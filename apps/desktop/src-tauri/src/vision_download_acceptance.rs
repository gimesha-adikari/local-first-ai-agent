//! The pinned screen vision pair, fetched through the real downloader and
//! the desktop's model file layer: cancelled once, resumed, verified and
//! opened. It uses the network, so it runs only when asked for:
//!
//! `AGENT_VISION_DOWNLOAD_DIR=<private directory> cargo test --release
//! -p local-first-ai-agent -- --ignored vision_download --nocapture`

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use agent_core::inference::Cancellation;
use engine::{BackgroundTask, BlockingTask, Engine, Platform, manifest::LFM25_VL};
use serde_json::Value;

/// Cancel once this much of the first file has arrived.
const CANCEL_AFTER: u64 = 64 * 1024 * 1024;
const LIMIT: Duration = Duration::from_secs(60 * 60);

/// The services of [`crate::platform::TauriPlatform`] without a window.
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

struct State {
    status: String,
    received: u64,
    resumable: bool,
    partial: bool,
    error: Value,
    active: bool,
}

fn state(engine: &Engine) -> State {
    let catalog = serde_json::to_value(engine.model_catalog().expect("catalog")).expect("json");
    let entry = catalog["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .find(|entry| entry["artifact"]["key"] == LFM25_VL.key)
        .expect("screen vision entry");
    State {
        status: entry["status"].as_str().expect("status").to_owned(),
        received: entry["received"].as_u64().expect("received"),
        resumable: entry["resumable"].as_bool().expect("resumable"),
        partial: entry["partial"].as_bool().expect("partial"),
        error: entry["error"].clone(),
        active: catalog["transferActive"].as_bool().expect("active"),
    }
}

/// The bytes held in partial files.
fn partial_bytes(models: &Path) -> u64 {
    std::fs::read_dir(models)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().contains(".partial"))
        .filter_map(|entry| entry.metadata().ok())
        .map(|metadata| metadata.len())
        .sum()
}

#[test]
#[ignore = "downloads 1.3 GB from the pinned model host"]
fn vision_download_cancels_resumes_and_verifies_the_pinned_pair() {
    let root = PathBuf::from(
        std::env::var("AGENT_VISION_DOWNLOAD_DIR").expect("a private download directory"),
    );
    let database = root.join("profile.sqlite");
    let models = root.join("profile.sqlite.models");
    let engine = Arc::new(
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
    );
    let began = Instant::now();
    let wait = |until: &dyn Fn(&State) -> bool| loop {
        let now = state(&engine);
        if until(&now) {
            return now;
        }
        assert!(began.elapsed() < LIMIT, "download took too long");
        thread::sleep(Duration::from_millis(100));
    };

    // An empty directory starts with the cancellation; a run that was itself
    // interrupted only resumes.
    let kept = if state(&engine).status == "available" {
        engine
            .start_model_download(LFM25_VL.key, false)
            .expect("start");
        let before = wait(&|now| now.received >= CANCEL_AFTER || !now.active);
        assert!(
            before.active,
            "ended early: {} {}",
            before.status, before.error
        );
        let cancelled = Instant::now();
        assert!(engine.cancel_model_download(LFM25_VL.key).expect("cancel"));
        let stopped = wait(&|now| !now.active);
        println!(
            "cancelled at {} bytes; stopped in {:?}; status {}",
            before.received,
            cancelled.elapsed(),
            stopped.status
        );
        assert_eq!(stopped.status, "interrupted");
        assert!(stopped.partial && stopped.resumable);
        partial_bytes(&models)
    } else {
        assert_eq!(state(&engine).status, "interrupted", "nothing to resume");
        partial_bytes(&models)
    };
    println!("partial bytes kept: {kept}");
    assert!(kept > 0);

    engine
        .start_model_download(LFM25_VL.key, false)
        .expect("resume");
    // A server that ignored the range would truncate the partial file.
    let mut lowest = u64::MAX;
    let mut reported = 0;
    let done = loop {
        let now = state(&engine);
        if now.active && now.received > 0 {
            if now.received < kept {
                let held = partial_bytes(&models);
                lowest = lowest.min(held);
            }
            if now.received / (256 * 1024 * 1024) > reported {
                reported = now.received / (256 * 1024 * 1024);
                println!("received {} bytes", now.received);
            }
        }
        if !now.active {
            break now;
        }
        assert!(began.elapsed() < LIMIT, "download took too long");
        thread::sleep(Duration::from_millis(100));
    };
    println!(
        "resume kept the partial file: {}",
        lowest == u64::MAX || lowest >= kept
    );
    println!(
        "finished in {:?} with status {} {}",
        began.elapsed(),
        done.status,
        done.error
    );
    assert_eq!(done.status, "installed");
    assert!(engine.screen_vision_installed().expect("installed"));
    let files = engine
        .open_verified_vision_model(&Cancellation::default())
        .expect("verified model");
    println!("verified model {}", files.id);
}
