//! End-to-end test for the self-managed background gateway (`upx start`).
//!
//! The test spawns the real CLI, which detaches a real gateway process and
//! tracks it through the pid file. Every fixture kills the recorded pid on
//! drop so a failure cannot leak a gateway into the test run.

#![cfg(unix)]

use std::fs;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Output};

use tempfile::TempDir;
use universal_proxy::config::{save_atomic, Config};

const BIN: &str = env!("CARGO_BIN_EXE_upx");

struct Fixture {
    _dir: TempDir,
    config: PathBuf,
    pid_file: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let port = {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let data = dir.path().join("data");
        fs::create_dir_all(&data).unwrap();
        let config_path = dir.path().join("config.toml");

        let mut config = Config::default();
        config.server.host = "127.0.0.1".to_string();
        config.server.port = port;
        config.management.socket = data.join("admin.sock");
        config.traffic.database = data.join("traffic.db");
        save_atomic(&config_path, &config).unwrap();

        fs::write(
            dir.path().join("install.toml"),
            format!(
                "install_dir = \"{}\"\nconfig_dir = \"{}\"\ndata_dir = \"{}\"\n",
                dir.path().display(),
                dir.path().display(),
                data.display()
            ),
        )
        .unwrap();

        Self {
            _dir: dir,
            pid_file: data.join("upx.pid"),
            config: config_path,
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(BIN)
            .arg("--config")
            .arg(&self.config)
            .args(args)
            .output()
            .expect("failed to run upx")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let Ok(text) = fs::read_to_string(&self.pid_file) else {
            return;
        };
        let Ok(pid) = text.trim().parse::<u32>() else {
            return;
        };
        let _ = Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status();
    }
}

/// Start a fixture, retrying with a fresh port when another test grabbed the
/// ephemeral port between probing and binding.
fn start_fixture() -> (Fixture, Output) {
    let mut last = None;
    for _ in 0..5 {
        let fixture = Fixture::new();
        let output = fixture.run(&["start"]);
        if output.status.success() {
            return (fixture, output);
        }
        last = Some(output);
    }
    panic!("start failed: {}", stdout(&last.unwrap()));
}

fn stdout(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn starts_reports_and_stops_a_background_gateway() {
    let (fixture, start) = start_fixture();
    assert!(stdout(&start).contains("Started universal proxy"));
    assert!(
        fixture.pid_file.is_file(),
        "start did not write a pid file at {}",
        fixture.pid_file.display()
    );

    let status = fixture.run(&["status"]);
    assert!(
        status.status.success(),
        "status failed: {}",
        stdout(&status)
    );
    assert!(stdout(&status).contains("Gateway running"));

    let again = fixture.run(&["start"]);
    assert!(!again.status.success(), "second start must fail");
    assert!(stdout(&again).contains("already running"));

    let stop = fixture.run(&["stop"]);
    assert!(stop.status.success(), "stop failed: {}", stdout(&stop));
    assert!(stdout(&stop).contains("Stopped universal proxy"));
    assert!(!fixture.pid_file.exists(), "stop left the pid file behind");

    let status = fixture.run(&["status"]);
    assert!(!status.status.success(), "status must fail after stop");
    assert!(stdout(&status).contains("cannot connect"));
}

#[test]
fn restart_starts_a_stopped_gateway() {
    let (fixture, _) = start_fixture();

    let restart = fixture.run(&["restart"]);
    assert!(
        restart.status.success(),
        "restart failed: {}",
        stdout(&restart)
    );
    assert!(stdout(&restart).contains("Started universal proxy"));

    let stop = fixture.run(&["stop"]);
    assert!(stop.status.success(), "stop failed: {}", stdout(&stop));
}
