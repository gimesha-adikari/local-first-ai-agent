//! Native playback of bounded speech segments on the desktop PipeWire graph.
//! The caller owns one stream per operation, including pause, drain and stop.

use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    ptr,
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicPtr, Ordering},
    },
    time::{Duration, Instant},
};

use agent_core::{
    inference::{Cancellation, ErrorCode, InferenceError, Result},
    synthesis::{MAX_SEGMENT_SECONDS, Pcm, PcmEncoding, SpeechFormat},
};
use zeroize::{Zeroize, Zeroizing};

use super::{
    Api, CoreMethods, DIRECTION_OUTPUT, FLAG_AUTOCONNECT, FLAG_DONT_RECONNECT, FLAG_MAP_BUFFERS,
    Hook, PwBuffer, RegistryEvents, RegistryMethods, STREAM_STATE_ERROR, STREAM_STATE_STREAMING,
    STREAM_STATE_UNCONNECTED, SpaData, SpaDict, SpaInterface, StreamEvents, VERSION_REGISTRY, api,
    lookup, spa,
};

const MAX_BLOCK_FRAMES: usize = 4096;
const FRAME_BYTES: usize = size_of::<i16>();
const OUTPUT_TIMEOUT: Duration = Duration::from_secs(3);
const DATA_WRITABLE: u32 = 1 << 1;

#[derive(Clone, Copy)]
pub(crate) struct PlaybackStatus {
    pub ready_for_segment: bool,
    pub started: bool,
    pub paused: bool,
    pub drained: bool,
}

#[derive(Default)]
struct State {
    segment: Option<Segment>,
    format: bool,
    streaming: bool,
    paused: bool,
    drained: bool,
    last_queued: Option<Instant>,
    failure: Option<OutputFailure>,
    route: Option<(u32, u32)>,
}

struct Segment {
    samples: Zeroizing<Vec<i16>>,
    offset: usize,
}

impl State {
    fn pending_frames(&self) -> u64 {
        self.segment
            .as_ref()
            .map_or(0, |segment| (segment.samples.len() - segment.offset) as u64)
    }
}

#[derive(Clone, Copy)]
enum OutputFailure {
    Disconnected,
    Unavailable,
    Unsupported,
}

impl From<OutputFailure> for InferenceError {
    fn from(failure: OutputFailure) -> Self {
        match failure {
            OutputFailure::Disconnected => Self::new(
                ErrorCode::ProviderUnavailable,
                "The audio output was disconnected.",
            ),
            OutputFailure::Unavailable => Self::new(
                ErrorCode::ProviderUnavailable,
                "No PipeWire audio output is available.",
            ),
            OutputFailure::Unsupported => Self::new(
                ErrorCode::UnsupportedCapability,
                "The audio output uses an unsupported PCM format.",
            ),
        }
    }
}

fn disconnected_or_unavailable(state: &State) -> OutputFailure {
    if state.format || state.last_queued.is_some() {
        OutputFailure::Disconnected
    } else {
        OutputFailure::Unavailable
    }
}

struct Callbacks {
    api: &'static Api,
    stream: AtomicPtr<c_void>,
    format: SpeechFormat,
    cancel: Cancellation,
    state: Mutex<State>,
}

impl Callbacks {
    fn lock(&self) -> Result<MutexGuard<'_, State>> {
        self.state
            .lock()
            .map_err(|_| OutputFailure::Unavailable.into())
    }
}

pub(crate) struct Playback {
    api: &'static Api,
    thread_loop: *mut c_void,
    context: *mut c_void,
    core: *mut c_void,
    registry: *mut c_void,
    stream: *mut c_void,
    registry_hook: Box<Hook>,
    stream_hook: Box<Hook>,
    callbacks: Box<Callbacks>,
    finishing: bool,
    drain_started: Option<Instant>,
    waiting_since: Instant,
}

struct LoopLock {
    api: &'static Api,
    thread_loop: *mut c_void,
}

impl LoopLock {
    fn new(api: &'static Api, thread_loop: *mut c_void) -> Self {
        // SAFETY: Playback keeps the started thread loop alive until unlock.
        unsafe { (api.loop_lock)(thread_loop) };
        Self { api, thread_loop }
    }
}

impl Drop for LoopLock {
    fn drop(&mut self) {
        unsafe { (self.api.loop_unlock)(self.thread_loop) };
    }
}

impl Playback {
    pub(crate) fn open(format: SpeechFormat, cancel: Cancellation) -> Result<Self> {
        if format.encoding != PcmEncoding::Signed16Le
            || format.channels != 1
            || !(8_000..=48_000).contains(&format.sample_rate)
        {
            return Err(OutputFailure::Unsupported.into());
        }
        let api = api().map_err(|_| OutputFailure::Unavailable)?;
        let latency = CString::new(format!("256/{}", format.sample_rate))
            .expect("fixed ASCII latency property");
        // SAFETY: the loop owns the stream callbacks. Their allocation stays
        // stable until the stream has been destroyed with the loop locked.
        unsafe {
            let thread_loop = (api.loop_new)(c"agent-speech-output".as_ptr(), ptr::null());
            if thread_loop.is_null() {
                return Err(OutputFailure::Unavailable.into());
            }
            if (api.loop_start)(thread_loop) < 0 {
                (api.loop_destroy)(thread_loop);
                return Err(OutputFailure::Unavailable.into());
            }
            let mut playback = Self {
                api,
                thread_loop,
                context: ptr::null_mut(),
                core: ptr::null_mut(),
                registry: ptr::null_mut(),
                stream: ptr::null_mut(),
                registry_hook: Box::new(Hook([ptr::null_mut(); 6])),
                stream_hook: Box::new(Hook([ptr::null_mut(); 6])),
                callbacks: Box::new(Callbacks {
                    api,
                    stream: AtomicPtr::new(ptr::null_mut()),
                    format,
                    cancel,
                    state: Mutex::default(),
                }),
                finishing: false,
                drain_started: None,
                waiting_since: Instant::now(),
            };
            let _lock = LoopLock::new(api, thread_loop);
            playback.context =
                (api.context_new)((api.loop_get_loop)(thread_loop), ptr::null_mut(), 0);
            if playback.context.is_null() {
                return Err(OutputFailure::Unavailable.into());
            }
            playback.core = (api.connect)(playback.context, ptr::null_mut(), 0);
            if playback.core.is_null() {
                return Err(OutputFailure::Unavailable.into());
            }
            let core = &*playback.core.cast::<SpaInterface>();
            let methods = &*core.funcs.cast::<CoreMethods>();
            playback.registry = (methods.get_registry)(core.data, VERSION_REGISTRY, 0);
            if playback.registry.is_null() {
                return Err(OutputFailure::Unavailable.into());
            }
            let registry = &*playback.registry.cast::<SpaInterface>();
            let listener = &*registry.funcs.cast::<RegistryMethods>();
            let data = (&raw mut *playback.callbacks).cast();
            if (listener.add_listener)(registry.data, &mut *playback.registry_hook, &REGISTRY, data)
                < 0
            {
                return Err(OutputFailure::Unavailable.into());
            }
            let props = (api.properties_new)(
                c"media.type".as_ptr(),
                c"Audio".as_ptr(),
                c"media.category".as_ptr(),
                c"Playback".as_ptr(),
                c"media.role".as_ptr(),
                c"Speech".as_ptr(),
                c"application.name".as_ptr(),
                c"local-first-ai-agent".as_ptr(),
                c"node.latency".as_ptr(),
                latency.as_ptr(),
                ptr::null::<c_char>(),
            );
            if props.is_null() {
                return Err(OutputFailure::Unavailable.into());
            }
            playback.stream = (api.stream_new)(playback.core, c"Chat Read aloud".as_ptr(), props);
            if playback.stream.is_null() {
                return Err(OutputFailure::Unavailable.into());
            }
            playback
                .callbacks
                .stream
                .store(playback.stream, Ordering::Release);
            (api.stream_add_listener)(playback.stream, &mut *playback.stream_hook, &STREAM, data);
            let format_pod = spa::mono_pcm_format(format.sample_rate);
            let mut params = [format_pod.as_ptr()];
            let flags = FLAG_AUTOCONNECT | FLAG_MAP_BUFFERS | FLAG_DONT_RECONNECT;
            if (api.stream_connect)(
                playback.stream,
                DIRECTION_OUTPUT,
                u32::MAX,
                flags,
                params.as_mut_ptr(),
                1,
            ) < 0
            {
                return Err(OutputFailure::Unavailable.into());
            }
            Ok(playback)
        }
    }

    pub(crate) fn enqueue(&mut self, pcm: Pcm) -> Result<()> {
        if pcm.format != self.callbacks.format
            || pcm.samples.is_empty()
            || pcm.samples.len() > pcm.format.sample_rate as usize * MAX_SEGMENT_SECONDS
        {
            return Err(InferenceError::new(
                ErrorCode::InvalidConfig,
                "Invalid speech playback segment.",
            ));
        }
        let mut state = self.callbacks.lock()?;
        if self.callbacks.cancel.is_cancelled() {
            return Err(stopped());
        }
        if self.finishing || state.segment.is_some() {
            return Err(InferenceError::new(
                ErrorCode::Busy,
                "The speech output buffer is occupied.",
            ));
        }
        if let Some(error) = state.failure {
            return Err(error.into());
        }
        state.segment = Some(Segment {
            samples: pcm.samples,
            offset: 0,
        });
        self.waiting_since = Instant::now();
        Ok(())
    }

    /// Frames accepted and not yet handed to the graph.
    pub(crate) fn pending_frames(&self) -> u64 {
        self.callbacks
            .lock()
            .map_or(0, |state| state.pending_frames())
    }

    /// Mark the last segment. Polling requests a graph drain once its final
    /// frames have been queued and waits for the drained event.
    pub(crate) fn finish(&mut self) -> Result<()> {
        let state = self.callbacks.lock()?;
        if let Some(error) = state.failure {
            return Err(error.into());
        }
        self.finishing = true;
        Ok(())
    }

    pub(crate) fn poll(&mut self, cancel: &Cancellation, paused: bool) -> Result<PlaybackStatus> {
        if cancel.is_cancelled() {
            return Err(stopped());
        }
        let _lock = LoopLock::new(self.api, self.thread_loop);
        let now = Instant::now();
        {
            let mut state = self.callbacks.lock()?;
            if let Some(error) = state.failure {
                return Err(error.into());
            }
            if state.paused != paused && !state.drained {
                state.paused = paused;
                self.waiting_since = now;
                self.drain_started = None;
                // A PipeWire call may dispatch a callback synchronously.
                drop(state);
                if unsafe { (self.api.stream_set_active)(self.stream, !paused) } < 0 {
                    return Err(OutputFailure::Disconnected.into());
                }
            }
        }
        let state = self.callbacks.lock()?;
        let ready = state.segment.is_none();
        let status = PlaybackStatus {
            ready_for_segment: ready && !self.finishing,
            started: state.last_queued.is_some(),
            paused: state.paused,
            drained: state.drained,
        };
        if paused || state.drained {
            return Ok(status);
        }
        if !state.streaming && now - self.waiting_since >= OUTPUT_TIMEOUT {
            return Err(disconnected_or_unavailable(&state).into());
        }
        if !ready
            && now
                - state
                    .last_queued
                    .unwrap_or(self.waiting_since)
                    .max(self.waiting_since)
                >= OUTPUT_TIMEOUT
        {
            return Err(disconnected_or_unavailable(&state).into());
        }
        if self.finishing && ready && state.streaming {
            if let Some(started) = self.drain_started {
                if now - started >= OUTPUT_TIMEOUT {
                    return Err(InferenceError::new(
                        ErrorCode::TimedOut,
                        "The audio output did not finish playback.",
                    ));
                }
            } else {
                drop(state);
                if unsafe { (self.api.stream_flush)(self.stream, true) } < 0 {
                    return Err(OutputFailure::Disconnected.into());
                }
                self.drain_started = Some(now);
            }
        }
        Ok(status)
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        // SAFETY: the loop lock serializes stream operations and callbacks.
        // No callback can outlive stream destruction.
        unsafe {
            let lock = LoopLock::new(self.api, self.thread_loop);
            if !self.stream.is_null() {
                self.callbacks
                    .stream
                    .store(ptr::null_mut(), Ordering::Release);
                (self.api.stream_set_active)(self.stream, false);
                (self.api.stream_flush)(self.stream, false);
                (self.api.stream_disconnect)(self.stream);
                (self.api.stream_destroy)(self.stream);
            }
            if !self.registry.is_null() {
                (self.api.proxy_destroy)(self.registry);
            }
            if !self.core.is_null() {
                (self.api.core_disconnect)(self.core);
            }
            drop(lock);
            (self.api.loop_stop)(self.thread_loop);
            if !self.context.is_null() {
                (self.api.context_destroy)(self.context);
            }
            (self.api.loop_destroy)(self.thread_loop);
        }
    }
}

unsafe extern "C" fn global(
    data: *mut c_void,
    link: u32,
    _: u32,
    kind: *const c_char,
    _: u32,
    props: *const SpaDict,
) {
    if kind.is_null() || unsafe { CStr::from_ptr(kind) }.to_bytes() != b"PipeWire:Interface:Link" {
        return;
    }
    let callbacks = unsafe { &*data.cast::<Callbacks>() };
    let stream = callbacks.stream.load(Ordering::Acquire);
    if stream.is_null() {
        return;
    }
    let node = unsafe { (callbacks.api.stream_node)(stream) };
    let output = unsafe { lookup(props, "link.output.node") }.and_then(|v| v.parse().ok());
    if node != u32::MAX
        && output == Some(node)
        && let Some(sink) = unsafe { lookup(props, "link.input.node") }.and_then(|v| v.parse().ok())
        && let Ok(mut state) = callbacks.lock()
    {
        state.route.get_or_insert((link, sink));
    }
}

unsafe extern "C" fn removed(data: *mut c_void, id: u32) {
    let callbacks = unsafe { &*data.cast::<Callbacks>() };
    if let Ok(mut state) = callbacks.lock()
        && state
            .route
            .is_some_and(|(link, sink)| id == link || id == sink)
        && !state.drained
    {
        state.failure.get_or_insert(OutputFailure::Disconnected);
    }
}

unsafe extern "C" fn state_changed(data: *mut c_void, old: c_int, new: c_int, _: *const c_char) {
    let callbacks = unsafe { &*data.cast::<Callbacks>() };
    if let Ok(mut state) = callbacks.lock() {
        if new == STREAM_STATE_ERROR || (new == STREAM_STATE_UNCONNECTED && old != new) {
            let failure = disconnected_or_unavailable(&state);
            state.failure.get_or_insert(failure);
        }
        state.streaming = new == STREAM_STATE_STREAMING;
    }
}

unsafe extern "C" fn parameter(data: *mut c_void, id: u32, pod: *const u8) {
    if id != spa::PARAM_FORMAT {
        return;
    }
    let callbacks = unsafe { &*data.cast::<Callbacks>() };
    if let Ok(mut state) = callbacks.lock() {
        if pod.is_null() {
            if state.format {
                state.failure.get_or_insert(OutputFailure::Disconnected);
            }
            state.format = false;
            return;
        }
        let size = unsafe { pod.cast::<u32>().read_unaligned() } as usize;
        state.format = size <= 65_536
            && spa::is_mono_pcm_format(
                unsafe { std::slice::from_raw_parts(pod, size + 8) },
                callbacks.format.sample_rate,
            ) == Some(true);
        if !state.format {
            state.failure.get_or_insert(OutputFailure::Unsupported);
        }
    }
}

unsafe fn buffer_data(buffer: &PwBuffer) -> Option<&SpaData> {
    let spa = unsafe { buffer.buffer.as_ref() }?;
    if spa.n_datas != 1 {
        return None;
    }
    let data = unsafe { spa.datas.as_ref() }?;
    if data.data.is_null()
        || data.chunk.is_null()
        || data.maxsize < FRAME_BYTES as u32
        || data.flags & DATA_WRITABLE == 0
        || !matches!(data.kind, spa::DATA_MEM_PTR | spa::DATA_MEM_FD)
    {
        return None;
    }
    Some(data)
}

unsafe fn write_frames(buffer: &mut PwBuffer, samples: &[i16]) -> Option<usize> {
    let data = unsafe { buffer_data(buffer) }?;
    let requested = if buffer.requested == 0 {
        1024
    } else {
        buffer.requested
    };
    let frames = samples
        .len()
        .min(data.maxsize as usize / FRAME_BYTES)
        .min(requested.min(MAX_BLOCK_FRAMES as u64) as usize);
    // SAFETY: PipeWire lends a writable mapped buffer until it is queued.
    // Only the validated number of bytes is touched.
    let bytes =
        unsafe { std::slice::from_raw_parts_mut(data.data.cast::<u8>(), frames * FRAME_BYTES) };
    for (sample, target) in samples.iter().zip(bytes.as_chunks_mut::<FRAME_BYTES>().0) {
        *target = sample.to_le_bytes();
    }
    let chunk = unsafe { &mut *data.chunk };
    chunk.offset = 0;
    chunk.size = bytes.len() as u32;
    chunk.stride = FRAME_BYTES as i32;
    chunk.flags = 0;
    buffer.size = frames as u64;
    Some(frames)
}

fn stopped() -> InferenceError {
    InferenceError::new(ErrorCode::Cancelled, "Speech playback was stopped.")
}

unsafe extern "C" fn process(data: *mut c_void) {
    let callbacks = unsafe { &*data.cast::<Callbacks>() };
    let Ok(mut state) = callbacks.lock() else {
        return;
    };
    if callbacks.cancel.is_cancelled() {
        state.segment = None;
        return;
    }
    if !state.format || state.paused || state.failure.is_some() {
        return;
    }
    let Some(segment) = state.segment.as_mut() else {
        return;
    };
    let stream = callbacks.stream.load(Ordering::Acquire);
    if stream.is_null() {
        return;
    }
    let Some(buffer) = (unsafe { (callbacks.api.stream_dequeue)(stream).as_mut() }) else {
        return;
    };
    let Some(frames) = (unsafe { write_frames(buffer, &segment.samples[segment.offset..]) }) else {
        state.failure = Some(OutputFailure::Unsupported);
        return;
    };
    if callbacks.cancel.is_cancelled() {
        // Cancellation raced the write. Return this buffer empty and
        // erase the PCM written into it before resubmitting it.
        if let Some(data) = unsafe { buffer_data(buffer) } {
            unsafe { std::slice::from_raw_parts_mut(data.data.cast::<u8>(), frames * FRAME_BYTES) }
                .zeroize();
        }
        let _ = unsafe { write_frames(buffer, &[]) };
        unsafe { (callbacks.api.stream_queue)(stream, buffer) };
        state.segment = None;
        return;
    }
    if unsafe { (callbacks.api.stream_queue)(stream, buffer) } < 0 {
        state.failure = Some(OutputFailure::Disconnected);
        return;
    }
    segment.samples[segment.offset..segment.offset + frames].zeroize();
    segment.offset += frames;
    if segment.offset == segment.samples.len() {
        state.segment = None;
    }
    state.last_queued = Some(Instant::now());
}

unsafe extern "C" fn remove_buffer(_: *mut c_void, buffer: *mut c_void) {
    let buffer = unsafe { &*buffer.cast::<PwBuffer>() };
    if let Some(data) = unsafe { buffer_data(buffer) } {
        // PipeWire has withdrawn this writable buffer and calls us before
        // unmapping it. Clear the full region previously written by us.
        let len = (data.maxsize as usize).min(MAX_BLOCK_FRAMES * FRAME_BYTES);
        unsafe { std::slice::from_raw_parts_mut(data.data.cast::<u8>(), len) }.zeroize();
    }
}

unsafe extern "C" fn drained(data: *mut c_void) {
    let callbacks = unsafe { &*data.cast::<Callbacks>() };
    if let Ok(mut state) = callbacks.lock() {
        state.drained = true;
    }
}

static STREAM: StreamEvents = StreamEvents {
    state_changed: Some(state_changed),
    param_changed: Some(parameter),
    process: Some(process),
    remove_buffer: Some(remove_buffer),
    drained: Some(drained),
    ..super::EVENTS
};

static REGISTRY: RegistryEvents = RegistryEvents {
    version: 0,
    global: Some(global),
    global_remove: Some(removed),
};

#[cfg(test)]
mod tests {
    use super::super::{SpaBuffer, SpaChunk};
    use super::*;
    use agent_core::synthesis::KOKORO_PCM;

    #[test]
    fn rejects_unsupported_playback_format_before_opening_pipewire() {
        let stereo = SpeechFormat {
            channels: 2,
            ..KOKORO_PCM
        };
        let error = Playback::open(stereo, Cancellation::default())
            .err()
            .expect("stereo refused");
        assert_eq!(error.code, ErrorCode::UnsupportedCapability);
    }

    #[test]
    fn counts_the_frames_not_yet_handed_to_the_graph() {
        let mut state = State::default();
        assert_eq!(state.pending_frames(), 0);
        state.segment = Some(Segment {
            samples: Zeroizing::new(vec![0; 5]),
            offset: 2,
        });
        assert_eq!(state.pending_frames(), 3);
    }

    #[test]
    fn bounds_writes_to_requested_frames_and_writable_capacity() {
        let mut memory = [0xffu8; 6];
        let mut chunk = SpaChunk {
            offset: 0,
            size: 0,
            stride: 0,
            flags: 0,
        };
        let mut data = SpaData {
            kind: spa::DATA_MEM_PTR,
            flags: DATA_WRITABLE,
            fd: -1,
            mapoffset: 0,
            maxsize: 4,
            data: memory.as_mut_ptr().cast(),
            chunk: &raw mut chunk,
        };
        let mut spa = SpaBuffer {
            n_metas: 0,
            n_datas: 1,
            metas: ptr::null_mut(),
            datas: &raw mut data,
        };
        let mut buffer = PwBuffer {
            buffer: &raw mut spa,
            user_data: ptr::null_mut(),
            size: 0,
            requested: 1,
        };
        let samples = [0x1234i16, -2, 0];
        assert_eq!(unsafe { write_frames(&mut buffer, &samples) }, Some(1));
        assert_eq!(memory, [0x34, 0x12, 0xff, 0xff, 0xff, 0xff]);
        assert_eq!((buffer.size, chunk.size, chunk.stride), (1, 2, 2));

        buffer.requested = 3;
        assert_eq!(unsafe { write_frames(&mut buffer, &samples) }, Some(2));
        assert_eq!(memory, [0x34, 0x12, 0xfe, 0xff, 0xff, 0xff]);
        assert_eq!((buffer.size, chunk.size, chunk.stride), (2, 4, 2));

        unsafe { (*spa.datas).flags = 0 };
        assert_eq!(unsafe { write_frames(&mut buffer, &samples) }, None);
    }
}
