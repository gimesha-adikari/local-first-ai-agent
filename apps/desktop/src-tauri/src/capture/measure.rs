//! Synthetic measurements of a watched screen through the app's own screen
//! monitor, engine watch, model helper and text recogniser. The screen is a
//! headless GNOME session driven by
//! `docs/stage-06-c2b-measure/controller.py`: no portal prompt, no
//! microphone and no user data. See that folder's README.

use std::{
    io::{BufRead, BufReader, Write},
    os::{fd::OwnedFd, unix::net::UnixStream},
    path::Path,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use agent_core::{
    inference::Cancellation,
    live::{ChannelBounds, LivePhase, LiveSessionKind, LiveSessionOffer, LiveSource},
};
use engine::{
    BackgroundTask, BlockingTask, Engine, Platform,
    live::{
        LiveRequest, LiveSession, MAX_SCREEN_LEASE, UserGesture,
        watch::{AskOrigin, ModelState, ScreenAsk, ScreenReply, ScreenWatch},
    },
};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::pipewire;

/// The helper's process name, which the kernel cuts at 15 bytes.
pub(crate) const HELPER: &str = "agent-vision-wo";

pub(crate) fn setting(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"))
}

struct Host;

impl Platform for Host {
    fn spawn_blocking(&self, task: BlockingTask) {
        drop(tauri::async_runtime::spawn_blocking(task));
    }

    fn spawn(&self, task: BackgroundTask) {
        drop(tauri::async_runtime::spawn(task));
    }

    fn model_files(&self, path: &Path) -> std::io::Result<Box<dyn engine::downloads::ModelFiles>> {
        crate::model_files::PrivateModelFiles::open(path)
    }

    fn available_memory(&self) -> Option<u64> {
        crate::platform::available_memory()
    }
}

/// An engine on the profile the download test installed the model into.
pub(crate) fn engine() -> Arc<Engine> {
    let database = Path::new(&setting("AGENT_MEASURE_PROFILE")).join("profile.sqlite");
    Arc::new(
        Engine::new(
            Arc::new(Host),
            Arc::new(
                inference::InferenceWorker::spawn(inference::LlamaProvider::default)
                    .expect("worker"),
            ),
            storage::SqliteStore::open_test_fixture(&database).expect("store"),
            database,
        )
        .expect("engine"),
    )
}

pub(crate) struct Screen {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Screen {
    pub(crate) fn open() -> Self {
        let mut child = Command::new("python3")
            .args(["-I", &setting("AGENT_MEASURE_CONTROLLER")])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("screen controller");
        let input = child.stdin.take().expect("controller input");
        let output = BufReader::new(child.stdout.take().expect("controller output"));
        let mut screen = Self {
            child,
            input,
            output,
        };
        assert_eq!(screen.reply(), "ready");
        screen
    }

    fn send(&mut self, command: &str) {
        writeln!(self.input, "{command}").expect("controller command");
    }

    fn reply(&mut self) -> String {
        let mut line = String::new();
        self.output.read_line(&mut line).expect("controller reply");
        let line = line.trim_end().to_owned();
        assert!(!line.is_empty() && !line.starts_with("error"), "{line}");
        line
    }

    pub(crate) fn ask(&mut self, command: &str) -> String {
        self.send(command);
        self.reply()
    }

    pub(crate) fn show(&mut self, picture: &str) {
        let path = Path::new(&setting("AGENT_MEASURE_SCREENS")).join(picture);
        self.ask(&format!("show {}", path.display()));
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = writeln!(self.input, "quit");
        let _ = self.child.wait();
    }
}

pub(crate) struct Watching {
    pub(crate) session: LiveSession,
    pub(crate) watch: ScreenWatch,
    pub(crate) monitor: JoinHandle<()>,
}

/// What `live_session_open` does, with the synthetic screen's node in place of
/// the portal's.
pub(crate) fn begin(engine: &Arc<Engine>, screen: &mut Screen) -> Watching {
    let session = engine
        .open_session(
            LiveRequest {
                offer: LiveSessionOffer {
                    kind: LiveSessionKind::Screen,
                    bounds: ChannelBounds::LOOPBACK,
                },
                source: LiveSource::PortalScreen,
                lifetime: MAX_SCREEN_LEASE,
            },
            UserGesture::confirmed(),
            || true,
        )
        .expect("screen session");
    let watch = engine
        .watch_screen(&session, crate::screen_watch::loader(Arc::clone(engine)))
        .expect("watch");
    let node = screen
        .ask("start")
        .strip_prefix("node ")
        .and_then(|node| node.parse().ok())
        .expect("a screen node");
    let socket = Path::new(&setting("XDG_RUNTIME_DIR")).join("pipewire-0");
    let remote = OwnedFd::from(UnixStream::connect(socket).expect("private PipeWire"));
    let (notify, listed) = tokio::sync::oneshot::channel();
    let control = session.control();
    let frames = watch.frames();
    let monitor = thread::spawn(move || {
        let held = pipewire::ScreenNodeWatch {
            node,
            control: control.clone(),
            frames,
        };
        if pipewire::monitor_screen(remote, held, notify).is_err() {
            control.source_ended();
        }
    });
    listed.blocking_recv().expect("stream running");
    watch.screen_shared();
    Watching {
        session,
        watch,
        monitor,
    }
}

fn end(watching: Watching, screen: &mut Screen) {
    watching.watch.stop();
    assert!(watching.watch.wait_stopped(Duration::from_secs(10)));
    watching.monitor.join().expect("monitor");
    screen.ask("stop");
}

pub(crate) fn until(limit: Duration, what: &str, done: impl Fn() -> bool) -> Duration {
    let began = Instant::now();
    while !done() {
        assert!(began.elapsed() < limit, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(5));
    }
    began.elapsed()
}

pub(crate) fn ready(watching: &Watching) -> Value {
    until(Duration::from_secs(180), "the model", || {
        match watching.watch.status().model {
            ModelState::Loading => false,
            ModelState::Ready => true,
            other => panic!("{other:?}"),
        }
    });
    until(Duration::from_secs(10), "a frame", || {
        watching.watch.frames().holds_frame()
    });
    serde_json::to_value(watching.watch.status().preload).expect("preload")
}

/// `(pid, parent, name, state)` of every process.
pub(crate) fn processes() -> Vec<(u32, u32, String, char)> {
    std::fs::read_dir("/proc")
        .expect("proc")
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter_map(|pid| {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            let (head, tail) = stat.rsplit_once(") ")?;
            let name = head.split_once('(')?.1.to_owned();
            let mut fields = tail.split(' ');
            let state = fields.next()?.chars().next()?;
            Some((pid, fields.next()?.parse().ok()?, name, state))
        })
        .collect()
}

/// This process's descendants, without the screen controller's.
fn descendants() -> Vec<(u32, String)> {
    let all = processes();
    let mut found = vec![(std::process::id(), String::from("app"))];
    let mut next = 0;
    while next < found.len() {
        let parent = found[next].0;
        for (pid, of, name, state) in &all {
            if *of == parent && *state != 'Z' && !name.starts_with("python") {
                found.push((*pid, name.clone()));
            }
        }
        next += 1;
    }
    found
}

/// Running model helpers of this process, and its bubblewrap processes that it
/// has not yet collected (zombies included), from one reading of the process
/// table. Each helper runs below its bubblewrap, so helpers are looked for
/// among all descendants, not only the children. Until the app has waited for
/// a bubblewrap, the helper's slot is still held, which is what "helper gone"
/// meant before the sandbox.
fn helper_state(all: &[(u32, u32, String, char)]) -> (Vec<u32>, Vec<u32>) {
    let me = std::process::id();
    let mut found = vec![me];
    let mut next = 0;
    while next < found.len() {
        let parent = found[next];
        for (pid, of, _, state) in all {
            if *of == parent && *state != 'Z' && !found.contains(pid) {
                found.push(*pid);
            }
        }
        next += 1;
    }
    let helpers = all
        .iter()
        .filter(|(pid, _, name, state)| {
            *state != 'Z' && found.contains(pid) && name.starts_with(HELPER)
        })
        .map(|(pid, ..)| *pid)
        .collect();
    let sandboxes = all
        .iter()
        .filter(|(_, parent, name, _)| *parent == me && name.starts_with("bwrap"))
        .map(|(pid, ..)| *pid)
        .collect();
    (helpers, sandboxes)
}

/// Running model helpers of this process.
fn helpers() -> Vec<u32> {
    helper_state(&processes()).0
}

fn question(
    engine: &Engine,
    watch: &ScreenWatch,
    text: &str,
    cancellation: Cancellation,
    on_piece: &mut dyn FnMut(),
) -> ScreenReply {
    engine.ask_screen(
        Some(watch),
        UserGesture::confirmed(),
        ScreenAsk {
            question: Zeroizing::new(text.to_owned()),
            origin: AskOrigin::Typed,
            cancellation,
        },
        &mut |_| {
            on_piece();
            Ok(())
        },
    )
}

fn plain(engine: &Engine, watch: &ScreenWatch, text: &str) -> ScreenReply {
    question(engine, watch, text, Cancellation::default(), &mut || {})
}

pub(crate) fn milliseconds(duration: Duration) -> f64 {
    (duration.as_secs_f64() * 10_000.0).round() / 10.0
}

pub(crate) fn summary(mut values: Vec<f64>) -> Value {
    values.sort_by(f64::total_cmp);
    let middle = values.len() / 2;
    let median = if values.len().is_multiple_of(2) {
        (values[middle - 1] + values[middle]) / 2.0
    } else {
        values[middle]
    };
    json!({"n": values.len(), "min": values[0], "median": median, "max": values[values.len() - 1]})
}

#[derive(serde::Deserialize)]
pub(crate) struct Asked {
    pub(crate) group: String,
    pub(crate) screen: String,
    pub(crate) question: String,
}

pub(crate) fn asks() -> Vec<Asked> {
    let file = std::fs::read(setting("AGENT_MEASURE_ASKS")).expect("questions");
    serde_json::from_slice(&file).expect("question list")
}

/// (a) From the screen going away to the lease revoked, the frame dropped and
/// the helper gone.
#[test]
#[ignore = "needs the synthetic screen session and the installed model"]
fn measure_revocation() {
    let engine = engine();
    let mut screen = Screen::open();
    let asked = asks().remove(0);
    screen.show(&asked.screen);
    for trigger in ["node_removed", "session_closed"] {
        for mid_ask in [false, true] {
            let runs = if mid_ask { 3 } else { 7 };
            let mut times = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
            for _ in 0..runs {
                let watching = begin(&engine, &mut screen);
                ready(&watching);
                thread::sleep(Duration::from_millis(500));
                assert_eq!(helpers().len(), 1, "one helper while watching");
                let control = watching.session.control();
                let frames = watching.watch.frames();
                thread::scope(|scope| {
                    let ask = mid_ask.then(|| {
                        scope.spawn(|| {
                            let reply = plain(&engine, &watching.watch, &asked.question);
                            (reply, Instant::now())
                        })
                    });
                    if mid_ask {
                        thread::sleep(Duration::from_millis(2500));
                    }
                    let began = Instant::now();
                    if trigger == "node_removed" {
                        screen.send("stop");
                    } else {
                        crate::portal_bus::session_closed_callback(control.clone())();
                    }
                    let mut seen = [None; 4];
                    while seen.iter().any(Option::is_none) {
                        // The cheap flags first and stamped at once; one
                        // reading of the process table (milliseconds) after.
                        let mut now = [!control.is_active(), !frames.holds_frame(), false, false];
                        let at = began.elapsed();
                        for (seen, now) in seen.iter_mut().zip(now).take(2) {
                            if now && seen.is_none() {
                                *seen = Some(at);
                            }
                        }
                        let (running, collected) = helper_state(&processes());
                        now[2] = running.is_empty() && collected.is_empty();
                        now[3] = running.is_empty();
                        let at = began.elapsed();
                        for (seen, now) in seen.iter_mut().zip(now).skip(2) {
                            if now && seen.is_none() {
                                *seen = Some(at);
                            }
                        }
                        assert!(began.elapsed() < Duration::from_secs(10), "{seen:?}");
                        thread::sleep(Duration::from_millis(1));
                    }
                    for (times, seen) in times.iter_mut().zip(seen) {
                        times.push(milliseconds(seen.expect("seen")));
                    }
                    if trigger == "node_removed" {
                        screen.reply();
                    }
                    if let Some(ask) = ask {
                        let (reply, returned) = ask.join().expect("ask");
                        println!(
                            "MID_ASK {trigger} outcome {:?} returned after {} ms",
                            reply.receipt.outcome,
                            milliseconds(returned.duration_since(began))
                        );
                    }
                });
                until(Duration::from_secs(5), "closing", || {
                    matches!(watching.session.status().phase, LivePhase::Closed { .. })
                });
                if let LivePhase::Closed { receipt } = watching.session.status().phase {
                    println!("REASON {trigger} {:?}", receipt.reason);
                }
                end(watching, &mut screen);
            }
            let [revoked, dropped, gone, exited] = times;
            // `helper_gone_ms` is as before the sandbox: the helper's process
            // has been collected. `helper_exited_ms` is when no helper process
            // was running any more.
            println!(
                "RESULT revocation trigger={trigger} mid_ask={mid_ask} revoked_ms={} frame_dropped_ms={} helper_gone_ms={} helper_exited_ms={}",
                summary(revoked),
                summary(dropped),
                summary(gone),
                summary(exited)
            );
        }
    }
}

/// Processor time a process has used, in seconds.
fn processor_seconds(pid: u32) -> f64 {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).expect("stat");
    let fields: Vec<_> = stat.rsplit_once(") ").expect("name").1.split(' ').collect();
    // utime and stime are the 14th and 15th fields; the 3rd starts `fields`.
    let ticks: u64 =
        fields[11].parse::<u64>().expect("utime") + fields[12].parse::<u64>().expect("stime");
    // SAFETY: sysconf reads a constant.
    ticks as f64 / unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64
}

/// (b) Frames delivered and processor time while watching and asking nothing.
#[test]
#[ignore = "needs the synthetic screen session and the installed model"]
fn measure_idle() {
    let engine = engine();
    let mut screen = Screen::open();
    screen.show(&asks()[0].screen);
    let watching = begin(&engine, &mut screen);
    println!("PRELOAD {}", ready(&watching));
    for (case, animate) in [("still", "0"), ("changing_30hz", "1"), ("still_again", "0")] {
        screen.ask(&format!("animate {animate}"));
        thread::sleep(Duration::from_secs(5));
        let helper = helpers()[0];
        let me = std::process::id();
        let before = (
            watching.watch.frames().delivered(),
            processor_seconds(me),
            processor_seconds(helper),
        );
        let began = Instant::now();
        thread::sleep(Duration::from_secs(60));
        let seconds = began.elapsed().as_secs_f64();
        println!(
            "RESULT idle case={case} seconds={seconds:.1} frames={} fps={:.2} app_cpu_percent={:.2} helper_cpu_percent={:.2}",
            watching.watch.frames().delivered() - before.0,
            (watching.watch.frames().delivered() - before.0) as f64 / seconds,
            (processor_seconds(me) - before.1) / seconds * 100.0,
            (processor_seconds(helper) - before.2) / seconds * 100.0,
        );
    }
    end(watching, &mut screen);
}

/// (c) Real-model questions through one watch, dense and sparse screens.
#[test]
#[ignore = "needs the synthetic screen session and the installed model"]
fn measure_asks() {
    let engine = engine();
    let mut screen = Screen::open();
    let list = asks();
    screen.show(&list[0].screen);
    let watching = begin(&engine, &mut screen);
    println!("PRELOAD {}", ready(&watching));
    let mut totals = std::collections::BTreeMap::<String, Vec<f64>>::new();
    for asked in &list {
        screen.show(&asked.screen);
        thread::sleep(Duration::from_millis(1500));
        let reply = plain(&engine, &watching.watch, &asked.question);
        totals
            .entry(asked.group.clone())
            .or_default()
            .push(reply.receipt.timings.total_ms as f64);
        println!(
            "ASK {}",
            json!({
                "group": asked.group, "screen": asked.screen, "question": asked.question,
                "receipt": reply.receipt,
                "answer": reply.answer.as_ref().ok().map(|answer| answer.text.value().to_string()),
                "error": reply.answer.as_ref().err().map(|error| error.message.clone()),
            })
        );
    }
    for (group, totals) in totals {
        println!("RESULT asks group={group} total_ms={}", summary(totals));
    }
    end(watching, &mut screen);
}

/// Asks for an answer long enough to be stopped while it arrives.
const LONG_ANSWER: &str = "Write out all the text visible on this screen, line by line.";

/// (d) From a cancellation at each point of a question to its return.
/// `AGENT_MEASURE_PHASE` limits the run to one point.
#[test]
#[ignore = "needs the synthetic screen session and the installed model"]
fn measure_cancel() {
    let engine = engine();
    let mut screen = Screen::open();
    let asked = asks().remove(0);
    screen.show(&asked.screen);
    let run = |watching: &Watching, text: &str, delay: Option<Duration>| {
        let cancellation = Cancellation::default();
        let stop = cancellation.clone();
        let (piece, first_piece) = mpsc::channel();
        thread::scope(|scope| {
            let canceller = scope.spawn(move || {
                match delay {
                    Some(delay) => thread::sleep(delay),
                    // Shortly after the answer starts arriving.
                    None => {
                        let _ = first_piece.recv_timeout(Duration::from_secs(60));
                        thread::sleep(Duration::from_millis(100));
                    }
                }
                let at = Instant::now();
                stop.cancel();
                at
            });
            let reply = question(&engine, &watching.watch, text, cancellation, &mut || {
                let _ = piece.send(());
            });
            let returned = Instant::now();
            let at = canceller.join().expect("canceller");
            (reply, returned.checked_duration_since(at))
        })
    };

    let watching = begin(&engine, &mut screen);
    ready(&watching);
    let baseline = plain(&engine, &watching.watch, &asked.question)
        .receipt
        .timings;
    println!("BASELINE {}", json!(baseline));
    end(watching, &mut screen);
    let value = |time: Option<u64>| time.unwrap_or(0);
    let settle = value(baseline.settle_ms);
    let seen = (value(baseline.image_ms) + value(baseline.waited_ms)).max(value(baseline.ocr_ms));
    let prompt = settle + seen + value(baseline.selection_ms) + value(baseline.prompt_ms) / 2;
    let phases = [
        ("model_loading", Some(500)),
        ("settling", Some(500)),
        ("reading_and_image", Some(settle + seen / 2)),
        ("prompt", Some(prompt)),
        ("generating", None),
    ];
    let only = std::env::var("AGENT_MEASURE_PHASE").ok();
    for (phase, delay) in phases {
        if only.as_ref().is_some_and(|only| only != phase) {
            continue;
        }
        let text = match delay {
            Some(_) => asked.question.as_str(),
            None => LONG_ANSWER,
        };
        let mut latencies = Vec::new();
        for _ in 0..3 {
            let watching = begin(&engine, &mut screen);
            if phase == "model_loading" {
                until(Duration::from_secs(10), "a frame", || {
                    watching.watch.frames().holds_frame()
                });
            } else {
                ready(&watching);
            }
            screen.ask(if phase == "settling" {
                "animate 1"
            } else {
                "animate 0"
            });
            thread::sleep(Duration::from_millis(if phase == "model_loading" {
                0
            } else {
                1000
            }));
            let helper = helpers();
            let (reply, latency) = run(&watching, text, delay.map(Duration::from_millis));
            let latency = latency.map(milliseconds);
            latencies.extend(latency);
            // What the next question has to wait for.
            let recovered = until(Duration::from_secs(180), "the model again", || {
                watching.watch.status().model == ModelState::Ready
            });
            screen.ask("animate 0");
            thread::sleep(Duration::from_millis(1000));
            let next = plain(&engine, &watching.watch, &asked.question).receipt;
            println!(
                "CANCEL phase={phase} latency_ms={latency:?} outcome={:?} helper_kept={} model_ready_after_ms={} next={:?} next_total_ms={} reached={}",
                reply.receipt.outcome,
                !helper.is_empty() && helper == helpers(),
                milliseconds(recovered),
                next.outcome,
                next.timings.total_ms,
                json!(reply.receipt.timings),
            );
            end(watching, &mut screen);
        }
        if !latencies.is_empty() {
            println!(
                "RESULT cancel phase={phase} latency_ms={}",
                summary(latencies)
            );
        }
    }
}

/// `(proportional, resident)` memory of a process in MiB.
pub(crate) fn memory(pid: u32) -> Option<(f64, f64)> {
    let rollup = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")).ok()?;
    let field = |name: &str| -> Option<f64> {
        let line = rollup.lines().find_map(|line| line.strip_prefix(name))?;
        Some(line.split_whitespace().next()?.parse::<f64>().ok()? / 1024.0)
    };
    Some((field("Pss:")?, field("Rss:")?))
}

#[derive(Default, Clone, Copy)]
struct Peak {
    total: f64,
    app: f64,
    helper: f64,
    other: f64,
    resident: f64,
}

fn sample(peak: &mut Peak) {
    let mut now = Peak::default();
    for (pid, name) in descendants() {
        let Some((proportional, resident)) = memory(pid) else {
            continue;
        };
        now.total += proportional;
        now.resident += resident;
        if name == "app" {
            now.app += proportional;
        } else if name.starts_with(HELPER) {
            now.helper += proportional;
        } else {
            now.other += proportional;
        }
    }
    peak.total = peak.total.max(now.total);
    peak.app = peak.app.max(now.app);
    peak.helper = peak.helper.max(now.helper);
    peak.other = peak.other.max(now.other);
    peak.resident = peak.resident.max(now.resident);
}

fn peak_during<T>(stage: &str, run: impl FnOnce() -> T) -> T {
    let done = AtomicBool::new(false);
    thread::scope(|scope| {
        let sampler = scope.spawn(|| {
            let mut peak = Peak::default();
            loop {
                sample(&mut peak);
                if done.load(Ordering::Acquire) {
                    return peak;
                }
                thread::sleep(Duration::from_millis(100));
            }
        });
        let value = run();
        done.store(true, Ordering::Release);
        let peak = sampler.join().expect("sampler");
        println!(
            "RESULT memory stage={stage} peak_pss_mib={:.0} app={:.0} helper={:.0} other={:.0} summed_rss_mib={:.0}",
            peak.total, peak.app, peak.helper, peak.other, peak.resident
        );
        value
    })
}

/// The monitor reports a share only once its stream runs, and a still
/// screen's picture then arrives. No model is needed.
#[test]
#[ignore = "needs the synthetic screen session"]
fn measure_ready() {
    let engine = engine();
    let mut screen = Screen::open();
    screen.show(&asks()[0].screen);
    for run in 1..=7 {
        let began = Instant::now();
        let watching = begin(&engine, &mut screen);
        let running = began.elapsed();
        let first_frame = until(Duration::from_secs(10), "a frame", || {
            watching.watch.frames().holds_frame()
        });
        assert!(watching.session.control().is_active());
        println!(
            "RESULT ready run={run} running_ms={:.1} then_frame_ms={:.1}",
            running.as_secs_f64() * 1000.0,
            first_frame.as_secs_f64() * 1000.0
        );
        end(watching, &mut screen);
    }
}

/// (e) Peak memory of this process and its helpers while watching with the
/// local chat model of a voice session loaded. No speech model is loaded, and
/// the app's window processes are not part of this program.
#[test]
#[ignore = "needs the synthetic screen session, the installed model and a local chat model"]
fn measure_memory() {
    let engine = engine();
    let mut screen = Screen::open();
    let list = asks();
    screen.show(&list[0].screen);
    peak_during("engine_only", || thread::sleep(Duration::from_secs(2)));
    peak_during("chat_model_loaded", || {
        let path = setting("AGENT_MEASURE_CHAT_MODEL").into();
        tauri::async_runtime::block_on(async {
            let lease = engine.reserve().expect("lease");
            let model = engine.register_model(&lease, path).await.expect("register");
            drop(lease);
            engine
                .load_model(model.id, model.settings)
                .await
                .expect("load");
        });
        thread::sleep(Duration::from_secs(2));
    });
    let watching = peak_during("watch_loading", || {
        let watching = begin(&engine, &mut screen);
        ready(&watching);
        watching
    });
    peak_during("watching_idle", || thread::sleep(Duration::from_secs(10)));
    peak_during("asking", || {
        for asked in list.iter().take(4) {
            screen.show(&asked.screen);
            thread::sleep(Duration::from_millis(1500));
            let reply = plain(&engine, &watching.watch, &asked.question);
            println!("ASKED {:?}", reply.receipt.outcome);
        }
    });
    end(watching, &mut screen);
    peak_during("watch_ended", || thread::sleep(Duration::from_secs(2)));
}
