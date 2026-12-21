//! Mock build adapter used for M0 development, tests and resource benchmarks.
//!
//! It produces deterministic logs and a fake artifact with fixed-size buffers,
//! can be told to fail at a given stage, hold for a while (cancellation tests)
//! or run an *allowlisted* tool through the real runner. It never touches
//! Xcode, Apple services or credentials.

use async_trait::async_trait;
use jbb_orchestrator::{ArtifactKind, ArtifactOutput, Artifacts, BuildAdapter, BuildContext, BuildError, RunSpec};
use serde::Deserialize;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

pub const ADAPTER_NAME: &str = "mock";

const MAX_LINES: u32 = 10_000_000;
const MAX_LINE_BYTES: u32 = 16 * 1024;
const MAX_ARTIFACT_BYTES: u64 = 256 * 1024 * 1024;
const MAX_DELAY_MS: u32 = 3_600_000;
const WRITE_CHUNK: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum FailAt {
    Validate,
    Prepare,
    Build,
}

/// An allowlisted tool to execute during `build` (exercises the real runner).
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Exec {
    pub tool: String,
    #[serde(default)]
    pub args: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct MockOptions {
    pub lines: u32,
    pub line_bytes: u32,
    pub line_delay_ms: u32,
    pub stage_delay_ms: u32,
    /// Extra time to hold in `build` (cancellable).
    pub hold_ms: u32,
    pub fail_at: Option<FailAt>,
    pub artifact_bytes: u64,
    pub exec: Option<Exec>,
    /// Panic inside `build` to prove the agent survives adapter bugs.
    pub panic_in_build: bool,
}

impl Default for MockOptions {
    fn default() -> Self {
        Self {
            lines: 20,
            line_bytes: 80,
            line_delay_ms: 0,
            stage_delay_ms: 0,
            hold_ms: 0,
            fail_at: None,
            artifact_bytes: 4096,
            exec: None,
            panic_in_build: false,
        }
    }
}

impl MockOptions {
    /// Parses and bounds-checks adapter options (`null` means defaults).
    pub fn parse(value: &serde_json::Value) -> Result<Self, BuildError> {
        let opts: MockOptions = if value.is_null() {
            MockOptions::default()
        } else {
            serde_json::from_value(value.clone())
                .map_err(|e| BuildError::Invalid(format!("invalid mock adapter options: {e}")))?
        };
        let bad = |m: &str| Err(BuildError::Invalid(format!("invalid mock adapter options: {m}")));
        if opts.lines > MAX_LINES {
            return bad("lines is too large");
        }
        if opts.line_bytes > MAX_LINE_BYTES {
            return bad("line_bytes is too large");
        }
        if opts.artifact_bytes > MAX_ARTIFACT_BYTES {
            return bad("artifact_bytes is too large");
        }
        if opts.line_delay_ms > MAX_DELAY_MS || opts.stage_delay_ms > MAX_DELAY_MS || opts.hold_ms > MAX_DELAY_MS {
            return bad("a delay is too large");
        }
        Ok(opts)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct MockAdapter;

/// Sleeps for `ms`, returning early with `Cancelled` if the job is cancelled.
async fn pause(ctx: &BuildContext, ms: u32) -> Result<(), BuildError> {
    if ms == 0 {
        return ctx.check_cancelled();
    }
    tokio::select! {
        () = tokio::time::sleep(Duration::from_millis(u64::from(ms))) => Ok(()),
        () = ctx.cancel.cancelled() => Err(BuildError::Cancelled),
    }
}

fn maybe_fail(opts: &MockOptions, at: FailAt) -> Result<(), BuildError> {
    if opts.fail_at == Some(at) {
        let stage = format!("{at:?}").to_lowercase();
        return Err(if at == FailAt::Validate {
            BuildError::Invalid(format!("mock failure injected at {stage}"))
        } else {
            BuildError::failed("build_failed", format!("mock failure injected at {stage}"))
        });
    }
    Ok(())
}

#[async_trait]
impl BuildAdapter for MockAdapter {
    fn name(&self) -> &'static str {
        ADAPTER_NAME
    }

    async fn validate(&self, ctx: &BuildContext) -> Result<(), BuildError> {
        let opts = MockOptions::parse(&ctx.job.adapter_options)?;
        ctx.events.info("mock: validating job configuration").await;
        pause(ctx, opts.stage_delay_ms).await?;
        maybe_fail(&opts, FailAt::Validate)
    }

    async fn prepare(&self, ctx: &BuildContext) -> Result<(), BuildError> {
        let opts = MockOptions::parse(&ctx.job.adapter_options)?;
        ctx.events.info("mock: preparing workspace").await;
        pause(ctx, opts.stage_delay_ms).await?;
        maybe_fail(&opts, FailAt::Prepare)
    }

    async fn build(&self, ctx: &BuildContext) -> Result<Artifacts, BuildError> {
        let opts = MockOptions::parse(&ctx.job.adapter_options)?;
        if opts.panic_in_build {
            panic!("mock adapter panic requested by job options");
        }
        ctx.events
            .info(&format!(
                "mock: building {} {} ({})",
                ctx.job.manifest.project.bundle_id, ctx.job.version, ctx.job.build_number
            ))
            .await;

        for i in 0..opts.lines {
            ctx.check_cancelled()?;
            let mut line = format!("mock compile unit {}/{} ", i + 1, opts.lines);
            while line.len() < opts.line_bytes as usize {
                line.push('.');
            }
            line.truncate(opts.line_bytes.max(1) as usize);
            ctx.events.info(&line).await;
            if opts.line_delay_ms > 0 {
                pause(ctx, opts.line_delay_ms).await?;
            }
        }
        pause(ctx, opts.hold_ms).await?;
        maybe_fail(&opts, FailAt::Build)?;

        if let Some(exec) = &opts.exec {
            let spec = RunSpec::new(exec.tool.clone()).args(exec.args.clone());
            ctx.runner.run(spec, &ctx.events, &ctx.cancel).await?;
        }

        let name = format!(
            "{}-{}-{}.mock.ipa",
            ctx.job.project_id, ctx.job.version, ctx.job.build_number
        );
        let path = ctx.workspace.out_dir().join(name);
        write_fake_artifact(&path, opts.artifact_bytes, ctx).await?;
        ctx.events
            .info(&format!("mock: wrote artifact ({} bytes)", opts.artifact_bytes))
            .await;
        Ok(Artifacts {
            items: vec![ArtifactOutput {
                kind: ArtifactKind::Ipa,
                path,
            }],
        })
    }
}

/// Streams deterministic pseudo-random bytes using a fixed-size buffer.
async fn write_fake_artifact(path: &std::path::Path, bytes: u64, ctx: &BuildContext) -> Result<(), BuildError> {
    let mut file = tokio::fs::File::create(path).await?;
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15 ^ u64::from(ctx.job.build_number);
    let mut buf = vec![0u8; WRITE_CHUNK];
    let mut remaining = bytes;
    while remaining > 0 {
        ctx.check_cancelled()?;
        let n = remaining.min(WRITE_CHUNK as u64) as usize;
        for b in &mut buf[..n] {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *b = (state & 0xFF) as u8;
        }
        file.write_all(&buf[..n]).await?;
        remaining -= n as u64;
    }
    file.flush().await?;
    Ok(())
}

/// Mock adapter for tests of the snapshot path: it requires an uploaded
/// snapshot and logs every extracted file (`snapshot-file: <path>`) in `prepare`.
pub struct MockSnapshotAdapter;

pub const SNAPSHOT_ADAPTER_NAME: &str = "mock-snapshot";

#[async_trait]
impl BuildAdapter for MockSnapshotAdapter {
    fn name(&self) -> &'static str {
        SNAPSHOT_ADAPTER_NAME
    }

    fn requires_snapshot(&self) -> bool {
        true
    }

    async fn validate(&self, ctx: &BuildContext) -> Result<(), BuildError> {
        MockAdapter.validate(ctx).await
    }

    async fn prepare(&self, ctx: &BuildContext) -> Result<(), BuildError> {
        let mut stack = vec![ctx.workspace.src_dir()];
        let mut files = 0u32;
        while let Some(dir) = stack.pop() {
            let mut rd = tokio::fs::read_dir(&dir).await?;
            while let Some(entry) = rd.next_entry().await? {
                let path = entry.path();
                if entry.file_type().await?.is_dir() {
                    stack.push(path);
                } else {
                    files += 1;
                    if files <= 200 {
                        let rel = path.strip_prefix(ctx.workspace.src_dir()).unwrap_or(&path);
                        ctx.events
                            .info(&format!("snapshot-file: {}", rel.to_string_lossy().replace('\\', "/")))
                            .await;
                    }
                }
            }
        }
        ctx.events.info(&format!("snapshot-files: {files}")).await;
        MockAdapter.prepare(ctx).await
    }

    async fn build(&self, ctx: &BuildContext) -> Result<Artifacts, BuildError> {
        MockAdapter.build(ctx).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn defaults_when_null() {
        assert_eq!(
            MockOptions::parse(&serde_json::Value::Null).unwrap(),
            MockOptions::default()
        );
    }

    #[test]
    fn parses_and_bounds_options() {
        let o =
            MockOptions::parse(&json!({"lines": 5, "fail_at": "build", "exec": {"tool": "t", "args": ["a"]}})).unwrap();
        assert_eq!(o.lines, 5);
        assert_eq!(o.fail_at, Some(FailAt::Build));
        assert_eq!(o.exec.unwrap().tool, "t");
        for bad in [
            json!({"lines": 99_999_999u64}),
            json!({"line_bytes": 1_000_000}),
            json!({"artifact_bytes": 1u64 << 40}),
            json!({"hold_ms": 99_999_999u64}),
            json!({"unknown": 1}),
            json!({"fail_at": "never"}),
            json!("string"),
        ] {
            assert!(MockOptions::parse(&bad).is_err(), "{bad}");
        }
    }
}
