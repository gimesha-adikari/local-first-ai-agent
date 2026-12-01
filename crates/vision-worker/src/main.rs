//! A local vision model in its own address space, spoken to over the private
//! socket its host passed as standard input and output. It exits when idle.

#[cfg(target_os = "linux")]
mod model;

#[cfg(target_os = "linux")]
fn main() {
    use std::{
        fs::File,
        os::fd::{FromRawFd, OwnedFd},
    };

    // Native libraries may print. Keep the socket on its own descriptor and
    // send anything else written to standard output where errors go.
    // SAFETY: duplicating and replacing standard descriptors before any other
    // thread exists.
    let replies = unsafe {
        let replies = libc::fcntl(1, libc::F_DUPFD_CLOEXEC, 3);
        if replies == -1 || libc::dup2(2, 1) == -1 {
            std::process::exit(1);
        }
        File::from(OwnedFd::from_raw_fd(replies))
    };
    let served = agent_vision_worker::serve::serve(
        model::LlamaLoader::default(),
        std::io::stdin(),
        replies,
        agent_vision_worker::serve::Waits {
            idle: agent_vision_worker::IDLE_UNLOAD,
            suffix: agent_vision_worker::SUFFIX_WAIT,
        },
    );
    if served.is_err() {
        std::process::exit(1);
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    std::process::exit(1);
}
