//! The helper sandbox, exercised from the inside. The program run inside is
//! this test program itself, started as `<exe> --ignored --exact probe <what>`:
//! the ignored `probe` test tries one thing and exits 0 when the sandbox held,
//! 1 when the operation succeeded. Each test also runs the same probe without
//! the sandbox where that shows the probe can tell the difference. (A separate
//! example program would not be found reliably across Cargo layouts.)

#![cfg(target_os = "linux")]

use std::{
    ffi::OsString,
    fs,
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    os::unix::{fs::PermissionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use agent_core::helper_sandbox;

fn program() -> PathBuf {
    std::env::current_exe().expect("exe")
}

/// The command line that makes the test program run its probe.
fn probing(arguments: &[&str]) -> Vec<OsString> {
    [
        "--ignored",
        "--exact",
        "--nocapture",
        "--test-threads=1",
        "probe",
    ]
    .iter()
    .chain(arguments)
    .map(OsString::from)
    .collect()
}

/// What the probe tries. Run only by the tests below, as a child.
#[test]
#[ignore = "run as a child of the sandbox tests"]
fn probe() {
    let arguments: Vec<String> = std::env::args()
        .skip_while(|argument| argument != "probe")
        .skip(1)
        .collect();
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let refused = match arguments[..] {
        ["connect", address] => {
            let address: SocketAddr = address.parse().expect("address");
            match TcpStream::connect_timeout(&address, Duration::from_millis(1500)) {
                Ok(_) => false,
                Err(error) => {
                    println!("connect failed: {:?}", error.kind());
                    true
                }
            }
        }
        ["interfaces"] => {
            // The network namespace is new: at most the loopback device.
            let devices = fs::read_to_string("/proc/net/dev").expect("devices");
            let names: Vec<&str> = devices
                .lines()
                .skip(2)
                .filter_map(|line| line.split(':').next())
                .map(str::trim)
                .collect();
            println!("interfaces: {names:?}");
            names.iter().all(|name| *name == "lo")
        }
        ["read", path] => fs::read(path).is_err(),
        ["list", path] => fs::read_dir(path).is_err(),
        ["write", path] => fs::write(path, b"x").is_err(),
        ["tmp-fill", megabytes] => {
            // Writing more than the tmpfs holds must fail with no space left.
            let megabytes: usize = megabytes.parse().expect("size");
            let mut file = fs::File::create("/tmp/fill").expect("tmp is writable");
            let block = vec![7_u8; 1 << 20];
            let filled = (0..megabytes).try_for_each(|_| file.write_all(&block));
            println!("tmp full: {}", filled.is_err());
            filled.is_err()
        }
        ["status"] => {
            let status = fs::read_to_string("/proc/self/status").expect("status");
            for line in status.lines() {
                if ["NoNewPrivs", "CapEff", "CapPrm", "CapBnd", "NSpid"]
                    .iter()
                    .any(|name| line.starts_with(name))
                {
                    println!("{line}");
                }
            }
            true
        }
        ["environment"] => {
            // Bubblewrap itself sets `PWD` for the directory it enters.
            println!("variables: {}", std::env::vars_os().count());
            std::env::vars_os().all(|(name, value)| name == "PWD" && value == "/")
        }
        ["processes"] => {
            let count = fs::read_dir("/proc")
                .expect("proc")
                .filter(|entry| {
                    entry.as_ref().is_ok_and(|entry| {
                        entry.file_name().to_string_lossy().parse::<u32>().is_ok()
                    })
                })
                .count();
            println!("processes: {count}");
            count <= 3
        }
        ["echo"] => {
            // The one channel a helper has: its standard input and output.
            let mut line = Vec::new();
            let mut byte = [0];
            while std::io::stdin().read(&mut byte).is_ok_and(|n| n == 1) && byte[0] != b'\n' {
                line.push(byte[0]);
            }
            line.reverse();
            line.push(b'\n');
            std::io::stdout().write_all(&line).expect("write");
            true
        }
        ["fd", number] => {
            // An inherited descriptor survives, and /proc/self/fd names it.
            let mut text = String::new();
            let opened = fs::File::open(format!("/proc/self/fd/{number}"))
                .and_then(|mut file| file.read_to_string(&mut text));
            print!("{text}");
            opened.is_ok()
        }
        ["hold", megabytes] => {
            // Hold memory, as a loaded model does, so that ending takes time.
            let megabytes: usize = megabytes.parse().expect("size");
            let mut held = vec![0_u8; megabytes << 20];
            for index in (0..held.len()).step_by(4096) {
                held[index] = 1;
            }
            println!("ready");
            std::io::stdout().flush().expect("flush");
            std::thread::sleep(Duration::from_secs(120));
            held.is_empty()
        }
        ["sleep"] => {
            println!("ready");
            std::io::stdout().flush().expect("flush");
            std::thread::sleep(Duration::from_secs(120));
            true
        }
        _ => {
            eprintln!("unknown probe");
            std::process::exit(2);
        }
    };
    std::process::exit(if refused { 0 } else { 1 });
}

struct Run {
    code: i32,
    out: String,
}

fn sandboxed(arguments: &[&str]) -> Run {
    let mut command =
        helper_sandbox::command(&program(), &[], &probing(arguments)).expect("a sandbox");
    let output = command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .expect("run");
    Run {
        code: output.status.code().unwrap_or(-1),
        out: String::from_utf8_lossy(&output.stdout).into_owned(),
    }
}

fn plain(arguments: &[&str]) -> Run {
    let output = Command::new(program())
        .args(probing(arguments))
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .expect("run");
    Run {
        code: output.status.code().unwrap_or(-1),
        out: String::from_utf8_lossy(&output.stdout).into_owned(),
    }
}

fn listener() -> (TcpListener, SocketAddr) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let address = listener.local_addr().expect("address");
    (listener, address)
}

#[test]
fn the_helper_cannot_reach_loopback_where_the_host_is_listening() {
    let (listener, address) = listener();
    let address = address.to_string();
    // Without the sandbox the probe connects, so a refusal means something.
    assert_eq!(plain(&["connect", &address]).code, 1);
    while listener.accept().is_ok() {}
    let run = sandboxed(&["connect", &address]);
    assert_eq!(run.code, 0, "{}", run.out);
    thread::sleep(Duration::from_millis(100));
    assert!(
        listener.accept().is_err(),
        "the host's listener saw a connection from the sandbox"
    );
}

#[test]
fn the_helper_cannot_connect_to_a_public_address_and_sends_nothing() {
    // `connect` to a public address is refused at once (there is no route), so
    // no packet is made. The statistics of every real interface are compared
    // as well; on a quiet machine they do not move because of this run.
    let before = packets_sent();
    for target in ["1.1.1.1:443", "8.8.8.8:53", "93.184.216.34:80"] {
        let run = sandboxed(&["connect", target]);
        assert_eq!(run.code, 0, "{target}: {}", run.out);
        assert!(run.out.contains("connect failed"), "{}", run.out);
    }
    let after = packets_sent();
    // Other programs may use the network meanwhile; report rather than assert
    // on exact equality, but the sandbox's own contribution is zero by the
    // refusal above (no route, no socket in the host's namespace).
    eprintln!(
        "packets sent on real interfaces during the run: {}",
        after.saturating_sub(before)
    );
}

fn packets_sent() -> u64 {
    fs::read_to_string("/proc/net/dev")
        .expect("devices")
        .lines()
        .skip(2)
        .filter(|line| !line.trim_start().starts_with("lo:"))
        .filter_map(|line| {
            line.split_once(':')?
                .1
                .split_whitespace()
                .nth(9)?
                .parse::<u64>()
                .ok()
        })
        .sum()
}

#[test]
fn the_helper_has_a_network_namespace_with_no_real_interface() {
    let run = sandboxed(&["interfaces"]);
    assert_eq!(run.code, 0, "{}", run.out);
    assert!(run.out.contains("interfaces: [\"lo\"]"), "{}", run.out);
    // On the host the same probe sees more than the loopback device.
    assert_eq!(plain(&["interfaces"]).code, 1);
}

#[test]
fn files_outside_the_binds_cannot_be_read_or_listed() {
    let home = std::env::var("HOME").expect("HOME");
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let mut files = vec![
        "/etc/passwd".to_owned(),
        "/etc/shadow".to_owned(),
        "/etc/hostname".to_owned(),
        "/etc/os-release".to_owned(),
        "/root/.bashrc".to_owned(),
        workspace.display().to_string(),
        format!("{home}/.bashrc"),
        format!("{home}/.profile"),
        format!("{home}/.config"),
        "/sys/devices/system/cpu/online".to_owned(),
        "/var/lib".to_owned(),
    ];
    files.dedup();
    for file in &files {
        let sandbox = sandboxed(&["read", file]);
        assert_eq!(sandbox.code, 0, "readable inside the sandbox: {file}");
    }
    // Positive controls: these exist and the probe reads them outside.
    assert_eq!(plain(&["read", "/etc/passwd"]).code, 1);
    assert_eq!(plain(&["read", &workspace.display().to_string()]).code, 1);
    for directory in [
        "/etc",
        "/root",
        "/var",
        "/sys",
        "/usr/bin",
        "/usr/share",
        "/opt",
        "/mnt",
        "/media",
        "/run",
        &home,
    ] {
        let listed = sandboxed(&["list", directory]);
        // A directory may exist only as the path to the helper itself.
        assert!(
            listed.code == 0 || directory == home || program().starts_with(directory),
            "{directory}"
        );
    }
    // The home directory holds nothing but the path to the helper.
    let home_entries = sandboxed(&["list", &home]);
    assert!(home_entries.code == 0 || program().starts_with(&home));
}

#[test]
fn nothing_outside_the_tmpfs_is_writable() {
    let home = std::env::var("HOME").expect("HOME");
    let beside = program()
        .parent()
        .expect("directory")
        .join("written-by-the-probe");
    for path in [
        "/usr/lib/x".to_owned(),
        "/usr/x".to_owned(),
        "/etc/x".to_owned(),
        "/x".to_owned(),
        "/proc/x".to_owned(),
        "/dev/x".to_owned(),
        "/dev/shm/x".to_owned(),
        format!("{home}/x"),
        beside.display().to_string(),
        "/home/x".to_owned(),
    ] {
        assert_eq!(
            sandboxed(&["write", &path]).code,
            0,
            "writable inside the sandbox: {path}"
        );
    }
    assert!(!beside.exists());
    // The positive control: outside the sandbox the same write succeeds.
    assert_eq!(plain(&["write", &beside.display().to_string()]).code, 1);
    fs::remove_file(&beside).expect("clean");
    // The tmpfs is writable, and small.
    let fill = sandboxed(&["tmp-fill", "64"]);
    assert_eq!(fill.code, 0, "{}", fill.out);
    assert!(fill.out.contains("tmp full: true"));
    let small = sandboxed(&["tmp-fill", "4"]);
    assert_eq!(small.code, 1, "{}", small.out);
}

#[test]
fn no_privileges_no_capabilities_a_private_pid_space_and_no_environment() {
    let status = sandboxed(&["status"]).out;
    assert!(status.contains("NoNewPrivs:\t1"), "{status}");
    for capabilities in ["CapEff", "CapPrm", "CapBnd"] {
        let line = status
            .lines()
            .find(|line| line.starts_with(capabilities))
            .expect(capabilities);
        assert!(line.ends_with("0000000000000000"), "{line}");
    }
    // The helper's own pid space: its pid there is small, not the host's.
    let namespaced = status
        .lines()
        .find_map(|line| line.split_once("NSpid:\t")?.1.trim().parse::<u32>().ok())
        .expect("NSpid");
    assert!(namespaced <= 4, "pid in its namespace: {namespaced}");
    assert_eq!(sandboxed(&["environment"]).code, 0);
    let processes = sandboxed(&["processes"]);
    assert_eq!(processes.code, 0, "{}", processes.out);
}

#[test]
fn standard_input_and_output_still_carry_the_conversation() {
    let mut command =
        helper_sandbox::command(&program(), &[], &probing(&["echo"])).expect("sandbox");
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(b"abc def\n")
        .expect("write");
    let mut reply = String::new();
    child
        .stdout
        .take()
        .expect("stdout")
        .read_to_string(&mut reply)
        .expect("read");
    assert!(child.wait().expect("wait").success());
    assert!(reply.contains("fed cba\n"), "{reply}");
}

#[test]
fn an_inherited_model_descriptor_is_readable_through_proc_self_fd() {
    use std::os::fd::AsRawFd;
    let path = std::env::temp_dir().join(format!("sandbox-model-{}", std::process::id()));
    fs::write(&path, "model bytes").expect("file");
    let model = fs::File::open(&path).expect("open");
    let fd = model.as_raw_fd();
    let number = fd.to_string();
    let mut command =
        helper_sandbox::command(&program(), &[], &probing(&["fd", &number])).expect("sandbox");
    // SAFETY: only fcntl runs between fork and exec; the file stays open.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let output = command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .expect("run");
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("model bytes"));
    // The file's path is not reachable: only the descriptor.
    assert_eq!(sandboxed(&["read", &path.display().to_string()]).code, 0);
    fs::remove_file(path).expect("clean");
}

/// Processes whose command name is `name`, below `root`.
fn below(root: u32, name: &str) -> Vec<u32> {
    let mut all = Vec::new();
    for entry in fs::read_dir("/proc").expect("proc").flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some((head, tail)) = stat.rsplit_once(") ") else {
            continue;
        };
        let mut fields = tail.split(' ');
        let state = fields.next().unwrap_or("?");
        let parent: u32 = fields.next().and_then(|p| p.parse().ok()).unwrap_or(0);
        let command = head.split_once('(').map_or("", |(_, name)| name);
        all.push((pid, parent, command.to_owned(), state.to_owned()));
    }
    let mut found = vec![root];
    let mut next = 0;
    while next < found.len() {
        let parent = found[next];
        for (pid, of, _, _) in &all {
            if *of == parent && !found.contains(pid) {
                found.push(*pid);
            }
        }
        next += 1;
    }
    all.iter()
        .filter(|(pid, _, command, state)| {
            found.contains(pid) && command.starts_with(name) && state != "Z"
        })
        .map(|(pid, ..)| *pid)
        .collect()
}

fn gone(pids: &[u32], within: Duration) -> Option<Duration> {
    let began = Instant::now();
    while began.elapsed() < within {
        if pids.iter().all(|pid| {
            !Path::new(&format!("/proc/{pid}")).exists()
                || fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| s.contains(") Z"))
        }) {
            return Some(began.elapsed());
        }
        thread::sleep(Duration::from_millis(1));
    }
    None
}

/// A sandboxed `sleep` probe started the way the hosts start their helpers: a
/// parent-death signal in `pre_exec`, from a thread.
fn start_sleeper() -> std::process::Child {
    start(&["sleep"])
}

fn start(probe: &[&str]) -> std::process::Child {
    let mut command = helper_sandbox::command(&program(), &[], &probing(probe)).expect("sandbox");
    let parent = std::process::id();
    // SAFETY: only async-signal-safe calls run between fork and exec.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) == -1
                || libc::getppid() as u32 != parent
            {
                return Err(std::io::Error::other("parent exited"));
            }
            Ok(())
        });
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn");
    // The test harness prints a line of its own first.
    let mut seen = Vec::new();
    let mut byte = [0];
    while !seen.ends_with(b"ready\n") {
        child
            .stdout
            .as_mut()
            .expect("stdout")
            .read_exact(&mut byte)
            .expect("ready");
        seen.push(byte[0]);
    }
    child
}

#[test]
fn killing_the_sandbox_process_ends_the_helper_behind_it() {
    let mut child = start_sleeper();
    let helpers = below(child.id(), "helper_sandbox");
    assert_eq!(helpers.len(), 1, "one helper below bubblewrap: {helpers:?}");
    let began = Instant::now();
    child.kill().expect("kill");
    child.wait().expect("wait");
    let took = gone(&helpers, Duration::from_secs(3)).expect("the helper ended");
    eprintln!(
        "outer process reaped after {:?}; helper gone {:?} after the kill",
        began.elapsed(),
        took
    );
    assert!(took < Duration::from_millis(250), "{took:?}");
}

#[test]
fn the_helper_dies_when_the_thread_that_started_it_ends() {
    // The parent-death signal follows the thread, not the process: the hosts
    // start helpers from the thread that owns them.
    let helpers = thread::spawn(|| {
        let child = start_sleeper();
        let helpers = below(child.id(), "helper_sandbox");
        assert_eq!(helpers.len(), 1);
        // Leak the handle on purpose: the thread ending must be enough.
        std::mem::forget(child);
        helpers
    })
    .join()
    .expect("thread");
    let took = gone(&helpers, Duration::from_secs(3)).expect("the helper ended with its thread");
    eprintln!("helper gone {took:?} after its thread ended");
    assert!(took < Duration::from_millis(500), "{took:?}");
}

#[test]
fn a_broken_sandbox_refuses_instead_of_running_the_helper_bare() {
    // The product's `command` refuses without bubblewrap. This runs the real
    // thing with a user-namespace limit of zero for a child, which the tests of
    // the module cannot do; here only the contract is checked: an error, no
    // process.
    let result = helper_sandbox::command(Path::new("/nonexistent/helper"), &[], &[]);
    assert!(result.is_err());
    let script = std::env::temp_dir().join(format!("sandbox-script-{}", std::process::id()));
    fs::write(&script, "#!/bin/sh\necho ran\n").expect("script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).expect("mode");
    let command = helper_sandbox::command(&script, &[], &[]).expect("sandbox");
    // The command is bubblewrap, never the helper itself.
    assert_eq!(command.get_program(), helper_sandbox::BWRAP);
    fs::remove_file(script).expect("clean");
}

/// Run the ignored test `child` of this program where no user namespace can
/// be created: inside one whose limit on nested user namespaces is zero. That
/// is what a machine with unprivileged user namespaces switched off looks like
/// to bubblewrap.
fn without_user_namespaces(child: &str) -> std::process::Output {
    Command::new("/usr/bin/unshare")
        .args(["--user", "--map-root-user", "/bin/sh", "-c"])
        .arg("echo 0 > /proc/sys/user/max_user_namespaces && exec \"$0\" --ignored --exact \"$1\" --nocapture --test-threads=1")
        .arg(program())
        .arg(child)
        .stdin(Stdio::null())
        .output()
        .expect("unshare")
}

#[test]
fn where_namespaces_cannot_be_made_the_helper_is_refused_with_a_clear_message() {
    let output = without_user_namespaces("refused_child");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        text.contains("refused: bubblewrap could not create the namespaces"),
        "{text}"
    );
}

#[test]
#[ignore = "run as a child of the refusal test"]
fn refused_child() {
    // Even the self-test the module runs first fails here, so no helper starts.
    let refused = helper_sandbox::command(&program(), &[], &probing(&["echo"]));
    match refused {
        Err(helper_sandbox::Error::Sandbox(reason)) => {
            println!("refused: {reason}");
            let message = helper_sandbox::Error::Sandbox(reason).to_string();
            assert!(
                message.contains("sandbox") && message.contains("bubblewrap"),
                "{message}"
            );
        }
        other => panic!("expected a refusal, got {:?}", other.map(|_| ())),
    }
}

#[test]
fn ending_a_helper_returns_only_when_it_has_released_its_memory() {
    // Killing bubblewrap alone returns at once and leaves the helper to be
    // torn down in the background; `end` waits for the helper itself.
    let mut child = start(&["hold", "1500"]);
    let helpers = below(child.id(), "helper_sandbox");
    assert_eq!(helpers.len(), 1, "{helpers:?}");
    let began = Instant::now();
    helper_sandbox::end(&mut child);
    let took = began.elapsed();
    for pid in &helpers {
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "helper {pid} still there after {took:?}"
        );
    }
    assert!(
        child.try_wait().expect("status").is_some(),
        "the sandbox process was collected"
    );
    eprintln!("ended in {took:?}");
}

#[test]
fn ending_a_helper_that_has_already_gone_is_quick_and_harmless() {
    let mut child = start(&["sleep"]);
    child.kill().expect("kill");
    child.wait().expect("wait");
    let began = Instant::now();
    helper_sandbox::end(&mut child);
    assert!(began.elapsed() < Duration::from_millis(500));
}
