use super::*;
use engine::manifest::{Artifact, KOKORO, LFM25, QWEN35, WHISPER_BASE};

#[test]
#[ignore = "uses real local GGUFs, Whisper, Kokoro and synthetic PipeWire audio"]
fn translated_audio_fixture() {
    let profile = isolated_profile();
    std::fs::write(profile.join("fixture-pid"), std::process::id().to_string()).unwrap();
    let script = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/desktop_acceptance/translation_acceptance.js"),
    )
    .unwrap();
    let window_script = script.clone();
    run_webview_fixture_with_worker(
        profile,
        script,
        "document.documentElement.dataset.translationResult || ''",
        move |main| {
            let engine = &main.state::<crate::commands::Desktop>().engine;
            let mut root = engine.database_path().as_os_str().to_owned();
            root.push(".models");
            let files = crate::model_files::PrivateModelFiles::open(Path::new(&root)).unwrap();
            let settings = ModelSettings {
                model: ModelConfig {
                    context_length: 1024,
                    threads: 4,
                },
                max_tokens: 64,
                ..ModelSettings::default()
            };
            let model = {
                let mut db = engine.store().lock().unwrap();
                for (artifact, variable, suffix) in [
                    (WHISPER_BASE, "AGENT_TRANSLATION_WHISPER", "bin"),
                    (KOKORO, "AGENT_TRANSLATION_KOKORO", "tar.bz2"),
                ] {
                    let mut input = std::fs::File::open(required(variable)).unwrap();
                    let mut staged = files
                        .open(&format!("{}.partial.{suffix}", artifact.key), true, true)
                        .unwrap();
                    std::io::copy(&mut input, &mut staged).unwrap();
                    staged.sync_all().unwrap();
                    db.begin_model_download(artifact.key, artifact.sha256)
                        .unwrap();
                    db.set_model_download_phase(artifact.key, "ready", None)
                        .unwrap();
                }
                let register = |db: &mut storage::SqliteStore, artifact: Artifact, variable| {
                    let model = db
                        .remember_model(&required(variable), artifact.file_name, settings)
                        .unwrap();
                    db.set_model_artifact(model.id, Some(artifact.key)).unwrap();
                    db.set_model_settings(model.id, settings, false).unwrap();
                    model
                };
                let lfm = register(&mut db, LFM25, "AGENT_TRANSLATION_LFM");
                register(&mut db, QWEN35, "AGENT_TRANSLATION_QWEN");
                lfm
            };
            tauri::async_runtime::block_on(engine.load_model(model.id, settings)).unwrap();
            let app = main.app_handle().clone();
            let script = window_script.clone();
            thread::spawn(move || drive(&app, &script));
        },
        || InferenceWorker::spawn(inference::LlamaProvider::default),
        Duration::from_secs(245),
    );
}

fn required(variable: &str) -> PathBuf {
    PathBuf::from(std::env::var_os(variable).unwrap())
}

fn drive(app: &tauri::AppHandle, script: &str) {
    let main = app.get_webview_window("main").unwrap();
    let engine = &main.state::<crate::commands::Desktop>().engine;
    let captions = main.state::<crate::captions::linux::CaptionsDesk>();
    let samples = required("AGENT_TRANSLATION_SAMPLES");
    let mut children = Vec::<std::process::Child>::new();
    let mut reports = serde_json::Map::new();
    let mut open = [false; 2];
    let mut previous = [String::new(), String::new()];
    let deadline = Instant::now() + Duration::from_secs(240);
    while Instant::now() < deadline {
        children.retain_mut(|child| child.try_wait().unwrap().is_none());
        for (index, label) in ["captions", "interpreter"].iter().enumerate() {
            let Some(pane) = app.get_webview_window(label) else {
                if open[index] {
                    main.eval(format!(
                        "document.documentElement.dataset.{label}Closed = 'yes';"
                    ))
                    .unwrap();
                }
                open[index] = false;
                continue;
            };
            if !open[index] {
                if eval_json(
                    &pane,
                    "JSON.stringify(Boolean(document.querySelector('.caption-window')))",
                ) != Some(json!(true))
                {
                    continue;
                }
                let reopened = *label == "interpreter" && reports.contains_key("interpreter");
                pane.eval(format!(
                    "window.__translationReopened = {reopened};\n{script}"
                ))
                .unwrap();
                open[index] = true;
                previous[index].clear();
            }
            let command = eval_json(
                &pane,
                "JSON.stringify(document.documentElement.dataset.translationNative || '')",
            )
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default();
            if command.is_empty() || command == previous[index] {
                continue;
            }
            previous[index] = command.clone();
            let (serial, action) = command.split_once(':').unwrap();
            let reply = match action {
                "caption-stats" => captions.fixture_stats(),
                "translation-delay" => {
                    captions.fixture_translation_delay(8_500);
                    json!({})
                }
                "translation-warm" => {
                    captions.fixture_translation_delay(0);
                    json!({})
                }
                "baseline" | "chat" => chat(engine),
                "mic-ready" => json!({"ready": capture_node("Chat voice input")}),
                "capture-quiet" => {
                    json!({"quiet": !capture_node("Chat voice input") && !capture_node("Live captions")})
                }
                action if action.starts_with("playback-monitor=") => {
                    let started: u64 = action[17..].parse().unwrap();
                    let output = std::fs::read_to_string(
                        required("AGENT_ACCEPTANCE_PROFILE").join("monitor.tsv"),
                    )
                    .unwrap_or_default();
                    let first = output.lines().find_map(|line| {
                        let mut values = line.split_whitespace();
                        let time: u64 = values.next()?.parse().ok()?;
                        let peak: u32 = values.next()?.parse().ok()?;
                        let rms: f32 = values.next()?.parse().ok()?;
                        (time >= started && peak > 750 && rms > 120.0).then(|| time - started)
                    });
                    json!({"heard": first.is_some(), "firstFrameMs": first})
                }
                action if action.starts_with("play=") => {
                    let (target, sample) = action[5..].split_once('/').unwrap();
                    children.push(
                        std::process::Command::new("pw-play")
                            .arg(format!("--target=fixture-sink-{target}"))
                            .arg(samples.join(sample))
                            .spawn()
                            .unwrap(),
                    );
                    json!({})
                }
                action if action.starts_with("done=") => {
                    let report: Value = serde_json::from_str(&action[5..]).unwrap();
                    let pass = report["pass"] == true;
                    let stage = report["stage"].as_str().unwrap_or(label).to_owned();
                    reports.insert(stage.clone(), report);
                    main.eval(format!(
                        "document.documentElement.dataset.{stage}Result = {:?};",
                        reports[&stage].to_string()
                    ))
                    .unwrap();
                    if pass && (stage == "captions" || stage == "interpreter") {
                        pane.close().unwrap();
                    }
                    json!({})
                }
                _ => json!({"error": "Unknown translation fixture action"}),
            };
            let _ = pane.eval(format!(
                "document.documentElement.dataset.translationReply = {:?};",
                format!("{serial}:{reply}")
            ));
        }
        thread::sleep(Duration::from_millis(35));
    }
    for mut child in children {
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn capture_node(name: &str) -> bool {
    caption_fixture_graph()
        .as_array()
        .unwrap()
        .iter()
        .any(|node| {
            node["type"] == "PipeWire:Interface:Node" && node["info"]["props"]["media.name"] == name
        })
}

fn chat(engine: &engine::Engine) -> Value {
    struct Discard;
    impl engine::chat::ChatEventSink for Discard {
        fn send(&self, _: engine::chat::ChatEvent) {}
    }
    let conversation = engine.create_conversation().unwrap();
    let start = Instant::now();
    let answer = tauri::async_runtime::block_on(engine.send_message(
        conversation.id,
        "Write one sentence about a train station, in English.".into(),
        Default::default(),
        std::sync::Arc::new(Discard),
    ));
    json!({
        "elapsedMs": start.elapsed().as_millis(),
        "completed": answer.as_ref().is_ok_and(|message| !message.content.is_empty()),
        "modelId": engine.active_model(),
        "generation": answer.as_ref().ok().and_then(|message| message.stats.as_ref()),
        "error": answer.err(),
    })
}
