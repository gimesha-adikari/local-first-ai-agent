//! Supervision of a real helper process holding a stand-in model. This test
//! program is also that helper: with `--fake-worker` it serves its socket.

#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
fn main() {
    let mut arguments = std::env::args().skip(1);
    let first = arguments.next();
    if first.as_deref() == Some("--fake-worker") {
        linux::helper(arguments.next().expect("idle milliseconds"));
    } else if first.as_deref() == Some("--without-user-namespaces") {
        linux::refused_without_namespaces();
    } else {
        linux::run();
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        fs::File,
        io::Write,
        path::Path,
        thread,
        time::{Duration, Instant},
    };

    use agent_core::{
        inference::{ErrorCode, InferenceError, Result},
        vision::{
            MAX_VISION_COUNT_BYTES, MAX_VISION_COUNT_LINES, MAX_VISION_PROMPT_BYTES, VisionFrame,
            VisionPixels, VisionReport, VisionRequest, VisionRuntime, WatchedVision, wire::Failure,
        },
    };
    use agent_vision_worker::{
        host::{Limits, ModelFiles, VisionWorker},
        serve::{Counts, Job, Loader, Model, Rest, Waits, serve},
    };
    use zeroize::Zeroizing;

    struct FakeLoader;

    struct FakeModel {
        paths: [String; 2],
        answered: u32,
    }

    impl Loader for FakeLoader {
        type Model = FakeModel;

        fn load(
            &mut self,
            model: &str,
            projector: &str,
            threads: u32,
        ) -> std::result::Result<FakeModel, Failure> {
            let read = |path: &str| std::fs::read(path).map_err(|_| Failure::Load);
            if read(model)? == b"slow-model" {
                thread::sleep(Duration::from_secs(20));
            }
            if read(model)? != b"model" || read(projector)? != b"projector" || threads != 4 {
                return Err(Failure::Load);
            }
            Ok(FakeModel {
                paths: [model.to_owned(), projector.to_owned()],
                answered: 0,
            })
        }
    }

    /// What the helper process can see of its host.
    fn containment(paths: &[String; 2]) -> String {
        let mut limit = libc::rlimit {
            rlim_cur: 1,
            rlim_max: 1,
        };
        // SAFETY: the pointer is to a live, writable value.
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_CORE, &mut limit) }, 0);
        let link = |fd: u32| {
            std::fs::read_link(format!("/proc/self/fd/{fd}"))
                .map(|target| target.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        // Bubblewrap sets `PWD=/` and nothing else.
        let variables = std::env::vars_os()
            .filter(|(name, value)| !(name == "PWD" && value == "/"))
            .count();
        let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        let devices = std::fs::read_to_string("/proc/net/dev").unwrap_or_default();
        let sandbox = status.contains("NoNewPrivs:\t1")
            && devices
                .lines()
                .skip(2)
                .all(|line| line.trim_start().starts_with("lo:"))
            && std::fs::read("/etc/passwd").is_err()
            && std::fs::write("/etc/written-by-the-helper", b"x").is_err()
            && std::net::TcpStream::connect(("127.0.0.1", 9)).is_err();
        format!(
            "environment={} sandbox={sandbox} core={}/{} stderr={} socket={} model_by_descriptor={}",
            variables,
            limit.rlim_cur,
            limit.rlim_max,
            link(2),
            link(0).starts_with("socket:") && link(1).starts_with("socket:"),
            paths.iter().all(|path| path.starts_with("/proc/self/fd/")),
        )
    }

    /// The pixel value of an ordinary frame, and of frames that make the
    /// first phase behave otherwise.
    const PLAIN: u8 = 40;
    const SLOW: u8 = 41;
    const HANGS: u8 = 42;
    const FAILS: u8 = 43;
    const RETIRES: u8 = 44;
    /// How long the stand-in helper waits for the text after a picture.
    const SUFFIX: Duration = Duration::from_millis(400);

    /// A line's length stands in for its tokens.
    fn tokens(line: &str) -> std::result::Result<u32, Failure> {
        match line {
            "crash\n" => std::process::abort(),
            "hang\n" => loop {
                thread::sleep(Duration::from_secs(1));
            },
            "slow\n" => thread::sleep(Duration::from_millis(20)),
            "fail\n" => return Err(Failure::Inference),
            _ => {}
        }
        Ok(line.len() as u32)
    }

    impl Model for FakeModel {
        fn answer(
            &mut self,
            job: &Job<'_>,
            cancelled: &dyn Fn() -> bool,
            rest: &mut Rest<'_>,
            emit: &mut dyn FnMut(&str) -> std::result::Result<(), Failure>,
        ) -> std::result::Result<Counts, Failure> {
            match job.rgb[0] {
                SLOW => thread::sleep(Duration::from_millis(100)),
                HANGS => loop {
                    thread::sleep(Duration::from_secs(1));
                },
                FAILS => return Err(Failure::Inference),
                RETIRES if self.answered > 0 => std::process::exit(0),
                _ => {}
            }
            if cancelled() {
                return Err(Failure::Cancelled);
            }
            let prompt = rest(&mut tokens)?;
            match prompt.as_str() {
                "crash" => {
                    emit("partial")?;
                    std::process::abort();
                }
                "hang" => loop {
                    thread::sleep(Duration::from_secs(1));
                },
                "slow" => loop {
                    if cancelled() {
                        return Err(Failure::Cancelled);
                    }
                    emit(".")?;
                    thread::sleep(Duration::from_millis(10));
                },
                "probe" => emit(&containment(&self.paths))?,
                "fail" => return Err(Failure::Inference),
                _ => {
                    emit(&format!("{}x{} ", job.width, job.height))?;
                    emit("seen")?;
                }
            }
            self.answered += 1;
            Ok(Counts {
                image_tokens: 3,
                prompt_tokens: 9,
                output_tokens: 2,
                truncated: false,
                ..Default::default()
            })
        }
    }

    pub fn helper(idle: String) {
        let idle = Duration::from_millis(idle.parse().expect("idle milliseconds"));
        let waits = Waits {
            idle,
            suffix: SUFFIX,
        };
        serve(FakeLoader, std::io::stdin(), std::io::stdout(), waits).expect("serve");
    }

    fn file(content: &str) -> File {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "agent-vision-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        File::create_new(&path)
            .and_then(|mut file| file.write_all(content.as_bytes()))
            .unwrap();
        let file = File::open(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        file
    }

    fn worker_with(model: &str, idle: Duration) -> VisionWorker {
        VisionWorker::new(
            std::env::current_exe().unwrap(),
            ModelFiles {
                id: "stand-in".into(),
                model: file(model),
                projector: file("projector"),
            },
        )
        .with_arguments(["--fake-worker".into(), idle.as_millis().to_string().into()])
        .with_limits(Limits {
            load: Duration::from_secs(5),
            job: Duration::from_millis(800),
            cancel_grace: Duration::from_millis(200),
        })
    }

    fn worker() -> VisionWorker {
        worker_with("model", Duration::from_secs(30))
    }

    /// For helpers that crash. The system's crash handler runs before the
    /// socket closes, which can outlast the short job limit; these tests are
    /// about the crash, not that limit.
    fn crashing_worker() -> VisionWorker {
        worker().with_limits(Limits {
            load: Duration::from_secs(5),
            job: Duration::from_secs(10),
            cancel_grace: Duration::from_millis(200),
        })
    }

    fn sized(width: u32, height: u32, value: u8) -> VisionFrame {
        let stride = width * 4;
        VisionFrame::new(
            width,
            height,
            stride,
            VisionPixels::Bgrx,
            Zeroizing::new(vec![value; (stride * height) as usize]),
        )
        .unwrap()
    }

    fn frame_of(value: u8) -> VisionFrame {
        sized(1280, 720, value)
    }

    fn request(frame: &VisionFrame) -> VisionRequest<'_> {
        VisionRequest {
            frame,
            max_tokens: 16,
            longest_side: 512,
        }
    }

    fn stopped() -> InferenceError {
        InferenceError::new(ErrorCode::Cancelled, "stopped")
    }

    fn text(prompt: &str) -> Result<Zeroizing<String>> {
        Ok(Zeroizing::new(prompt.to_owned()))
    }

    /// One job whose `check` succeeds until `stop` returns true for the text
    /// seen so far.
    fn ask_until(
        worker: &mut VisionWorker,
        prompt: &str,
        stop: impl Fn(&str) -> bool,
    ) -> (Result<VisionReport>, String) {
        let frame = frame_of(PLAIN);
        let seen = std::cell::RefCell::new(String::new());
        let result = worker.observe(
            &request(&frame),
            &mut |_| text(prompt),
            &mut || {
                if stop(&seen.borrow()) {
                    Err(stopped())
                } else {
                    Ok(())
                }
            },
            &mut |part| {
                seen.borrow_mut().push_str(part);
                Ok(())
            },
        );
        (result, seen.into_inner())
    }

    fn ask(worker: &mut VisionWorker, prompt: &str) -> (Result<VisionReport>, String) {
        ask_until(worker, prompt, |_| false)
    }

    /// One job on a frame of `value`, whose second phase is `compose`. Also
    /// returns how often that was called.
    fn two_phase(
        worker: &mut VisionWorker,
        value: u8,
        mut compose: impl FnMut(&mut dyn FnMut(&str) -> Result<Vec<u32>>) -> Result<Zeroizing<String>>,
        mut check: impl FnMut() -> Result<()>,
    ) -> (Result<VisionReport>, u32) {
        // Small enough to be sent at once, so that what happens next is
        // about the phases.
        let frame = sized(128, 72, value);
        let mut composed = 0;
        let result = worker.observe(
            &request(&frame),
            &mut |count| {
                composed += 1;
                compose(count)
            },
            &mut check,
            &mut |_| Ok(()),
        );
        (result, composed)
    }

    fn answered(worker: &mut VisionWorker) -> u32 {
        let (result, text) = ask(worker, "look");
        assert_eq!(text, "512x288 seen", "{result:?}");
        result.unwrap();
        worker.process_id().expect("kept helper")
    }

    fn code(result: Result<VisionReport>) -> ErrorCode {
        result.unwrap_err().code
    }

    fn alive(process: u32) -> bool {
        Path::new(&format!("/proc/{process}")).exists()
    }

    fn answers_stream_and_one_helper_is_reused() {
        let mut worker = worker();
        assert_eq!(worker.model_id(), "stand-in");
        assert_eq!(worker.process_id(), None);
        let (report, text) = ask(&mut worker, "look");
        let report = report.unwrap();
        assert_eq!(text, "512x288 seen");
        assert_eq!((report.sent_width, report.sent_height), (512, 288));
        assert_eq!((report.image_tokens, report.output_tokens), (3, 2));
        let first = worker.process_id().unwrap();
        let (second, _) = ask(&mut worker, "look");
        assert_eq!(second.unwrap().load_ms, 0);
        assert_eq!(worker.process_id(), Some(first));
        drop(worker);
        assert!(!alive(first), "dropping the supervisor ends the helper");
    }

    fn a_model_that_cannot_load_is_a_typed_error_without_a_process() {
        let mut worker = worker_with("broken", Duration::from_secs(30));
        let (result, text) = ask(&mut worker, "look");
        assert_eq!(code(result), ErrorCode::LoadFailed);
        assert_eq!((text.as_str(), worker.process_id()), ("", None));
    }

    fn a_missing_helper_is_a_typed_error() {
        let mut worker = VisionWorker::new(
            "/nonexistent/agent-vision-worker".into(),
            ModelFiles {
                id: "stand-in".into(),
                model: file("model"),
                projector: file("projector"),
            },
        );
        assert_eq!(
            code(ask(&mut worker, "look").0),
            ErrorCode::UnsupportedCapability
        );
    }

    fn a_crash_is_a_typed_error_and_the_next_job_restarts() {
        let mut worker = crashing_worker();
        let first = answered(&mut worker);
        let (result, text) = ask(&mut worker, "crash");
        assert_eq!(code(result), ErrorCode::WorkerStopped);
        assert_eq!(text, "partial");
        assert_eq!(worker.process_id(), None);
        assert!(!alive(first));
        assert_ne!(answered(&mut worker), first);
    }

    fn a_failed_job_ends_the_helper() {
        let mut worker = worker();
        let first = answered(&mut worker);
        assert_eq!(
            code(ask(&mut worker, "fail").0),
            ErrorCode::GenerationFailed
        );
        assert!(!alive(first));
        answered(&mut worker);
    }

    fn a_hung_job_times_out_and_is_killed() {
        let mut worker = worker();
        let first = answered(&mut worker);
        let started = Instant::now();
        assert_eq!(code(ask(&mut worker, "hang").0), ErrorCode::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(!alive(first));
        assert_ne!(answered(&mut worker), first);
    }

    fn cancellation_stops_generation_and_keeps_the_helper() {
        let mut worker = worker();
        let first = answered(&mut worker);
        let (result, text) = ask_until(&mut worker, "slow", |text| text.len() >= 3);
        assert_eq!(result.unwrap_err().message, "stopped");
        assert!(text.len() < 10, "{text}");
        assert_eq!(worker.process_id(), Some(first));
        assert_eq!(answered(&mut worker), first);
    }

    fn a_job_that_ignores_cancellation_is_killed_after_the_grace() {
        let mut worker = worker();
        let first = answered(&mut worker);
        let started = Instant::now();
        let (result, _) = ask_until(&mut worker, "hang", |_| {
            started.elapsed() >= Duration::from_millis(50)
        });
        assert_eq!(result.unwrap_err().message, "stopped");
        // The grace, well before the job deadline.
        assert!(started.elapsed() < Duration::from_millis(700));
        assert!(!alive(first));
        assert_ne!(answered(&mut worker), first);
    }

    fn a_refused_sink_stops_the_job() {
        let mut worker = worker();
        let first = answered(&mut worker);
        let frame = frame_of(PLAIN);
        let result = worker.observe(
            &request(&frame),
            &mut |_| text("slow"),
            &mut || Ok(()),
            &mut |_| Err(InferenceError::new(ErrorCode::StreamClosed, "closed")),
        );
        assert_eq!(code(result), ErrorCode::StreamClosed);
        assert_eq!(answered(&mut worker), first);
    }

    fn a_job_stopped_before_it_starts_spawns_nothing() {
        let mut worker = worker();
        let (result, _) = ask_until(&mut worker, "look", |_| true);
        assert_eq!(result.unwrap_err().message, "stopped");
        assert_eq!(worker.process_id(), None);
    }

    fn lines_are_counted_between_the_phases() {
        let mut worker = worker();
        let most = "y\n".repeat(MAX_VISION_COUNT_LINES);
        let mut counts = Vec::new();
        let (result, composed) = two_phase(
            &mut worker,
            PLAIN,
            |count| {
                counts.push(count("ab\n\nmulti é\n")?);
                // The largest count the helper accepts.
                counts.push(count(&most)?);
                text("look")
            },
            || Ok(()),
        );
        result.unwrap();
        assert_eq!(composed, 1);
        assert_eq!(counts[0], [3, 1, 9]);
        assert_eq!(counts[1], vec![2; MAX_VISION_COUNT_LINES]);
        let first = worker.process_id().unwrap();
        assert_eq!(answered(&mut worker), first);
    }

    fn the_text_is_asked_for_only_after_the_picture_is_taken_in() {
        let mut worker = worker();
        let first = answered(&mut worker);
        let started = Instant::now();
        let mut waited = Duration::ZERO;
        let (result, composed) = two_phase(
            &mut worker,
            SLOW,
            |_| {
                waited = started.elapsed();
                text("look")
            },
            || Ok(()),
        );
        result.unwrap();
        assert_eq!(composed, 1);
        assert!(waited >= Duration::from_millis(100), "{waited:?}");
        assert_eq!(worker.process_id(), Some(first));
    }

    fn a_picture_the_model_cannot_take_in_never_asks_for_text() {
        let mut worker = worker();
        let first = answered(&mut worker);
        let (result, composed) = two_phase(&mut worker, FAILS, |_| text("look"), || Ok(()));
        assert_eq!(code(result), ErrorCode::GenerationFailed);
        assert_eq!(composed, 0);
        assert!(!alive(first));
        answered(&mut worker);
    }

    fn unusable_counts_and_text_are_refused_and_the_helper_is_kept() {
        let mut worker = worker();
        let first = answered(&mut worker);
        let many = "\n".repeat(MAX_VISION_COUNT_LINES + 1);
        let long = format!("{}\n", "x".repeat(MAX_VISION_COUNT_BYTES));
        for lines in ["", "no break", many.as_str(), long.as_str()] {
            let (result, _) = two_phase(
                &mut worker,
                PLAIN,
                |count| {
                    count(lines)?;
                    text("look")
                },
                || Ok(()),
            );
            assert_eq!(code(result), ErrorCode::InvalidConfig);
            assert_eq!(worker.process_id(), Some(first));
        }
        let long = "x".repeat(MAX_VISION_PROMPT_BYTES + 1);
        for prompt in ["", long.as_str(), "bell\u{7}"] {
            assert_eq!(code(ask(&mut worker, prompt).0), ErrorCode::InvalidConfig);
            assert_eq!(worker.process_id(), Some(first));
        }
        assert_eq!(answered(&mut worker), first);
    }

    fn a_second_phase_that_fails_ends_the_job_and_keeps_the_helper() {
        let mut worker = worker();
        let first = answered(&mut worker);
        let (result, _) = two_phase(
            &mut worker,
            PLAIN,
            |_| Err(InferenceError::new(ErrorCode::TimedOut, "no text")),
            || Ok(()),
        );
        assert_eq!(result.unwrap_err().message, "no text");
        assert_eq!(worker.process_id(), Some(first));
        assert_eq!(answered(&mut worker), first);
    }

    /// Text that arrives after the helper gave the job up, however the host
    /// learns of that.
    fn text_that_comes_too_late_is_a_typed_error_and_the_helper_is_kept() {
        let mut worker = worker();
        let first = answered(&mut worker);
        let late = || thread::sleep(SUFFIX + Duration::from_millis(150));
        // Found out when the text is sent.
        let (result, _) = two_phase(
            &mut worker,
            PLAIN,
            |_| {
                late();
                text("look")
            },
            || Ok(()),
        );
        assert_eq!(code(result), ErrorCode::TimedOut);
        assert_eq!(worker.process_id(), Some(first));
        assert_eq!(answered(&mut worker), first);
        // Found out when lines are counted, whatever is composed afterwards.
        for give_up in [false, true] {
            let (result, _) = two_phase(
                &mut worker,
                PLAIN,
                |count| {
                    late();
                    assert_eq!(count("a\n").unwrap_err().code, ErrorCode::TimedOut);
                    assert_eq!(count("b\n").unwrap_err().code, ErrorCode::TimedOut);
                    if give_up {
                        Err(stopped())
                    } else {
                        text("look")
                    }
                },
                || Ok(()),
            );
            let expected = if give_up {
                ErrorCode::Cancelled
            } else {
                ErrorCode::TimedOut
            };
            assert_eq!(code(result), expected);
            assert_eq!(worker.process_id(), Some(first), "{give_up}");
            assert_eq!(answered(&mut worker), first);
        }
        // The caller fails after it.
        let (result, _) = two_phase(
            &mut worker,
            PLAIN,
            |_| {
                late();
                Err(stopped())
            },
            || Ok(()),
        );
        assert_eq!(result.unwrap_err().message, "stopped");
        assert_eq!(answered(&mut worker), first);
    }

    /// A check that stops the job once `after` has passed.
    fn stops_after(after: Duration) -> impl FnMut() -> Result<()> {
        let started = Instant::now();
        move || {
            (started.elapsed() < after)
                .then_some(())
                .ok_or_else(stopped)
        }
    }

    fn cancellation_while_the_picture_is_taken_in() {
        let mut worker = worker();
        // A first phase that ends within the grace keeps the helper.
        let first = answered(&mut worker);
        let after = Duration::from_millis(20);
        let (result, composed) = two_phase(&mut worker, SLOW, |_| text("look"), stops_after(after));
        assert_eq!(result.unwrap_err().message, "stopped");
        assert_eq!(composed, 0);
        assert_eq!(worker.process_id(), Some(first));
        assert_eq!(answered(&mut worker), first);
        // One that does not is ended with it.
        let started = Instant::now();
        let (result, composed) =
            two_phase(&mut worker, HANGS, |_| text("look"), stops_after(after));
        assert_eq!(result.unwrap_err().message, "stopped");
        assert!(started.elapsed() < Duration::from_millis(700));
        assert_eq!(composed, 0);
        assert!(!alive(first));
        assert_ne!(answered(&mut worker), first);
    }

    fn cancellation_while_the_text_is_awaited_keeps_the_helper() {
        let mut worker = worker();
        let first = answered(&mut worker);
        let cancelled = std::cell::Cell::new(false);
        let stop = |cancelled: &std::cell::Cell<bool>| {
            (!cancelled.get()).then_some(()).ok_or_else(stopped)
        };
        // While the caller composes, and just as it returns its text.
        for returns_text in [false, true] {
            cancelled.set(false);
            let (result, composed) = two_phase(
                &mut worker,
                PLAIN,
                |_| {
                    cancelled.set(true);
                    if returns_text {
                        text("look")
                    } else {
                        Err(stopped())
                    }
                },
                || stop(&cancelled),
            );
            assert_eq!(result.unwrap_err().message, "stopped", "{returns_text}");
            assert_eq!(composed, 1);
            assert_eq!(worker.process_id(), Some(first));
            assert_eq!(answered(&mut worker), first);
        }
    }

    fn a_count_stops_when_cancelled_and_keeps_the_helper() {
        let mut worker = worker();
        let first = answered(&mut worker);
        let lines = "slow\n".repeat(200);
        let started = Instant::now();
        let (result, _) = two_phase(
            &mut worker,
            PLAIN,
            |count| {
                count(&lines)?;
                text("look")
            },
            stops_after(Duration::from_millis(100)),
        );
        assert_eq!(result.unwrap_err().message, "stopped");
        assert!(started.elapsed() < Duration::from_millis(700));
        assert_eq!(worker.process_id(), Some(first));
        assert_eq!(answered(&mut worker), first);
    }

    fn a_count_that_fails_hangs_or_crashes_ends_the_helper() {
        for (line, code_) in [
            ("fail\n", ErrorCode::GenerationFailed),
            ("hang\n", ErrorCode::TimedOut),
            ("crash\n", ErrorCode::WorkerStopped),
        ] {
            let mut worker = if line == "crash\n" {
                crashing_worker()
            } else {
                worker()
            };
            let first = answered(&mut worker);
            let (result, _) = two_phase(
                &mut worker,
                PLAIN,
                |count| {
                    // A counting failure ends the job even if it is ignored.
                    let _ = count(line);
                    text("look")
                },
                || Ok(()),
            );
            assert_eq!(code(result), code_, "{line}");
            assert!(!alive(first));
            answered(&mut worker);
        }
    }

    fn unusable_requests_are_refused_before_any_process() {
        let mut worker = worker();
        let frame = frame_of(PLAIN);
        for (max_tokens, longest_side) in [(0, 512), (100_000, 512), (16, 1), (16, 100_000)] {
            let request = VisionRequest {
                frame: &frame,
                max_tokens,
                longest_side,
            };
            let result = worker.observe(
                &request,
                &mut |_| panic!("composed"),
                &mut || Ok(()),
                &mut |_| Ok(()),
            );
            assert_eq!(code(result), ErrorCode::InvalidConfig);
        }
        assert_eq!(worker.process_id(), None);
    }

    fn an_idle_helper_exits_and_the_next_job_reloads() {
        let mut worker = worker_with("model", Duration::from_millis(100));
        let first = answered(&mut worker);
        let state = || {
            std::fs::read_to_string(format!("/proc/{first}/status"))
                .ok()
                .and_then(|status| {
                    status
                        .lines()
                        .find(|line| line.starts_with("State:"))
                        .map(str::to_owned)
                })
        };
        let started = Instant::now();
        // Exited but not yet collected is a zombie: it holds no memory.
        while state().is_some_and(|line| !line.contains('Z')) {
            assert!(started.elapsed() < Duration::from_secs(3), "still running");
            thread::sleep(Duration::from_millis(10));
        }
        assert_ne!(answered(&mut worker), first);
        assert!(!alive(first));
    }

    fn a_helper_that_retires_as_a_job_arrives_is_replaced() {
        let mut worker = worker();
        let first = answered(&mut worker);
        let (result, composed) = two_phase(&mut worker, RETIRES, |_| text("look"), || Ok(()));
        result.unwrap();
        assert_eq!(composed, 1);
        assert_ne!(worker.process_id(), Some(first));
    }

    fn a_helper_lost_with_its_starting_thread_is_replaced() {
        let mut worker = thread::spawn(|| {
            let mut worker = worker();
            answered(&mut worker);
            worker
        })
        .join()
        .unwrap();
        thread::sleep(Duration::from_millis(50));
        answered(&mut worker);
    }

    fn unloading_ends_the_helper() {
        let mut worker = worker();
        let first = answered(&mut worker);
        worker.unload();
        assert_eq!(worker.process_id(), None);
        assert!(!alive(first));
        worker.unload();
        answered(&mut worker);
    }

    fn loading_ahead_starts_the_helper_the_next_job_uses() {
        let mut worker = worker();
        assert!(!worker.keep_loaded());
        worker.load(&mut || Ok(())).unwrap();
        let loaded = worker.process_id().expect("a loaded helper");
        // Loading again changes nothing.
        worker.load(&mut || Ok(())).unwrap();
        assert_eq!(worker.process_id(), Some(loaded));
        let (result, _) = ask(&mut worker, "look");
        assert_eq!(result.unwrap().load_ms, 0);
        assert_eq!(worker.process_id(), Some(loaded));
    }

    fn a_load_that_fails_or_is_stopped_leaves_no_helper() {
        let mut broken = worker_with("something else", Duration::from_secs(30));
        assert_eq!(
            broken.load(&mut || Ok(())).unwrap_err().code,
            ErrorCode::LoadFailed
        );
        assert_eq!(broken.process_id(), None);
        let mut slow = worker_with("slow-model", Duration::from_secs(30));
        let began = Instant::now();
        let mut check = stops_after(Duration::from_millis(100));
        assert_eq!(
            slow.load(&mut check).unwrap_err().code,
            ErrorCode::Cancelled
        );
        assert!(began.elapsed() < Duration::from_secs(2));
        assert_eq!(slow.process_id(), None);
        assert!(!slow.keep_loaded());
    }

    fn a_helper_asked_to_stay_loaded_outlives_its_idle_limit() {
        let mut worker = worker_with("model", Duration::from_millis(400));
        worker.load(&mut || Ok(())).unwrap();
        let loaded = worker.process_id().expect("a loaded helper");
        for _ in 0..10 {
            thread::sleep(Duration::from_millis(100));
            assert!(worker.keep_loaded());
        }
        assert_eq!(answered(&mut worker), loaded);
        // Left alone it retires, says so when asked, and can be loaded anew.
        thread::sleep(Duration::from_millis(900));
        assert!(!worker.keep_loaded());
        assert_eq!(worker.process_id(), None);
        assert!(!alive(loaded));
        worker.load(&mut || Ok(())).unwrap();
        assert_ne!(answered(&mut worker), loaded);
    }

    fn the_helper_gets_no_environment_core_dumps_or_paths() {
        let mut worker = worker();
        let (result, text) = ask(&mut worker, "probe");
        result.unwrap();
        assert_eq!(
            text,
            "environment=0 sandbox=true core=0/0 stderr=/dev/null socket=true model_by_descriptor=true"
        );
    }

    /// Every process below `root`, other than `root` itself.
    fn below(root: u32) -> Vec<u32> {
        let all: Vec<(u32, u32)> = std::fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .filter_map(|entry| entry.file_name().to_string_lossy().parse::<u32>().ok())
            .filter_map(|pid| {
                let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
                let tail = stat.rsplit_once(") ")?.1;
                let mut fields = tail.split(' ');
                let zombie = fields.next()? == "Z";
                let parent = fields.next()?.parse().ok()?;
                (!zombie).then_some((pid, parent))
            })
            .collect();
        let mut found = vec![root];
        let mut next = 0;
        while next < found.len() {
            let parent = found[next];
            for (pid, of) in &all {
                if *of == parent && !found.contains(pid) {
                    found.push(*pid);
                }
            }
            next += 1;
        }
        found.split_off(1)
    }

    fn the_helper_runs_behind_the_sandbox_and_ends_with_its_supervisor() {
        let mut worker = worker();
        let outer = {
            let (result, _) = ask(&mut worker, "look");
            result.unwrap();
            worker.process_id().expect("a helper")
        };
        // The supervised process is bubblewrap; the helper is below it.
        let inside = below(outer);
        assert!(!inside.is_empty(), "the helper behind bubblewrap");
        drop(worker);
        let began = Instant::now();
        while inside.iter().any(|pid| alive(*pid)) {
            assert!(
                began.elapsed() < Duration::from_secs(2),
                "{inside:?} still running"
            );
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn a_start_without_a_sandbox_is_refused_and_no_helper_runs() {
        let output = std::process::Command::new("/usr/bin/unshare")
            .args(["--user", "--map-root-user", "/bin/sh", "-c"])
            .arg("echo 0 > /proc/sys/user/max_user_namespaces && exec \"$0\" --without-user-namespaces")
            .arg(std::env::current_exe().unwrap())
            .stdin(std::process::Stdio::null())
            .output()
            .expect("unshare");
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "{text}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(text.contains("refused: UnsupportedCapability"), "{text}");
    }

    /// The child of the test above, started where user namespaces cannot be
    /// made. It must be refused, with no helper, bare or sandboxed.
    pub fn refused_without_namespaces() {
        let mut worker = worker();
        let (result, text) = ask(&mut worker, "look");
        let error = result.unwrap_err();
        assert_eq!(text, "");
        assert_eq!(worker.process_id(), None);
        assert!(
            below(std::process::id()).is_empty(),
            "no helper was started"
        );
        assert!(error.message.contains("sandbox"), "{}", error.message);
        println!("refused: {:?}", error.code);
    }

    pub fn run() {
        let tests: &[(&str, fn())] = &[
            (
                "the_helper_runs_behind_the_sandbox_and_ends_with_its_supervisor",
                the_helper_runs_behind_the_sandbox_and_ends_with_its_supervisor,
            ),
            (
                "a_start_without_a_sandbox_is_refused_and_no_helper_runs",
                a_start_without_a_sandbox_is_refused_and_no_helper_runs,
            ),
            (
                "answers_stream_and_one_helper_is_reused",
                answers_stream_and_one_helper_is_reused,
            ),
            (
                "a_model_that_cannot_load_is_a_typed_error_without_a_process",
                a_model_that_cannot_load_is_a_typed_error_without_a_process,
            ),
            (
                "a_missing_helper_is_a_typed_error",
                a_missing_helper_is_a_typed_error,
            ),
            (
                "a_crash_is_a_typed_error_and_the_next_job_restarts",
                a_crash_is_a_typed_error_and_the_next_job_restarts,
            ),
            ("a_failed_job_ends_the_helper", a_failed_job_ends_the_helper),
            (
                "a_hung_job_times_out_and_is_killed",
                a_hung_job_times_out_and_is_killed,
            ),
            (
                "cancellation_stops_generation_and_keeps_the_helper",
                cancellation_stops_generation_and_keeps_the_helper,
            ),
            (
                "a_job_that_ignores_cancellation_is_killed_after_the_grace",
                a_job_that_ignores_cancellation_is_killed_after_the_grace,
            ),
            ("a_refused_sink_stops_the_job", a_refused_sink_stops_the_job),
            (
                "a_job_stopped_before_it_starts_spawns_nothing",
                a_job_stopped_before_it_starts_spawns_nothing,
            ),
            (
                "lines_are_counted_between_the_phases",
                lines_are_counted_between_the_phases,
            ),
            (
                "the_text_is_asked_for_only_after_the_picture_is_taken_in",
                the_text_is_asked_for_only_after_the_picture_is_taken_in,
            ),
            (
                "a_picture_the_model_cannot_take_in_never_asks_for_text",
                a_picture_the_model_cannot_take_in_never_asks_for_text,
            ),
            (
                "unusable_counts_and_text_are_refused_and_the_helper_is_kept",
                unusable_counts_and_text_are_refused_and_the_helper_is_kept,
            ),
            (
                "a_second_phase_that_fails_ends_the_job_and_keeps_the_helper",
                a_second_phase_that_fails_ends_the_job_and_keeps_the_helper,
            ),
            (
                "text_that_comes_too_late_is_a_typed_error_and_the_helper_is_kept",
                text_that_comes_too_late_is_a_typed_error_and_the_helper_is_kept,
            ),
            (
                "cancellation_while_the_picture_is_taken_in",
                cancellation_while_the_picture_is_taken_in,
            ),
            (
                "cancellation_while_the_text_is_awaited_keeps_the_helper",
                cancellation_while_the_text_is_awaited_keeps_the_helper,
            ),
            (
                "a_count_stops_when_cancelled_and_keeps_the_helper",
                a_count_stops_when_cancelled_and_keeps_the_helper,
            ),
            (
                "a_count_that_fails_hangs_or_crashes_ends_the_helper",
                a_count_that_fails_hangs_or_crashes_ends_the_helper,
            ),
            (
                "unusable_requests_are_refused_before_any_process",
                unusable_requests_are_refused_before_any_process,
            ),
            (
                "an_idle_helper_exits_and_the_next_job_reloads",
                an_idle_helper_exits_and_the_next_job_reloads,
            ),
            (
                "a_helper_that_retires_as_a_job_arrives_is_replaced",
                a_helper_that_retires_as_a_job_arrives_is_replaced,
            ),
            (
                "a_helper_lost_with_its_starting_thread_is_replaced",
                a_helper_lost_with_its_starting_thread_is_replaced,
            ),
            ("unloading_ends_the_helper", unloading_ends_the_helper),
            (
                "loading_ahead_starts_the_helper_the_next_job_uses",
                loading_ahead_starts_the_helper_the_next_job_uses,
            ),
            (
                "a_load_that_fails_or_is_stopped_leaves_no_helper",
                a_load_that_fails_or_is_stopped_leaves_no_helper,
            ),
            (
                "a_helper_asked_to_stay_loaded_outlives_its_idle_limit",
                a_helper_asked_to_stay_loaded_outlives_its_idle_limit,
            ),
            (
                "the_helper_gets_no_environment_core_dumps_or_paths",
                the_helper_gets_no_environment_core_dumps_or_paths,
            ),
        ];
        let filter = std::env::args()
            .nth(1)
            .filter(|name| !name.starts_with('-'));
        let mut failed = Vec::new();
        let mut ran = 0;
        for (name, test) in tests {
            if filter
                .as_ref()
                .is_some_and(|wanted| !name.contains(wanted.as_str()))
            {
                continue;
            }
            ran += 1;
            match std::panic::catch_unwind(test) {
                Ok(()) => println!("test {name} ... ok"),
                Err(_) => {
                    println!("test {name} ... FAILED");
                    failed.push(name);
                }
            }
        }
        println!(
            "supervision result: {} passed; {} failed",
            ran - failed.len(),
            failed.len()
        );
        assert!(failed.is_empty(), "{failed:?}");
    }
}
