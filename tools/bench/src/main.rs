//! Resource benchmark for the headless agent (spec §11 "Resource management").
//!
//! Starts the real `jbb-agent` binary with the mock adapter, then measures:
//!   * idle RSS,
//!   * peak/steady RSS while building jobs that emit very large logs and large
//!     artifacts while clients follow the event stream (one deliberately slow),
//!   * status-API latency under load,
//!   * event throughput and on-disk footprint.
//!
//! Budgets (idle <= 30 MiB, active <= 100 MiB) are *targets from the design
//! document*; numbers measured on Windows are indicative only and must be
//! re-measured on the macOS ARM64 worker.

use anyhow::{Context, Result, bail};
use clap::Parser;
use jbb_client::ApiClient;
use jbb_core::{JobState, Target};
use jbb_protocol::CreateJobRequest;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use tokio::task::JoinHandle;

const MIB: f64 = 1024.0 * 1024.0;
const IDLE_BUDGET_MIB: f64 = 30.0;
const ACTIVE_BUDGET_MIB: f64 = 100.0;

const MANIFEST: &str = r#"
schemaVersion: 1
project: {id: bench-app, name: Bench App, framework: native-ios, bundleId: com.example.bench}
build: {version: "1.0.0", entry: Bench.xcodeproj, scheme: Bench}
signing: {profileRef: local, mode: automatic}
distribution: {target: build}
"#;

#[derive(Parser)]
#[command(about = "Resource benchmark for jbb-agent")]
struct Args {
    /// Path to the jbb-agent binary. Built in release mode when omitted.
    #[arg(long)]
    agent: Option<PathBuf>,
    /// Seconds to sample the idle agent (the release gate uses 600).
    #[arg(long, default_value_t = 10)]
    idle_secs: u64,
    /// Jobs to run back to back.
    #[arg(long, default_value_t = 3)]
    jobs: u32,
    /// Log lines emitted per job.
    #[arg(long, default_value_t = 100_000)]
    lines: u32,
    #[arg(long, default_value_t = 120)]
    line_bytes: u32,
    /// Artifact size per job (streamed, never held in memory).
    #[arg(long, default_value_t = 64)]
    artifact_mib: u64,
    /// Concurrent event followers; the last one is artificially slow.
    #[arg(long, default_value_t = 2)]
    followers: u32,
    /// Also upload a source snapshot of this many MiB (random, incompressible)
    /// and measure agent memory while it streams to disk. 0 skips the phase.
    #[arg(long, default_value_t = 0)]
    snapshot_mib: u64,
    /// Exit non-zero when the design-document memory budgets are exceeded.
    #[arg(long)]
    check: bool,
    /// Also write the JSON report to this file.
    #[arg(long)]
    output: Option<PathBuf>,
}

#[derive(Default, Clone, Serialize)]
struct RssStats {
    samples: u64,
    min_mib: f64,
    mean_mib: f64,
    peak_mib: f64,
    last_mib: f64,
}

#[derive(Serialize)]
struct Report {
    host: String,
    agent: String,
    idle: RssStats,
    active: RssStats,
    jobs: u32,
    lines_per_job: u32,
    line_bytes: u32,
    artifact_mib: u64,
    events_total: u64,
    load_seconds: f64,
    events_per_second: f64,
    jobs_per_minute: f64,
    status_latency_ms: Latency,
    follower_events_seen: Vec<u64>,
    db_mib: f64,
    artifacts_mib: f64,
    budgets: Budgets,
    snapshot: Option<SnapshotReport>,
}

#[derive(Serialize)]
struct SnapshotReport {
    source_mib: u64,
    archive_mib: f64,
    upload_seconds: f64,
    upload_mib_per_second: f64,
    rss_before_mib: f64,
    rss_peak_mib: f64,
    rss_growth_mib: f64,
    budget_ok: bool,
}

#[derive(Serialize, Default)]
struct Latency {
    samples: usize,
    p50: f64,
    p95: f64,
    max: f64,
}

#[derive(Serialize)]
struct Budgets {
    idle_budget_mib: f64,
    active_budget_mib: f64,
    idle_ok: bool,
    active_ok: bool,
    note: &'static str,
}

fn find_agent(explicit: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        return Ok(p);
    }
    eprintln!("building jbb-agent (release)...");
    let out = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
        .args(["build", "--release", "-p", "jbb-agent", "--message-format=json"])
        .stderr(Stdio::inherit())
        .output()
        .context("run cargo")?;
    if !out.status.success() {
        bail!("cargo build failed");
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["reason"] == "compiler-artifact" && v["target"]["name"] == "jbb-agent")
        .find_map(|v| v["executable"].as_str().map(PathBuf::from))
        .context("agent executable not found in cargo output")
}

fn rss_mib(sys: &mut System, pid: Pid) -> Option<f64> {
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing().with_memory(),
    );
    sys.process(pid).map(|p| p.memory() as f64 / MIB)
}

/// Samples the agent's RSS until `stop` is set.
fn spawn_sampler(pid: Pid, stop: Arc<AtomicBool>) -> JoinHandle<RssStats> {
    tokio::task::spawn_blocking(move || {
        let mut sys = System::new().expect("sysinfo");
        let mut stats = RssStats {
            min_mib: f64::MAX,
            ..RssStats::default()
        };
        let mut sum = 0.0;
        while !stop.load(Ordering::Relaxed) {
            if let Some(mib) = rss_mib(&mut sys, pid) {
                stats.samples += 1;
                sum += mib;
                stats.min_mib = stats.min_mib.min(mib);
                stats.peak_mib = stats.peak_mib.max(mib);
                stats.last_mib = mib;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        stats.mean_mib = if stats.samples > 0 {
            sum / stats.samples as f64
        } else {
            0.0
        };
        if stats.samples == 0 {
            stats.min_mib = 0.0;
        }
        stats
    })
}

fn free_port() -> Result<u16> {
    let l = std::net::TcpListener::bind("127.0.0.1:0")?;
    Ok(l.local_addr()?.port())
}

fn dir_size(path: &Path) -> u64 {
    let mut total = 0;
    if let Ok(rd) = std::fs::read_dir(path) {
        for e in rd.flatten() {
            match e.metadata() {
                Ok(m) if m.is_dir() => total += dir_size(&e.path()),
                Ok(m) => total += m.len(),
                Err(_) => {}
            }
        }
    }
    total
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let agent = find_agent(args.agent.clone())?;
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("data");

    // Token for the benchmark client, created through the agent's own admin CLI.
    let out = Command::new(&agent)
        .args([
            "--root",
            root.to_str().context("utf8 path")?,
            "token",
            "create",
            "--name",
            "bench",
        ])
        .output()
        .context("create token")?;
    if !out.status.success() {
        bail!("token create failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    let token = String::from_utf8(out.stdout)?.trim().to_string();

    let port = free_port()?;
    let listen = format!("127.0.0.1:{port}");
    let mut child = Command::new(&agent)
        .args([
            "--root",
            root.to_str().context("utf8 path")?,
            "run",
            "--no-tls",
            "--listen",
            &listen,
            "--adapter",
            "mock",
            "--min-free-gib",
            "0",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("start agent")?;
    let pid = Pid::from_u32(child.id());
    let result = run_benchmark(&args, &agent, &root, &listen, &token, pid).await;
    let _ = child.kill();
    let _ = child.wait();
    let report = result?;

    let json = serde_json::to_string_pretty(&report)?;
    println!("{json}");
    if let Some(path) = &args.output {
        std::fs::write(path, &json)?;
    }
    eprintln!(
        "\nidle RSS   mean {:.1} MiB / peak {:.1} MiB   (budget {IDLE_BUDGET_MIB} MiB)  {}",
        report.idle.mean_mib,
        report.idle.peak_mib,
        if report.budgets.idle_ok { "OK" } else { "OVER BUDGET" }
    );
    eprintln!(
        "active RSS mean {:.1} MiB / peak {:.1} MiB   (budget {ACTIVE_BUDGET_MIB} MiB)  {}",
        report.active.mean_mib,
        report.active.peak_mib,
        if report.budgets.active_ok { "OK" } else { "OVER BUDGET" }
    );
    eprintln!(
        "{} events in {:.1}s = {:.0} events/s; status API p95 {:.1} ms (max {:.1} ms)",
        report.events_total,
        report.load_seconds,
        report.events_per_second,
        report.status_latency_ms.p95,
        report.status_latency_ms.max
    );
    if let Some(s) = &report.snapshot {
        eprintln!(
            "snapshot {} MiB -> {:.0} MiB archive uploaded in {:.1}s ({:.0} MiB/s); agent RSS {:.1} -> peak {:.1} MiB (+{:.1})  {}",
            s.source_mib,
            s.archive_mib,
            s.upload_seconds,
            s.upload_mib_per_second,
            s.rss_before_mib,
            s.rss_peak_mib,
            s.rss_growth_mib,
            if s.budget_ok { "OK" } else { "OVER BUDGET" }
        );
    }
    let snapshot_ok = report.snapshot.as_ref().is_none_or(|s| s.budget_ok);
    if args.check && !(report.budgets.idle_ok && report.budgets.active_ok && snapshot_ok) {
        bail!("memory budget exceeded");
    }
    Ok(())
}

/// Uploads a large incompressible snapshot and records how much the agent's
/// memory grows while it is streamed to disk (it must stay bounded, not scale
/// with the archive size).
async fn snapshot_phase(client: &ApiClient, mib: u64, pid: Pid) -> Result<SnapshotReport> {
    use std::io::Write;
    eprintln!("preparing a {mib} MiB random source file and packing it...");
    let dir = tempfile::tempdir()?;
    let src = dir.path().join("src");
    std::fs::create_dir_all(&src)?;
    {
        let mut f = std::io::BufWriter::new(std::fs::File::create(src.join("blob.bin"))?);
        let mut state: u64 = 0x2545_F491_4F6C_DD1D;
        let mut buf = vec![0u8; 1024 * 1024];
        for _ in 0..mib {
            for chunk in buf.chunks_mut(8) {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                let b = state.to_le_bytes();
                chunk.copy_from_slice(&b[..chunk.len()]);
            }
            f.write_all(&buf)?;
        }
        f.flush()?;
    }
    let archive = dir.path().join("s.tar.zst");
    let src2 = src.clone();
    let archive2 = archive.clone();
    let packed = tokio::task::spawn_blocking(move || {
        let opts = jbb_transfer::PackOptions {
            zstd_level: 1,
            ..jbb_transfer::PackOptions::default()
        };
        jbb_transfer::pack_dir(&src2, &archive2, &opts)
    })
    .await?
    .map_err(|e| anyhow::anyhow!("pack failed: {e}"))?;

    let req = CreateJobRequest {
        project_id: "bench-app".into(),
        target: Target::Build,
        version: None,
        build_number: None,
        snapshot_sha256: None,
        adapter_options: None,
    };
    let (job, _) = client.create_job("bench-snapshot", &req).await?;

    let mut probe = System::new().expect("sysinfo");
    let before = rss_mib(&mut probe, pid).unwrap_or(0.0);
    let stop = Arc::new(AtomicBool::new(false));
    let sampler = spawn_sampler(pid, stop.clone());
    let started = Instant::now();
    client
        .upload_snapshot(job.id, &archive, &packed.sha256, packed.compressed_bytes)
        .await?;
    let upload_seconds = started.elapsed().as_secs_f64();
    stop.store(true, Ordering::Relaxed);
    let stats = sampler.await?;
    // Abandon the job: cancelling a CREATED job also deletes the stored archive.
    client.cancel(job.id).await?;

    let archive_mib = packed.compressed_bytes as f64 / MIB;
    Ok(SnapshotReport {
        source_mib: mib,
        archive_mib,
        upload_seconds,
        upload_mib_per_second: archive_mib / upload_seconds.max(0.001),
        rss_before_mib: before,
        rss_peak_mib: stats.peak_mib,
        rss_growth_mib: stats.peak_mib - before,
        budget_ok: stats.peak_mib <= ACTIVE_BUDGET_MIB,
    })
}

async fn run_benchmark(args: &Args, agent: &Path, root: &Path, listen: &str, token: &str, pid: Pid) -> Result<Report> {
    let client = ApiClient::new(&format!("http://{listen}"), token)?;
    // Wait for the agent to come up.
    let started = Instant::now();
    loop {
        if client.health().await.is_ok() {
            break;
        }
        if started.elapsed() > Duration::from_secs(30) {
            bail!("agent did not start");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    client.register_project(MANIFEST).await?;
    // Let start-up allocations settle before measuring.
    tokio::time::sleep(Duration::from_secs(1)).await;

    // ---- idle ----
    eprintln!("sampling idle RSS for {}s...", args.idle_secs);
    let stop = Arc::new(AtomicBool::new(false));
    let sampler = spawn_sampler(pid, stop.clone());
    tokio::time::sleep(Duration::from_secs(args.idle_secs.max(1))).await;
    stop.store(true, Ordering::Relaxed);
    let idle = sampler.await?;

    // ---- load ----
    eprintln!(
        "running {} jobs x {} log lines + {} MiB artifacts...",
        args.jobs, args.lines, args.artifact_mib
    );
    let stop = Arc::new(AtomicBool::new(false));
    let sampler = spawn_sampler(pid, stop.clone());
    let load_started = Instant::now();

    let options = serde_json::json!({
        "lines": args.lines,
        "line_bytes": args.line_bytes,
        "artifact_bytes": args.artifact_mib * 1024 * 1024,
    });
    let mut job_ids = Vec::new();
    for i in 0..args.jobs {
        let req = CreateJobRequest {
            project_id: "bench-app".into(),
            target: Target::Build,
            version: None,
            build_number: None,
            snapshot_sha256: None,
            adapter_options: Some(options.clone()),
        };
        let (job, _) = client.create_job(&format!("bench-{i}"), &req).await?;
        client.commit_job(job.id, None).await?;
        job_ids.push(job.id);
    }

    // Followers: all but the last read at full speed; the last one is slow.
    let mut followers = Vec::new();
    for f in 0..args.followers {
        let c = client.clone();
        let ids = job_ids.clone();
        let slow = f + 1 == args.followers && args.followers > 1;
        followers.push(tokio::spawn(async move {
            let mut seen = 0u64;
            for id in ids {
                let _ = c
                    .follow_events(id, 0, Duration::from_millis(if slow { 400 } else { 50 }), |_| seen += 1)
                    .await;
            }
            seen
        }));
    }

    // Status latency while the agent is busy.
    let lat_client = client.clone();
    let lat_stop = stop.clone();
    let latency_task = tokio::spawn(async move {
        let mut samples = Vec::new();
        while !lat_stop.load(Ordering::Relaxed) {
            let t = Instant::now();
            if lat_client.worker().await.is_ok() {
                samples.push(t.elapsed().as_secs_f64() * 1000.0);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        samples
    });

    let mut events_total = 0u64;
    for id in &job_ids {
        loop {
            let job = client.job(*id).await?;
            if job.state.is_terminal() {
                if job.state != JobState::Completed {
                    bail!("job {id} ended as {} ({:?})", job.state, job.error_message);
                }
                events_total += job.last_event_seq;
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
    let load_seconds = load_started.elapsed().as_secs_f64();
    let mut follower_events_seen = Vec::new();
    for f in followers {
        follower_events_seen.push(f.await?);
    }
    stop.store(true, Ordering::Relaxed);
    let active = sampler.await?;
    let mut lat = latency_task.await?;
    lat.sort_by(f64::total_cmp);

    let status_latency_ms = Latency {
        samples: lat.len(),
        p50: percentile(&lat, 0.5),
        p95: percentile(&lat, 0.95),
        max: lat.last().copied().unwrap_or(0.0),
    };
    let snapshot = if args.snapshot_mib > 0 {
        Some(snapshot_phase(&client, args.snapshot_mib, pid).await?)
    } else {
        None
    };
    let idle_ok = idle.peak_mib <= IDLE_BUDGET_MIB;
    let active_ok = active.peak_mib <= ACTIVE_BUDGET_MIB;
    let _ = agent;
    Ok(Report {
        host: format!(
            "{} {}",
            System::name().unwrap_or_default(),
            System::os_version().unwrap_or_default()
        ),
        agent: agent.display().to_string(),
        idle,
        active,
        jobs: args.jobs,
        lines_per_job: args.lines,
        line_bytes: args.line_bytes,
        artifact_mib: args.artifact_mib,
        events_total,
        load_seconds,
        events_per_second: events_total as f64 / load_seconds.max(0.001),
        jobs_per_minute: f64::from(args.jobs) / (load_seconds / 60.0).max(0.0001),
        status_latency_ms,
        follower_events_seen,
        db_mib: dir_size(&root.join("db")) as f64 / MIB,
        artifacts_mib: dir_size(&root.join("artifacts")) as f64 / MIB,
        snapshot,
        budgets: Budgets {
            idle_budget_mib: IDLE_BUDGET_MIB,
            active_budget_mib: ACTIVE_BUDGET_MIB,
            idle_ok,
            active_ok,
            note: "RSS here is the OS-reported resident/working-set size of the agent process only (children excluded). Budgets are design targets; re-measure on the macOS ARM64 worker.",
        },
    })
}
