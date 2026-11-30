//! Native microphone and selected output-monitor streams on the user's PipeWire graph.

use agent_core::audio::{
    CAPTURE_RATE, CapturedAudio, LiveAudioKind, MAX_RECORDING_SECONDS, Microphone,
    microphone_labels,
};
use std::{
    collections::HashMap,
    ffi::CString,
    sync::{
        Arc, MutexGuard,
        atomic::{AtomicBool, AtomicPtr, Ordering},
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
    RouteUnverified,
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
    pub kind: LiveAudioKind,
}

use serde::Serialize;

#[derive(Default)]
struct Graph {
    cookie: Option<u32>,
    devices: Vec<Device>,
    serial: Option<i32>,
    listed: bool,
    target: Option<u32>,
    max_samples: usize,
    route: Option<LiveAudioKind>,
    links: HashMap<u32, Link>,
    monitor_ports: HashMap<u32, u32>,
    verified_route: bool,
    format: bool,
    failure: Option<AudioFailure>,
    last: Option<Instant>,
    level: f32,
    samples: Zeroizing<Vec<i16>>,
    copy_samples: Option<Arc<AtomicBool>>,
}

struct Link {
    input: u32,
    output: u32,
    port: u32,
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

    fn open_stream(&mut self, device: &Device, continuous: bool) -> Result<()> {
        let serial = CString::new(device.id.as_str()).map_err(|_| AudioFailure::Unavailable)?;
        {
            let mut graph = self.lock()?;
            graph.target = Some(device.node);
            graph.route = continuous.then_some(device.kind);
            graph.max_samples = if continuous {
                CAPTURE_RATE * 2
            } else {
                MAX_SAMPLES
            };
            graph.samples = Zeroizing::new(Vec::with_capacity(graph.max_samples));
        }
        // SAFETY: the stream and hook are kept live under the loop lock.
        // The requested object is identified by its non-recycled serial.
        unsafe {
            let monitor = if device.kind == LiveAudioKind::SystemAudio {
                c"true"
            } else {
                c"false"
            };
            let stream_name = if self.lock()?.copy_samples.is_some() {
                c"Voice conversation"
            } else if continuous {
                c"Live captions"
            } else {
                c"Chat voice input"
            };
            let role = if continuous {
                c"Production"
            } else {
                c"Communication"
            };
            let properties = (self.api.properties_new)(
                c"media.type".as_ptr(),
                c"Audio".as_ptr(),
                c"media.category".as_ptr(),
                c"Capture".as_ptr(),
                c"media.role".as_ptr(),
                role.as_ptr(),
                c"application.name".as_ptr(),
                c"local-first-ai-agent".as_ptr(),
                c"target.object".as_ptr(),
                serial.as_ptr(),
                c"node.dont-fallback".as_ptr(),
                c"true".as_ptr(),
                c"node.dont-reconnect".as_ptr(),
                c"true".as_ptr(),
                c"node.dont-move".as_ptr(),
                c"true".as_ptr(),
                c"stream.capture.sink".as_ptr(),
                monitor.as_ptr(),
                ptr::null::<c_char>(),
            );
            self.stream = (self.api.stream_new)(self.core, stream_name.as_ptr(), properties);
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

pub(crate) fn inputs() -> Result<(u32, Vec<Device>)> {
    let capture = Capture::connect()?;
    let devices = capture.wait_for_listing(&|| true)?;
    let graph = capture.lock()?;
    Ok((graph.cookie.ok_or(AudioFailure::RouteUnverified)?, devices))
}

pub(crate) fn microphones() -> Result<Vec<Device>> {
    Ok(Capture::connect()?
        .wait_for_listing(&|| true)?
        .into_iter()
        .filter(|device| device.kind == LiveAudioKind::Microphone)
        .collect())
}

/// The owner calls this on a capture thread. The callback must return promptly
/// and must never wait for recognition or a frontend receiver to catch up.
pub(crate) fn capture_live(
    kind: LiveAudioKind,
    cookie: u32,
    serial: u64,
    live: &dyn Fn() -> bool,
    receive: impl FnMut(&Device, &[i16]),
) -> Result<()> {
    capture_continuous(kind, cookie, serial, live, None, receive)
}

pub(crate) fn capture_voice(
    cookie: u32,
    serial: u64,
    live: &dyn Fn() -> bool,
    copy_samples: Arc<AtomicBool>,
    receive: impl FnMut(&Device, &[i16]),
) -> Result<()> {
    capture_continuous(
        LiveAudioKind::Microphone,
        cookie,
        serial,
        live,
        Some(copy_samples),
        receive,
    )
}

fn capture_continuous(
    kind: LiveAudioKind,
    cookie: u32,
    serial: u64,
    live: &dyn Fn() -> bool,
    copy_samples: Option<Arc<AtomicBool>>,
    mut receive: impl FnMut(&Device, &[i16]),
) -> Result<()> {
    let mut capture = Capture::connect()?;
    let device = capture
        .wait_for_listing(live)?
        .into_iter()
        .find(|device| device.kind == kind && device.id.parse() == Ok(serial))
        .ok_or(AudioFailure::Disconnected)?;
    if capture.lock()?.cookie != Some(cookie) {
        return Err(AudioFailure::Disconnected);
    }
    if !live() {
        return Err(AudioFailure::Cancelled);
    }
    capture.lock()?.copy_samples = copy_samples;
    capture.open_stream(&device, true)?;
    let opened = Instant::now();
    let mut batch = Zeroizing::new(Vec::with_capacity(CAPTURE_RATE * 2));
    while live() {
        {
            let mut graph = capture.lock()?;
            let node = unsafe { (capture.api.stream_node)(capture.stream) };
            verify_route(&mut graph, node);
            if let Some(error) = graph.failure {
                return Err(error);
            }
            match graph.last {
                Some(last) if last.elapsed() > MISSING_AUDIO => {
                    return Err(AudioFailure::MissingSamples);
                }
                None if opened.elapsed() >= STARTUP => {
                    return Err(if graph.verified_route {
                        AudioFailure::NoSamples
                    } else {
                        AudioFailure::RouteUnverified
                    });
                }
                _ => {}
            }
            std::mem::swap(&mut graph.samples, &mut batch);
        }
        if !batch.is_empty() && live() {
            receive(&device, &batch);
        }
        use zeroize::Zeroize;
        batch.zeroize();
        capture.wait();
    }
    Err(AudioFailure::Cancelled)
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
        .find(|device| device.kind == LiveAudioKind::Microphone && device.id == source.device_id)
        .ok_or(AudioFailure::Disconnected)?;
    if !live() || stop() {
        return Err(AudioFailure::Cancelled);
    }
    capture.open_stream(&device, false)?;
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
    if kind.is_null() {
        return;
    }
    let callbacks = unsafe { &*data.cast::<Callbacks>() };
    let Ok(mut graph) = callbacks.lock() else {
        return;
    };
    let prop = |key| unsafe { lookup(props, key) };
    let number = |key| prop(key).and_then(|value| value.parse::<u32>().ok());
    match unsafe { CStr::from_ptr(kind) }.to_bytes() {
        b"PipeWire:Interface:Node" => {
            let kind = match prop("media.class").as_deref() {
                Some("Audio/Sink") => LiveAudioKind::SystemAudio,
                Some("Audio/Source") if prop("device.class").as_deref() != Some("monitor") => {
                    LiveAudioKind::Microphone
                }
                _ => return,
            };
            let Some(id) = prop("object.serial").filter(|id| id.parse::<u64>().is_ok()) else {
                return;
            };
            let name = prop("node.description")
                .or_else(|| prop("node.nick"))
                .or_else(|| prop("node.name"))
                .unwrap_or_else(|| match kind {
                    LiveAudioKind::Microphone => "Microphone".to_owned(),
                    LiveAudioKind::SystemAudio => "Audio output".to_owned(),
                });
            graph.devices.retain(|entry| entry.node != node);
            if graph.devices.len() < 128 {
                graph.devices.push(Device {
                    node,
                    id,
                    name: name.chars().take(160).collect(),
                    kind,
                });
            }
        }
        b"PipeWire:Interface:Port" if prop("port.monitor").as_deref() == Some("true") => {
            if let Some(owner) = number("node.id") {
                if graph.monitor_ports.len() == 4096 {
                    graph.failure = Some(AudioFailure::RouteUnverified);
                } else {
                    graph.monitor_ports.insert(node, owner);
                }
            }
        }
        b"PipeWire:Interface:Link" => {
            if let (Some(input), Some(output), Some(port)) = (
                number("link.input.node"),
                number("link.output.node"),
                number("link.output.port"),
            ) {
                if graph.links.len() == 4096 {
                    graph.failure = Some(AudioFailure::RouteUnverified);
                } else {
                    graph.links.insert(
                        node,
                        Link {
                            input,
                            output,
                            port,
                        },
                    );
                }
            }
        }
        _ => {}
    }
}

/// All incoming links must come directly from the approved native node.
/// For playback, the output port must independently identify as a monitor.
fn verify_route(graph: &mut Graph, stream_node: u32) -> bool {
    let (Some(kind), Some(target)) = (graph.route, graph.target) else {
        return true;
    };
    let mut incoming = graph
        .links
        .values()
        .filter(|link| link.input == stream_node)
        .peekable();
    let linked = incoming.peek().is_some();
    let valid = incoming.all(|link| {
        link.output == target
            && match kind {
                LiveAudioKind::SystemAudio => graph.monitor_ports.get(&link.port) == Some(&target),
                LiveAudioKind::Microphone => !graph.monitor_ports.contains_key(&link.port),
            }
    });
    if !valid || (!linked && graph.verified_route) {
        graph.failure = Some(AudioFailure::RouteUnverified);
    }
    graph.verified_route = linked && valid;
    graph.verified_route
}

unsafe extern "C" fn removed(data: *mut c_void, node: u32) {
    let capture = unsafe { &*data.cast::<Callbacks>() };
    if let Ok(mut graph) = capture.lock() {
        graph.devices.retain(|entry| entry.node != node);
        graph.links.remove(&node);
        graph.monitor_ports.remove(&node);
        if graph.target == Some(node) {
            graph.failure = Some(AudioFailure::Disconnected);
        }
    }
    capture.signal();
}

/// Prefix of pw_core_info. A serial is unique only within this server.
#[repr(C)]
struct CoreIdentity {
    _id: u32,
    cookie: u32,
}

unsafe extern "C" fn core_info(data: *mut c_void, info: *const c_void) {
    let callbacks = unsafe { &*data.cast::<Callbacks>() };
    if let Some(info) = unsafe { info.cast::<CoreIdentity>().as_ref() }
        && let Ok(mut graph) = callbacks.lock()
    {
        if graph.cookie.is_some_and(|cookie| cookie != info.cookie) {
            graph.failure = Some(AudioFailure::Disconnected);
        }
        graph.cookie = Some(info.cookie);
        callbacks.signal();
    }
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
        && verify_route(&mut graph, unsafe { (capture.api.stream_node)(stream) })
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
    if graph
        .copy_samples
        .as_ref()
        .is_some_and(|gate| !gate.load(Ordering::Acquire))
    {
        // Keep the verified route alive, but do not read the mapped PCM.
        graph.last = Some(Instant::now());
        return Ok(());
    }
    let memory =
        unsafe { std::slice::from_raw_parts(data.data.cast::<u8>(), data.maxsize as usize) };
    let bytes = chunk_bytes(memory, offset, chunk.size).ok_or(AudioFailure::MissingSamples)?;
    let remaining = graph.max_samples.saturating_sub(graph.samples.len());
    if graph.route.is_some() && bytes.len() / 2 > remaining {
        return Err(AudioFailure::MissingSamples);
    }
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
    info: Some(core_info),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_capture_requires_the_exact_monitor_and_fails_on_route_change() {
        let mut graph = Graph {
            target: Some(10),
            route: Some(LiveAudioKind::SystemAudio),
            ..Graph::default()
        };
        assert!(!verify_route(&mut graph, 20));
        assert!(graph.failure.is_none());
        graph.monitor_ports.insert(11, 10);
        graph.links.insert(
            1,
            Link {
                input: 20,
                output: 10,
                port: 11,
            },
        );
        assert!(verify_route(&mut graph, 20));
        graph.links.insert(
            2,
            Link {
                input: 20,
                output: 42,
                port: 43,
            },
        );
        assert!(!verify_route(&mut graph, 20));
        assert_eq!(graph.failure, Some(AudioFailure::RouteUnverified));
        graph.links.remove(&2);
        graph.failure = None;
        graph.monitor_ports.clear();
        assert!(!verify_route(&mut graph, 20));
        assert_eq!(graph.failure, Some(AudioFailure::RouteUnverified));
    }
}
