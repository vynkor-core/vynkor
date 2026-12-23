use std::fs;
use std::time::{Duration, Instant};

const VYN: &str = env!("CARGO_BIN_EXE_vyn");

/// A service manager may stop the kernel at any moment after it is up. The
/// socket is what peers wait for, so from then on SIGTERM must be graceful:
/// the signal is sent the instant the socket exists.
#[test]
fn kernel_exits_cleanly_on_sigterm_as_soon_as_its_socket_exists() {
    use nix::sys::signal::{kill, Signal};
    use nix::unistd::Pid;

    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let socket = path("vyn.sock");
    fs::write(
        path("config.yaml"),
        format!(
            "port: {port}\n\
             log_level: info\n\
             pid_file: {}\n\
             log_file: {}\n\
             data_dir: {}\n\
             socket_path: {}\n\
             allow_no_auth: true\n",
            path("vyn.pid").display(),
            path("vyn.log").display(),
            path("data").display(),
            socket.display(),
        ),
    )
    .unwrap();

    let mut child = std::process::Command::new(VYN)
        .args(["start", "--foreground", "--config"])
        .arg(path("config.yaml"))
        .spawn()
        .expect("failed to spawn vyn binary");

    let start = Instant::now();
    while !socket.exists() {
        if start.elapsed() > Duration::from_secs(10) {
            child.kill().unwrap();
            panic!("kernel UDS socket never appeared — vyn start may have failed");
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    kill(Pid::from_raw(child.id() as i32), Signal::SIGTERM).unwrap();

    let start = Instant::now();
    let status = loop {
        match child.try_wait().unwrap() {
            Some(s) => break s,
            None if start.elapsed() > Duration::from_secs(5) => {
                child.kill().unwrap();
                panic!("vyn did not exit within 5 s after SIGTERM");
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    assert!(
        status.success(),
        "vyn must exit with code 0 after SIGTERM, got: {status}"
    );
}
