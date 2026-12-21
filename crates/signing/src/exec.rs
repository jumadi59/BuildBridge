//! Bounded execution of the few OS helpers this crate needs (`icacls`, `whoami`, PowerShell for
//! DPAPI, `keytool`). Output is capped and every call has a deadline. Secrets are passed only on
//! stdin or in the environment, never in argv.

use std::io::{Read, Write};

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const MAX_OUTPUT: u64 = 256 * 1024;

pub(crate) struct Output {
    pub success: bool,
    pub stdout: Vec<u8>,
    /// Only filled by [`run_with_stderr`] (bounded); [`run`] discards stderr.
    pub stderr: Vec<u8>,
}

/// Runs `cmd` with optional `stdin`, capturing at most 256 KiB of stdout; stderr is discarded
/// (tools may echo what they were given). Kills the child at `timeout`.
pub(crate) fn run(cmd: Command, stdin: Option<&[u8]>, timeout: Duration) -> std::io::Result<Output> {
    run_inner(cmd, stdin, timeout, false)
}

/// Like [`run`] but keeps (at most 16 KiB of) stderr, for tools whose error line is needed to explain a failure.
/// The caller must only surface what it has checked is safe to show.
pub(crate) fn run_with_stderr(cmd: Command, stdin: Option<&[u8]>, timeout: Duration) -> std::io::Result<Output> {
    run_inner(cmd, stdin, timeout, true)
}

fn run_inner(mut cmd: Command, stdin: Option<&[u8]>, timeout: Duration, keep_stderr: bool) -> std::io::Result<Output> {
    cmd.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(if keep_stderr { Stdio::piped() } else { Stdio::null() });
    let mut child = cmd.spawn()?;
    let writer = stdin.map(|data| {
        let mut pipe = child.stdin.take();
        let data = data.to_vec();
        std::thread::spawn(move || {
            if let Some(p) = pipe.as_mut() {
                let _ = p.write_all(&data);
            }
            drop(pipe);
        })
    });
    let mut err = child.stderr.take();
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(e) = err.as_mut() {
            let _ = e.take(16 * 1024).read_to_end(&mut buf);
            let _ = std::io::copy(e, &mut std::io::sink());
        }
        buf
    });
    let mut out = child.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(o) = out.as_mut() {
            let _ = o.take(MAX_OUTPUT).read_to_end(&mut buf);
            // Drain the rest so the child never blocks on a full pipe.
            let _ = std::io::copy(o, &mut std::io::sink());
        }
        buf
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break Some(st);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    if let Some(w) = writer {
        let _ = w.join();
    }
    let stdout = reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    match status {
        Some(st) => Ok(Output {
            success: st.success(),
            stdout,
            stderr,
        }),
        None => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "helper tool timed out",
        )),
    }
}

/// `%SystemRoot%\System32\<rel>`: Windows helpers are always resolved from there, never via PATH.
#[cfg(windows)]
pub(crate) fn system32(rel: &str) -> std::path::PathBuf {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    std::path::Path::new(&root).join("System32").join(rel)
}
