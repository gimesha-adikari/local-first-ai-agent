use super::*;
use crate::{
    BackgroundTask, BlockingTask, Platform,
    credentials::NoSecureStorage,
    fixture::{Authority, Fixture, Handler},
    network::{BoundaryConfig, Limits, ResolveFuture, Resolver, TrustAnchors},
};
use futures_executor::block_on;
use inference::{InferenceWorker, LlamaProvider};
use std::{
    fs::{self, OpenOptions},
    thread,
    time::{Duration, Instant},
};
use storage::profile::{DatabaseKey, Profile};

const ETAG: &str = "\"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\"";
const CDN: &str = "us.aws.cdn.hf.co";
const REDIRECT_PATH: &str = "/xet-bridge-us/0123456789abcdef01234567/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef?Signature=synthetic";
static NEXT: AtomicU64 = AtomicU64::new(1);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "agent-model-downloads-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct LocalFiles(PathBuf, u64);

impl ModelFiles for LocalFiles {
    fn inspection_path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
    fn open(&self, name: &str, writable: bool, create: bool) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .write(writable)
            .create_new(create)
            .open(self.0.join(name))
    }
    fn free_bytes(&self) -> io::Result<u64> {
        Ok(self.1)
    }
    fn install(&self, partial: &str, final_name: &str) -> io::Result<()> {
        fs::hard_link(self.0.join(partial), self.0.join(final_name))?;
        fs::remove_file(self.0.join(partial))
    }
    fn remove(&self, name: &str) -> io::Result<()> {
        match fs::remove_file(self.0.join(name)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }
}

struct LocalPlatform(u64);

impl Platform for LocalPlatform {
    fn spawn_blocking(&self, task: BlockingTask) {
        thread::spawn(task);
    }
    fn spawn(&self, task: BackgroundTask) {
        thread::spawn(move || block_on(task));
    }
    fn available_memory(&self) -> Option<u64> {
        Some(8 << 30)
    }
    fn model_files(&self, path: &Path) -> io::Result<Box<dyn ModelFiles>> {
        fs::create_dir_all(path)?;
        Ok(Box::new(LocalFiles(path.into(), self.0)))
    }
}

struct TestResolver(&'static [&'static str]);

impl Resolver for TestResolver {
    fn resolve(&self, _host: &str, _port: u16) -> ResolveFuture {
        let addresses = self.0.iter().map(|ip| ip.parse().unwrap()).collect();
        Box::pin(async move { Ok(addresses) })
    }
}

// Sufficient GGUF metadata for native inspection, with no model weights.
fn gguf() -> Vec<u8> {
    fn string(out: &mut Vec<u8>, value: &str) {
        out.extend_from_slice(&(value.len() as u64).to_le_bytes());
        out.extend_from_slice(value.as_bytes());
    }
    let mut data = b"GGUF".to_vec();
    data.extend_from_slice(&3u32.to_le_bytes());
    data.extend_from_slice(&0u64.to_le_bytes());
    data.extend_from_slice(&2u64.to_le_bytes());
    string(&mut data, "general.architecture");
    data.extend_from_slice(&8u32.to_le_bytes());
    string(&mut data, "llama");
    string(&mut data, "llama.context_length");
    data.extend_from_slice(&4u32.to_le_bytes());
    data.extend_from_slice(&4096u32.to_le_bytes());
    data.resize(data.len().next_multiple_of(32), 0);
    data
}

fn artifact(data: &[u8]) -> &'static Artifact {
    Box::leak(Box::new(Artifact {
        key: "fixture",
        file_name: "fixture.gguf",
        bytes: data.len() as u64,
        sha256: Box::leak(format!("{:x}", Sha256::digest(data)).into_boxed_str()),
        ..manifest::LFM25
    }))
}

struct Harness {
    engine: Arc<Engine>,
    fixture: Fixture,
    path: PathBuf,
    key: DatabaseKey,
    _scratch: Scratch,
}

impl Harness {
    fn new(
        space: u64,
        handler: Handler,
        fixture_route: bool,
        addresses: &'static [&'static str],
    ) -> Self {
        let scratch = Scratch::new();
        let path = scratch.0.join("profile.sqlite3");
        let key = DatabaseKey::generate().unwrap();
        let db = Profile::claim(&path).unwrap().open(&key).unwrap();
        let authority = Authority::new();
        let fixture = Fixture::start(
            Some(authority.server(&["huggingface.co", CDN], false)),
            handler,
        );
        let engine = Arc::new(
            Engine::with_network(
                Arc::new(LocalPlatform(space)),
                Arc::new(InferenceWorker::spawn(LlamaProvider::default).unwrap()),
                db,
                path.clone(),
                Arc::new(NoSecureStorage),
                BoundaryConfig {
                    resolver: Arc::new(TestResolver(addresses)),
                    anchors: TrustAnchors::from_der([authority.root_der()]),
                    limits: Limits::default(),
                },
            )
            .unwrap(),
        );
        if fixture_route {
            crate::network::artifact::route_fixture(&engine.policy, fixture.port);
        }
        Self {
            engine,
            fixture,
            path,
            key,
            _scratch: scratch,
        }
    }

    fn start(&self, artifact: &'static Artifact, restart: bool) -> Result<()> {
        self.engine
            .start_acquisition(artifact, Acquire::Download { restart })
    }

    fn wait(&self, artifact: &Artifact) -> DownloadRecord {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if self.engine.downloads.0.lock().unwrap().is_none() {
                return database(&self.engine.database)
                    .unwrap()
                    .model_download(artifact.key, artifact.sha256)
                    .unwrap()
                    .unwrap();
            }
            assert!(Instant::now() < deadline, "download fixture did not finish");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn partial(&self, artifact: &Artifact) -> PathBuf {
        self.engine.model_directory().join(partial_name(artifact))
    }
}

fn send(out: &mut dyn Write, head: &str, body: &[u8]) {
    let _ = out.write_all(head.as_bytes());
    let _ = out.write_all(body);
    let _ = out.flush();
}

fn hub_redirect(artifact: &Artifact, target: &str) -> String {
    format!(
        "HTTP/1.1 302 Found\r\nLocation: {target}\r\nX-Linked-Etag: \"{}\"\r\nX-Linked-Size: {}\r\nContent-Length: 0\r\n\r\n",
        artifact.sha256, artifact.bytes
    )
}

fn full(size: u64) -> String {
    format!("HTTP/1.1 200 OK\r\nContent-Length: {size}\r\nETag: {ETAG}\r\n\r\n")
}

fn via_cdn(artifact: &'static Artifact, handler: Handler) -> Handler {
    Arc::new(move |request, output| {
        let request_text = std::str::from_utf8(request).unwrap();
        assert!(!request_text.contains("Authorization:") && !request_text.contains("Cookie:"));
        if request_text.contains("Host: huggingface.co") {
            assert!(request_text.starts_with(&format!(
                "GET /{}/resolve/{}/{}?download=true",
                artifact.source.strip_prefix("huggingface.co/").unwrap(),
                artifact.revision,
                artifact.file_name
            )));
            assert!(!request_text.contains("If-Range:"));
            send(
                output,
                &hub_redirect(artifact, &format!("https://{CDN}{REDIRECT_PATH}")),
                &[],
            );
        } else {
            assert!(request_text.starts_with(&format!("GET {REDIRECT_PATH} HTTP/1.1")));
            handler(request, output);
        }
    })
}

#[test]
fn interruption_resumes_through_the_verified_cdn_and_registers_once() {
    let data = gguf();
    let artifact = artifact(&data);
    let data_on_wire = data.clone();
    let offset = 32;
    let handler = via_cdn(
        artifact,
        Arc::new(move |request, output| {
            let request = std::str::from_utf8(request).unwrap();
            if request.contains("Range: bytes=32-") {
                assert!(request.contains(&format!("If-Range: {ETAG}")));
                send(
                    output,
                    &format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes 32-{}/{}\r\nETag: {ETAG}\r\n\r\n",
                        artifact.bytes - 32,
                        artifact.bytes - 1,
                        artifact.bytes,
                    ),
                    &data_on_wire[offset..],
                );
            } else {
                send(output, &full(artifact.bytes), &data_on_wire[..offset]);
            }
        }),
    );
    let h = Harness::new(u64::MAX, handler, true, &["127.0.0.1"]);
    h.start(artifact, false).unwrap();
    assert_eq!(h.wait(artifact).phase, "interrupted");
    assert_eq!(
        fs::metadata(h.partial(artifact)).unwrap().len(),
        offset as u64
    );
    assert!(h.engine.list_models().unwrap().is_empty());
    h.start(artifact, false).unwrap();
    assert_eq!(h.wait(artifact).phase, "installed");
    assert_eq!(h.fixture.requests().len(), 4);
    assert_eq!(fs::read(h.engine.final_path(artifact)).unwrap(), data);
    assert!(!h.partial(artifact).exists());
    let model = h.engine.list_models().unwrap().pop().unwrap();
    assert_eq!(model.artifact.as_deref(), Some(artifact.key));
    assert_eq!(h.engine.active_model(), None);
    assert_eq!(
        h.start(artifact, false).unwrap_err().code,
        ErrorCode::InvalidConfig
    );
    let record: String = {
        let eng = &h.engine;
        database(&eng.database)
            .unwrap()
            .model_download(artifact.key, artifact.sha256)
            .unwrap()
            .unwrap()
            .phase
    };
    assert_eq!(record, "installed");

    // Removing managed bytes retains the model id, settings and historic row.
    let model_path = h.engine.final_path(artifact);
    h.engine.active_model.store(model.id, Ordering::Release);
    assert_eq!(
        block_on(h.engine.remove_artifact(artifact, true))
            .unwrap_err()
            .code,
        ErrorCode::Busy
    );
    h.engine.active_model.store(0, Ordering::Release);
    block_on(h.engine.remove_artifact(artifact, true)).unwrap();
    assert!(!model_path.exists());
    assert_eq!(h.engine.list_models().unwrap()[0].id, model.id);
    let Harness {
        engine,
        path,
        key,
        _scratch,
        ..
    } = h;
    drop(engine);
    assert!(!fs::read(&path).unwrap().starts_with(b"SQLite format"));
    let db = Profile::claim(&path).unwrap().open(&key).unwrap();
    assert_eq!(
        db.model_download(artifact.key, artifact.sha256)
            .unwrap()
            .unwrap()
            .phase,
        "removed"
    );
}

#[test]
fn rejects_bad_integrity_size_framing_and_unapproved_targets() {
    let data = gguf();
    let artifact = artifact(&data);
    let tests: Vec<(Handler, &str, usize)> = vec![
        (
            Arc::new(move |_, out| {
                send(
                    out,
                    &full(artifact.bytes),
                    &vec![0; artifact.bytes as usize],
                )
            }),
            "incompatible",
            1,
        ),
        (
            Arc::new(move |_, out| send(out, &full(artifact.bytes + 1), &[])),
            "failed",
            1,
        ),
        (
            {
                let data = data.clone();
                Arc::new(move |_, out| {
                    send(out, &full(artifact.bytes), &data);
                    let _ = out.write_all(b"x");
                })
            },
            "failed",
            1,
        ),
        (
            Arc::new(move |_, out| {
                send(
                    out,
                    &hub_redirect(artifact, "http://us.aws.cdn.hf.co/oops"),
                    &[],
                )
            }),
            "interrupted",
            1,
        ),
        (
            Arc::new(move |_, out| {
                send(
                    out,
                    &hub_redirect(artifact, "https://us.aws.cdn.hf.co.attacker.invalid/data"),
                    &[],
                )
            }),
            "interrupted",
            1,
        ),
        (
            Arc::new(move |_, out| {
                send(out, &hub_redirect(artifact, "https://127.0.0.1/oops"), &[])
            }),
            "interrupted",
            1,
        ),
    ];
    for (handler, phase, connections) in tests {
        let h = Harness::new(u64::MAX, handler, true, &["127.0.0.1"]);
        h.start(artifact, false).unwrap();
        assert_eq!(h.wait(artifact).phase, phase);
        assert_eq!(h.fixture.accepted(), connections);
        assert!(h.engine.list_models().unwrap().is_empty());
        assert!(!h.engine.final_path(artifact).exists());
    }

    for addresses in [&["10.1.2.3"][..], &["1.1.1.1", "::ffff:127.0.0.1"][..]] {
        let h = Harness::new(
            u64::MAX,
            Arc::new(|_, _| panic!("forbidden connection")),
            false,
            addresses,
        );
        h.start(artifact, false).unwrap();
        assert_eq!(h.wait(artifact).phase, "interrupted");
        assert_eq!(h.engine.network().connections(), 0);
    }
}

#[test]
fn unsafe_continuation_is_rejected_and_a_full_response_can_restart() {
    for ignore_range in [false, true] {
        let data = gguf();
        let artifact = artifact(&data);
        let count = AtomicU64::new(0);
        let handler = Arc::new(move |request: &[u8], out: &mut dyn Write| {
            match count.fetch_add(1, Ordering::Relaxed) {
                0 => send(out, &full(artifact.bytes), &data[..32]),
                1 if !ignore_range => {
                    assert!(String::from_utf8_lossy(request).contains("Range: bytes=32-"));
                    send(
                        out,
                        &format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes 31-{}/{}\r\nETag: {ETAG}\r\n\r\n",
                            artifact.bytes - 32,
                            artifact.bytes - 1,
                            artifact.bytes,
                        ),
                        &data[32..],
                    );
                }
                _ => send(out, &full(artifact.bytes), &data),
            }
        });
        let h = Harness::new(u64::MAX, handler, true, &["127.0.0.1"]);
        h.start(artifact, false).unwrap();
        assert_eq!(h.wait(artifact).phase, "interrupted");
        h.start(artifact, false).unwrap();
        let second = h.wait(artifact);
        if ignore_range {
            assert_eq!(second.phase, "installed");
        } else {
            assert_eq!(second.phase, "failed");
            assert!(second.representation.is_none());
            assert_eq!(fs::metadata(h.partial(artifact)).unwrap().len(), 32);
            h.start(artifact, false).unwrap();
            assert_eq!(h.wait(artifact).phase, "installed");
            assert!(!String::from_utf8_lossy(&h.fixture.requests()[2]).contains("Range: bytes"));
        }
    }
}

#[test]
fn a_curated_download_starts_directly_and_cancellation_preserves_the_partial() {
    let mut data = gguf();
    let saved = 1024 * 1024;
    data.resize(saved, 0);
    let artifact = &manifest::LFM25;
    let (sent, received) = std::sync::mpsc::channel();
    let handler = Arc::new(move |_: &[u8], out: &mut dyn Write| {
        send(out, &full(artifact.bytes), &data[..saved]);
        let _ = sent.send(());
        thread::sleep(Duration::from_secs(3));
    });
    let h = Harness::new(u64::MAX, handler, true, &["127.0.0.1"]);
    h.engine.start_model_download(artifact.key, false).unwrap();
    received.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(
        h.engine
            .start_model_download(artifact.key, false)
            .unwrap_err()
            .code,
        ErrorCode::Busy
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    while fs::metadata(h.partial(artifact)).unwrap().len() != saved as u64 {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    assert!(h.engine.cancel_model_download(artifact.key).unwrap());
    let phase = h.wait(artifact);
    assert_eq!(phase.phase, "interrupted");
    assert_eq!(
        fs::metadata(h.partial(artifact)).unwrap().len(),
        saved as u64
    );
    assert!(phase.representation.is_some());
    assert_eq!(h.fixture.accepted(), 1);
    block_on(h.engine.remove_model_download(artifact.key, false)).unwrap();
    assert!(!h.partial(artifact).exists());
}

#[test]
fn low_disk_preflight_and_local_registration_recovery() {
    let data = gguf();
    let artifact = artifact(&data);
    let h = Harness::new(
        artifact.bytes,
        Arc::new(|_, _| panic!("low disk must stop before network")),
        true,
        &["127.0.0.1"],
    );
    h.start(artifact, false).unwrap();
    assert!(h.wait(artifact).error.unwrap().contains("free disk space"));
    assert_eq!(h.fixture.accepted(), 0);
    fs::write(h.engine.final_path(artifact), &data).unwrap();
    database(&h.engine.database)
        .unwrap()
        .set_model_download_phase(artifact.key, "ready", None)
        .unwrap();
    h.engine
        .start_acquisition(artifact, Acquire::Finish)
        .unwrap();
    assert_eq!(h.wait(artifact).phase, "installed");
    assert_eq!(h.fixture.accepted(), 0);
    assert_eq!(h.engine.list_models().unwrap().len(), 1);
}

#[test]
fn manual_import_still_works_and_catalog_removal_cannot_delete_external_files() {
    let data = gguf();
    let artifact = artifact(&data);
    let h = Harness::new(
        u64::MAX,
        Arc::new(|_, _| panic!("existing model")),
        true,
        &["127.0.0.1"],
    );
    let external = h.path.with_extension("gguf");
    fs::write(&external, &data).unwrap();
    let lease = h.engine.reserve().unwrap();
    let model = block_on(h.engine.register_model(&lease, external.clone())).unwrap();
    drop(lease);
    database(&h.engine.database)
        .unwrap()
        .set_model_sha256(model.id, artifact.sha256)
        .unwrap();
    assert_eq!(
        h.start(artifact, false).unwrap_err().code,
        ErrorCode::InvalidConfig
    );
    assert_eq!(
        block_on(h.engine.remove_artifact(artifact, true))
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );
    assert_eq!(fs::read(external).unwrap(), data);
    assert_eq!(h.fixture.accepted(), 0);
}

#[test]
#[ignore = "retrieves the single 64 MiB BGE artifact from its pinned public distribution into a disposable profile"]
fn live_bge_distribution() {
    let scratch = Scratch::new();
    let path = scratch.0.join("profile.sqlite3");
    let key = DatabaseKey::generate().unwrap();
    let engine = Arc::new(
        Engine::new(
            Arc::new(LocalPlatform(u64::MAX)),
            Arc::new(InferenceWorker::spawn(LlamaProvider::default).unwrap()),
            Profile::claim(&path).unwrap().open(&key).unwrap(),
            path,
        )
        .unwrap(),
    );
    let artifact = &manifest::BGE_SMALL_EN;
    engine.start_model_download(artifact.key, false).unwrap();
    let deadline = Instant::now() + Duration::from_secs(360);
    while engine.downloads.0.lock().unwrap().is_some() {
        if Instant::now() >= deadline {
            engine.cancel_model_download(artifact.key).unwrap();
            panic!("BGE transfer exceeded the live fixture deadline");
        }
        thread::sleep(Duration::from_millis(50));
    }
    let entry = engine
        .model_catalog()
        .unwrap()
        .entries
        .into_iter()
        .find(|entry| entry.artifact == artifact)
        .unwrap();
    assert_eq!(entry.status, Status::Installed, "{:?}", entry.error);
    assert_eq!(entry.received, artifact.bytes);
    assert!(!engine.embedding_status().available);
    assert!(
        block_on(engine.use_downloaded_embedding(artifact.key))
            .unwrap()
            .available
    );
    assert_eq!(
        block_on(engine.remove_model_download(artifact.key, true))
            .unwrap_err()
            .code,
        ErrorCode::Busy
    );
    block_on(engine.unload_embedding_model()).unwrap();
    block_on(engine.remove_model_download(artifact.key, true)).unwrap();
    assert!(!engine.final_path(artifact).exists());
}

#[test]
fn speech_download_verifies_bytes_without_gguf_registration_and_protects_removal() {
    let bytes = b"small synthetic whisper-format fixture";
    let artifact = Box::leak(Box::new(Artifact {
        bytes: bytes.len() as u64,
        sha256: Box::leak(format!("{:x}", Sha256::digest(bytes)).into_boxed_str()),
        ..manifest::WHISPER_BASE
    }));
    let artifact: &'static Artifact = artifact;
    let damaged = Arc::new(AtomicBool::new(true));
    let response = Arc::clone(&damaged);
    let handler = via_cdn(
        artifact,
        Arc::new(move |_, output| {
            let mut delivered = bytes.to_vec();
            if response.load(Ordering::Acquire) {
                delivered[0] ^= 1;
            }
            send(output, &full(artifact.bytes), &delivered);
        }),
    );
    let h = Harness::new(u64::MAX, handler, true, &["127.0.0.1"]);
    h.start(artifact, false).unwrap();
    assert_eq!(h.wait(artifact).phase, "incompatible");
    assert!(!h.engine.final_path(artifact).exists());
    block_on(h.engine.remove_artifact(artifact, false)).unwrap();

    damaged.store(false, Ordering::Release);
    h.start(artifact, false).unwrap();
    assert_eq!(h.wait(artifact).phase, "installed");
    assert_eq!(fs::read(h.engine.final_path(artifact)).unwrap(), bytes);
    assert!(h.engine.list_models().unwrap().is_empty());
    let operation = h.engine.reserve().unwrap();
    assert_eq!(
        block_on(h.engine.remove_artifact(artifact, true))
            .unwrap_err()
            .code,
        ErrorCode::Busy
    );
    drop(operation);
    block_on(h.engine.remove_artifact(artifact, true)).unwrap();
    assert!(!h.engine.final_path(artifact).exists());
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
#[ignore = "explicitly downloads the public pinned Kokoro archive in a disposable profile"]
fn real_kokoro_download_uses_the_governed_transport() {
    assert_eq!(
        std::env::var("AGENT_TEST_PUBLIC_KOKORO").as_deref(),
        Ok("1")
    );
    let scratch = Scratch::new();
    let path = scratch.0.join("profile.sqlite3");
    let key = DatabaseKey::generate().unwrap();
    let db = Profile::claim(&path).unwrap().open(&key).unwrap();
    let engine = Arc::new(
        Engine::with_network(
            Arc::new(LocalPlatform(2 << 30)),
            Arc::new(InferenceWorker::spawn(LlamaProvider::default).unwrap()),
            db,
            path,
            Arc::new(NoSecureStorage),
            BoundaryConfig::default(),
        )
        .unwrap(),
    );
    let artifact = manifest::KOKORO;
    assert!(!engine.synthesis_model_installed().unwrap());
    engine.start_model_download(artifact.key, false).unwrap();
    let deadline = Instant::now() + Duration::from_secs(300);
    while engine.downloads.0.lock().unwrap().is_some() {
        assert!(
            Instant::now() < deadline,
            "public model transfer did not finish"
        );
        thread::sleep(Duration::from_millis(100));
    }
    let record = database(&engine.database)
        .unwrap()
        .model_download(artifact.key, artifact.sha256)
        .unwrap()
        .unwrap();
    assert_eq!(record.phase, "installed", "{:?}", record.error);
    assert!(engine.synthesis_model_installed().unwrap());
    assert!(engine.final_path(&artifact).is_file());
    assert!(
        !engine
            .model_directory()
            .join(partial_name(&artifact))
            .exists()
    );
}

// A model that needs two pinned files: the weights and an image projector.

const MODEL_BYTES: &[u8] = b"synthetic vision model weights, long enough to be cut in two";
const PROJECTOR_BYTES: &[u8] = b"synthetic image projector weights, long enough to be cut in two";
const CUT: usize = 32;

fn pair() -> &'static Artifact {
    fn part(key: &'static str, file_name: &'static str, data: &[u8]) -> Artifact {
        Artifact {
            key,
            file_name,
            bytes: data.len() as u64,
            sha256: Box::leak(format!("{:x}", Sha256::digest(data)).into_boxed_str()),
            companion: None,
            ..manifest::LFM25_VL
        }
    }
    let projector = Box::leak(Box::new(part(
        "fixture-projector",
        "fixture-projector.gguf",
        PROJECTOR_BYTES,
    )));
    Box::leak(Box::new(Artifact {
        companion: Some(projector),
        ..part("fixture-vision", "fixture-vision.gguf", MODEL_BYTES)
    }))
}

fn cdn_path(artifact: &Artifact) -> String {
    format!(
        "/xet-bridge-us/0123456789abcdef01234567/{}?Signature=synthetic",
        artifact.sha256
    )
}

/// What the storage host sends for one of the pair's files.
#[derive(Clone, Copy)]
enum Serve {
    Whole,
    /// The first request breaks off; a range request completes it.
    Cut,
    Corrupt,
}

fn serve_pair(artifact: &'static Artifact, model: Serve, projector: Serve) -> Handler {
    Arc::new(move |request, output| {
        let text = std::str::from_utf8(request).unwrap();
        assert!(!text.contains("Authorization:") && !text.contains("Cookie:"));
        if text.contains("Host: huggingface.co") {
            let part = artifact
                .parts()
                .find(|part| {
                    text.starts_with(&format!(
                        "GET /{}/resolve/{}/{}?download=true",
                        part.source.strip_prefix("huggingface.co/").unwrap(),
                        part.revision,
                        part.file_name
                    ))
                })
                .expect("a pinned file");
            send(
                output,
                &hub_redirect(part, &format!("https://{CDN}{}", cdn_path(part))),
                &[],
            );
            return;
        }
        let part = artifact
            .parts()
            .find(|part| text.starts_with(&format!("GET {} HTTP/1.1", cdn_path(part))))
            .expect("a pinned storage path");
        let (serve, data) = if part.key == artifact.key {
            (model, MODEL_BYTES)
        } else {
            (projector, PROJECTOR_BYTES)
        };
        match serve {
            Serve::Whole => send(output, &full(part.bytes), data),
            Serve::Corrupt => send(output, &full(part.bytes), &vec![0; data.len()]),
            Serve::Cut if text.contains(&format!("Range: bytes={CUT}-")) => send(
                output,
                &format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {CUT}-{}/{}\r\nETag: {ETAG}\r\n\r\n",
                    part.bytes - CUT as u64,
                    part.bytes - 1,
                    part.bytes,
                ),
                &data[CUT..],
            ),
            Serve::Cut => send(output, &full(part.bytes), &data[..CUT]),
        }
    })
}

fn pair_harness(artifact: &'static Artifact, model: Serve, projector: Serve) -> Harness {
    Harness::new(
        u64::MAX,
        serve_pair(artifact, model, projector),
        true,
        &["127.0.0.1"],
    )
}

impl Harness {
    fn entry(&self, artifact: &'static Artifact) -> Entry {
        self.engine.catalog_entry(artifact, None, None).unwrap()
    }

    fn phase(&self, artifact: &Artifact) -> Option<String> {
        database(&self.engine.database)
            .unwrap()
            .model_download(artifact.key, artifact.sha256)
            .unwrap()
            .map(|record| record.phase)
    }

    fn files_present(&self, artifact: &'static Artifact) -> usize {
        artifact
            .parts()
            .flat_map(|part| [self.engine.final_path(part), self.partial(part)])
            .filter(|path| path.exists())
            .count()
    }
}

#[test]
fn a_two_file_model_downloads_and_is_removed_as_one_item() {
    let artifact = pair();
    let projector = artifact.companion.unwrap();
    let h = pair_harness(artifact, Serve::Whole, Serve::Whole);
    let total = artifact.bytes + projector.bytes;
    let before = h.entry(artifact);
    assert_eq!((before.status, before.bytes), (Status::Available, total));

    h.start(artifact, false).unwrap();
    assert_eq!(h.wait(artifact).phase, "installed");
    assert_eq!(h.phase(projector).as_deref(), Some("installed"));
    assert_eq!(
        fs::read(h.engine.final_path(artifact)).unwrap(),
        MODEL_BYTES
    );
    assert_eq!(
        fs::read(h.engine.final_path(projector)).unwrap(),
        PROJECTOR_BYTES
    );
    assert_eq!(h.fixture.requests().len(), 4);
    assert!(
        h.engine.list_models().unwrap().is_empty(),
        "a vision model is not a Chat model"
    );
    let entry = h.entry(artifact);
    assert_eq!(entry.status, Status::Installed);
    assert_eq!(entry.received, total);
    assert!(entry.managed_file && !entry.partial && !entry.resumable);
    assert!(entry.model_id.is_none() && entry.recommended.is_none());
    assert_eq!(
        h.start(artifact, false).unwrap_err().code,
        ErrorCode::InvalidConfig
    );
    // An installed pair is not a partial download that can be discarded.
    assert_eq!(
        block_on(h.engine.remove_artifact(artifact, false))
            .unwrap_err()
            .code,
        ErrorCode::InvalidConfig
    );

    let operation = h.engine.reserve().unwrap();
    assert_eq!(
        block_on(h.engine.remove_artifact(artifact, true))
            .unwrap_err()
            .code,
        ErrorCode::Busy
    );
    drop(operation);
    assert_eq!(h.files_present(artifact), 2);
    block_on(h.engine.remove_artifact(artifact, true)).unwrap();
    assert_eq!(h.files_present(artifact), 0);
    assert_eq!(h.entry(artifact).status, Status::Available);
}

#[test]
fn an_interrupted_second_file_resumes_without_fetching_the_first_again() {
    let artifact = pair();
    let projector = artifact.companion.unwrap();
    let h = pair_harness(artifact, Serve::Whole, Serve::Cut);
    h.start(artifact, false).unwrap();
    assert_eq!(
        h.wait(artifact).phase,
        "ready",
        "the first file is verified"
    );
    assert_eq!(h.phase(projector).as_deref(), Some("interrupted"));
    let entry = h.entry(artifact);
    assert_eq!(entry.status, Status::Interrupted);
    assert_eq!(entry.received, artifact.bytes + CUT as u64);
    assert!(entry.resumable && entry.partial && !entry.managed_file);
    assert!(entry.error.is_some());
    assert!(!h.engine.model_installed(artifact).unwrap());
    assert!(
        h.engine
            .start_acquisition(artifact, Acquire::Finish)
            .is_err(),
        "half a model cannot be installed"
    );

    let seen = h.fixture.requests().len();
    h.start(artifact, false).unwrap();
    assert_eq!(h.wait(artifact).phase, "installed");
    assert_eq!(h.phase(projector).as_deref(), Some("installed"));
    let later = &h.fixture.requests()[seen..];
    assert_eq!(later.len(), 2);
    assert!(
        String::from_utf8_lossy(&later[0]).contains(projector.file_name),
        "only the missing file is requested"
    );
    assert!(String::from_utf8_lossy(&later[1]).contains(&format!("Range: bytes={CUT}-")));
    assert_eq!(
        fs::read(h.engine.final_path(projector)).unwrap(),
        PROJECTOR_BYTES
    );
    assert!(h.engine.model_installed(artifact).unwrap());
}

#[test]
fn discarding_half_a_download_deletes_both_files() {
    let artifact = pair();
    let projector = artifact.companion.unwrap();
    let h = pair_harness(artifact, Serve::Whole, Serve::Cut);
    h.start(artifact, false).unwrap();
    assert_eq!(h.wait(artifact).phase, "ready");
    assert_eq!(h.files_present(artifact), 2);
    // Nothing is installed, so the operation gate is not needed.
    let _operation = h.engine.reserve().unwrap();
    block_on(h.engine.remove_artifact(artifact, false)).unwrap();
    assert_eq!(h.files_present(artifact), 0);
    assert_eq!(h.phase(artifact).as_deref(), Some("removed"));
    assert_eq!(h.phase(projector).as_deref(), Some("removed"));
    let entry = h.entry(artifact);
    assert_eq!(entry.status, Status::Available);
    assert!(!entry.partial && entry.error.is_none());
}

#[test]
fn a_corrupt_second_file_installs_nothing() {
    let artifact = pair();
    let projector = artifact.companion.unwrap();
    let h = pair_harness(artifact, Serve::Whole, Serve::Corrupt);
    h.start(artifact, false).unwrap();
    assert_eq!(h.wait(artifact).phase, "ready");
    assert_eq!(h.phase(projector).as_deref(), Some("incompatible"));
    assert!(!h.engine.final_path(projector).exists());
    assert_eq!(h.entry(artifact).status, Status::Incompatible);
    assert!(!h.engine.model_installed(artifact).unwrap());
    block_on(h.engine.remove_artifact(artifact, false)).unwrap();
    assert_eq!(h.files_present(artifact), 0);
}

#[test]
fn verified_files_can_finish_installing_without_the_network() {
    for already_committed in [false, true] {
        let artifact = pair();
        let projector = artifact.companion.unwrap();
        let h = pair_harness(artifact, Serve::Whole, Serve::Whole);
        h.start(artifact, false).unwrap();
        assert_eq!(h.wait(artifact).phase, "installed");
        // As after a stop between verification and the final records.
        {
            let mut db = database(&h.engine.database).unwrap();
            db.set_model_download_phase(projector.key, "ready", None)
                .unwrap();
            if !already_committed {
                db.set_model_download_phase(artifact.key, "ready", None)
                    .unwrap();
            }
        }
        assert_eq!(h.entry(artifact).status, Status::ReadyToFinish);
        let seen = h.fixture.requests().len();
        h.engine
            .start_acquisition(artifact, Acquire::Finish)
            .unwrap();
        assert_eq!(h.wait(artifact).phase, "installed");
        assert_eq!(h.phase(projector).as_deref(), Some("installed"));
        assert_eq!(h.fixture.requests().len(), seen);
    }
}

#[test]
fn both_files_are_verified_again_before_they_are_used() {
    let artifact = pair();
    let projector = artifact.companion.unwrap();
    let h = pair_harness(artifact, Serve::Whole, Serve::Whole);
    let cancel = Cancellation::default();
    assert_eq!(
        h.engine
            .open_verified_files(artifact, &cancel)
            .unwrap_err()
            .code,
        ErrorCode::NoModel
    );
    h.start(artifact, false).unwrap();
    assert_eq!(h.wait(artifact).phase, "installed");

    let mut files = h.engine.open_verified_files(artifact, &cancel).unwrap();
    assert_eq!(files.len(), 2);
    for (file, expected) in files.iter_mut().zip([MODEL_BYTES, PROJECTOR_BYTES]) {
        let mut read = Vec::new();
        file.read_to_end(&mut read).unwrap();
        assert_eq!(read, expected, "each file is handed over from its start");
    }

    fs::write(
        h.engine.final_path(projector),
        vec![0; PROJECTOR_BYTES.len()],
    )
    .unwrap();
    assert_eq!(
        h.engine
            .open_verified_files(artifact, &cancel)
            .unwrap_err()
            .code,
        ErrorCode::InvalidModel
    );
    assert_eq!(h.phase(projector).as_deref(), Some("incompatible"));
    assert_eq!(h.phase(artifact).as_deref(), Some("installed"));
    assert!(!h.engine.model_installed(artifact).unwrap());
    let entry = h.entry(artifact);
    assert_eq!(entry.status, Status::Incompatible);
    assert!(entry.managed_file, "the damaged pair can be removed");
    block_on(h.engine.remove_artifact(artifact, true)).unwrap();
    assert_eq!(h.files_present(artifact), 0);
}

#[test]
fn an_installed_pair_with_a_missing_file_can_be_fetched_again_or_discarded() {
    for discard in [false, true] {
        let artifact = pair();
        let projector = artifact.companion.unwrap();
        let h = pair_harness(artifact, Serve::Whole, Serve::Whole);
        h.start(artifact, false).unwrap();
        assert_eq!(h.wait(artifact).phase, "installed");
        fs::remove_file(h.engine.final_path(projector)).unwrap();
        let entry = h.entry(artifact);
        assert_eq!(entry.status, Status::Missing);
        assert!(entry.partial && !entry.managed_file);
        if discard {
            let operation = h.engine.reserve().unwrap();
            assert_eq!(
                block_on(h.engine.remove_artifact(artifact, false))
                    .unwrap_err()
                    .code,
                ErrorCode::Busy,
                "the remaining file is installed and may be in use"
            );
            drop(operation);
            block_on(h.engine.remove_artifact(artifact, false)).unwrap();
            assert_eq!(h.files_present(artifact), 0);
            assert_eq!(h.entry(artifact).status, Status::Available);
        } else {
            let seen = h.fixture.requests().len();
            h.start(artifact, false).unwrap();
            assert_eq!(h.wait(artifact).phase, "installed");
            assert_eq!(h.fixture.requests().len(), seen + 2);
            assert!(h.engine.model_installed(artifact).unwrap());
        }
    }
}

#[test]
fn the_screen_vision_files_are_managed_and_supported_on_linux_only() {
    let h = Harness::new(
        u64::MAX,
        Arc::new(|_, _| panic!("no connection")),
        false,
        &["127.0.0.1"],
    );
    for part in manifest::LFM25_VL.parts() {
        assert_eq!(
            h.engine
                .artifact_for_managed_path(&h.engine.final_path(part)),
            Some(part)
        );
    }
    assert_eq!(
        model_supported(&manifest::LFM25_VL),
        cfg!(target_os = "linux")
    );
    assert!(!h.engine.screen_vision_installed().unwrap());
    assert_eq!(
        h.engine
            .open_verified_vision_model(&Cancellation::default())
            .unwrap_err()
            .code,
        ErrorCode::NoModel
    );
    assert_eq!(h.engine.network().connections(), 0);
}
