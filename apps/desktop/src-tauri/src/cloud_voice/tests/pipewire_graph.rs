//! The real capture and playback on the private graph of
//! `docs/stage-06-b1b-measure/session.sh`, with the scripted session in place
//! of the engine's. Nothing is contacted and no real microphone exists.

use std::{
    io::{Read, Write},
    process::{Child, Command, Stdio},
};

use agent_core::audio::LiveAudioKind;

use super::*;

const PREFIX: &str = "LiveVoiceFixture";
const RATE: u32 = OUTPUT_RATE;
/// 20 ms of monitor audio.
const BLOCK: usize = RATE as usize / 50;
const AMPLITUDE: f32 = 8_000.0;

/// The synthetic microphone. Panics on any graph holding another device.
fn microphone() -> Microphone {
    assert!(
        std::env::var_os("AGENT_ACCEPTANCE_PROFILE").is_some(),
        "run this through session.sh"
    );
    let (graph, devices) = audio::inputs().expect("the private graph");
    assert!(
        devices.iter().all(|device| device.name.starts_with(PREFIX)),
        "a device outside the fixture is visible"
    );
    let device = devices
        .iter()
        .find(|device| {
            device.name == "LiveVoiceFixtureMic" && device.kind == LiveAudioKind::Microphone
        })
        .expect("the synthetic microphone");
    Microphone {
        graph,
        serial: device.id.parse().unwrap(),
    }
}

fn tone(samples: usize) -> Vec<i16> {
    (0..samples)
        .map(|at| {
            let turn = at as f32 * 440.0 / RATE as f32;
            (AMPLITUDE * (turn * std::f32::consts::TAU).sin()) as i16
        })
        .collect()
}

fn pw_cat(direction: &str, target: &str) -> Command {
    let mut command = Command::new("pw-cat");
    command.args([
        direction,
        "--raw",
        "--target",
        target,
        "--format",
        "s16",
        "--rate",
        "24000",
        "--channels",
        "1",
        "--latency",
        "20ms",
        "-",
    ]);
    command
}

struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A continuous tone into the synthetic microphone.
fn speak() -> Killed {
    let mut child = pw_cat("-p", "live-voice-fixture-input")
        .stdin(Stdio::piped())
        .spawn()
        .expect("pw-cat playback");
    let mut input = child.stdin.take().unwrap();
    thread::spawn(move || {
        let second: Vec<u8> = tone(RATE as usize)
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect();
        while input.write_all(&second).is_ok() {}
    });
    Killed(child)
}

/// When each audible 20 ms of the default output arrived.
struct Monitor {
    _recorder: Killed,
    heard: Arc<Mutex<Vec<Instant>>>,
}

impl Monitor {
    fn start() -> Self {
        let mut child = pw_cat("-r", "live-voice-fixture-monitor")
            .stdout(Stdio::piped())
            .spawn()
            .expect("pw-cat recording");
        let mut output = child.stdout.take().unwrap();
        let heard = Arc::new(Mutex::new(Vec::new()));
        let seen = heard.clone();
        thread::spawn(move || {
            let mut block = vec![0; BLOCK * 2];
            while output.read_exact(&mut block).is_ok() {
                let loud = block
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .any(|sample| i16::from_le_bytes(*sample).unsigned_abs() > 1000);
                if loud {
                    seen.lock().unwrap().push(Instant::now());
                }
            }
        });
        Self {
            _recorder: Killed(child),
            heard,
        }
    }

    fn blocks_since(&self, since: Instant) -> usize {
        let heard = self.heard.lock().unwrap();
        heard.iter().filter(|at| **at >= since).count()
    }

    fn last(&self) -> Option<Instant> {
        self.heard.lock().unwrap().last().copied()
    }
}

/// The app's streams on the graph, as `(captures, playbacks)`.
fn streams() -> (usize, usize) {
    let dump = Command::new("pw-dump").output().expect("pw-dump");
    let objects: serde_json::Value = serde_json::from_slice(&dump.stdout).expect("pw-dump JSON");
    let count = |class: &str| {
        objects
            .as_array()
            .unwrap()
            .iter()
            .filter(|object| {
                let props = &object["info"]["props"];
                props["application.name"] == "local-first-ai-agent" && props["media.class"] == class
            })
            .count()
    };
    (count("Stream/Input/Audio"), count("Stream/Output/Audio"))
}

struct Live {
    session: Arc<Fake>,
    /// While set, the indicator is marked as the window marks it.
    shown: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    marking: Arc<AtomicBool>,
    run: JoinHandle<(Option<InferenceError>, Instant)>,
}

fn open(shown: bool) -> Live {
    let Microphone { graph, serial } = microphone();
    let session = Arc::new(Fake::default());
    let heartbeat = Arc::new(IndicatorHeartbeat::default());
    let shown = Arc::new(AtomicBool::new(shown));
    let paused = Arc::new(AtomicBool::new(false));
    let marking = Arc::new(AtomicBool::new(true));
    {
        let (heartbeat, shown, marking) = (heartbeat.clone(), shown.clone(), marking.clone());
        thread::spawn(move || {
            while marking.load(Ordering::Acquire) {
                if shown.load(Ordering::Acquire) {
                    heartbeat.mark();
                }
                thread::sleep(Duration::from_millis(50));
            }
        });
    }
    // Marked before the bridge first looks.
    if shown.load(Ordering::Acquire) {
        heartbeat.mark();
    }
    let run = {
        let (session, paused) = (session.clone(), paused.clone());
        thread::spawn(move || {
            // The calls `run` makes, around the scripted session.
            let failure = drive(
                &session,
                &|| heartbeat.marked(),
                &|| paused.load(Ordering::Acquire),
                move |live, copy, receive| {
                    audio::capture_voice(graph, serial, live, copy, |_, samples| receive(samples))
                },
                Device::open,
                |_| {},
            );
            (failure, Instant::now())
        })
    };
    Live {
        session,
        shown,
        paused,
        marking,
        run,
    }
}

impl Live {
    fn sent(&self) -> usize {
        self.session.state().sent.iter().sum()
    }

    fn loud(&self) -> usize {
        self.session.state().loud
    }

    /// One reply of `seconds` of tone, as the server would deliver it.
    fn reply(&self, generation: u64, seconds: f32) {
        for piece in tone((RATE as f32 * seconds) as usize).chunks(RATE as usize / 10) {
            let mut state = self.session.state();
            state.current = Some(generation);
            state.events.push_back(CloudVoiceEvent::Audio {
                generation,
                samples: Zeroizing::new(piece.to_vec()),
            });
        }
        self.session
            .push(CloudVoiceEvent::ResponseFinished { generation });
    }

    /// What the engine does on an interruption: the reply is no longer current
    /// and nothing of it stays queued.
    fn interrupt(&self) {
        let mut state = self.session.state();
        state.current = None;
        state.events.clear();
    }

    /// Samples sent during `time`.
    fn sent_during(&self, time: Duration) -> usize {
        let before = self.sent();
        thread::sleep(time);
        self.sent() - before
    }

    fn join(self) -> (Option<InferenceError>, Instant) {
        self.marking.store(false, Ordering::Release);
        until(|| self.run.is_finished());
        self.run.join().unwrap()
    }
}

fn pause(milliseconds: u64) {
    thread::sleep(Duration::from_millis(milliseconds));
}

#[test]
#[ignore = "needs the private PipeWire graph of docs/stage-06-b1b-measure/session.sh"]
fn cloud_voice_pipewire_fixture() {
    let _mic = microphone();
    let _speaking = speak();
    let monitor = Monitor::start();
    pause(500);
    assert_eq!(
        monitor.blocks_since(Instant::now() - Duration::from_secs(1)),
        0
    );
    assert_eq!(streams(), (0, 0));

    // An indicator that never appears: revoked, and no stream was ever opened.
    let began = Instant::now();
    let live = open(false);
    live.session.state().wants = true;
    while !live.run.is_finished() {
        assert_eq!(streams().0, 0, "capture opened without an indicator");
        pause(100);
    }
    let session = live.session.clone();
    let (_, ended) = live.join();
    assert_eq!(session.state().ended, Some("revoked"));
    assert!(session.state().sent.is_empty());
    eprintln!(
        "no indicator: revoked after {:?}, nothing captured",
        ended - began
    );

    // Capture waits for the session, and obeys its gate and the pause.
    let live = open(true);
    pause(600);
    assert_eq!(live.session.state().confirmed, 1);
    assert_eq!(
        streams(),
        (0, 0),
        "capture opened before the session listened"
    );
    assert_eq!(live.sent(), 0);
    let asked = Instant::now();
    live.session.state().wants = true;
    until(|| live.sent() > 0);
    eprintln!(
        "capture: first samples {:?} after listening",
        asked.elapsed()
    );
    until(|| live.loud() >= 48_000);
    assert_eq!(streams(), (1, 0));
    let second = live.sent_during(Duration::from_secs(1));
    eprintln!("capture: {second} samples in one second at 48 kHz");
    assert!((40_000..=56_000).contains(&second));
    live.paused.store(true, Ordering::Release);
    pause(150);
    assert_eq!(live.sent_during(Duration::from_millis(500)), 0);
    assert_eq!(streams().0, 1, "a pause keeps the stream");
    live.paused.store(false, Ordering::Release);
    assert!(live.sent_during(Duration::from_millis(500)) > 0);
    live.session.state().wants = false;
    pause(150);
    assert_eq!(live.sent_during(Duration::from_millis(500)), 0);
    eprintln!("capture: nothing sent while paused or while the session did not listen");
    assert_eq!(live.session.state().ended, None);

    // A whole reply is audible on the default output and reported once drained.
    let start = Instant::now();
    live.reply(1, 1.0);
    until(|| live.session.state().drained == [1]);
    let drained = start.elapsed();
    pause(300);
    let blocks = monitor.blocks_since(start);
    eprintln!("playback: 1 s reply heard in {blocks} blocks of 20 ms, drained after {drained:?}");
    assert!((45..=58).contains(&blocks));
    assert!(drained >= Duration::from_millis(950));
    assert_eq!(live.session.state().discarded, 0);
    until(|| streams().1 == 0);

    // Interrupting stops the sound at once; the session goes on.
    let start = Instant::now();
    live.reply(2, 6.0);
    until(|| monitor.blocks_since(start) >= 25);
    assert_eq!(streams().1, 1);
    let interrupted = Instant::now();
    live.interrupt();
    pause(1500);
    let tail = monitor
        .last()
        .unwrap()
        .saturating_duration_since(interrupted);
    eprintln!(
        "interrupt: last audible block {tail:?} after it, {} samples taken and not played",
        live.session.state().discarded
    );
    assert!(tail < Duration::from_millis(500));
    assert!(live.session.state().discarded > 0);
    assert_eq!(live.session.state().drained, [1]);
    assert_eq!(streams().1, 0);
    assert_eq!(live.session.state().ended, None);

    // Losing the indicator during capture and playback ends both.
    live.session.state().wants = true;
    let start = Instant::now();
    live.reply(3, 6.0);
    until(|| monitor.blocks_since(start) >= 25 && live.sent_during(Duration::from_millis(50)) > 0);
    assert_eq!(streams(), (1, 1));
    let hidden = Instant::now();
    live.shown.store(false, Ordering::Release);
    let session = live.session.clone();
    let (failure, ended) = live.join();
    pause(1000);
    let tail = monitor.last().unwrap().saturating_duration_since(hidden);
    let sent: usize = session.state().sent.iter().sum();
    pause(300);
    assert_eq!(session.state().sent.iter().sum::<usize>(), sent);
    eprintln!(
        "indicator lost: bridge ended after {:?}, last audible block after {tail:?}, local failure {:?}",
        ended.saturating_duration_since(hidden),
        failure.map(|error| error.message),
    );
    assert_eq!(session.state().ended, Some("revoked"));
    assert!(ended.saturating_duration_since(hidden) < Duration::from_secs(1));
    assert!(tail < Duration::from_millis(800));
    assert_eq!(streams(), (0, 0));
}
