//! Cancellable, allowlisted subprocess runner (spec §9).
//!
//! * Programs are looked up by *name* in an operator-provided allowlist; there is
//!   no way to execute an arbitrary path or shell string.
//! * Arguments are an argv array (never shell-interpolated), the environment is
//!   cleared and set explicitly, and the working directory is confined to the
//!   job workspace.
//! * Each child runs in its own process group (Unix) / job object (Windows) so
//!   cancellation terminates the whole tree.
//! * stdout/stderr are read with a bounded line buffer, redacted and forwarded
//!   to the bounded [`EventSink`].

use crate::events::EventSink;
use crate::workspace::is_verbatim_drive_path;
use crate::workspace::strip_verbatim;
use jbb_core::LogLevel;
use jbb_core::paths::validate_relative_path;
use process_wrap::tokio::{ChildWrapper, CommandWrap, KillOnDrop};
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// How long to wait for output pipes to drain after the process exited.
const DRAIN_GRACE: Duration = Duration::from_secs(2);
const READ_BUFFER_BYTES: usize = 8 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum RunnerError {
    #[error("tool `{0}` is not on the allowlist")]
    ToolNotAllowed(String),
    #[error("working directory is invalid or outside the job workspace: {0}")]
    BadWorkingDirectory(String),
    #[error("failed to start `{tool}`: {source}")]
    Spawn { tool: String, source: io::Error },
    #[error("process I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("cancelled")]
    Cancelled,
    #[error("process timed out after {0:?}")]
    Timeout(Duration),
    #[error("`{tool}` exited with {}", describe_code(*.code))]
    NonZeroExit { tool: String, code: Option<i32> },
}

fn describe_code(code: Option<i32>) -> String {
    match code {
        Some(c) => format!("status {c}"),
        None => "a signal".to_string(),
    }
}

#[derive(Clone, Debug)]
pub struct RunSpec {
    /// Allowlist key, e.g. `xcodebuild`.
    pub tool: String,
    pub args: Vec<String>,
    /// Workspace-relative working directory (`.` for the workspace root).
    pub cwd: String,
    /// Complete environment; nothing is inherited from the agent.
    pub env: BTreeMap<String, String>,
    pub timeout: Option<Duration>,
}

impl RunSpec {
    pub fn new(tool: impl Into<String>) -> Self {
        Self {
            tool: tool.into(),
            args: Vec::new(),
            cwd: ".".to_string(),
            env: BTreeMap::new(),
            timeout: None,
        }
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args = args.into_iter().map(Into::into).collect();
        self
    }

    pub fn cwd(mut self, cwd: impl Into<String>) -> Self {
        self.cwd = cwd.into();
        self
    }

    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunOutcome {
    pub exit_code: i32,
}

/// Runner scoped to one job workspace.
#[derive(Clone)]
pub struct Runner {
    tools: Arc<HashMap<String, PathBuf>>,
    scope: PathBuf,
    kill_grace: Duration,
    /// Per-job scratch directory; becomes `TEMP`/`TMP` of children on Windows.
    scratch: Option<PathBuf>,
    /// Per-worker profile directory; becomes `USERPROFILE`/`APPDATA`/`LOCALAPPDATA` of children on Windows.
    profile_dir: Option<PathBuf>,
}

impl Runner {
    pub fn new(tools: Arc<HashMap<String, PathBuf>>, scope: PathBuf, kill_grace: Duration) -> Self {
        Self {
            tools,
            scope,
            kill_grace,
            scratch: None,
            profile_dir: None,
        }
    }

    /// Scratch directory exported as `TEMP`/`TMP` to children (Windows only; Unix adapters set `TMPDIR`).
    pub fn with_scratch(mut self, scratch: PathBuf) -> Self {
        self.scratch = Some(strip_verbatim(&scratch));
        self
    }

    /// Worker-private profile directory exported as `USERPROFILE`, `APPDATA` and `LOCALAPPDATA` to children
    /// (Windows only), so tools never touch the operator's real profile.
    pub fn with_profile_dir(mut self, dir: PathBuf) -> Self {
        self.profile_dir = Some(strip_verbatim(&dir));
        self
    }

    /// Whether `tool` is on the allowlist.
    pub fn allows(&self, tool: &str) -> bool {
        self.tools.contains_key(tool)
    }

    /// Program path of an allowlisted tool.
    pub fn tool_path(&self, tool: &str) -> Option<&Path> {
        self.tools.get(tool).map(PathBuf::as_path)
    }

    /// Sorted names of the allowlisted tools starting with `prefix` (e.g. `flutter@`).
    pub fn tools_with_prefix(&self, prefix: &str) -> Vec<String> {
        let mut v: Vec<String> = self.tools.keys().filter(|k| k.starts_with(prefix)).cloned().collect();
        v.sort();
        v
    }

    /// Runs `spec` to completion. Returns `Ok` only for exit status 0.
    pub async fn run(
        &self,
        spec: RunSpec,
        events: &EventSink,
        cancel: &CancellationToken,
    ) -> Result<RunOutcome, RunnerError> {
        self.run_inner(spec, events, cancel, None)
            .await
            .map(|(outcome, _)| outcome)
    }

    /// Like [`Runner::run`], but keeps at most `max_bytes` of the child's standard output and returns them instead of
    /// forwarding them to the event stream (stderr is still forwarded). For tools whose output the caller must
    /// parse, such as `bundletool dump manifest`. The remainder beyond `max_bytes` is discarded.
    pub async fn run_capture(
        &self,
        spec: RunSpec,
        events: &EventSink,
        cancel: &CancellationToken,
        max_bytes: usize,
    ) -> Result<Vec<u8>, RunnerError> {
        self.run_inner(spec, events, cancel, Some(max_bytes))
            .await
            .map(|(_, out)| out)
    }

    async fn run_inner(
        &self,
        spec: RunSpec,
        events: &EventSink,
        cancel: &CancellationToken,
        capture: Option<usize>,
    ) -> Result<(RunOutcome, Vec<u8>), RunnerError> {
        let program = strip_verbatim(
            self.tools
                .get(&spec.tool)
                .ok_or_else(|| RunnerError::ToolNotAllowed(spec.tool.clone()))?,
        );
        let cwd = self.resolve_cwd(&spec.cwd).await?;
        if cancel.is_cancelled() {
            return Err(RunnerError::Cancelled);
        }

        #[cfg(windows)]
        let baseline = {
            let (env, dirs) = windows_baseline_env(&spec.env, self.scratch.as_deref(), self.profile_dir.as_deref());
            for dir in dirs {
                // Best effort: a missing directory only affects tools that want to write there.
                let _ = tokio::fs::create_dir_all(dir).await;
            }
            env
        };
        let mut command = CommandWrap::with_new(&program, |c| {
            c.args(&spec.args)
                .current_dir(&cwd)
                .env_clear()
                .envs(&spec.env)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            #[cfg(windows)]
            for (key, value) in baseline {
                c.env(key, value);
            }
        });
        #[cfg(unix)]
        command.wrap(process_wrap::tokio::ProcessGroup::leader());
        #[cfg(windows)]
        command.wrap(process_wrap::tokio::JobObject);
        command.wrap(KillOnDrop);

        let mut child = command.spawn().map_err(|source| RunnerError::Spawn {
            tool: spec.tool.clone(),
            source,
        })?;

        // Buffer a little past the limit (the longest secret): the sink redacts a line before cutting it.
        let max_line = events.max_line_bytes().saturating_add(events.redaction_holdback());
        let captured: Arc<std::sync::Mutex<Vec<u8>>> = Arc::default();
        let stdout_pump = match (child.stdout().take(), capture) {
            (Some(s), None) => Some(spawn_pump(s, events.clone(), LogLevel::Info, max_line)),
            (Some(s), Some(limit)) => Some(tokio::spawn(collect_bounded(s, Arc::clone(&captured), limit))),
            (None, _) => None,
        };
        let pumps: Vec<JoinHandle<()>> = [
            stdout_pump,
            child
                .stderr()
                .take()
                .map(|s| spawn_pump(s, events.clone(), LogLevel::Warn, max_line)),
        ]
        .into_iter()
        .flatten()
        .collect();

        let timeout = async {
            match spec.timeout {
                Some(t) => tokio::time::sleep(t).await,
                None => std::future::pending::<()>().await,
            }
        };

        enum Exit {
            Status(io::Result<std::process::ExitStatus>),
            Cancelled,
            TimedOut,
        }
        let exit = tokio::select! {
            status = wait_leader(&mut child) => Exit::Status(status),
            () = cancel.cancelled() => Exit::Cancelled,
            () = timeout => Exit::TimedOut,
        };

        let result = match exit {
            Exit::Status(status) => {
                let status = status?;
                // The leader exited; sweep any stragglers it left in the group.
                let _ = child.start_kill();
                match status.code() {
                    Some(0) => Ok(RunOutcome { exit_code: 0 }),
                    code => Err(RunnerError::NonZeroExit {
                        tool: spec.tool.clone(),
                        code,
                    }),
                }
            }
            Exit::Cancelled => {
                self.terminate(&mut child).await;
                Err(RunnerError::Cancelled)
            }
            Exit::TimedOut => {
                self.terminate(&mut child).await;
                Err(RunnerError::Timeout(spec.timeout.unwrap_or_default()))
            }
        };

        // Let readers finish what is buffered; a grandchild that escaped the
        // group and still holds a pipe must not hang the job.
        for pump in pumps {
            let abort = pump.abort_handle();
            if tokio::time::timeout(DRAIN_GRACE, pump).await.is_err() {
                abort.abort();
            }
        }
        let out = std::mem::take(&mut *captured.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
        result.map(|outcome| (outcome, out))
    }

    async fn resolve_cwd(&self, cwd: &str) -> Result<PathBuf, RunnerError> {
        validate_relative_path(cwd).map_err(|e| RunnerError::BadWorkingDirectory(e.to_string()))?;
        let joined = self.scope.join(cwd);
        let canonical = tokio::fs::canonicalize(&joined)
            .await
            .map_err(|e| RunnerError::BadWorkingDirectory(format!("{cwd}: {e}")))?;
        let scope = tokio::fs::canonicalize(&self.scope).await?;
        if !canonical.starts_with(&scope) {
            return Err(RunnerError::BadWorkingDirectory(format!("{cwd} escapes the workspace")));
        }
        // Keep the verbatim form for the check above, but never hand `\\?\` to a child: cmd.exe rejects it.
        let plain = strip_verbatim(&canonical);
        if cfg!(windows) && is_verbatim_drive_path(&plain) {
            return Err(RunnerError::BadWorkingDirectory(format!(
                "workspace path too long for a Windows working directory ({} characters); \
                 use a shorter managed root such as C:\\jbb",
                plain.as_os_str().len()
            )));
        }
        Ok(plain)
    }

    /// Graceful stop of the whole process tree: SIGTERM + grace, then SIGKILL
    /// (Unix); job-object termination (Windows).
    async fn terminate(&self, child: &mut Box<dyn ChildWrapper>) {
        #[cfg(unix)]
        {
            let _ = child.signal(15); // SIGTERM to the process group
            let waited = tokio::time::timeout(self.kill_grace, child.wait()).await;
            // Always SIGKILL the group afterwards to catch survivors.
            let _ = child.start_kill();
            if waited.is_err() {
                let _ = child.wait().await;
            }
        }
        #[cfg(not(unix))]
        {
            let _ = self.kill_grace;
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(10), child.wait()).await;
        }
    }

    pub fn scope(&self) -> &Path {
        &self.scope
    }
}

/// Joins directories into a `PATH` value with the platform separator (`:` or `;`), so Windows drive
/// letters survive. Entries the platform cannot represent (containing the separator) are dropped.
pub fn join_path_dirs(dirs: &[PathBuf]) -> String {
    let ok: Vec<&PathBuf> = dirs
        .iter()
        .filter(|d| std::env::join_paths(std::iter::once(d)).is_ok())
        .collect();
    std::env::join_paths(ok)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Waits for the leader process only. On Windows the job-object wrapper's own `wait` blocks until the whole job
/// is empty, so a daemon left behind by a successful build would turn it into a timeout; the caller kills the job
/// afterwards instead.
async fn wait_leader(child: &mut Box<dyn ChildWrapper>) -> io::Result<std::process::ExitStatus> {
    #[cfg(windows)]
    {
        leaf(child.as_mut()).wait().await
    }
    #[cfg(not(windows))]
    {
        child.wait().await
    }
}

/// The innermost wrapper (the plain process), whose `wait` covers the leader alone.
#[cfg(windows)]
fn leaf(c: &mut dyn ChildWrapper) -> &mut dyn ChildWrapper {
    let same = std::ptr::addr_eq(c.inner() as *const dyn ChildWrapper, c as *const dyn ChildWrapper);
    if same { c } else { leaf(c.inner_mut()) }
}

/// Environment every Windows child needs to start at all, plus per-job/per-worker redirections of the
/// temp and profile directories. Explicit `spec_env` entries always win. Also returns the directories the
/// redirections point at, which the caller creates (no blocking I/O here).
#[cfg(windows)]
fn windows_baseline_env(
    spec_env: &BTreeMap<String, String>,
    scratch: Option<&Path>,
    profile: Option<&Path>,
) -> (Vec<(String, std::ffi::OsString)>, Vec<PathBuf>) {
    let has = |k: &str| spec_env.keys().any(|e| e.eq_ignore_ascii_case(k));
    let mut out: Vec<(String, std::ffi::OsString)> = Vec::new();
    // Copied from the agent's own environment when present, never invented.
    for key in [
        "SystemRoot",
        "windir",
        "ComSpec",
        "PATHEXT",
        "SystemDrive",
        "OS",
        "NUMBER_OF_PROCESSORS",
        "PROCESSOR_ARCHITECTURE",
        "PROCESSOR_IDENTIFIER",
        "PROCESSOR_LEVEL",
        "PROCESSOR_REVISION",
        "USERNAME",
        "HOMEDRIVE",
        "HOMEPATH",
        "ProgramData",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
        "CommonProgramFiles",
    ] {
        if !has(key)
            && let Some(v) = std::env::var_os(key)
        {
            out.push((key.to_string(), v));
        }
    }
    let temp = scratch
        .map(Path::to_path_buf)
        .or_else(|| spec_env.get("TMPDIR").map(PathBuf::from));
    if let Some(t) = temp {
        for key in ["TEMP", "TMP"] {
            if !has(key) {
                out.push((key.to_string(), strip_verbatim(&t).into_os_string()));
            }
        }
    }
    let mut dirs = Vec::new();
    if let Some(p) = profile {
        let wanted = [
            ("USERPROFILE", p.to_path_buf()),
            ("APPDATA", p.join("AppData").join("Roaming")),
            ("LOCALAPPDATA", p.join("AppData").join("Local")),
        ];
        for (key, dir) in wanted {
            // A directory the spec already redirects is not ours to create.
            if !has(key) {
                dirs.push(dir.clone());
                out.push((key.to_string(), dir.into_os_string()));
            }
        }
    }
    (out, dirs)
}

fn spawn_pump<R>(stream: R, sink: EventSink, level: LogLevel, max_line: usize) -> JoinHandle<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    // Windows tools (pod, flutter, xcodebuild-like progress) redraw with bare carriage returns; Unix keeps the
    // historical behaviour of ending lines at `\n` only.
    let split_cr = cfg!(windows);
    tokio::spawn(async move { pump_lines(stream, sink, level, max_line, split_cr).await })
}

/// Reads a stream to its end, keeping the first `limit` bytes in `sink` and discarding the rest.
async fn collect_bounded<R: AsyncRead + Unpin>(mut stream: R, sink: Arc<std::sync::Mutex<Vec<u8>>>, limit: usize) {
    use tokio::io::AsyncReadExt;
    let mut buf = vec![0u8; READ_BUFFER_BYTES];
    loop {
        match stream.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let mut out = sink.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let room = limit.saturating_sub(out.len());
                out.extend_from_slice(&buf[..n.min(room)]);
            }
        }
    }
}

/// Minimum time between two emitted `\r` redraw states; states in between are coalesced.
const REDRAW_INTERVAL: Duration = Duration::from_millis(250);

/// Index of the first byte that ends a line: `\n`, or (with `split_cr`) a bare `\r`.
pub(crate) fn line_break(buf: &[u8], split_cr: bool) -> Option<usize> {
    buf.iter().position(|b| *b == b'\n' || (split_cr && *b == b'\r'))
}

/// Line assembly state of one stream.
struct Lines {
    sink: EventSink,
    level: LogLevel,
    line: Vec<u8>,
    truncated: bool,
    /// Latest `\r` redraw state not yet emitted (older ones were superseded).
    pending: Option<(Vec<u8>, bool)>,
    last_emit: Option<tokio::time::Instant>,
}

impl Lines {
    async fn emit_now(&mut self, mut line: Vec<u8>, truncated: bool) {
        while line.last() == Some(&b'\r') {
            line.pop();
        }
        if !line.is_empty() {
            let mut text = String::from_utf8_lossy(&line).into_owned();
            if truncated {
                text.push_str(" …[line truncated]");
            }
            self.sink.log(self.level, &text).await;
        }
        self.last_emit = Some(tokio::time::Instant::now());
    }

    fn take_line(&mut self) -> (Vec<u8>, bool) {
        (std::mem::take(&mut self.line), std::mem::take(&mut self.truncated))
    }

    /// `\n` (or end of stream): a complete line. It supersedes any pending redraw state; an empty one (the `\n` of a
    /// `\r\n`) flushes it instead.
    async fn hard_break(&mut self) {
        let (line, truncated) = self.take_line();
        if line.is_empty() {
            self.flush_pending().await;
        } else {
            self.pending = None;
            self.emit_now(line, truncated).await;
        }
    }

    /// Bare `\r`: a redraw. Emitted at once if the last emission is old enough, otherwise held back (replacing
    /// the previous held state) until a newline, the end of the stream or a quiet period.
    async fn soft_break(&mut self) {
        let (line, truncated) = self.take_line();
        if line.is_empty() {
            return;
        }
        let due = self.last_emit.is_none_or(|t| t.elapsed() >= REDRAW_INTERVAL);
        if due {
            self.pending = None;
            self.emit_now(line, truncated).await;
        } else {
            self.pending = Some((line, truncated));
        }
    }

    async fn flush_pending(&mut self) {
        if let Some((line, truncated)) = self.pending.take() {
            self.emit_now(line, truncated).await;
        }
    }
}

/// Reads lines with a hard cap on buffered bytes per line; overlong lines are
/// truncated rather than accumulated. With `split_cr`, a bare `\r` ends a line too (progress redraws), at most
/// one state per [`REDRAW_INTERVAL`] being emitted.
pub(crate) async fn pump_lines<R: AsyncRead + Unpin>(
    stream: R,
    sink: EventSink,
    level: LogLevel,
    max_line: usize,
    split_cr: bool,
) {
    let mut reader = BufReader::with_capacity(READ_BUFFER_BYTES, stream);
    let mut st = Lines {
        sink,
        level,
        line: Vec::with_capacity(256),
        truncated: false,
        pending: None,
        last_emit: None,
    };
    loop {
        let filled = if st.pending.is_some() {
            tokio::time::timeout(REDRAW_INTERVAL, reader.fill_buf()).await.ok()
        } else {
            Some(reader.fill_buf().await)
        };
        let (consumed, brk) = {
            let buf = match filled {
                None => {
                    st.flush_pending().await;
                    continue;
                }
                Some(Ok(b)) if !b.is_empty() => b,
                _ => break,
            };
            let pos = line_break(buf, split_cr);
            let take = pos.unwrap_or(buf.len());
            let room = max_line.saturating_sub(st.line.len());
            if take > room {
                st.truncated = true;
            }
            st.line.extend_from_slice(&buf[..take.min(room)]);
            (pos.map_or(take, |p| p + 1), pos.map(|p| buf[p]))
        };
        reader.consume(consumed);
        match brk {
            Some(b'\r') => st.soft_break().await,
            Some(_) => st.hard_break().await,
            None => {}
        }
    }
    st.hard_break().await;
    st.flush_pending().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_line_splitting_ignores_bare_carriage_returns() {
        let buf = b"a\rb\rc\r\nd";
        assert_eq!(line_break(buf, false), Some(6), "only the newline ends a line");
        assert_eq!(
            line_break(buf, true),
            Some(1),
            "windows: the first bare \\r ends a line"
        );
        assert_eq!(line_break(b"no break", false), None);
        assert_eq!(line_break(b"no break", true), None);
        assert_eq!(line_break(b"x\r", false), None);
    }

    #[test]
    fn this_platform_splits_on_carriage_returns_only_on_windows() {
        // spawn_pump passes `cfg!(windows)`; pin the choice so a change is deliberate.
        assert_eq!(line_break(b"a\rb", cfg!(windows)).is_some(), cfg!(windows));
    }

    #[cfg(windows)]
    #[test]
    fn baseline_env_copies_only_what_the_agent_has_and_skips_overridden_profile_dirs() {
        let profile = PathBuf::from(r"C:\jbb\profile");
        let mut spec = BTreeMap::new();
        spec.insert("USERPROFILE".to_string(), r"D:\mine".to_string());
        let (env, dirs) = windows_baseline_env(&spec, None, Some(&profile));
        let get = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        for key in ["ProgramFiles", "ProgramData", "USERNAME", "CommonProgramFiles"] {
            assert_eq!(get(key), std::env::var_os(key), "{key}");
        }
        assert!(get("USERPROFILE").is_none(), "the spec wins");
        assert!(
            !dirs.contains(&profile),
            "no directory is created for an overridden variable"
        );
        assert!(dirs.contains(&profile.join("AppData").join("Roaming")));
        assert!(get("APPDATA").is_some() && get("LOCALAPPDATA").is_some());
    }
}
