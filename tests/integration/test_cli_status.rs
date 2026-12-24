use std::fs;
use std::process::Command;
use std::time::{Duration, Instant};

const VYN: &str = env!("CARGO_BIN_EXE_vyn");

/// What the installer leaves is a config with a random `jwt_secret` and no token
/// anywhere. `vyn status` is the first command a new person runs after `vyn start`.
#[test]
fn status_needs_no_token_on_the_host_that_has_the_secret() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    fs::write(
        path("config.yaml"),
        format!(
            "port: {port}\n\
             bind: 127.0.0.1\n\
             log_level: info\n\
             pid_file: {}\n\
             log_file: {}\n\
             data_dir: {}\n\
             socket_path: {}\n\
             jwt_secret: 0123456789abcdef0123456789abcdef\n",
            path("vyn.pid").display(),
            path("vyn.log").display(),
            path("data").display(),
            path("vyn.sock").display(),
        ),
    )
    .unwrap();
    let mut kernel = Command::new(VYN)
        .args(["start", "--foreground", "--config"])
        .arg(path("config.yaml"))
        .spawn()
        .expect("failed to spawn vyn binary");
    // the status command finds the kernel by its pid file, which the kernel writes
    // itself a moment after it starts
    fs::write(path("vyn.pid"), kernel.id().to_string()).unwrap();

    let start = Instant::now();
    let said = loop {
        let out = Command::new(VYN)
            .args(["status", "--config"])
            .arg(path("config.yaml"))
            .env_remove("VYN_JWT_TOKEN")
            .output()
            .unwrap();
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        // the API comes up a moment after the process
        // (and the pid file is empty for an instant while the kernel rewrites it)
        let up = [
            "kernel not running",
            "vynkor is not running",
            "cannot read TLS",
        ]
        .iter()
        .all(|not_yet| !said.contains(not_yet));
        if up || start.elapsed() > Duration::from_secs(10) {
            break said;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    kernel.kill().unwrap();
    kernel.wait().unwrap();
    assert!(said.contains("vynkor is running"), "{said}");
    assert!(!said.contains("plugins: "), "status failed: {said}");
}
