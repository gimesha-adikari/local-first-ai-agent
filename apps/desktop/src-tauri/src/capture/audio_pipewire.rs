//! Native microphone streams on the desktop user's PipeWire graph. Camera
//! portal access is a separate mechanism and is only used for video.

use agent_core::audio::{
    CAPTURE_RATE, CapturedAudio, MAX_RECORDING_SECONDS, Microphone, microphone_labels,
};
use std::{
    ffi::CString,
    sync::{
        MutexGuard,
        atomic::{AtomicPtr, Ordering},
    },
};
use zeroize::Zeroizing;

use super::{
    Api, CoreEvents, CoreMethods, DIRECTION_INPUT, FLAG_AUTOCONNECT, FLAG_DONT_RECONNECT,
    FLAG_MAP_BUFFERS, Hook, PW_ID_CORE, RegistryEvents, RegistryMethods, STREAM_STATE_ERROR,
    STREAM_STATE_UNCONNECTED, SpaDict, SpaInterface, StreamEvents, VERSION_REGISTRY, api,
    chunk_bytes, lookup, spa,
};
use std::{
    ffi::{CStr, c_char, c_int, c_void},
    ptr,
    sync::Mutex,
    time::{Duration, Instant},
};

const MAX_SAMPLES: usize = CAPTURE_RATE * MAX_RECORDING_SECONDS;
const STARTUP: Duration = Duration::from_secs(3);
const MISSING_AUDIO: Duration = Duration::from_millis(750);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AudioFailure {
    Unavailable,
    Disconnected,
    NoSamples,
    Unsupported,
    MissingSamples,
    Cancelled,
}

type Result<T> = std::result::Result<T, AudioFailure>;

#[derive(Clone, Serialize)]
pub(crate) struct Device {
    #[serde(skip)]
    node: u32,
    pub id: String,
    pub name: String,
}

use serde::Serialize;

#[derive(Default)]
struct Graph {
    devices: Vec<Device>,
    serial: Option<i32>,
    listed: bool,
    target: Option<u32>,
    format: bool,
    failure: Option<AudioFailure>,
    last: Option<Instant>,
    level: f32,
    samples: Zeroizing<Vec<i16>>,
}

struct Capture {
    api: &'static Api,
    thread_loop: *mut c_void,
    context: *mut c_void,
    core: *mut c_void,
    registry: *mut c_void,
    stream: *mut c_void,
    core_hook: Hook,
    registry_hook: Hook,
    stream_hook: Hook,
    callbacks: Box<Callbacks>,
}

struct Callbacks {
    api: &'static Api,
    thread_loop: *mut c_void,
    stream: AtomicPtr<c_void>,
    graph: Mutex<Graph>,
}

impl Callbacks {
    fn lock(&self) -> Result<MutexGuard<'_, Graph>> {
        self.graph.lock().map_err(|_| AudioFailure::Unavailable)
    }

    fn signal(&self) {
        unsafe { (self.api.loop_signal)(self.thread_loop, false) };
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        // The loop remains locked until its proxies and hooks are detached.
        unsafe {
            if !self.stream.is_null() {
                (self.api.stream_disconnect)(self.stream);
                (self.api.stream_destroy)(self.stream);
            }
            if !self.registry.is_null() {
                (self.api.proxy_destroy)(self.registry);
            }
            if !self.core.is_null() {
                (self.api.core_disconnect)(self.core);
            }
            (self.api.loop_unlock)(self.thread_loop);
            (self.api.loop_stop)(self.thread_loop);
            (self.api.context_destroy)(self.context);
            (self.api.loop_destroy)(self.thread_loop);
        }
    }
}

impl Capture {
    fn connect() -> Result<Box<Self>> {
        let api = api().map_err(|_| AudioFailure::Unavailable)?;
        // SAFETY: handles are checked before use. PipeWire emits callbacks
        // on its locked thread loop. The pinned allocation and hooks outlive
        // every proxy that can invoke a callback.
        unsafe {
            let thread_loop = (api.loop_new)(c"agent-microphone".as_ptr(), ptr::null());
            if thread_loop.is_null() {
                return Err(AudioFailure::Unavailable);
            }
            let context = (api.context_new)((api.loop_get_loop)(thread_loop), ptr::null_mut(), 0);
            if context.is_null() {
                (api.loop_destroy)(thread_loop);
                return Err(AudioFailure::Unavailable);
            }
            if (api.loop_start)(thread_loop) < 0 {
                (api.context_destroy)(context);
                (api.loop_destroy)(thread_loop);
                return Err(AudioFailure::Unavailable);
            }
            (api.loop_lock)(thread_loop);
            let mut capture = Box::new(Self {
                api,
                thread_loop,
                context,
                core: ptr::null_mut(),
                registry: ptr::null_mut(),
                stream: ptr::null_mut(),
                core_hook: Hook([ptr::null_mut(); 6]),
                registry_hook: Hook([ptr::null_mut(); 6]),
                stream_hook: Hook([ptr::null_mut(); 6]),
                callbacks: Box::new(Callbacks {
                    api,
                    thread_loop,
                    stream: AtomicPtr::new(ptr::null_mut()),
                    graph: Mutex::new(Graph::default()),
                }),
            });
            capture.core = (api.connect)(context, ptr::null_mut(), 0);
            if capture.core.is_null() {
                return Err(AudioFailure::Unavailable);
            }
            let data = (&raw mut *capture.callbacks).cast();
            let core = &*(capture.core as *const SpaInterface);
            let methods = &*(core.funcs as *const CoreMethods);
            (methods.add_listener)(core.data, &mut capture.core_hook, &CORE, data);
            capture.registry = (methods.get_registry)(core.data, VERSION_REGISTRY, 0);
            if capture.registry.is_null() {
                return Err(AudioFailure::Unavailable);
            }
            let registry = &*(capture.registry as *const SpaInterface);
            let listener = &*(registry.funcs as *const RegistryMethods);
            (listener.add_listener)(registry.data, &mut capture.registry_hook, &REGISTRY, data);
            let sequence = (methods.sync)(core.data, PW_ID_CORE, 0);
            if sequence < 0 {
                return Err(AudioFailure::Unavailable);
            }
            capture.lock()?.serial = Some(sequence);
            Ok(capture)
        }
    }

    fn lock(&self) -> Result<MutexGuard<'_, Graph>> {
        self.callbacks.lock()
    }

    fn wait(&self) {
        let mut deadline = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        unsafe {
            if (self.api.loop_get_time)(self.thread_loop, &mut deadline, 25_000_000) == 0 {
                (self.api.loop_timed_wait)(self.thread_loop, &deadline);
            }
        }
    }

    fn wait_for_listing(&self, live: &dyn Fn() -> bool) -> Result<Vec<Device>> {
        let until = Instant::now() + STARTUP;
        loop {
            if !live() {
                return Err(AudioFailure::Cancelled);
            }
            {
                let graph = self.lock()?;
                if let Some(error) = graph.failure {
                    return Err(error);
                }
                if graph.listed {
                    let mut devices = graph.devices.clone();
                    devices.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
                    return Ok(devices);
                }
            }
            if Instant::now() >= until {
                return Err(AudioFailure::Unavailable);
            }
            self.wait();
        }
    }

    fn open_stream(&mut self, device: &Device) -> Result<()> {
        let serial = CString::new(device.id.as_str()).map_err(|_| AudioFailure::Unavailable)?;
        {
            let mut graph = self.lock()?;
            graph.target = Some(device.node);
            graph.samples = Zeroizing::new(Vec::with_capacity(MAX_SAMPLES));
        }
        // SAFETY: the stream and hook are kept live under the loop lock.
        // The requested object is identified by its non-recycled serial.
        unsafe {
            let properties = (self.api.properties_new)(
                c"media.type".as_ptr(),
                c"Audio".as_ptr(),
                c"media.category".as_ptr(),
                c"Capture".as_ptr(),
                c"media.role".as_ptr(),
                c"Communication".as_ptr(),
                c"application.name".as_ptr(),
                c"local-first-ai-agent".as_ptr(),
                c"target.object".as_ptr(),
                serial.as_ptr(),
                c"node.dont-fallback".as_ptr(),
                c"true".as_ptr(),
                c"node.dont-reconnect".as_ptr(),
                c"true".as_ptr(),
                ptr::null::<c_char>(),
            );
            self.stream =
                (self.api.stream_new)(self.core, c"Chat voice input".as_ptr(), properties);
            if self.stream.is_null() {
                return Err(AudioFailure::Unavailable);
            }
            self.callbacks.stream.store(self.stream, Ordering::Release);
            let data = (&raw mut *self.callbacks).cast();
            (self.api.stream_add_listener)(self.stream, &mut self.stream_hook, &STREAM, data);
            let format = spa::microphone_format();
            let mut params = [format.as_ptr()];
            let flags = FLAG_AUTOCONNECT | FLAG_MAP_BUFFERS | FLAG_DONT_RECONNECT;
            if (self.api.stream_connect)(
                self.stream,
                DIRECTION_INPUT,
                u32::MAX,
                flags,
                params.as_mut_ptr(),
                1,
            ) < 0
            {
                return Err(AudioFailure::Unavailable);
            }
        }
        Ok(())
    }
}

pub(crate) fn microphones() -> Result<Vec<Device>> {
    Capture::connect()?.wait_for_listing(&|| true)
}

/// Starts only when the caller already holds a live observation lease and
/// has displayed its recording indicator. The stream is destroyed before
/// any audio is returned.
pub(crate) fn record(
    source: Microphone<'_>,
    live: &dyn Fn() -> bool,
    stop: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(usize, f32),
) -> Result<CapturedAudio> {
    if !live() {
        return Err(AudioFailure::Cancelled);
    }
    let mut capture = Capture::connect()?;
    let device = capture
        .wait_for_listing(live)?
        .into_iter()
        .find(|device| device.id == source.device_id)
        .ok_or(AudioFailure::Disconnected)?;
    if !live() || stop() {
        return Err(AudioFailure::Cancelled);
    }
    capture.open_stream(&device)?;
    let started = Instant::now();
    let samples = loop {
        if !live() {
            return Err(AudioFailure::Cancelled);
        }
        {
            let mut graph = capture.lock()?;
            if let Some(error) = graph.failure {
                return Err(error);
            }
            if let Some(last) = graph.last {
                if last.elapsed() > MISSING_AUDIO {
                    return Err(AudioFailure::MissingSamples);
                }
            } else if started.elapsed() >= STARTUP {
                return Err(AudioFailure::NoSamples);
            }
            if stop()
                || started.elapsed() >= Duration::from_secs(MAX_RECORDING_SECONDS as u64)
                || graph.samples.len() == MAX_SAMPLES
            {
                break std::mem::take(&mut graph.samples);
            }
            progress(graph.samples.len(), graph.level);
        }
        capture.wait();
    };
    drop(capture);
    Ok(CapturedAudio {
        samples,
        sample_rate: CAPTURE_RATE,
        channels: 1,
        labels: microphone_labels(),
    })
}

unsafe extern "C" fn global(
    data: *mut c_void,
    node: u32,
    _: u32,
    kind: *const c_char,
    _: u32,
    props: *const SpaDict,
) {
    if kind.is_null()
        || unsafe { CStr::from_ptr(kind) }.to_bytes() != b"PipeWire:Interface:Node"
        || unsafe { lookup(props, "media.class") }.as_deref() != Some("Audio/Source")
    {
        return;
    }
    let Some(id) =
        (unsafe { lookup(props, "object.serial") }).filter(|id| id.parse::<u64>().is_ok())
    else {
        return;
    };
    let name = unsafe { lookup(props, "node.description") }
        .or_else(|| unsafe { lookup(props, "node.nick") })
        .unwrap_or_else(|| "Microphone".to_owned());
    let capture = unsafe { &*data.cast::<Callbacks>() };
    if let Ok(mut graph) = capture.lock() {
        graph.devices.retain(|entry| entry.node != node);
        if graph.devices.len() < 32 {
            graph.devices.push(Device { node, id, name });
        }
    }
}

unsafe extern "C" fn removed(data: *mut c_void, node: u32) {
    let capture = unsafe { &*data.cast::<Callbacks>() };
    if let Ok(mut graph) = capture.lock() {
        graph.devices.retain(|entry| entry.node != node);
        if graph.target == Some(node) {
            graph.failure = Some(AudioFailure::Disconnected);
        }
    }
    capture.signal();
}

unsafe extern "C" fn done(data: *mut c_void, id: u32, sequence: i32) {
    let capture = unsafe { &*data.cast::<Callbacks>() };
    if id == PW_ID_CORE
        && let Ok(mut graph) = capture.lock()
        && graph.serial == Some(sequence)
    {
        graph.listed = true;
        capture.signal();
    }
}

unsafe extern "C" fn core_error(data: *mut c_void, id: u32, _: c_int, _: c_int, _: *const c_char) {
    let capture = unsafe { &*data.cast::<Callbacks>() };
    if id == PW_ID_CORE
        && let Ok(mut graph) = capture.lock()
    {
        graph.failure = Some(AudioFailure::Unavailable);
        capture.signal();
    }
}

unsafe extern "C" fn state(data: *mut c_void, old: c_int, new: c_int, _: *const c_char) {
    let capture = unsafe { &*data.cast::<Callbacks>() };
    if (new == STREAM_STATE_ERROR || (new == STREAM_STATE_UNCONNECTED && old != new))
        && let Ok(mut graph) = capture.lock()
    {
        let failure = if graph.last.is_some() {
            AudioFailure::Disconnected
        } else {
            AudioFailure::Unavailable
        };
        graph.failure.get_or_insert(failure);
        capture.signal();
    }
}

unsafe extern "C" fn parameter(data: *mut c_void, id: u32, parameter: *const u8) {
    if id != spa::PARAM_FORMAT || parameter.is_null() {
        return;
    }
    let capture = unsafe { &*data.cast::<Callbacks>() };
    let size = unsafe { parameter.cast::<u32>().read_unaligned() } as usize;
    let supported = size <= 65_536
        && spa::is_microphone_format(unsafe { std::slice::from_raw_parts(parameter, size + 8) })
            == Some(true);
    if let Ok(mut graph) = capture.lock() {
        graph.format = supported;
        if !supported {
            graph.failure = Some(AudioFailure::Unsupported);
        }
    }
    capture.signal();
}

unsafe extern "C" fn process(data: *mut c_void) {
    let capture = unsafe { &*data.cast::<Callbacks>() };
    let stream = capture.stream.load(Ordering::Acquire);
    let buffer = unsafe { (capture.api.stream_dequeue)(stream) };
    if buffer.is_null() {
        return;
    }
    if let Ok(mut graph) = capture.lock()
        && graph.format
        && graph.failure.is_none()
        && let Err(error) = unsafe { append(&mut graph, &*buffer) }
    {
        graph.failure = Some(error);
    }
    unsafe { (capture.api.stream_queue)(stream, buffer) };
    capture.signal();
}

unsafe fn append(graph: &mut Graph, buffer: &super::PwBuffer) -> Result<()> {
    let spa = unsafe { buffer.buffer.as_ref() }.ok_or(AudioFailure::Unsupported)?;
    if spa.n_datas != 1 {
        return Err(AudioFailure::Unsupported);
    }
    let data = unsafe { spa.datas.as_ref() }.ok_or(AudioFailure::Unsupported)?;
    let chunk = unsafe { data.chunk.as_ref() }.ok_or(AudioFailure::Unsupported)?;
    if chunk.flags & 1 != 0 {
        return Err(AudioFailure::MissingSamples);
    }
    if chunk.size == 0 {
        return Ok(());
    }
    if data.data.is_null()
        || data.maxsize == 0
        || !matches!(data.kind, spa::DATA_MEM_PTR | spa::DATA_MEM_FD)
        || !matches!(chunk.stride, 0 | 2)
        || !chunk.size.is_multiple_of(2)
    {
        return Err(AudioFailure::Unsupported);
    }
    let offset = chunk.offset % data.maxsize;
    // A period of more than one second indicates an unsupported layout.
    if chunk.size > (CAPTURE_RATE * 2) as u32 {
        return Err(AudioFailure::MissingSamples);
    }
    let memory =
        unsafe { std::slice::from_raw_parts(data.data.cast::<u8>(), data.maxsize as usize) };
    let bytes = chunk_bytes(memory, offset, chunk.size).ok_or(AudioFailure::MissingSamples)?;
    let remaining = MAX_SAMPLES - graph.samples.len();
    let mut peak = 0;
    for sample in bytes.as_chunks::<2>().0.iter().take(remaining) {
        let value = if chunk.flags & 2 != 0 {
            0
        } else {
            i16::from_le_bytes(*sample)
        };
        peak = peak.max(value.unsigned_abs());
        graph.samples.push(value);
    }
    graph.last = Some(Instant::now());
    graph.level = f32::from(peak) / 32768.0;
    Ok(())
}

static CORE: CoreEvents = CoreEvents {
    done: Some(done),
    error: Some(core_error),
    ..super::CORE_EVENTS
};
static REGISTRY: RegistryEvents = RegistryEvents {
    version: 0,
    global: Some(global),
    global_remove: Some(removed),
};
static STREAM: StreamEvents = StreamEvents {
    state_changed: Some(state),
    param_changed: Some(parameter),
    process: Some(process),
    ..super::EVENTS
};
