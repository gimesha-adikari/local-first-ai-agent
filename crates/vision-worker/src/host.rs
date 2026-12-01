//! The host's side: spawn one helper with a private socket pair, hand it the
//! already opened model files, and supervise each job. A crash, a hang or an
//! unanswered cancellation ends the process and returns a typed error.
//!
//! Containment matches the speech helpers: no inherited environment, stderr
//! discarded, no core dumps, and the helper is killed if the spawning thread
//! or the host process ends. It is not a sandbox: nothing stops the process
//! from opening files or sockets.

use std::{
    ffi::OsString,
    fs::File,
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    path::PathBuf,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use agent_core::{
    inference::{ErrorCode, InferenceError, Result},
    vision::{
        LineTokens, MAX_VISION_ANSWER_BYTES, MAX_VISION_ANSWER_TOKENS, MAX_VISION_COUNT_LINES,
        MAX_VISION_LONGEST_SIDE, MIN_VISION_LONGEST_SIDE, VisionReport, VisionRequest,
        VisionRuntime, count_usable, prompt_usable,
        wire::{self, Decoder, Failure, Reply, Request},
    },
};
use zeroize::Zeroizing;

use crate::THREADS;

/// Longest wait for the model to load.
pub const LOAD_TIMEOUT: Duration = Duration::from_secs(60);
/// Longest wait for one answer once the model is loaded.
pub const JOB_TIMEOUT: Duration = Duration::from_secs(90);
/// How long a cancelled job may take to stop before the helper is killed.
/// Image encoding cannot be interrupted any other way.
pub const CANCEL_GRACE: Duration = Duration::from_millis(500);
const POLL: Duration = Duration::from_millis(5);
// Every count fits in one reply.
const _: () = assert!(MAX_VISION_COUNT_LINES * 4 <= MAX_VISION_ANSWER_BYTES);

#[derive(Clone, Copy)]
pub struct Limits {
    pub load: Duration,
    pub job: Duration,
    pub cancel_grace: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            load: LOAD_TIMEOUT,
            job: JOB_TIMEOUT,
            cancel_grace: CANCEL_GRACE,
        }
    }
}

/// A verified model and projector, opened by the host.
pub struct ModelFiles {
    /// Recorded in receipts; carries no path.
    pub id: String,
    pub model: File,
    pub projector: File,
}

/// At most one helper process, kept loaded between jobs until it idles out.
/// The helper is killed when the thread that started it exits, so keep one
/// long-lived thread for jobs; otherwise the next job reloads the model.
pub struct VisionWorker {
    program: PathBuf,
    arguments: Vec<OsString>,
    files: ModelFiles,
    limits: Limits,
    running: Option<Running>,
    jobs: u64,
}

impl VisionWorker {
    pub fn new(program: PathBuf, files: ModelFiles) -> Self {
        Self {
            program,
            arguments: Vec::new(),
            files,
            limits: Limits::default(),
            running: None,
            jobs: 0,
        }
    }

    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    pub fn with_arguments(mut self, arguments: impl IntoIterator<Item = OsString>) -> Self {
        self.arguments = arguments.into_iter().collect();
        self
    }

    /// The helper's process, while one is kept.
    pub fn process_id(&self) -> Option<u32> {
        self.running.as_ref().map(|running| running.child.id())
    }

    /// Release the model by ending the helper.
    pub fn unload(&mut self) {
        let Some(mut running) = self.running.take() else {
            return;
        };
        let deadline = Instant::now() + self.limits.cancel_grace;
        if running
            .send(&Request::Shutdown, &[], deadline, &mut || Ok(()))
            .is_ok()
        {
            while Instant::now() < deadline && !running.exited() {
                thread::sleep(POLL);
            }
        }
        // Dropping kills a helper that is still running and collects it.
    }

    /// Start a helper and wait for it to load the model.
    fn start(&self, check: &mut dyn FnMut() -> Result<()>) -> std::result::Result<Running, Stop> {
        let (socket, remote) = UnixStream::pair().map_err(|_| Stop::Broken)?;
        socket.set_nonblocking(true).map_err(|_| Stop::Broken)?;
        let stdin: OwnedFd = remote.try_clone().map_err(|_| Stop::Broken)?.into();
        let stdout: OwnedFd = remote.into();
        let files = [&self.files.model, &self.files.projector].map(AsRawFd::as_raw_fd);
        let mut command = Command::new(&self.program);
        command
            .args(&self.arguments)
            .env_clear()
            .stdin(Stdio::from(stdin))
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::null());
        let parent = std::process::id();
        // SAFETY: only async-signal-safe syscalls run between fork and exec.
        // The files stay open in this process through spawn, and the helper
        // inherits exactly these two read-only descriptors.
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) == -1
                    || libc::getppid() as u32 != parent
                {
                    return Err(io::Error::other("vision helper parent exited"));
                }
                // Core dumps would persist screen content.
                let limit = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                if libc::setrlimit(libc::RLIMIT_CORE, &limit) == -1 {
                    return Err(io::Error::last_os_error());
                }
                for fd in files {
                    if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let child = command.spawn().map_err(|_| Stop::Missing)?;
        drop(command); // Close this process's copies of the helper's socket.
        let mut running = Running {
            socket,
            child,
            replies: Decoder::new(MAX_VISION_ANSWER_BYTES),
        };
        let deadline = Instant::now() + self.limits.load;
        let [model, projector] = files.map(|fd| format!("/proc/self/fd/{fd}"));
        let load = Request::Load {
            model,
            projector,
            threads: THREADS,
        };
        running.send(&load, &[], deadline, check)?;
        match running.receive(deadline, check)?.0 {
            Reply::Loaded => Ok(running),
            Reply::Failed { .. } => Err(Stop::Failed(Failure::Load)),
            _ => Err(Stop::Broken),
        }
    }

    /// One job on a loaded helper. `replied` records whether the helper said
    /// anything about it.
    fn job(
        &mut self,
        running: &mut Running,
        request: &VisionRequest<'_>,
        replied: &mut bool,
        check: &mut dyn FnMut() -> Result<()>,
        on_text: &mut dyn FnMut(&str) -> Result<()>,
    ) -> std::result::Result<VisionReport, Stop> {
        self.jobs += 1;
        let job = self.jobs;
        let deadline = Instant::now() + self.limits.job;
        let frame = request.frame;
        let observe = Request::Observe {
            job,
            width: frame.width(),
            height: frame.height(),
            stride: frame.stride(),
            format: frame.format(),
            prompt: request.prompt.to_owned(),
            max_tokens: request.max_tokens,
            longest_side: request.longest_side,
        };
        // A frame cut off part way cannot be cancelled, only killed.
        running.send(&observe, frame.pixels(), deadline, check)?;
        loop {
            let (reply, body) = match running.receive(deadline, check) {
                Ok(received) => received,
                Err(Stop::Caller(error)) => {
                    return Err(self.cancel(running, job, error));
                }
                Err(stop) => return Err(stop),
            };
            *replied = true;
            match reply {
                Reply::Text { job: answered } if answered == job => {
                    let text = std::str::from_utf8(&body).map_err(|_| Stop::Broken)?;
                    if let Err(error) = on_text(text) {
                        return Err(self.cancel(running, job, error));
                    }
                }
                Reply::Done {
                    job: answered,
                    report,
                } if answered == job => return Ok(report),
                Reply::Failed { failure } => return Err(Stop::Failed(failure)),
                _ => return Err(Stop::Broken),
            }
        }
    }

    /// Token counts for each line, on a loaded helper.
    fn counting(
        &mut self,
        running: &mut Running,
        lines: &str,
        replied: &mut bool,
        check: &mut dyn FnMut() -> Result<()>,
    ) -> std::result::Result<Vec<u32>, Stop> {
        self.jobs += 1;
        let job = self.jobs;
        let deadline = Instant::now() + self.limits.job;
        running.send(&Request::Count { job }, lines.as_bytes(), deadline, check)?;
        let (reply, body) = match running.receive(deadline, check) {
            Ok(received) => received,
            Err(Stop::Caller(error)) => return Err(self.cancel(running, job, error)),
            Err(stop) => return Err(stop),
        };
        *replied = true;
        match reply {
            Reply::Counted { job: answered }
                if answered == job && body.len() == lines.split_inclusive('\n').count() * 4 =>
            {
                Ok(body
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|&count| u32::from_le_bytes(count))
                    .collect())
            }
            Reply::Failed { failure } => Err(Stop::Failed(failure)),
            _ => Err(Stop::Broken),
        }
    }

    /// Run `job` on the kept helper, or on a new one, and keep the helper if
    /// it can be trusted afterwards. Also returns how long loading took.
    fn on_helper<T>(
        &mut self,
        check: &mut dyn FnMut() -> Result<()>,
        mut job: impl FnMut(
            &mut Self,
            &mut Running,
            &mut bool,
            &mut dyn FnMut() -> Result<()>,
        ) -> std::result::Result<T, Stop>,
    ) -> Result<(T, u64)> {
        check()?;
        loop {
            let mut kept = self.running.take();
            if kept.as_mut().is_some_and(Running::exited) {
                kept = None;
            }
            let reused = kept.is_some();
            let started = Instant::now();
            let mut running = match kept {
                Some(running) => running,
                None => self.start(check).map_err(Stop::error)?,
            };
            let load_ms = if reused {
                0
            } else {
                started.elapsed().as_millis() as u64
            };
            let mut replied = false;
            match job(self, &mut running, &mut replied, check) {
                Ok(done) => {
                    self.running = Some(running);
                    return Ok((done, load_ms));
                }
                Err(stop @ Stop::Cancelled(_)) => {
                    self.running = Some(running);
                    return Err(stop.error());
                }
                // A kept helper can reach its idle limit as a job is sent.
                // It exits cleanly without a word; ask a new one once.
                Err(Stop::Broken) if reused && !replied && retired(&mut running) => {}
                Err(stop) => return Err(stop.error()),
            }
        }
    }

    /// Ask the helper to stop. It is kept only if it confirms in time.
    fn cancel(&self, running: &mut Running, job: u64, error: InferenceError) -> Stop {
        let deadline = Instant::now() + self.limits.cancel_grace;
        let mut go_on = || Ok(());
        if running
            .send(&Request::Cancel { job }, &[], deadline, &mut go_on)
            .is_ok()
        {
            while let Ok((reply, _)) = running.receive(deadline, &mut go_on) {
                if matches!(
                    reply,
                    Reply::Done { .. } | Reply::Counted { .. } | Reply::Failed { .. }
                ) {
                    return Stop::Cancelled(error);
                }
            }
        }
        Stop::Caller(error)
    }
}

/// Why a job did not finish.
enum Stop {
    /// The caller stopped it, and the helper must be ended.
    Caller(InferenceError),
    /// The caller stopped it, and the helper confirmed.
    Cancelled(InferenceError),
    Missing,
    TimedOut,
    Broken,
    Failed(Failure),
}

impl Stop {
    fn error(self) -> InferenceError {
        let (code, message) = match self {
            Self::Caller(error) | Self::Cancelled(error) => return error,
            Self::Missing => (
                ErrorCode::UnsupportedCapability,
                "The local vision runtime is missing from this build.",
            ),
            Self::TimedOut => (ErrorCode::TimedOut, "Reading the screen took too long."),
            Self::Broken => (
                ErrorCode::WorkerStopped,
                "The local vision helper stopped unexpectedly.",
            ),
            Self::Failed(Failure::Load) => (
                ErrorCode::LoadFailed,
                "The vision model could not be loaded.",
            ),
            Self::Failed(Failure::ContextLimit) => (
                ErrorCode::ContextLimit,
                "The question and image are too long for the vision model.",
            ),
            Self::Failed(_) => (
                ErrorCode::GenerationFailed,
                "The vision model could not answer about this frame.",
            ),
        };
        InferenceError::new(code, message)
    }
}

/// A live helper. Dropping it kills and collects the process.
struct Running {
    socket: UnixStream,
    child: Child,
    replies: Decoder,
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Running {
    fn exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }

    fn send(
        &mut self,
        request: &Request,
        body: &[u8],
        deadline: Instant,
        check: &mut dyn FnMut() -> Result<()>,
    ) -> std::result::Result<(), Stop> {
        let head = wire::head(request, body.len()).map_err(|_| Stop::Broken)?;
        for mut rest in [head.as_slice(), body] {
            while !rest.is_empty() {
                check().map_err(Stop::Caller)?;
                if Instant::now() >= deadline {
                    return Err(Stop::TimedOut);
                }
                match self.socket.write(rest) {
                    Ok(0) => return Err(Stop::Broken),
                    Ok(count) => rest = &rest[count..],
                    Err(error) if retry(&error) => thread::sleep(POLL),
                    Err(_) => return Err(Stop::Broken),
                }
            }
        }
        Ok(())
    }

    fn receive(
        &mut self,
        deadline: Instant,
        check: &mut dyn FnMut() -> Result<()>,
    ) -> std::result::Result<(Reply, Zeroizing<Vec<u8>>), Stop> {
        let mut chunk = Zeroizing::new([0; 4096]);
        loop {
            check().map_err(Stop::Caller)?;
            if let Some(reply) = self.replies.take().map_err(|_| Stop::Broken)? {
                return Ok(reply);
            }
            if Instant::now() >= deadline {
                return Err(Stop::TimedOut);
            }
            let room = self.replies.room().min(chunk.len());
            match self.socket.read(&mut chunk[..room]) {
                Ok(0) => return Err(Stop::Broken),
                Ok(count) => self.replies.push(&chunk[..count]),
                Err(error) if retry(&error) => thread::sleep(POLL),
                Err(_) => return Err(Stop::Broken),
            }
        }
    }
}

fn retry(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

fn usable(request: &VisionRequest<'_>) -> bool {
    prompt_usable(request.prompt)
        && (1..=MAX_VISION_ANSWER_TOKENS).contains(&request.max_tokens)
        && (MIN_VISION_LONGEST_SIDE..=MAX_VISION_LONGEST_SIDE).contains(&request.longest_side)
}

impl VisionRuntime for VisionWorker {
    fn model_id(&self) -> &str {
        &self.files.id
    }

    fn count_line_tokens(
        &mut self,
        lines: &str,
        check: &mut dyn FnMut() -> Result<()>,
    ) -> Result<LineTokens> {
        if !count_usable(lines) {
            return Err(InferenceError::new(
                ErrorCode::InvalidConfig,
                "This screen text is outside the vision model's limits.",
            ));
        }
        let (counts, load_ms) = self.on_helper(check, |worker, running, replied, check| {
            worker.counting(running, lines, replied, check)
        })?;
        Ok(LineTokens { counts, load_ms })
    }

    fn observe(
        &mut self,
        request: &VisionRequest<'_>,
        check: &mut dyn FnMut() -> Result<()>,
        on_text: &mut dyn FnMut(&str) -> Result<()>,
    ) -> Result<VisionReport> {
        if !usable(request) {
            return Err(InferenceError::new(
                ErrorCode::InvalidConfig,
                "This screen question is outside the vision model's limits.",
            ));
        }
        let (report, load_ms) = self.on_helper(check, |worker, running, replied, check| {
            worker.job(running, request, replied, check, on_text)
        })?;
        Ok(VisionReport { load_ms, ..report })
    }
}

/// Whether the helper ended of its own accord, successfully.
fn retired(running: &mut Running) -> bool {
    let deadline = Instant::now() + CANCEL_GRACE;
    loop {
        match running.child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < deadline => thread::sleep(POLL),
            _ => return false,
        }
    }
}
