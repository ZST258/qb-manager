//! Bounded external-process execution.
//!
//! `std::process::Command::output` can wait forever and its pipe buffers can fill while a child
//! is running. This helper drains both pipes concurrently, enforces a deadline, and always reaps
//! a timed-out child.

use std::io::Read;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

const DEFAULT_CAPTURE_LIMIT_BYTES: usize = 8 * 1024 * 1024;

pub fn output_with_timeout(command: &mut Command, timeout: Duration) -> Result<Output> {
    output_with_timeout_limits(
        command,
        timeout,
        DEFAULT_CAPTURE_LIMIT_BYTES,
        DEFAULT_CAPTURE_LIMIT_BYTES,
    )
}

/// Run a child process while continuously draining both pipes and retaining at most the requested
/// number of bytes from either stream. The child is always reaped. If a stream exceeds its limit,
/// the remaining bytes are discarded while the process runs and an explicit error is returned
/// after it exits, so diagnostics can never grow process memory without bound.
pub fn output_with_timeout_limits(
    command: &mut Command,
    timeout: Duration,
    stdout_limit: usize,
    stderr_limit: usize,
) -> Result<Output> {
    harden_environment(command);
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().context("spawn external process")?;
    let stdout = child.stdout.take().context("capture child stdout")?;
    let stderr = child.stderr.take().context("capture child stderr")?;
    let stdout_reader = std::thread::spawn(move || read_bounded(stdout, stdout_limit));
    let stderr_reader = std::thread::spawn(move || read_bounded(stderr, stderr_limit));
    let started = Instant::now();

    let status = loop {
        if let Some(status) = child.try_wait().context("poll external process")? {
            break status;
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_reader.join();
            let _ = stderr_reader.join();
            bail!("external process timed out after {}s", timeout.as_secs());
        }
        std::thread::sleep(Duration::from_millis(100));
    };

    let stdout = stdout_reader
        .join()
        .map_err(|_| anyhow::anyhow!("stdout reader thread panicked"))??;
    let stderr = stderr_reader
        .join()
        .map_err(|_| anyhow::anyhow!("stderr reader thread panicked"))??;
    if stdout.exceeded || stderr.exceeded {
        let stream = match (stdout.exceeded, stderr.exceeded) {
            (true, true) => "stdout and stderr",
            (true, false) => "stdout",
            (false, true) => "stderr",
            (false, false) => unreachable!(),
        };
        bail!(
            "external process {stream} exceeded capture limit (stdout={stdout_limit} bytes, stderr={stderr_limit} bytes)"
        );
    }
    Ok(Output {
        status,
        stdout: stdout.bytes,
        stderr: stderr.bytes,
    })
}

/// Child tools receive only non-secret process settings. In particular, unrelated
/// `QB_MANAGER_*`, cloud, and CI credentials are never inherited.
pub fn harden_environment(command: &mut Command) {
    let values = allowed_environment();
    command.env_clear();
    command.envs(values);
}

pub fn harden_tokio_environment(command: &mut tokio::process::Command) {
    let values = allowed_environment();
    command.env_clear();
    command.envs(values);
}

fn allowed_environment() -> Vec<(&'static str, std::ffi::OsString)> {
    const ALLOWED: &[&str] = &[
        "PATH",
        "HOME",
        "TMPDIR",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "TZ",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
    ];
    ALLOWED
        .iter()
        .filter_map(|name| std::env::var_os(name).map(|value| (*name, value)))
        .collect()
}

struct BoundedRead {
    bytes: Vec<u8>,
    exceeded: bool,
}

fn read_bounded(mut reader: impl Read, limit: usize) -> std::io::Result<BoundedRead> {
    let mut bytes = Vec::with_capacity(limit.min(64 * 1024));
    let mut exceeded = false;
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        let remaining = limit.saturating_sub(bytes.len());
        let retained = remaining.min(count);
        bytes.extend_from_slice(&buffer[..retained]);
        exceeded |= retained < count;
    }
    Ok(BoundedRead { bytes, exceeded })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn captures_output() {
        let mut command = Command::new("sh");
        command.args(["-c", "printf ready"]);
        let output = output_with_timeout(&mut command, Duration::from_secs(2)).unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"ready");
    }

    #[test]
    fn kills_timed_out_process() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 2"]);
        let error = output_with_timeout(&mut command, Duration::from_millis(50)).unwrap_err();
        assert!(error.to_string().contains("timed out"));
    }

    #[test]
    fn drains_but_rejects_output_over_the_capture_limit() {
        let mut command = Command::new("sh");
        command.args(["-c", "printf 1234567890"]);
        let error =
            output_with_timeout_limits(&mut command, Duration::from_secs(2), 5, 5).unwrap_err();
        assert!(error.to_string().contains("stdout exceeded capture limit"));
    }
}
