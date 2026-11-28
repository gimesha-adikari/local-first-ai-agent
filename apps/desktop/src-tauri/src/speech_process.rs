//! One cancellable local speech subprocess. Only PCM and a bounded text
//! response cross the private socket. The verified model is an open file.

use std::{
    io::{self, Read, Write},
    net::Shutdown,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use agent_core::{
    audio::{MAX_TRANSCRIPT_BYTES, SpeechAudio, SpeechRecognizer, SpeechText},
    inference::{Cancellation, ErrorCode, InferenceError, Result},
};
use zeroize::{Zeroize, Zeroizing};

pub(crate) struct WhisperProcess<'a>(pub(crate) &'a std::fs::File);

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

fn failed() -> InferenceError {
    InferenceError::new(
        ErrorCode::GenerationFailed,
        "Local speech recognition could not finish.",
    )
}

pub(crate) struct Worker(pub(crate) Child);

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl SpeechRecognizer for WhisperProcess<'_> {
    fn recognize(
        &self,
        audio: &SpeechAudio,
        language: Option<&str>,
        cancel: &Cancellation,
    ) -> Result<SpeechText> {
        const MAX_REPLY: usize = MAX_TRANSCRIPT_BYTES * 6 + 128;
        let mut command = Command::new(executable()?);
        let (mut socket, remote) = UnixStream::pair().map_err(|_| failed())?;
        socket.set_nonblocking(true).map_err(|_| failed())?;
        let stdin: OwnedFd = remote.try_clone().map_err(|_| failed())?.into();
        let stdout: OwnedFd = remote.into();
        command
            .arg(language.unwrap_or("auto"))
            .stdin(Stdio::from(stdin))
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::null());
        let fd = self.0.as_raw_fd();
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
        let mut child = Worker(command.spawn().map_err(|_| unavailable())?);
        drop(command); // Close the parent's copies of the worker's socket.
        let deadline = Instant::now() + Duration::from_secs(45);
        let mut pcm = Zeroizing::new(Vec::with_capacity(audio.samples.len() * 2));
        for sample in audio.samples.iter() {
            pcm.extend_from_slice(&sample.to_le_bytes());
        }
        let mut offset = 0;
        let mut wrote_eof = false;
        let mut reply = Zeroizing::new(Vec::with_capacity(MAX_REPLY));
        let mut buffer = Zeroizing::new([0u8; 4096]);
        let mut received_eof = false;
        loop {
            if cancel.is_cancelled() {
                return Err(InferenceError::new(
                    ErrorCode::Cancelled,
                    "Dictation was cancelled.",
                ));
            }
            if Instant::now() >= deadline {
                return Err(InferenceError::new(
                    ErrorCode::TimedOut,
                    "Local speech recognition took too long.",
                ));
            }
            if !wrote_eof {
                if offset < pcm.len() {
                    match socket.write(&pcm[offset..]) {
                        Ok(count) => offset += count,
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                            ) => {}
                        Err(_) => return Err(failed()),
                    }
                }
                if offset == pcm.len() {
                    socket.shutdown(Shutdown::Write).map_err(|_| failed())?;
                    pcm.zeroize();
                    wrote_eof = true;
                }
            }
            if !received_eof {
                match socket.read(&mut buffer[..]) {
                    Ok(0) => received_eof = true,
                    Ok(count) if reply.len() + count <= MAX_REPLY => {
                        reply.extend_from_slice(&buffer[..count])
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) => {}
                    _ => return Err(failed()),
                }
            }
            if let Some(status) = child.0.try_wait().map_err(|_| failed())? {
                if !status.success() {
                    return Err(failed());
                }
                if received_eof {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let response: SpeechText = serde_json::from_slice(&reply).map_err(|_| failed())?;
        if response.text.len() > MAX_TRANSCRIPT_BYTES
            || !(2..=3).contains(&response.language.len())
            || !response.language.bytes().all(|b| b.is_ascii_lowercase())
        {
            return Err(failed());
        }
        Ok(response)
    }
}
