//! Supervision of a real helper process holding a stand-in model. This test
//! program is also that helper: with `--fake-worker` it serves its socket.

#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
fn main() {
    let mut arguments = std::env::args().skip(1);
    if arguments.next().as_deref() == Some("--fake-worker") {
        linux::helper(arguments.next().expect("idle milliseconds"));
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
            LineTokens, MAX_VISION_COUNT_BYTES, MAX_VISION_COUNT_LINES, MAX_VISION_PROMPT_BYTES,
            VisionFrame, VisionPixels, VisionReport, VisionRequest, VisionRuntime, wire::Failure,
        },
    };
    use agent_vision_worker::{
        host::{Limits, ModelFiles, VisionWorker},
        serve::{Counts, Job, Loader, Model, serve},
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
        format!(
            "environment={} core={}/{} stderr={} socket={} model_by_descriptor={}",
            std::env::vars_os().count(),
            limit.rlim_cur,
            limit.rlim_max,
            link(2),
            link(0).starts_with("socket:") && link(1).starts_with("socket:"),
            paths.iter().all(|path| path.starts_with("/proc/self/fd/")),
        )
    }

    impl Model for FakeModel {
        /// A line's length stands in for its tokens.
        fn count(&mut self, line: &str) -> std::result::Result<u32, Failure> {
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

        fn answer(
            &mut self,
            job: &Job<'_>,
            cancelled: &dyn Fn() -> bool,
            emit: &mut dyn FnMut(&str) -> std::result::Result<(), Failure>,
        ) -> std::result::Result<Counts, Failure> {
            match job.prompt {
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
                "retire" if self.answered > 0 => std::process::exit(0),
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
        serve(FakeLoader, std::io::stdin(), std::io::stdout(), idle).expect("serve");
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

    fn frame() -> VisionFrame {
        VisionFrame::new(
            1280,
            720,
            5120,
            VisionPixels::Bgrx,
            Zeroizing::new(vec![40; 5120 * 720]),
        )
        .unwrap()
    }

    /// One job whose `check` succeeds until `stop` returns true for the text
    /// seen so far.
    fn ask_until(
        worker: &mut VisionWorker,
        prompt: &str,
        stop: impl Fn(&str) -> bool,
    ) -> (Result<VisionReport>, String) {
        let frame = frame();
        let text = std::cell::RefCell::new(String::new());
        let result = worker.observe(
            &VisionRequest {
                frame: &frame,
                prompt,
                max_tokens: 16,
                longest_side: 512,
            },
            &mut || {
                if stop(&text.borrow()) {
                    Err(InferenceError::new(ErrorCode::Cancelled, "stopped"))
                } else {
                    Ok(())
                }
            },
            &mut |part| {
                text.borrow_mut().push_str(part);
                Ok(())
            },
        );
        (result, text.into_inner())
    }

    fn ask(worker: &mut VisionWorker, prompt: &str) -> (Result<VisionReport>, String) {
        ask_until(worker, prompt, |_| false)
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
        let mut worker = worker();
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
        let frame = frame();
        let result = worker.observe(
            &VisionRequest {
                frame: &frame,
                prompt: "slow",
                max_tokens: 16,
                longest_side: 512,
            },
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

    fn count(worker: &mut VisionWorker, lines: &str) -> Result<LineTokens> {
        worker.count_line_tokens(lines, &mut || Ok(()))
    }

    fn lines_are_counted_on_the_helper_that_answers() {
        let mut worker = worker();
        let counted = count(&mut worker, "ab\n\nmulti é\n").unwrap();
        assert_eq!(counted.counts, [3, 1, 9]);
        let first = worker.process_id().unwrap();
        let again = count(&mut worker, "x\n").unwrap();
        assert_eq!((again.counts, again.load_ms), (vec![2], 0));
        // The job that follows needs no second load.
        assert_eq!(answered(&mut worker), first);
        // The largest count the helper accepts.
        let most = "y\n".repeat(MAX_VISION_COUNT_LINES);
        assert_eq!(
            count(&mut worker, &most).unwrap().counts,
            vec![2; MAX_VISION_COUNT_LINES]
        );
        assert_eq!(worker.process_id(), Some(first));
    }

    fn unusable_counts_are_refused_before_any_process() {
        let mut worker = worker();
        let many = "\n".repeat(MAX_VISION_COUNT_LINES + 1);
        let long = format!("{}\n", "x".repeat(MAX_VISION_COUNT_BYTES));
        for lines in ["", "no break", many.as_str(), long.as_str()] {
            assert_eq!(
                count(&mut worker, lines).unwrap_err().code,
                ErrorCode::InvalidConfig
            );
        }
        assert_eq!(worker.process_id(), None);
    }

    fn a_count_stops_when_cancelled_and_keeps_the_helper() {
        let mut worker = worker();
        let first = answered(&mut worker);
        let lines = "slow\n".repeat(200);
        let started = Instant::now();
        let result = worker.count_line_tokens(&lines, &mut || {
            (started.elapsed() < Duration::from_millis(100))
                .then_some(())
                .ok_or_else(|| InferenceError::new(ErrorCode::Cancelled, "stopped"))
        });
        assert_eq!(result.unwrap_err().message, "stopped");
        assert!(started.elapsed() < Duration::from_millis(700));
        assert_eq!(worker.process_id(), Some(first));
        assert_eq!(answered(&mut worker), first);
    }

    fn a_count_that_fails_hangs_or_crashes_ends_the_helper() {
        for (line, code) in [
            ("fail\n", ErrorCode::GenerationFailed),
            ("hang\n", ErrorCode::TimedOut),
            ("crash\n", ErrorCode::WorkerStopped),
        ] {
            let mut worker = worker();
            let first = answered(&mut worker);
            assert_eq!(count(&mut worker, line).unwrap_err().code, code, "{line}");
            assert!(!alive(first));
            answered(&mut worker);
        }
    }

    fn unusable_requests_are_refused_before_any_process() {
        let mut worker = worker();
        let long = "x".repeat(MAX_VISION_PROMPT_BYTES + 1);
        for prompt in ["", long.as_str(), "bell\u{7}"] {
            assert_eq!(code(ask(&mut worker, prompt).0), ErrorCode::InvalidConfig);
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
        let (result, _) = ask(&mut worker, "retire");
        result.unwrap();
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

    fn the_helper_gets_no_environment_core_dumps_or_paths() {
        let mut worker = worker();
        let (result, text) = ask(&mut worker, "probe");
        result.unwrap();
        assert_eq!(
            text,
            "environment=0 core=0/0 stderr=/dev/null socket=true model_by_descriptor=true"
        );
    }

    pub fn run() {
        let tests: &[(&str, fn())] = &[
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
                "lines_are_counted_on_the_helper_that_answers",
                lines_are_counted_on_the_helper_that_answers,
            ),
            (
                "unusable_counts_are_refused_before_any_process",
                unusable_counts_are_refused_before_any_process,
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
