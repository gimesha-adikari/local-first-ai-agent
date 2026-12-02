//! Voice turns with the screen included, on real models: the session loop,
//! PipeWire capture and playback, Whisper, the screen model, Kokoro and a
//! loaded local Chat model. Spoken questions are synthetic WAV files played
//! into a virtual microphone, and the screen is the headless GNOME session of
//! the screen measurements. No microphone, portal, window or user data. See
//! `docs/stage-06-e-measure/README.md`.
//!
//! The window is not part of this program: the indicator is marked here, the
//! confirmation dialog is skipped and the switch is set on the session.

use std::{
    path::PathBuf,
    process::Command,
    sync::atomic::AtomicUsize,
    thread,
    time::{Duration, Instant},
};

use engine::manifest::WHISPER_BASE;
use serde_json::{Value, json};

use super::*;
use crate::{capture::measure as screen, kokoro_process::KokoroAssets};

const MIC: &str = "LiveVoiceFixtureMic";
const PLAY_INTO: &str = "--target=live-voice-fixture-input";

fn setting(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"))
}

fn load_chat(engine: &Engine) {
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
}

/// Record the Whisper file the run script placed in the profile as installed.
/// The engine verifies it before every use.
fn record_whisper(engine: &Engine) {
    if engine.speech_model_installed().expect("speech model state") {
        return;
    }
    let mut store = engine.store().lock().expect("store");
    store
        .begin_model_download(WHISPER_BASE.key, WHISPER_BASE.sha256)
        .expect("record");
    store
        .set_model_download_phase(WHISPER_BASE.key, "installed", None)
        .expect("record");
}

/// Proportional memory of this program and the model processes it started, in
/// MiB, by kind. The screen controller and the question player are left out.
#[derive(Debug, Clone, Copy, Default, Serialize)]
struct Memory {
    total: f64,
    app: f64,
    speech_worker: f64,
    kokoro_worker: f64,
    vision_helper: f64,
    text_recogniser: f64,
    other: f64,
    /// Part of the total counted as resident size, for a process whose
    /// proportional size the kernel doesn't show (a hardened helper). It
    /// overstates shared pages.
    resident_instead: f64,
}

/// The resident size of a process in MiB, from its world-readable status.
fn resident(pid: u32) -> Option<f64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let line = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?;
    Some(line.split_whitespace().next()?.parse::<f64>().ok()? / 1024.0)
}

fn memory_now() -> Memory {
    let all = screen::processes();
    let mut found = vec![(std::process::id(), String::from("app"))];
    let mut next = 0;
    while next < found.len() {
        let parent = found[next].0;
        for (pid, of, name, state) in &all {
            let harness = name.starts_with("python") || name.starts_with("pw-play");
            if *of == parent && *state != 'Z' && !harness {
                found.push((*pid, name.clone()));
            }
        }
        next += 1;
    }
    let mut now = Memory::default();
    for (pid, name) in found {
        let proportional = match screen::memory(pid) {
            Some((proportional, _)) => proportional,
            None => {
                let Some(resident) = resident(pid) else {
                    continue;
                };
                now.resident_instead += resident;
                resident
            }
        };
        now.total += proportional;
        *match name.as_str() {
            "app" => &mut now.app,
            name if name.starts_with("agent-speech") => &mut now.speech_worker,
            name if name.starts_with("agent-kokoro") => &mut now.kokoro_worker,
            name if name.starts_with("agent-vision") => &mut now.vision_helper,
            name if name.starts_with("tesseract") => &mut now.text_recogniser,
            _ => &mut now.other,
        } += proportional;
    }
    now
}

/// The largest total seen in each stage, with what made it up at that instant.
struct Sampler {
    stage: AtomicUsize,
    stages: Vec<&'static str>,
    peaks: Mutex<Vec<Memory>>,
    done: AtomicBool,
}

impl Sampler {
    fn new(stages: Vec<&'static str>) -> Self {
        Self {
            peaks: Mutex::new(vec![Memory::default(); stages.len()]),
            stage: AtomicUsize::new(0),
            stages,
            done: AtomicBool::new(false),
        }
    }

    fn enter(&self, stage: &str) {
        let index = self.stages.iter().position(|name| *name == stage);
        self.stage
            .store(index.expect("a known stage"), Ordering::Release);
    }

    fn run(&self) {
        while !self.done.load(Ordering::Acquire) {
            let stage = self.stage.load(Ordering::Acquire);
            let now = memory_now();
            let mut peaks = self.peaks.lock().expect("peaks");
            if now.total > peaks[stage].total {
                peaks[stage] = now;
            }
            drop(peaks);
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn report(&self) {
        for (stage, peak) in self
            .stages
            .iter()
            .zip(self.peaks.lock().expect("peaks").iter())
        {
            println!("MEMORY {}", json!({"stage": stage, "peak_pss_mib": peak}));
        }
    }
}

/// Ends what a failed step would otherwise leave running.
struct Ending<'a>(&'a Run, &'a Sampler);

impl Drop for Ending<'_> {
    fn drop(&mut self) {
        self.0.end(TerminalReason::UserStopped, None);
        if thread::panicking() {
            self.1.done.store(true, Ordering::Release);
        }
    }
}

fn listening(run: &Run) -> bool {
    let state = run.state();
    state.activity.phase == VoicePhase::Listening
        && state.microphone_open
        && !state.pending
        && state.turn.is_none()
        && run.copy_samples.load(Ordering::Acquire)
}

fn wait_for(run: &Run, limit: Duration, what: &str, done: impl Fn() -> bool) {
    let began = Instant::now();
    while !done() {
        let notice = run.state().notice.clone();
        assert!(
            run.lease.control().is_active(),
            "the session ended while waiting for {what}: {notice:?}"
        );
        assert!(began.elapsed() < limit, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// Play one spoken question into the virtual microphone and wait for the turn
/// it makes to finish.
fn speak_turn(run: &Run, wav: PathBuf) -> Snapshot {
    wait_for(run, Duration::from_secs(30), "listening", || listening(run));
    thread::sleep(Duration::from_millis(500));
    let turns = run.state().turns;
    let played = Command::new("pw-play")
        .arg(PLAY_INTO)
        .arg(&wav)
        .status()
        .expect("pw-play");
    assert!(played.success());
    wait_for(run, Duration::from_secs(30), "a turn", || {
        run.state().turns > turns
    });
    wait_for(run, Duration::from_secs(180), "the turn to finish", || {
        listening(run)
    });
    run.snapshot()
}

fn since_speech(metrics: &Metrics, at: Option<u64>) -> Option<u64> {
    at.map(|at| at.saturating_sub(metrics.endpoint_ms))
}

fn timings(metrics: &Metrics) -> Value {
    json!({
        "transcript_ms": since_speech(metrics, metrics.transcript_ms),
        "first_text_ms": since_speech(metrics, metrics.first_token_ms),
        "screen_answer_ms": since_speech(metrics, metrics.screen_answer_ms),
        "first_audio_ms": since_speech(metrics, metrics.playback_ms),
        "speak_start_ms": since_speech(metrics, metrics.speak_ms),
        "kokoro_ready_ms": since_speech(metrics, metrics.kokoro_ready_ms),
        "first_segment_ms": since_speech(metrics, metrics.first_segment_ms),
    })
}

fn median_and_max(mut values: Vec<u64>) -> Value {
    if values.is_empty() {
        return Value::Null;
    }
    values.sort_unstable();
    let middle = values.len() / 2;
    let median = if values.len().is_multiple_of(2) {
        (values[middle - 1] + values[middle]) / 2
    } else {
        values[middle]
    };
    json!({"n": values.len(), "median": median, "max": values[values.len() - 1]})
}

#[test]
#[ignore = "needs the synthetic screen and audio session and the installed models"]
fn measure_voice_screen_turns() {
    let sampler = Sampler::new(vec![
        "engine_only",
        "chat_model_loaded",
        "watch_loading",
        "watching_idle",
        "chat_turn",
        "screen_turn_dense",
        "screen_turn_sparse",
    ]);
    thread::scope(|scope| {
        scope.spawn(|| sampler.run());
        measure(&sampler);
        sampler.done.store(true, Ordering::Release);
    });
    sampler.report();
}

fn measure(sampler: &Sampler) {
    let engine = screen::engine();
    let speech = SpeechDesk::default();
    let mut display = screen::Screen::open();
    thread::sleep(Duration::from_secs(1));
    record_whisper(&engine);
    // Held in memory by the program, as the installed Kokoro files are.
    speech.set_voice_fixture_assets(KokoroAssets::fixture_files(&PathBuf::from(setting(
        "AGENT_MEASURE_KOKORO",
    ))));
    sampler.enter("chat_model_loaded");
    load_chat(&engine);
    thread::sleep(Duration::from_secs(2));

    let questions = PathBuf::from(setting("AGENT_MEASURE_QUESTIONS"));
    let asks = screen::asks();
    for group in ["dense", "sparse"] {
        let stage = format!("screen_turn_{group}");
        let numbered: Vec<_> = asks
            .iter()
            .enumerate()
            .filter(|(_, ask)| ask.group == group)
            .collect();
        display.show(&numbered[0].1.screen);

        sampler.enter("watch_loading");
        let watching = screen::begin(&engine, &mut display);
        screen::ready(&watching);
        let screen::Watching {
            session,
            watch,
            monitor,
        } = watching;
        let shared = SharedScreen::measured(session, watch);
        sampler.enter("watching_idle");
        thread::sleep(Duration::from_secs(3));

        let (graph, devices) = audio::inputs().expect("inputs");
        let serial = devices
            .iter()
            .find(|device| device.name.contains(MIC))
            .expect("the virtual microphone")
            .id
            .parse()
            .expect("serial");
        let capture = speech.capture().expect("capture admission");
        let lease = engine
            .open_voice_session(UserGesture::confirmed(), LEASE, || true)
            .expect("voice session");
        let run = Arc::new(Run::new(lease, VoiceMode::Speakers, None));
        let mut times: [Vec<u64>; 4] = Default::default();
        thread::scope(|scope| {
            let ending = Ending(&run, sampler);
            scope.spawn(|| {
                while run.lease.control().is_active() {
                    run.indicator.mark();
                    thread::sleep(Duration::from_millis(20));
                }
            });
            let (engine, speech, held) = (&engine, &speech, shared.held_again());
            let session_run = &run;
            scope.spawn(move || {
                let screen = || Some(held.held_again());
                run_session(session_run, engine, speech, capture, graph, serial, &screen);
            });

            // An ordinary turn first and last, so the Chat model has answered
            // while the screen is watched.
            let chat = |label: &str| {
                sampler.enter("chat_turn");
                run.exclude_screen();
                let view = speak_turn(&run, questions.join("chat/00.wav"));
                println!(
                    "CHAT {}",
                    json!({
                        "group": group, "turn": label,
                        "transcript": view.transcript, "answer": view.answer,
                        "timings": timings(&view.metrics),
                    })
                );
            };
            chat("first");
            run.include_screen(None).expect("the switch");
            for (number, ask) in &numbered {
                sampler.enter("watching_idle");
                display.show(&ask.screen);
                thread::sleep(Duration::from_millis(1500));
                let asked = engine.screen_ask_receipts().len();
                sampler.enter(&stage);
                let view = speak_turn(&run, questions.join(format!("{number:02}.wav")));
                let receipts = engine.screen_ask_receipts();
                let receipt = (receipts.len() > asked).then(|| receipts.last()).flatten();
                let turn = receipt.and(view.screen_turns.last());
                for (times, at) in times.iter_mut().zip([
                    view.metrics.transcript_ms,
                    view.metrics.first_token_ms,
                    view.metrics.screen_answer_ms,
                    view.metrics.playback_ms,
                ]) {
                    times.extend(since_speech(&view.metrics, at));
                }
                println!(
                    "TURN {}",
                    json!({
                        "group": group, "number": number, "screen": ask.screen,
                        "spoken": ask.question,
                        "heard": turn.map(|turn| &turn.question),
                        "answer": turn.map(|turn| &turn.text),
                        "cut": turn.map(|turn| turn.cut),
                        "image_only": turn.map(|turn| turn.image_only),
                        "notice": view.screen_notice,
                        "timings": timings(&view.metrics),
                        "receipt": receipt,
                    })
                );
            }
            sampler.enter("watching_idle");
            chat("last");
            drop(ending);
        });
        let [transcript, first_text, answer, audio] = times;
        println!(
            "RESULT group={group} {}",
            json!({
                "transcript_ms": median_and_max(transcript),
                "first_text_ms": median_and_max(first_text),
                "screen_answer_ms": median_and_max(answer),
                "first_audio_ms": median_and_max(audio),
            })
        );
        let receipt = run.snapshot().receipt.expect("the session receipt");
        println!(
            "SESSION {}",
            serde_json::to_string(&receipt).expect("receipt")
        );
        // Only the two ordinary turns may have been saved.
        let saved: Vec<usize> = engine
            .list_conversations("")
            .expect("chats")
            .iter()
            .map(|chat| {
                engine
                    .get_conversation(chat.id)
                    .expect("chat")
                    .messages
                    .len()
            })
            .collect();
        println!("SAVED group={group} messages_per_conversation={saved:?}");

        let watch = shared.watch().expect("watch");
        watch.stop();
        assert!(watch.wait_stopped(Duration::from_secs(10)));
        monitor.join().expect("monitor");
        display.ask("stop");
    }
}
