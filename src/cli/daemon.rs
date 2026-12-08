//! Self-managed background gateway.
//!
//! The CLI never talks to systemd. `upx start` spawns a detached
//! `upx serve --config <path>` process, records its pid under the persistent
//! data directory, and waits until the management socket answers. `upx stop`
//! sends `SIGTERM` and waits for the process to exit.

use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

use crate::cli::client::fetch_status;
use crate::cli::lifecycle::load_install_info;
use crate::config::Config;
use crate::management::StatusResponse;

const PID_FILE_NAME: &str = "upx.pid";
const LOG_FILE_NAME: &str = "upx.log";
const START_TIMEOUT: Duration = Duration::from_secs(30);
const STOP_TIMEOUT: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const LOG_TAIL_LINES: usize = 20;

struct RuntimePaths {
    data_dir: PathBuf,
    pid_file: PathBuf,
    log_file: PathBuf,
}

fn runtime_paths(config_path: &Path) -> Result<RuntimePaths> {
    let data_dir = load_install_info(config_path)?.data_dir;
    Ok(RuntimePaths {
        pid_file: data_dir.join(PID_FILE_NAME),
        log_file: data_dir.join(LOG_FILE_NAME),
        data_dir,
    })
}

/// Start the gateway as a detached background process and wait until it is
/// ready. Returns the status reported by the new process.
pub fn start(config_path: &Path) -> Result<StatusResponse> {
    let config = Config::load(config_path)?;
    let socket = config.socket_path(config_path);
    let paths = runtime_paths(config_path)?;

    if let Some(status) = probe(&socket)? {
        bail!(
            "the gateway is already running (pid {}); management socket {}",
            status.pid,
            socket.display()
        );
    }
    if let Some(pid) = read_pid_file(&paths.pid_file)? {
        if pid_alive(pid) {
            bail!(
                "pid file {} points at a live process ({pid}) that does not answer on {}; \
                 run `upx stop` (or `kill {pid}`) before starting again",
                paths.pid_file.display(),
                socket.display()
            );
        }
        let _ = fs::remove_file(&paths.pid_file);
    }

    fs::create_dir_all(&paths.data_dir).with_context(|| {
        format!(
            "failed to create data directory {}; check ownership or pass --data-dir",
            paths.data_dir.display()
        )
    })?;
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&paths.log_file)
        .with_context(|| format!("failed to open {}", paths.log_file.display()))?;

    let executable = std::env::current_exe().context("failed to locate the running executable")?;
    let mut command = Command::new(&executable);
    command
        .arg("serve")
        .arg("--config")
        .arg(config_path)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log));
    detach(&mut command)?;

    let mut child = command
        .spawn()
        .with_context(|| format!("failed to launch {}", executable.display()))?;
    let pid = child.id();
    if let Err(error) = write_pid_file(&paths.pid_file, pid) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }

    println!("Starting universal proxy (pid {pid}) ...");
    match wait_ready(&socket, &mut child) {
        Ok(status) => {
            println!(
                "Started universal proxy v{} (pid {pid}) for {}.",
                status.version, status.config_path
            );
            println!("  listening: {}", status.listen);
            println!("  socket:    {}", status.management_socket);
            println!("  log:       {}", paths.log_file.display());
            Ok(status)
        }
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = fs::remove_file(&paths.pid_file);
            match log_tail(&paths.log_file) {
                Some(tail) => bail!(
                    "the gateway did not become ready: {error}\n--- tail of {} ---\n{tail}",
                    paths.log_file.display()
                ),
                None => bail!(
                    "the gateway did not become ready: {error}; see {}",
                    paths.log_file.display()
                ),
            }
        }
    }
}

/// Stop the background gateway, if any.
pub fn stop(config_path: &Path) -> Result<()> {
    let config = Config::load(config_path)?;
    let socket = config.socket_path(config_path);
    let paths = runtime_paths(config_path)?;
    let from_status = probe(&socket)?;

    let pid = match (from_status, read_pid_file(&paths.pid_file)?) {
        (Some(status), _) => status.pid,
        (None, Some(pid)) => {
            if pid_alive(pid) {
                bail!(
                    "pid {pid} from {} is alive but {} does not answer; refusing to signal \
                     a process the gateway does not confirm (use `kill {pid}` if you are sure)",
                    paths.pid_file.display(),
                    socket.display()
                );
            }
            let _ = fs::remove_file(&paths.pid_file);
            println!("The gateway is not running.");
            return Ok(());
        }
        (None, None) => {
            println!("The gateway is not running.");
            return Ok(());
        }
    };

    terminate(pid)?;
    wait_stopped(pid)?;
    let _ = fs::remove_file(&paths.pid_file);
    println!("Stopped universal proxy (pid {pid}).");
    Ok(())
}

/// Restart the background gateway, starting it when it is not running.
pub fn restart(config_path: &Path) -> Result<StatusResponse> {
    if is_running(config_path)? {
        stop(config_path)?;
    }
    start(config_path)
}

/// Whether a gateway appears to be running for this config.
pub fn is_running(config_path: &Path) -> Result<bool> {
    let config = Config::load(config_path)?;
    let socket = config.socket_path(config_path);
    if socket.exists() {
        return Ok(true);
    }
    let paths = runtime_paths(config_path)?;
    Ok(read_pid_file(&paths.pid_file)?.is_some_and(pid_alive))
}

/// Remove the pid file, e.g. after the gateway was stopped externally.
pub fn clear_pid_file(config_path: &Path) -> Result<()> {
    let paths = runtime_paths(config_path)?;
    match fs::remove_file(&paths.pid_file) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("failed to remove {}", paths.pid_file.display()))
        }
    }
}

fn probe(socket: &Path) -> Result<Option<StatusResponse>> {
    if !socket.exists() {
        return Ok(None);
    }
    match fetch_status(socket) {
        Ok(status) => Ok(Some(status)),
        // A gateway that died without cleaning up leaves the socket behind.
        Err(error) if is_stale_socket(&error) => Ok(None),
        Err(error) => bail!(
            "management socket {} exists but does not respond ({error:#}); remove it if no \
             gateway is running",
            socket.display()
        ),
    }
}

fn is_stale_socket(error: &anyhow::Error) -> bool {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<io::Error>())
        .is_some_and(|error| {
            matches!(
                error.kind(),
                io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::NotFound
            )
        })
}

fn wait_ready(socket: &Path, child: &mut Child) -> Result<StatusResponse> {
    let pid = child.id();
    let deadline = Instant::now() + START_TIMEOUT;
    let mut last_error = "no response from the management socket".to_string();
    while Instant::now() < deadline {
        if let Some(status) = child
            .try_wait()
            .context("failed to poll the gateway process")?
        {
            bail!("the gateway process exited during startup ({status})");
        }
        match fetch_status(socket) {
            Ok(status) if status.pid == pid => return Ok(status),
            Ok(status) => last_error = format!("the management API reports pid {}", status.pid),
            Err(error) => last_error = format!("{error:#}"),
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    bail!(
        "the gateway did not answer on {} within {}s ({last_error})",
        socket.display(),
        START_TIMEOUT.as_secs()
    )
}

fn wait_stopped(pid: u32) -> Result<()> {
    let deadline = Instant::now() + STOP_TIMEOUT;
    while Instant::now() < deadline {
        if !pid_alive(pid) {
            return Ok(());
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    bail!(
        "the gateway (pid {pid}) did not exit within {}s; run `kill -9 {pid}` if it is wedged",
        STOP_TIMEOUT.as_secs()
    )
}

fn read_pid_file(path: &Path) -> Result<Option<u32>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", path.display()))
        }
    };
    match text.trim().parse::<u32>() {
        Ok(pid) if pid > 0 => Ok(Some(pid)),
        _ => {
            eprintln!("warning: ignoring invalid pid file {}", path.display());
            Ok(None)
        }
    }
}

fn write_pid_file(path: &Path, pid: u32) -> Result<()> {
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    fs::write(&temporary, format!("{pid}\n"))
        .with_context(|| format!("failed to write {}", temporary.display()))?;
    fs::rename(&temporary, path).with_context(|| format!("failed to write {}", path.display()))?;
    Ok(())
}

fn log_tail(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let lines = text.lines().collect::<Vec<_>>();
    let start = lines.len().saturating_sub(LOG_TAIL_LINES);
    let tail = lines[start..].join("\n");
    if tail.trim().is_empty() {
        None
    } else {
        Some(tail)
    }
}

#[cfg(unix)]
fn detach(command: &mut Command) -> Result<()> {
    use std::os::unix::process::CommandExt;

    // `setsid` puts the gateway in its own session, so closing the terminal
    // that ran `upx start`, or pressing Ctrl-C there, cannot signal it.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(())
}

#[cfg(not(unix))]
fn detach(_command: &mut Command) -> Result<()> {
    bail!("background gateways require a Unix-like operating system")
}

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    // Safety: `kill` with signal 0 only probes for existence.
    if unsafe { libc::kill(pid as i32, 0) } == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn pid_alive(_pid: u32) -> bool {
    false
}

#[cfg(unix)]
fn terminate(pid: u32) -> Result<()> {
    if pid == 0 || pid > i32::MAX as u32 {
        bail!("refusing to signal invalid pid {pid}");
    }
    // Safety: `kill` only delivers a signal to the validated pid.
    if unsafe { libc::kill(pid as i32, libc::SIGTERM) } == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        return Ok(());
    }
    Err(error).with_context(|| format!("failed to stop the gateway (pid {pid})"))
}

#[cfg(not(unix))]
fn terminate(_pid: u32) -> Result<()> {
    bail!("background gateways require a Unix-like operating system")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pid_files_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("upx.pid");
        assert_eq!(read_pid_file(&path).unwrap(), None);

        write_pid_file(&path, 4242).unwrap();
        assert_eq!(read_pid_file(&path).unwrap(), Some(4242));
        assert_eq!(fs::read_to_string(&path).unwrap().trim(), "4242");

        fs::write(&path, "not-a-pid\n").unwrap();
        assert_eq!(read_pid_file(&path).unwrap(), None);
    }

    #[test]
    fn logs_are_tailed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("upx.log");
        assert_eq!(log_tail(&path), None);

        fs::write(&path, "one\ntwo\nthree\n").unwrap();
        assert_eq!(log_tail(&path).as_deref(), Some("one\ntwo\nthree"));
    }

    #[cfg(unix)]
    #[test]
    fn pid_probes_reject_nonsense() {
        assert!(!pid_alive(0));
        assert!(!pid_alive(u32::MAX));
        assert!(pid_alive(std::process::id()));
    }
}
