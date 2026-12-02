//! The host's side: spawn one helper with a private socket pair, hand it the
//! already opened model files, and supervise each job through its two phases.
//! A crash, a hang or an unanswered cancellation ends the process and returns
//! a typed error. A job that ends between the phases leaves the helper ready
//! for the next one.
//!
//! The helper always runs in the [`helper_sandbox`]: no network at all, no
//! file but the helper itself and the system libraries, nothing writable but a
//! small memory-backed `/tmp`, no new privileges. There is no unsandboxed
//! start: where the sandbox cannot be made, `start` refuses with a message.
//! Beyond that: no inherited environment, stderr discarded, no core dumps, and
//! the helper is killed if the spawning thread or the host process ends.

use std::{
    ffi::OsString,
    fs::File,
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    path::PathBuf,
    process::{Child, Stdio},
    thread,
    time::{Duration, Instant},
};

use agent_core::{
    helper_sandbox,
    inference::{ErrorCode, InferenceError, Result},
    vision::{
        Compose, MAX_VISION_ANSWER_BYTES, MAX_VISION_ANSWER_TOKENS, MAX_VISION_COUNT_LINES,
        MAX_VISION_LONGEST_SIDE, MIN_VISION_LONGEST_SIDE, VisionReport, VisionRequest,
        VisionRuntime, WatchedVision, count_usable, prompt_usable,
        wire::{self, Decoder, Failure, Reply, Request},
    },
};
use zeroize::Zeroizing;

use crate::THREADS;

/// Longest wait for the model to load.
pub const LOAD_TIMEOUT: Duration = Duration::from_secs(60);
/// Longest wait for one job, both phases, once the model is loaded.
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
        let mut command =
            helper_sandbox::command(&self.program, &[], &self.arguments).map_err(|error| {
                match error {
                    helper_sandbox::Error::Path => Stop::Missing,
                    helper_sandbox::Error::Sandbox(reason) => Stop::Sandbox(reason),
                }
            })?;
        command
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

    /// One job on a loaded helper: the picture, then the text `compose`
    /// writes. `replied` records whether the helper said anything about it.
    fn job(
        &mut self,
        running: &mut Running,
        request: &VisionRequest<'_>,
        replied: &mut bool,
        compose: &mut Compose<'_>,
        check: &mut dyn FnMut() -> Result<()>,
        on_text: &mut dyn FnMut(&str) -> Result<()>,
    ) -> std::result::Result<VisionReport, Stop> {
        self.jobs += 1;
        let job = Open {
            number: self.jobs,
            deadline: Instant::now() + self.limits.job,
            grace: self.limits.cancel_grace,
        };
        let frame = request.frame;
        let observe = Request::Observe {
            job: job.number,
            width: frame.width(),
            height: frame.height(),
            stride: frame.stride(),
            format: frame.format(),
            max_tokens: request.max_tokens,
            longest_side: request.longest_side,
        };
        // A frame cut off part way cannot be cancelled, only killed.
        running.send(&observe, frame.pixels(), job.deadline, check)?;
        match job.next(running, replied, check)? {
            (Reply::Prepared { job: taken }, _) if taken == job.number => {}
            _ => return Err(Stop::Broken),
        }
        // What ended the job while its lines were counted.
        let mut lost = None;
        let composed = compose(&mut |lines: &str| {
            if let Some(stop) = &lost {
                return Err(Stop::reason(stop));
            }
            if !count_usable(lines) {
                return Err(outside("This screen text is"));
            }
            job.count(running, lines, replied, check).map_err(|stop| {
                let reason = stop.reason();
                lost = Some(stop);
                reason
            })
        });
        let prompt = match (composed, lost) {
            // The helper had given the job up; the caller's reason stands.
            (Err(error), Some(Stop::Abandoned)) => return Err(Stop::Cancelled(error)),
            (_, Some(stop)) => return Err(stop),
            (Err(error), None) => return Err(job.cancel(running, error)),
            (Ok(prompt), None) => prompt,
        };
        if !prompt_usable(&prompt) {
            return Err(job.cancel(running, outside("This screen question is")));
        }
        if let Err(error) = check() {
            return Err(job.cancel(running, error));
        }
        let ask = Request::Ask {
            job: job.number,
            prompt: prompt.as_str().to_owned(),
        };
        running.send(&ask, &[], job.deadline, check)?;
        drop((ask, prompt));
        loop {
            let (reply, body) = job.next(running, replied, check)?;
            match reply {
                Reply::Text { job: answered } if answered == job.number => {
                    let text = std::str::from_utf8(&body).map_err(|_| Stop::Broken)?;
                    if let Err(error) = on_text(text) {
                        return Err(job.cancel(running, error));
                    }
                }
                Reply::Done {
                    job: answered,
                    report,
                } if answered == job.number => return Ok(report),
                _ => return Err(Stop::Broken),
            }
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
                None => self.start(check).map_err(|stop| stop.reason())?,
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
                Err(stop @ (Stop::Cancelled(_) | Stop::Abandoned)) => {
                    self.running = Some(running);
                    return Err(stop.reason());
                }
                // A kept helper can reach its idle limit as a job is sent.
                // It exits cleanly without a word; ask a new one once.
                Err(Stop::Broken) if reused && !replied && retired(&mut running) => {}
                Err(stop) => return Err(stop.reason()),
            }
        }
    }
}

/// The job the helper is working on.
#[derive(Clone, Copy)]
struct Open {
    number: u64,
    deadline: Instant,
    /// How long the helper may take to confirm a cancellation.
    grace: Duration,
}

impl Open {
    /// The helper's next word about this job. A caller that stops waiting
    /// cancels it.
    fn next(
        &self,
        running: &mut Running,
        replied: &mut bool,
        check: &mut dyn FnMut() -> Result<()>,
    ) -> std::result::Result<(Reply, Zeroizing<Vec<u8>>), Stop> {
        let (reply, body) = match running.receive(self.deadline, check) {
            Ok(received) => received,
            Err(Stop::Caller(error)) => return Err(self.cancel(running, error)),
            Err(stop) => return Err(stop),
        };
        *replied = true;
        match reply {
            Reply::Failed {
                failure: Failure::Abandoned,
            } => Err(Stop::Abandoned),
            Reply::Failed { failure } => Err(Stop::Failed(failure)),
            reply => Ok((reply, body)),
        }
    }

    /// Token counts for each of `lines`, between the job's phases.
    fn count(
        &self,
        running: &mut Running,
        lines: &str,
        replied: &mut bool,
        check: &mut dyn FnMut() -> Result<()>,
    ) -> std::result::Result<Vec<u32>, Stop> {
        if let Err(error) = check() {
            return Err(self.cancel(running, error));
        }
        let count = Request::Count { job: self.number };
        running.send(&count, lines.as_bytes(), self.deadline, check)?;
        match self.next(running, replied, check)? {
            (Reply::Counted { job }, body)
                if job == self.number && body.len() == lines.split_inclusive('\n').count() * 4 =>
            {
                Ok(body
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|&count| u32::from_le_bytes(count))
                    .collect())
            }
            _ => Err(Stop::Broken),
        }
    }

    /// Ask the helper to stop. It is kept only if it confirms in time that the
    /// job is over.
    fn cancel(&self, running: &mut Running, error: InferenceError) -> Stop {
        let deadline = Instant::now() + self.grace;
        let mut go_on = || Ok(());
        let cancel = Request::Cancel { job: self.number };
        if running.send(&cancel, &[], deadline, &mut go_on).is_ok() {
            while let Ok((reply, _)) = running.receive(deadline, &mut go_on) {
                if matches!(reply, Reply::Done { .. } | Reply::Failed { .. }) {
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
    /// The helper stopped waiting for the text after the picture.
    Abandoned,
    Missing,
    /// The sandbox every helper runs in cannot be made here.
    Sandbox(&'static str),
    TimedOut,
    Broken,
    Failed(Failure),
}

impl Stop {
    fn reason(&self) -> InferenceError {
        let (code, message) = match self {
            Self::Caller(error) | Self::Cancelled(error) => return error.clone(),
            Self::Abandoned => (
                ErrorCode::TimedOut,
                "The screen's text took too long to reach the vision model.",
            ),
            Self::Missing => (
                ErrorCode::UnsupportedCapability,
                "The local vision runtime is missing from this build.",
            ),
            Self::Sandbox(reason) => {
                return InferenceError::new(
                    ErrorCode::UnsupportedCapability,
                    helper_sandbox::Error::Sandbox(reason).to_string(),
                );
            }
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

/// A live helper. Dropping it ends the helper and collects the process.
struct Running {
    socket: UnixStream,
    child: Child,
    replies: Decoder,
}

impl Drop for Running {
    fn drop(&mut self) {
        // Returns once the helper behind the sandbox has gone too.
        helper_sandbox::end(&mut self.child);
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
    (1..=MAX_VISION_ANSWER_TOKENS).contains(&request.max_tokens)
        && (MIN_VISION_LONGEST_SIDE..=MAX_VISION_LONGEST_SIDE).contains(&request.longest_side)
}

fn outside(what: &str) -> InferenceError {
    InferenceError::new(
        ErrorCode::InvalidConfig,
        format!("{what} outside the vision model's limits."),
    )
}

impl VisionRuntime for VisionWorker {
    fn model_id(&self) -> &str {
        &self.files.id
    }

    fn observe(
        &mut self,
        request: &VisionRequest<'_>,
        compose: &mut Compose<'_>,
        check: &mut dyn FnMut() -> Result<()>,
        on_text: &mut dyn FnMut(&str) -> Result<()>,
    ) -> Result<VisionReport> {
        if !usable(request) {
            return Err(outside("This screen question is"));
        }
        // A job is retried only before the helper says anything, which is
        // before `compose` is called.
        let (report, load_ms) = self.on_helper(check, |worker, running, replied, check| {
            worker.job(running, request, replied, compose, check, on_text)
        })?;
        Ok(VisionReport { load_ms, ..report })
    }
}

impl WatchedVision for VisionWorker {
    fn load(&mut self, check: &mut dyn FnMut() -> Result<()>) -> Result<()> {
        check()?;
        if self
            .running
            .as_mut()
            .is_some_and(|running| !running.exited())
        {
            return Ok(());
        }
        self.running = None;
        self.running = Some(self.start(check).map_err(|stop| stop.reason())?);
        Ok(())
    }

    /// A cancellation of job zero, which no job has: the helper answers
    /// nothing, and its idle wait begins again.
    fn keep_loaded(&mut self) -> bool {
        let deadline = Instant::now() + self.limits.cancel_grace;
        let kept = self.running.as_mut().is_some_and(|running| {
            !running.exited()
                && running
                    .send(&Request::Cancel { job: 0 }, &[], deadline, &mut || Ok(()))
                    .is_ok()
        });
        if !kept {
            self.running = None;
        }
        kept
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
