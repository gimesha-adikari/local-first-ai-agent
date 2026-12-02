//! The sandbox every model helper runs in: the screen vision helper, the
//! Whisper worker and the Kokoro worker.
//!
//! The helper is started through bubblewrap with new user, pid, ipc, uts and
//! cgroup namespaces and a new network namespace that no one configures, so it
//! has no network, not even loopback. Its filesystem is an in-memory root that
//! is read-only after setup. It holds the system libraries, the helper itself
//! and, for a helper that ships libraries of its own, that directory, all
//! read-only, plus `/proc`, a minimal `/dev` and one small tmpfs at `/tmp`.
//! It sees no home directory, no models by path (the model files are open
//! descriptors it inherits), no other process and no environment. It has no
//! capabilities and cannot gain any, and it dies with its parent.
//!
//! There is no unsandboxed path. When bubblewrap or unprivileged user
//! namespaces are missing, [`command`] returns [`Error::Sandbox`] and the
//! feature that wanted the helper does not start.
//!
//! This is std-only on purpose, so a helper's host crate can use it without
//! pulling in anything else. It builds a [`Command`]; the caller keeps its own
//! `pre_exec` (parent-death signal, descriptors, core limit), which applies to
//! bubblewrap and, through `--die-with-parent`, to the helper behind it.

use std::{
    ffi::OsString,
    fmt,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
};

/// The only bubblewrap that is run. It is never found through `PATH`.
pub const BWRAP: &str = "/usr/bin/bwrap";
/// Size of the one writable area, in bytes.
pub const TMPFS_BYTES: u32 = 16 * 1024 * 1024;

/// Why a sandboxed helper could not be prepared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// A path was not absolute, could not be resolved, or was not a file or
    /// directory. The helper was not started.
    Path,
    /// The sandbox cannot be created here. The helper was not started.
    Sandbox(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Path => formatter.write_str("the helper's location is not usable"),
            Self::Sandbox(reason) => write!(
                formatter,
                "The model helper needs a sandbox and none is available ({reason}). \
                 Install bubblewrap and allow unprivileged user namespaces."
            ),
        }
    }
}

impl std::error::Error for Error {}

/// The part of the argument list that does not depend on the helper.
fn isolation() -> Vec<OsString> {
    let mut arguments: Vec<OsString> = [
        "--unshare-user",
        "--unshare-ipc",
        "--unshare-pid",
        "--unshare-uts",
        "--unshare-cgroup",
        // No network namespace access at all, not even loopback.
        "--unshare-net",
        "--disable-userns",
        "--die-with-parent",
        "--new-session",
        "--cap-drop",
        "ALL",
        "--clearenv",
        "--hostname",
        "sandbox",
        "--ro-bind",
        "/usr/lib",
        "/usr/lib",
        "--ro-bind-try",
        "/usr/lib64",
        "/usr/lib64",
        "--symlink",
        "usr/lib",
        "/lib",
        "--symlink",
        "usr/lib64",
        "/lib64",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--size",
    ]
    .map(OsString::from)
    .into();
    arguments.push(TMPFS_BYTES.to_string().into());
    arguments.extend(["--tmpfs", "/tmp"].map(OsString::from));
    arguments
}

/// Take an absolute path to a file or directory as bubblewrap should see it:
/// symbolic links resolved, so the same path exists inside.
fn resolve(path: &Path) -> Result<PathBuf, Error> {
    if !path.is_absolute() || path.as_os_str().as_bytes().contains(&0) {
        return Err(Error::Path);
    }
    let path = path.canonicalize().map_err(|_| Error::Path)?;
    (path.is_file() || path.is_dir())
        .then_some(path)
        .ok_or(Error::Path)
}

/// The complete argument list for bubblewrap, without the program itself.
///
/// `read_only` names directories the helper needs besides the system
/// libraries, such as the one holding the Kokoro runtime's own libraries.
/// `arguments` are the helper's, after `--`; bubblewrap never reads them as
/// its own. Paths are only ever the operands of `--ro-bind`, so no string of
/// a user or a model file can become a bubblewrap option.
pub fn arguments(
    program: &Path,
    read_only: &[&Path],
    helper_arguments: &[OsString],
) -> Result<Vec<OsString>, Error> {
    let program = resolve(program)?;
    if !program.is_file() {
        return Err(Error::Path);
    }
    let mut binds: Vec<PathBuf> = Vec::new();
    for path in read_only {
        let path = resolve(path)?;
        if !binds.contains(&path) {
            binds.push(path);
        }
    }
    if !binds.iter().any(|bound| program.starts_with(bound)) {
        binds.push(program.clone());
    }
    let mut all = isolation();
    for path in &binds {
        all.extend([
            OsString::from("--ro-bind"),
            path.clone().into(),
            path.clone().into(),
        ]);
    }
    // Nothing else is writable once the mounts are in place.
    // `/dev` is a tmpfs of its own, with no size limit unless it is read-only.
    all.extend(
        [
            "--remount-ro",
            "/dev",
            "--remount-ro",
            "/",
            "--chdir",
            "/",
            "--",
        ]
        .map(OsString::from),
    );
    all.push(program.into());
    all.extend(helper_arguments.iter().cloned());
    Ok(all)
}

static WORKS: AtomicBool = AtomicBool::new(false);

/// Run the sandbox once around a program that does nothing, to find out
/// whether bubblewrap and user namespaces are available. A success is
/// remembered for the process; a failure is looked at again next time.
pub fn check() -> Result<(), Error> {
    check_with(Path::new(BWRAP), Path::new("/usr/bin/true"))
}

fn check_with(bwrap: &Path, nothing: &Path) -> Result<(), Error> {
    if WORKS.load(Ordering::Relaxed) && bwrap == Path::new(BWRAP) {
        return Ok(());
    }
    if !bwrap.is_file() {
        return Err(Error::Sandbox("bubblewrap is not installed"));
    }
    let arguments = arguments(nothing, &[], &[])
        .map_err(|_| Error::Sandbox("a program for the sandbox self-test is missing"))?;
    let status = Command::new(bwrap)
        .args(&arguments)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|_| Error::Sandbox("bubblewrap could not be run"))?;
    if !status.success() {
        return Err(Error::Sandbox("bubblewrap could not create the namespaces"));
    }
    if bwrap == Path::new(BWRAP) {
        WORKS.store(true, Ordering::Relaxed);
    }
    Ok(())
}

/// A command that runs `program` in the sandbox, with `arguments` as the
/// helper's own. The caller sets standard input, output and error, the
/// `pre_exec` hook and anything else, and spawns it. Standard input and
/// output are the helper's only channel.
pub fn command(
    program: &Path,
    read_only: &[&Path],
    helper_arguments: &[OsString],
) -> Result<Command, Error> {
    check()?;
    let mut command = Command::new(BWRAP);
    command
        .args(arguments(program, read_only, helper_arguments)?)
        .env_clear();
    Ok(command)
}

/// The start time of a process, which tells it from a later one that got its
/// number, or `None` if it is not there.
fn started(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Fields after the command name, which may hold spaces and brackets.
    stat.rsplit_once(") ")?.1.split(' ').nth(19)?.parse().ok()
}

/// The children of `pid`, from the kernel's per-task lists. `None` where the
/// kernel does not offer them.
fn children(pid: u32) -> Option<Vec<u32>> {
    let mut found = Vec::new();
    for task in std::fs::read_dir(format!("/proc/{pid}/task"))
        .ok()?
        .flatten()
    {
        let list = std::fs::read_to_string(task.path().join("children")).ok()?;
        found.extend(
            list.split_whitespace()
                .filter_map(|pid| pid.parse::<u32>().ok()),
        );
    }
    Some(found)
}

/// Every process below `root`, with its start time, from the whole process
/// table. Slower than [`children`], which is tried first.
fn scan_below(root: u32) -> Vec<(u32, u64)> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut table: Vec<(u32, u32)> = Vec::new();
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let parent = stat
            .rsplit_once(") ")
            .and_then(|(_, tail)| tail.split(' ').nth(1)?.parse().ok());
        if let Some(parent) = parent {
            table.push((pid, parent));
        }
    }
    let mut found = vec![root];
    let mut next = 0;
    while next < found.len() {
        let parent = found[next];
        for &(pid, of) in &table {
            if of == parent && !found.contains(&pid) {
                found.push(pid);
            }
        }
        next += 1;
    }
    found
        .into_iter()
        .skip(1)
        .filter_map(|pid| Some((pid, started(pid)?)))
        .collect()
}

/// Every process below `root`, with its start time.
fn below(root: u32) -> Vec<(u32, u64)> {
    let mut found: Vec<u32> = vec![root];
    let mut next = 0;
    while next < found.len() {
        let Some(children) = children(found[next]) else {
            return scan_below(root);
        };
        for pid in children {
            if !found.contains(&pid) {
                found.push(pid);
            }
        }
        next += 1;
    }
    found
        .into_iter()
        .skip(1)
        .filter_map(|pid| Some((pid, started(pid)?)))
        .collect()
}

fn present(pid: u32, started: u64) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            let tail = stat.rsplit_once(") ")?.1.to_owned();
            let fields: Vec<&str> = tail.split(' ').collect();
            // A zombie has already released its memory.
            (fields.first() != Some(&"Z") && fields.get(19)?.parse::<u64>().ok()? == started)
                .then_some(())
        })
        .is_some()
}

/// How long [`end`] waits for the helper itself to go.
const GONE: std::time::Duration = std::time::Duration::from_secs(3);

/// End a sandboxed helper and return only once it is gone. Killing
/// bubblewrap is enough to end the helper, but the kernel then tears the
/// helper down in the background: the supervised process is collected at once
/// while a loaded model's memory is still being released. A caller that
/// ends a helper to free its memory, or to prove it ended, needs the helper
/// itself, which is found before bubblewrap is killed.
pub fn end(child: &mut std::process::Child) {
    let behind = below(child.id());
    let _ = child.kill();
    let _ = child.wait();
    let began = std::time::Instant::now();
    while began.elapsed() < GONE && behind.iter().any(|&(pid, started)| present(pid, started)) {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// The same as [`command`] with a bubblewrap at another place, for tests of
/// the refusal. Never reached from the product.
#[cfg(test)]
fn command_using(bwrap: &Path, program: &Path) -> Result<Command, Error> {
    check_with(bwrap, Path::new("/usr/bin/true"))?;
    let mut command = Command::new(bwrap);
    command.args(arguments(program, &[], &[])?);
    Ok(command)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn text(arguments: &[OsString]) -> Vec<String> {
        arguments
            .iter()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect()
    }

    fn exe() -> PathBuf {
        std::env::current_exe().expect("exe")
    }

    #[test]
    fn every_namespace_but_none_of_the_network_is_shared() {
        let arguments = text(&arguments(&exe(), &[], &[]).expect("arguments"));
        for flag in [
            "--unshare-user",
            "--unshare-ipc",
            "--unshare-pid",
            "--unshare-uts",
            "--unshare-cgroup",
            "--unshare-net",
            "--disable-userns",
            "--die-with-parent",
            "--new-session",
            "--clearenv",
            "--remount-ro",
        ] {
            assert!(arguments.iter().any(|argument| argument == flag), "{flag}");
        }
        // Nothing gives namespaces back, and the `-try` forms, which carry on
        // without the isolation, are not used for namespaces.
        for forbidden in [
            "--share-net",
            "--unshare-cgroup-try",
            "--unshare-all",
            "--bind",
        ] {
            assert!(
                arguments.iter().all(|argument| argument != forbidden),
                "{forbidden}"
            );
        }
    }

    #[test]
    fn the_only_writable_area_is_one_small_tmpfs() {
        let arguments = text(&arguments(&exe(), &[], &[]).expect("arguments"));
        let tmpfs: Vec<_> = arguments
            .iter()
            .enumerate()
            .filter(|(_, argument)| *argument == "--tmpfs")
            .collect();
        assert_eq!(tmpfs.len(), 1);
        let at = tmpfs[0].0;
        assert_eq!(arguments[at + 1], "/tmp");
        assert_eq!(arguments[at - 2], "--size");
        assert_eq!(arguments[at - 1], TMPFS_BYTES.to_string());
        const { assert!(TMPFS_BYTES <= 32 * 1024 * 1024) };
        // The root becomes read-only after every mount is made.
        let remount = arguments
            .iter()
            .position(|a| a == "--remount-ro")
            .expect("remount");
        let last_mount = arguments
            .iter()
            .rposition(|a| {
                ["--ro-bind", "--ro-bind-try", "--tmpfs", "--proc", "--dev"].contains(&a.as_str())
            })
            .expect("mount");
        assert!(remount > last_mount);
    }

    #[test]
    fn the_helper_and_its_directory_are_the_only_binds_besides_system_libraries() {
        let directory = std::env::temp_dir().join(format!("sandbox-binds-{}", std::process::id()));
        fs::create_dir_all(&directory).expect("dir");
        let program = directory.join("worker");
        fs::write(&program, b"x").expect("file");
        let other = directory.join("libs");
        fs::create_dir_all(&other).expect("dir");
        let arguments = text(
            &arguments(
                &program,
                &[other.as_path()],
                &["--one".into(), "two".into()],
            )
            .expect("arguments"),
        );
        let canonical = |path: &Path| {
            path.canonicalize()
                .expect("canonical")
                .display()
                .to_string()
        };
        let binds: Vec<(&str, &str)> = arguments
            .windows(3)
            .filter(|window| window[0].starts_with("--ro-bind"))
            .map(|window| (window[1].as_str(), window[2].as_str()))
            .collect();
        let (program, other) = (canonical(&program), canonical(&other));
        assert!(
            binds
                .iter()
                .all(|(source, destination)| source == destination)
        );
        let sources: Vec<&str> = binds.iter().map(|bind| bind.0).collect();
        assert_eq!(
            sources,
            ["/usr/lib", "/usr/lib64", other.as_str(), program.as_str()]
        );
        // The helper's own arguments follow `--` and nothing follows them.
        let split = arguments.iter().position(|a| a == "--").expect("separator");
        assert_eq!(&arguments[split + 1..], [program.as_str(), "--one", "two"]);
        fs::remove_dir_all(directory).expect("clean");
    }

    #[test]
    fn a_program_inside_a_bound_directory_is_not_bound_twice() {
        let directory = std::env::temp_dir().join(format!("sandbox-inside-{}", std::process::id()));
        fs::create_dir_all(&directory).expect("dir");
        let program = directory.join("worker");
        fs::write(&program, b"x").expect("file");
        let arguments = text(&arguments(&program, &[directory.as_path()], &[]).expect("arguments"));
        let user_binds = arguments
            .iter()
            .filter(|argument| argument.starts_with(&*directory.display().to_string()))
            .count();
        // The directory's source and destination, and the program to run.
        assert_eq!(user_binds, 3);
        fs::remove_dir_all(directory).expect("clean");
    }

    #[test]
    fn nothing_a_user_chooses_can_become_a_bubblewrap_option() {
        let directory = std::env::temp_dir().join(format!("sandbox-inject-{}", std::process::id()));
        fs::create_dir_all(&directory).expect("dir");
        // Names that look like options, and arguments that look like options.
        let program = directory.join("--share-net");
        fs::write(&program, b"x").expect("file");
        let library = directory.join("--bind");
        fs::create_dir_all(&library).expect("dir");
        let hostile: Vec<OsString> = [
            "--share-net",
            "--unshare-net=0",
            "--bind",
            "/",
            "/",
            "--",
            "--cap-add",
            "ALL",
        ]
        .map(OsString::from)
        .into();
        let arguments =
            text(&arguments(&program, &[library.as_path()], &hostile).expect("arguments"));
        let separator = arguments.iter().position(|a| a == "--").expect("separator");
        for (index, argument) in arguments.iter().enumerate().take(separator) {
            let is_path = argument.contains("--share-net")
                || argument.contains("--bind") && argument.starts_with('/');
            if is_path {
                // A path only ever stands as an operand of `--ro-bind`.
                let first = arguments[index - 1] == "--ro-bind";
                let second = arguments[index - 2] == "--ro-bind";
                assert!(first || second, "{argument} at {index}");
            }
        }
        // Before the separator, every token starting with `--` is one of ours.
        let ours = text(&isolation());
        let known = |argument: &String| {
            ours.contains(argument)
                || ["--ro-bind", "--remount-ro", "--chdir", "--"].contains(&argument.as_str())
        };
        assert!(
            arguments[..separator]
                .iter()
                .filter(|argument| argument.starts_with("--") && !argument.starts_with("--/"))
                .all(|argument| known(argument) || argument.starts_with('/')),
            "{arguments:?}"
        );
        // Everything the caller passed is after the separator, unchanged.
        assert_eq!(&arguments[separator + 2..], &text(&hostile)[..]);
        fs::remove_dir_all(directory).expect("clean");
    }

    #[test]
    fn relative_missing_and_odd_paths_are_refused() {
        for path in ["", "worker", "./worker", "../worker", "/nonexistent/worker"] {
            assert_eq!(
                arguments(Path::new(path), &[], &[]),
                Err(Error::Path),
                "{path:?}"
            );
        }
        // A directory cannot be the program, and the extra paths are checked too.
        assert_eq!(arguments(Path::new("/usr/lib"), &[], &[]), Err(Error::Path));
        assert_eq!(
            arguments(&exe(), &[Path::new("relative")], &[]),
            Err(Error::Path)
        );
        assert_eq!(
            arguments(&exe(), &[Path::new("/nonexistent")], &[]),
            Err(Error::Path)
        );
    }

    #[test]
    fn a_missing_or_broken_bubblewrap_refuses_and_nothing_is_started() {
        let missing = command_using(Path::new("/nonexistent/bwrap"), &exe());
        assert!(matches!(missing, Err(Error::Sandbox(_))));
        // A bubblewrap that cannot make the namespaces: it exits with an error.
        let directory = std::env::temp_dir().join(format!("sandbox-broken-{}", std::process::id()));
        fs::create_dir_all(&directory).expect("dir");
        let broken = directory.join("bwrap");
        fs::write(&broken, "#!/bin/sh\nexit 1\n").expect("script");
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&broken, fs::Permissions::from_mode(0o700)).expect("mode");
        let refused = command_using(&broken, &exe());
        assert!(matches!(refused, Err(Error::Sandbox(_))), "{refused:?}");
        fs::remove_dir_all(directory).expect("clean");
        // The message says what to do and carries no path.
        let message = Error::Sandbox("bubblewrap is not installed").to_string();
        assert!(
            message.contains("bubblewrap") && !message.contains('/'),
            "{message}"
        );
    }

    #[test]
    fn both_ways_of_finding_what_runs_below_a_process_agree() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "sleep 30 & sleep 30 & wait"])
            .spawn()
            .expect("shell");
        let mut fast = Vec::new();
        for _ in 0..200 {
            fast = below(child.id());
            if fast.len() == 2 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let mut slow = scan_below(child.id());
        slow.sort_unstable();
        fast.sort_unstable();
        assert_eq!(fast.len(), 2, "{fast:?}");
        assert_eq!(fast, slow);
        let sleepers = fast.clone();
        child.kill().expect("kill");
        child.wait().expect("wait");
        // The sleepers outlive their shell; end them through their numbers.
        for (pid, started) in sleepers {
            assert!(present(pid, started));
            // SAFETY: signalling a process this test started.
            assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGKILL) }, 0);
        }
    }

    #[test]
    fn the_real_sandbox_is_available_here() {
        // The machine this runs on has bubblewrap and user namespaces; if it
        // does not, the product refuses to start a helper, as intended.
        check().expect("a sandbox");
    }
}
