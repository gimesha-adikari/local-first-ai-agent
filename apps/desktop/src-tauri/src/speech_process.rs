//! One cancellable local speech subprocess. Only PCM and a bounded text
//! response cross the private socket. The verified model is an open file. The
//! process always runs in the [`agent_core::helper_sandbox`]: no network, no
//! files but its own binary and the system libraries, nothing writable but a
//! small memory-backed `/tmp`. Where that cannot be made, it is not started.

use std::{
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    path::PathBuf,
    process::{Child, Stdio},
    time::{Duration, Instant},
};

use agent_core::{
    audio::{
        MAX_SPEECH_REPLY, MAX_SPEECH_SAMPLES, MAX_TRANSCRIPT_BYTES, SPEECH_PREVIEW_FLAG,
        SpeechAudio, SpeechRecognizer, SpeechText, WindowSpeech,
    },
    helper_sandbox,
    inference::{Cancellation, ErrorCode, InferenceError, Result},
};
use zeroize::Zeroizing;

pub(crate) enum WhisperProcess<'a> {
    Dictation(&'a std::fs::File),
    LiveTurn(&'a std::fs::File),
}

pub(crate) fn executable() -> Result<PathBuf> {
    let mut path = std::env::current_exe().map_err(|_| unavailable())?;
    path.pop();
    #[cfg(test)]
    if path.ends_with("deps") || path.ends_with("out") {
        while path
            .file_name()
            .is_some_and(|name| name != "release" && name != "debug")
        {
            if !path.pop() {
                break;
            }
        }
    }
    path.push("agent-speech-worker");
    path.is_file().then_some(path).ok_or_else(unavailable)
}

fn unavailable() -> InferenceError {
    InferenceError::new(
        ErrorCode::UnsupportedCapability,
        "The local speech runtime is missing from this build.",
    )
}

/// What a sandbox that cannot be made means to the caller.
pub(crate) fn refused(error: helper_sandbox::Error) -> InferenceError {
    match error {
        helper_sandbox::Error::Path => unavailable(),
        helper_sandbox::Error::Sandbox(_) => {
            InferenceError::new(ErrorCode::UnsupportedCapability, error.to_string())
        }
    }
}

fn failed() -> InferenceError {
    InferenceError::new(
        ErrorCode::GenerationFailed,
        "Local speech recognition could not finish.",
    )
}

pub(crate) struct Worker(pub(crate) Child);

impl Drop for Worker {
    fn drop(&mut self) {
        // Returns once the helper behind the sandbox has gone too.
        agent_core::helper_sandbox::end(&mut self.0);
    }
}

impl SpeechRecognizer for WhisperProcess<'_> {
    fn recognize(
        &self,
        audio: &SpeechAudio,
        language: Option<&str>,
        cancel: &Cancellation,
    ) -> Result<SpeechText> {
        let mut session = match self {
            Self::Dictation(file) => WhisperSession::open(file, language, "dictation")?,
            Self::LiveTurn(file) => WhisperSession::open_live(file, language, cancel)?,
        };
        let reply = session.recognize(audio, cancel, false)?;
        let text = reply
            .segments
            .into_iter()
            .map(|part| part.text)
            .collect::<Vec<_>>()
            .join(" ");
        Ok(SpeechText {
            text,
            language: reply.language,
        })
    }
}

/// One isolated process retains its verified model and Whisper state across
/// bounded windows. Dropping it kills and reaps any current recognition.
pub(crate) struct WhisperSession {
    socket: UnixStream,
    _child: Worker,
}

impl WhisperSession {
    pub(crate) fn open_live(
        model: &std::fs::File,
        language: Option<&str>,
        cancel: &Cancellation,
    ) -> Result<Self> {
        let session = Self::open(model, language, "progressive")?;
        let mut ready = [0];
        Self::transfer(
            &mut ready,
            cancel,
            Instant::now() + Duration::from_secs(10),
            |remaining| (&session.socket).read(remaining),
        )?;
        (ready == *b"R").then_some(session).ok_or_else(failed)
    }

    fn open(model: &std::fs::File, language: Option<&str>, mode: &str) -> Result<Self> {
        let arguments = [
            std::ffi::OsString::from(language.unwrap_or("auto")),
            std::ffi::OsString::from(mode),
        ];
        let mut command =
            helper_sandbox::command(&executable()?, &[], &arguments).map_err(refused)?;
        let (socket, remote) = UnixStream::pair().map_err(|_| failed())?;
        socket.set_nonblocking(true).map_err(|_| failed())?;
        let stdin: OwnedFd = remote.try_clone().map_err(|_| failed())?.into();
        let stdout: OwnedFd = remote.into();
        command
            .stdin(Stdio::from(stdin))
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::null());
        let fd = model.as_raw_fd();
        let parent = std::process::id();
        // SAFETY: only async-signal-safe syscalls run between fork and exec.
        // File stays open in the parent through spawn. The child gets a fixed
        // read-only descriptor, with no model path taken from IPC.
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) == -1
                    || libc::getppid() as u32 != parent
                {
                    return Err(io::Error::other("speech worker parent exited"));
                }
                let result = if fd == 3 {
                    libc::fcntl(fd, libc::F_SETFD, 0)
                } else {
                    libc::dup2(fd, 3)
                };
                if result == -1 {
                    return Err(io::Error::last_os_error());
                }
                // Prevent OS core dumps from persisting transient audio.
                let limit = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                if libc::setrlimit(libc::RLIMIT_CORE, &limit) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = Worker(command.spawn().map_err(|_| unavailable())?);
        drop(command); // Close the parent's copies of the worker's socket.
        Ok(Self {
            socket,
            _child: child,
        })
    }

    pub(crate) fn recognize(
        &mut self,
        audio: &SpeechAudio,
        cancel: &Cancellation,
        provisional: bool,
    ) -> Result<WindowSpeech> {
        if audio.samples.is_empty() || audio.samples.len() > MAX_SPEECH_SAMPLES {
            return Err(failed());
        }
        let mut request = Zeroizing::new(Vec::with_capacity(4 + audio.samples.len() * 2));
        let mut size = (audio.samples.len() * 2) as u32;
        if provisional {
            size |= SPEECH_PREVIEW_FLAG;
        }
        request.extend_from_slice(&size.to_le_bytes());
        for sample in audio.samples.iter() {
            request.extend_from_slice(&sample.to_le_bytes());
        }
        let deadline = Instant::now() + Duration::from_secs(45);
        Self::transfer(&mut request, cancel, deadline, |remaining| {
            self.socket.write(remaining)
        })?;
        drop(request);
        let mut header = [0; 4];
        Self::transfer(&mut header, cancel, deadline, |remaining| {
            self.socket.read(remaining)
        })?;
        let size = u32::from_le_bytes(header) as usize;
        if size == 0 || size > MAX_SPEECH_REPLY {
            return Err(failed());
        }
        let mut reply = Zeroizing::new(vec![0; size]);
        Self::transfer(&mut reply[..], cancel, deadline, |remaining| {
            self.socket.read(remaining)
        })?;
        let response: WindowSpeech = serde_json::from_slice(&reply).map_err(|_| failed())?;
        let text_bytes: usize = response
            .segments
            .iter()
            .map(|part| part.text.len() + 1)
            .sum();
        if text_bytes.saturating_sub(1) > MAX_TRANSCRIPT_BYTES
            || response.segments.len() > 64
            || !(2..=3).contains(&response.language.len())
            || !response.language.bytes().all(|b| b.is_ascii_lowercase())
        {
            return Err(failed());
        }
        Ok(response)
    }

    fn transfer(
        buffer: &mut [u8],
        cancel: &Cancellation,
        deadline: Instant,
        mut operation: impl FnMut(&mut [u8]) -> io::Result<usize>,
    ) -> Result<()> {
        let mut offset = 0;
        while offset < buffer.len() {
            if cancel.is_cancelled() {
                return Err(InferenceError::new(
                    ErrorCode::Cancelled,
                    "Speech recognition was cancelled.",
                ));
            }
            if Instant::now() >= deadline {
                return Err(InferenceError::new(
                    ErrorCode::TimedOut,
                    "Local speech recognition took too long.",
                ));
            }
            match operation(&mut buffer[offset..]) {
                Ok(0) => return Err(failed()),
                Ok(count) => offset += count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => return Err(failed()),
            }
        }
        Ok(())
    }
}
