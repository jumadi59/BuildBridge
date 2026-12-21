//! `jbb`: command line client for Jumbox Build Bridge.
//!
//! Human-readable progress goes to stderr; with `--json`, machine-readable
//! results go to stdout. Exit codes follow the design document §12.

use clap::{Parser, Subcommand};
use jbb_client::outbox::{self, Entry, Limits, Outbox, Outcome, SnapshotMeta};
use jbb_client::{ApiClient, ClientError, Profile, ProfileStore};
use jbb_core::{BuildNumberSpec, JobId, JobState, Target};
use jbb_protocol::{CheckStatus, CreateJobRequest, EventView, JobView, RetryStage};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

mod chain;

/// Exit codes (spec §12).
mod exit {
    pub const SUCCESS: u8 = 0;
    pub const FAILURE: u8 = 1;
    pub const INVALID_INPUT: u8 = 2;
    pub const WORKER_UNAVAILABLE: u8 = 3;
    pub const PREFLIGHT_FAILED: u8 = 4;
    pub const BUILD_FAILED: u8 = 5;
    pub const UPLOAD_FAILED: u8 = 6;
    pub const NEEDS_ACTION: u8 = 7;
    pub const CANCELLED: u8 = 8;
}

#[derive(Parser)]
#[command(name = "jbb", version, about = "Jumbox Build Bridge CLI")]
struct Cli {
    /// Worker base URL.
    #[arg(long, env = "JBB_URL", default_value = "http://127.0.0.1:7878", global = true)]
    url: String,
    /// File containing the API token (alternatively set JBB_TOKEN). Tokens are
    /// deliberately not accepted as a flag: they would show up in process lists.
    #[arg(long, env = "JBB_TOKEN_FILE", global = true)]
    token_file: Option<PathBuf>,
    /// Use a saved worker profile (see `worker pair`); overrides --url and the token options.
    #[arg(long, env = "JBB_PROFILE", global = true)]
    profile: Option<String>,
    /// Where profiles are stored (default: per-user config directory).
    #[arg(long, env = "JBB_CONFIG_DIR", global = true)]
    config_dir: Option<PathBuf>,
    /// Print machine-readable JSON on stdout.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum UnityCommand {
    /// Install the batch-mode exporter script into a Unity project (the only change made to it).
    Install {
        /// Unity project directory.
        #[arg(default_value = ".")]
        path: PathBuf,
    },
}

// The `build` variant carries every flag of the command; clap needs them inline.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
enum Command {
    /// Worker information.
    Worker {
        #[command(subcommand)]
        action: WorkerCommand,
    },
    /// Validate a buildbridge.yaml without contacting the worker.
    Validate {
        #[arg(default_value = ".")]
        path: PathBuf,
    },
    /// Submit a build.
    Build {
        /// Project directory (or manifest file).
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Platform to build for. Taken from the manifest (`build.platform`, default ios); if given it must match.
        #[arg(long)]
        target: Option<String>,
        /// Distribution: `none` (build only) or `testflight` (upload + internal group).
        #[arg(long, default_value = "none")]
        deploy: String,
        #[arg(long)]
        version: Option<String>,
        /// `auto` or a positive integer.
        #[arg(long)]
        build_number: Option<String>,
        /// Adapter specific JSON options (development/testing).
        #[arg(long)]
        adapter_options: Option<String>,
        /// Unity: use this already exported Xcode project instead of running the Unity Editor.
        #[arg(long)]
        unity_export_dir: Option<PathBuf>,
        /// Unity: path to the Editor executable (default: the Hub install matching ProjectVersion.txt).
        #[arg(long)]
        unity_editor: Option<PathBuf>,
        /// Wait for the job to finish and exit with its status.
        #[arg(long)]
        wait: bool,
        /// If the worker cannot be reached, keep the build (with a snapshot of the source taken now) in the
        /// offline queue and send it later with `jbb queue flush`. Needs --profile. With --chain only stage 1 (the
        /// export on --export-profile) is queued; stage 2 is never started from the queue.
        #[arg(long)]
        queue: bool,
        /// Unity iOS: run the Unity export on another worker (--export-profile) and build the downloaded Xcode
        /// project on this Mac (--profile), as two chained jobs.
        #[arg(long)]
        chain: bool,
        /// With --chain: the worker profile that runs the Unity Editor (stage 1, export-ios).
        #[arg(long, env = "JBB_EXPORT_PROFILE")]
        export_profile: Option<String>,
        /// With --chain: continue the chain with this id (or a unique prefix of it) from where it stopped.
        #[arg(long, requires = "chain", value_name = "CHAIN_ID")]
        resume: Option<String>,
        /// With --resume: run a failed or cancelled stage again as a new job (the build reuses the kept export).
        #[arg(long, requires = "resume", value_parser = ["export", "build"])]
        retry_stage: Option<String>,
        /// With --chain: keep the downloaded export after a successful build.
        #[arg(long, requires = "chain")]
        keep_export: bool,
        /// With --chain: submit stage 1 and return; continue with --resume.
        #[arg(long, requires = "chain")]
        detach: bool,
    },
    /// Chains made by `build --chain`.
    Chain {
        #[command(subcommand)]
        action: ChainCommand,
    },
    /// Unity helpers (the Editor runs on this machine, never on the worker).
    Unity {
        #[command(subcommand)]
        action: UnityCommand,
    },
    /// Builds waiting for a worker that was out of reach (see `build --queue`).
    Queue {
        #[command(subcommand)]
        action: QueueCommand,
    },
    /// Job history.
    Jobs {
        #[command(subcommand)]
        action: JobsCommand,
    },
    /// Show job logs.
    Logs {
        id: String,
        #[arg(long, short)]
        follow: bool,
        /// Only events after this sequence number.
        #[arg(long, default_value_t = 0)]
        after: u64,
    },
    /// Cancel a job.
    Cancel { id: String },
    /// Retry an interrupted, failed or cancelled job.
    Retry {
        id: String,
        /// `upload`: send the stored IPA again (same build number). `build`: rebuild as a new job.
        /// Default: upload if a testflight IPA is stored and was not rejected, else build; interrupted jobs are re-queued.
        #[arg(long, value_parser = ["upload", "build"])]
        stage: Option<String>,
    },
    /// Continue a TestFlight job that is waiting (NEEDS_ACTION, UPLOAD_UNCERTAIN, or pending at Apple).
    Resume {
        id: String,
        /// Send the IPA again when Apple has no record of the build (UPLOAD_UNCERTAIN only).
        #[arg(long)]
        reupload: bool,
        /// Wait for the job to settle and exit with its status.
        #[arg(long)]
        wait: bool,
    },
    /// Send the build of a finished TestFlight job (TESTFLIGHT_READY) to App Store review.
    ///
    /// Without --confirm nothing changes at Apple: the checks run and the steps are listed.
    /// Prepare the App Store version (metadata, screenshots, review info) in App Store Connect first;
    /// the release type is forced to MANUAL, so an approved version waits for you to press Release.
    Release {
        id: String,
        /// "What's New" text for every localization of the version.
        #[arg(long)]
        whats_new: Option<String>,
        /// Really submit for review. This cannot be undone from here.
        #[arg(long)]
        confirm: bool,
    },
    /// Show the Apple-side progress of a TestFlight job.
    Deployment { id: String },
    /// Build artifacts.
    Artifacts {
        #[command(subcommand)]
        action: ArtifactsCommand,
    },
    /// Disk usage, backup and cleanup of the worker.
    Storage {
        #[command(subcommand)]
        action: StorageCommand,
    },
}

#[derive(Subcommand)]
enum WorkerCommand {
    Status,
    /// Run the worker's environment checks (exit 4 when one fails).
    Doctor,
    /// Find workers announced on this network (mDNS).
    Discover,
    /// Pair with a worker over HTTPS and save a profile.
    ///
    /// Easiest: `jbb worker pair --code XXXX-XXXX` (the code `jbb-agent pair-code create` printed, valid 2 minutes); the worker
    /// address is found automatically when exactly one is on the network (otherwise add `--url`).
    /// Advanced (older method): `--fingerprint <sha256>` pins the CA by hand together with `--code`.
    Pair {
        /// SHA-256 fingerprint of the worker CA (colons allowed).
        #[arg(long, requires = "code")]
        fingerprint: Option<String>,
        /// One-time pairing code.
        #[arg(long)]
        code: Option<String>,
        /// Name to save the profile under.
        #[arg(long = "name", default_value = "default")]
        profile_name: String,
    },
    /// List saved worker profiles.
    Profiles,
    /// Point a saved profile at a new address (the worker's IP changed, or switch to a name).
    ///
    /// Keeps the token, the pinned CA and the client identity, so no new pairing and no
    /// `jbb-agent access grant` is needed. The new address is checked against the worker first.
    SetUrl {
        /// Profile to change (see `jbb worker profiles`).
        profile: String,
        /// New address, e.g. https://build-mac.local:7878
        url: String,
        /// Save without contacting the worker.
        #[arg(long)]
        no_check: bool,
    },
}

#[derive(Subcommand)]
enum ChainCommand {
    /// All chains on this machine.
    List,
    /// One chain: phase, jobs, the failure if any.
    Show { id: String },
    /// Delete a chain and its kept export.
    Remove {
        id: String,
        /// Also when a job of the chain may still be running.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum QueueCommand {
    /// Show what is waiting, how much disk it uses and when it expires.
    List,
    /// Send what is waiting for the worker of --profile, now.
    Flush {
        /// Also send entries past their lifetime (they are otherwise kept, not sent).
        #[arg(long)]
        send_expired: bool,
    },
    /// Keep running and send whenever the worker is reachable (Ctrl-C to stop).
    Watch {
        /// Seconds between checks.
        #[arg(long, default_value_t = 30)]
        interval: u64,
        #[arg(long)]
        send_expired: bool,
    },
    /// Delete a queued build and its snapshot.
    Remove { id: String },
    /// Put a build the worker refused back in the queue.
    Retry { id: String },
}

#[derive(Subcommand)]
enum JobsCommand {
    List {
        #[arg(long)]
        state: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
    Show {
        id: String,
    },
}

#[derive(Subcommand)]
enum StorageCommand {
    /// Disk use, artifact backup counts and whether the backup destination is usable.
    Status,
    /// Copy artifacts and a database snapshot to the worker's backup destination now.
    Backup,
    /// Show the cleanup plan; add `--apply` to carry it out (nothing is deleted without it).
    Prune {
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Subcommand)]
enum ArtifactsCommand {
    List {
        id: String,
    },
    /// Download and verify every artifact of a job.
    Pull {
        id: String,
        #[arg(long, short, default_value = ".")]
        out: PathBuf,
    },
}

#[derive(Debug)]
struct CliError {
    code: u8,
    message: String,
}

type CliResult<T = u8> = Result<T, CliError>;

impl CliError {
    fn new(code: u8, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn invalid(message: impl Into<String>) -> Self {
        Self::new(exit::INVALID_INPUT, message)
    }
}

impl From<ClientError> for CliError {
    fn from(err: ClientError) -> Self {
        let code = match &err {
            ClientError::Transport(_) => exit::WORKER_UNAVAILABLE,
            ClientError::Api { status, envelope } => match (*status, envelope.code.as_str()) {
                (401 | 403, _) => exit::WORKER_UNAVAILABLE,
                (
                    _,
                    "adapter_unavailable"
                    | "preflight_failed"
                    | "disk_low"
                    | "unsupported_target"
                    | "apple_rejected"
                    | "build_number_taken",
                ) => exit::PREFLIGHT_FAILED,
                (_, "apple_unavailable") => exit::WORKER_UNAVAILABLE,
                (500.., _) => exit::FAILURE,
                _ => exit::INVALID_INPUT,
            },
            ClientError::InvalidInput(_) => exit::INVALID_INPUT,
            ClientError::Io(_) | ClientError::Integrity(_) | ClientError::Unexpected(_) => exit::FAILURE,
        };
        let mut message = err.to_string();
        if err.is_auth() && !err.is_forbidden() {
            message.push_str(" - check JBB_TOKEN / --token-file");
        }
        Self { code, message }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: cannot start runtime: {e}");
            return ExitCode::from(exit::FAILURE);
        }
    };
    match runtime.block_on(run(cli)) {
        Ok(code) => ExitCode::from(code),
        Err(err) => {
            eprintln!("error: {}", err.message);
            ExitCode::from(err.code)
        }
    }
}

fn load_token(cli: &Cli) -> CliResult<String> {
    if let Some(path) = &cli.token_file {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| CliError::invalid(format!("cannot read token file {}: {e}", path.display())))?;
        return Ok(raw.trim().to_string());
    }
    std::env::var("JBB_TOKEN").map(|t| t.trim().to_string()).map_err(|_| {
        CliError::new(
            exit::WORKER_UNAVAILABLE,
            "no API token: set JBB_TOKEN or pass --token-file",
        )
    })
}

fn store(cli: &Cli) -> ProfileStore {
    // An explicit --config-dir keeps everything (token included) in that directory; the default
    // location uses the OS secret store where there is one (the macOS Keychain).
    match cli.config_dir.clone() {
        Some(dir) => ProfileStore::new(dir),
        None => ProfileStore::for_user(ProfileStore::default_dir()),
    }
}

/// The client for the saved profile `name` (a chain talks to two workers, so it cannot use `--profile` alone).
fn client_for(cli: &Cli, name: &str) -> CliResult<ApiClient> {
    let (profile, token) = store(cli).load(name)?;
    Ok(profile.client(&token)?)
}

fn client(cli: &Cli) -> CliResult<ApiClient> {
    if let Some(name) = &cli.profile {
        return client_for(cli, name);
    }
    Ok(ApiClient::new(&cli.url, &load_token(cli)?)?)
}

fn parse_id(raw: &str) -> CliResult<JobId> {
    raw.parse()
        .map_err(|_| CliError::invalid(format!("`{raw}` is not a valid job id")))
}

/// Strips terminal control sequences from text that came from the network.
fn printable(text: &str) -> String {
    text.chars().filter(|c| !c.is_control() || *c == '\t').collect()
}

fn print_json<T: Serialize>(value: &T) {
    match serde_json::to_string(value) {
        Ok(s) => println!("{s}"),
        Err(e) => eprintln!("error: cannot encode output: {e}"),
    }
}

fn format_event(e: &EventView) -> String {
    let time = e
        .time
        .split_once('T')
        .map_or(e.time.as_str(), |(_, t)| t)
        .trim_end_matches('Z');
    format!(
        "{:>5} {time} {:<15} {:<5} {}",
        e.seq,
        e.stage,
        e.level,
        printable(&e.message)
    )
}

/// Maps a finished job to the documented exit code.
fn exit_for_job(job: &JobView) -> u8 {
    match job.state {
        JobState::Completed | JobState::TestflightReady => exit::SUCCESS,
        JobState::Cancelled => exit::CANCELLED,
        // Waiting for a person, or Apple is still busy: resume later with `jbb resume`.
        JobState::NeedsAction | JobState::AppleProcessing | JobState::Distributing => exit::NEEDS_ACTION,
        JobState::UploadUncertain => exit::UPLOAD_FAILED,
        JobState::Failed => match job.error_code.as_deref() {
            Some("preflight_failed" | "disk_low" | "adapter_unavailable") => exit::PREFLIGHT_FAILED,
            Some("upload_failed" | "apple_rejected" | "apple_unavailable") => exit::UPLOAD_FAILED,
            _ => exit::BUILD_FAILED,
        },
        // Interrupted jobs need an explicit retry; surface as a build failure.
        JobState::Interrupted => exit::BUILD_FAILED,
        _ => exit::FAILURE,
    }
}

fn print_job(job: &JobView, json: bool) {
    if json {
        print_json(job);
        return;
    }
    println!(
        "{}  {:<16} {} {} (build {}){}",
        job.id,
        job.state,
        job.project_id,
        job.version,
        job.build_number.map_or("-".to_string(), |n| n.to_string()),
        job.error_message
            .as_deref()
            .map_or(String::new(), |m| format!("  error: {}", printable(m)))
    );
}

async fn run(cli: Cli) -> CliResult {
    match &cli.command {
        Command::Validate { path } => validate(path, cli.json),
        Command::Worker {
            action: WorkerCommand::Status,
        } => {
            let info = client(&cli)?.worker().await?;
            if cli.json {
                print_json(&info);
            } else {
                println!("{} v{} (protocol {})", info.name, info.version, info.protocol_version);
                println!(
                    "adapters: {}",
                    if info.adapters.is_empty() {
                        "none".into()
                    } else {
                        info.adapters.join(", ")
                    }
                );
                println!("queue: {} queued, {} active", info.queue.queued, info.queue.active);
                if let Some(free) = info.disk_free_bytes {
                    println!("disk free: {} GiB", free / (1024 * 1024 * 1024));
                }
                println!("uptime: {}s", info.uptime_secs);
                if let Some(mode) = &info.network_mode {
                    println!("network mode: {mode}");
                }
            }
            Ok(exit::SUCCESS)
        }
        Command::Worker {
            action:
                WorkerCommand::Pair {
                    fingerprint,
                    code,
                    profile_name,
                },
        } => {
            // Without an explicit address, use the one worker announced on the network.
            let mut url = cli.url.clone();
            if url == "http://127.0.0.1:7878" {
                let found = jbb_client::discover_workers(4).await?;
                match found.as_slice() {
                    [one] => {
                        eprintln!("Found worker `{}` at {}", one.name, one.url);
                        url = one.url.clone();
                    }
                    [] => {
                        return Err(CliError::invalid(
                            "no worker found on this network; add --url https://<address>:7878",
                        ));
                    }
                    many => {
                        let list: Vec<String> = many.iter().map(|w| format!("{} ({})", w.name, w.url)).collect();
                        return Err(CliError::invalid(format!(
                            "several workers found: {}; choose one with --url",
                            list.join(", ")
                        )));
                    }
                }
            }
            let paired = match (fingerprint, code) {
                (_, None) => return Err(CliError::invalid("give the pairing code: --code XXXX-XXXX")),
                (Some(f), Some(c)) => jbb_client::pair(&url, f, c).await?,
                (None, Some(c)) => jbb_client::pair_with_code(&url, c).await?,
            };
            let profile = Profile {
                name: profile_name.clone(),
                url: url.trim_end_matches('/').to_string(),
                ca_pem: Some(paired.ca_pem.clone()),
                fingerprint: Some(paired.fingerprint.clone()),
            };
            store(&cli).save(&profile, &paired.token)?;
            eprintln!(
                "Paired with worker `{}` as client `{}`. Saved profile `{profile_name}`; use --profile {profile_name} (or JBB_PROFILE).",
                paired.worker_name, paired.client_name
            );
            if cli.json {
                print_json(&serde_json::json!({
                    "profile": profile_name,
                    "url": profile.url,
                    "fingerprint": paired.fingerprint,
                    "worker": paired.worker_name,
                    "client": paired.client_name,
                }));
            }
            Ok(exit::SUCCESS)
        }
        Command::Worker {
            action: WorkerCommand::Discover,
        } => {
            let found = jbb_client::discover_workers(4).await?;
            if cli.json {
                print_json(&found);
            } else if found.is_empty() {
                println!("no workers found on this network");
            } else {
                for w in &found {
                    println!("{}\t{}", w.name, w.url);
                }
            }
            Ok(exit::SUCCESS)
        }
        Command::Worker {
            action: WorkerCommand::Doctor,
        } => {
            let report = client(&cli)?.doctor().await?;
            if cli.json {
                print_json(&report);
            } else {
                for c in &report.checks {
                    let mark = match c.status {
                        CheckStatus::Pass => "ok  ",
                        CheckStatus::Warn => "warn",
                        CheckStatus::Fail => "FAIL",
                    };
                    println!("[{mark}] {}: {}", c.name, c.message);
                    if let (CheckStatus::Fail, Some(h)) = (c.status, &c.hint) {
                        println!("       hint: {h}");
                    }
                }
            }
            Ok(if report.ok {
                exit::SUCCESS
            } else {
                exit::PREFLIGHT_FAILED
            })
        }
        Command::Worker {
            action: WorkerCommand::Profiles,
        } => {
            let profiles = store(&cli).list()?;
            if cli.json {
                print_json(&profiles);
            } else {
                for p in &profiles {
                    println!("{}  {}  {}", p.name, p.url, p.fingerprint.as_deref().unwrap_or("-"));
                }
            }
            Ok(exit::SUCCESS)
        }
        Command::Worker {
            action: WorkerCommand::SetUrl { profile, url, no_check },
        } => {
            let st = store(&cli);
            let (old, token) = st.load(profile)?;
            let new_url = url.trim().trim_end_matches('/').to_string();
            if !*no_check {
                // Same pinned CA, new address: proves the address is this worker before the token goes there.
                let candidate = Profile {
                    url: new_url.clone(),
                    ..old.clone()
                };
                let info = candidate.client(&token)?.worker().await.map_err(|e| {
                    let mut err = CliError::from(e);
                    err.message
                        .push_str(" (nothing was changed; check the address, or use --no-check to save it anyway)");
                    err
                })?;
                eprintln!("Reached worker `{}` at {new_url}.", info.name);
            }
            let saved = st.set_url(profile, url)?;
            eprintln!("Profile `{profile}`: {} -> {}", old.url, saved.url);
            if cli.json {
                print_json(&serde_json::json!({ "profile": profile, "old": old.url, "url": saved.url }));
            }
            Ok(exit::SUCCESS)
        }
        Command::Build {
            path,
            target,
            deploy,
            version,
            build_number,
            adapter_options,
            unity_export_dir,
            unity_editor,
            wait,
            queue,
            chain,
            export_profile,
            resume,
            retry_stage,
            keep_export,
            detach,
        } => {
            if *chain {
                return chain_build(
                    &cli,
                    ChainArgs {
                        path,
                        target: target.as_deref(),
                        deploy,
                        version: version.as_deref(),
                        build_number: build_number.as_deref(),
                        export_profile: export_profile.as_deref(),
                        resume: resume.as_deref(),
                        retry_stage: retry_stage.as_deref(),
                        keep_export: *keep_export,
                        detach: *detach,
                        queue: *queue,
                        unity_flags: unity_export_dir.is_some() || unity_editor.is_some() || adapter_options.is_some(),
                    },
                )
                .await;
            }
            build(
                &cli,
                BuildArgs {
                    queue: *queue,
                    path,
                    target: target.as_deref(),
                    deploy,
                    version: version.as_deref(),
                    build_number: build_number.as_deref(),
                    adapter_options: adapter_options.as_deref(),
                    unity_export_dir: unity_export_dir.as_deref(),
                    unity_editor: unity_editor.as_deref(),
                    wait: *wait,
                },
            )
            .await
        }
        Command::Unity {
            action: UnityCommand::Install { path },
        } => {
            let dest = jbb_client::unity::install_exporter(path).map_err(|e| CliError::invalid(e.to_string()))?;
            eprintln!("Installed the exporter at {}", dest.display());
            eprintln!("Commit it with the project; `jbb build` runs it in Unity batch mode.");
            Ok(exit::SUCCESS)
        }
        Command::Chain { action } => chain_command(&cli, action),
        Command::Queue { action } => queue_command(&cli, action).await,
        Command::Storage { action } => storage(&cli, action).await,
        Command::Jobs { action } => match action {
            JobsCommand::List { state, limit } => {
                let list = client(&cli)?.jobs(state.as_deref(), None, *limit, None).await?;
                if cli.json {
                    print_json(&list);
                } else if list.jobs.is_empty() {
                    eprintln!("no jobs");
                } else {
                    list.jobs.iter().for_each(|j| print_job(j, false));
                }
                Ok(exit::SUCCESS)
            }
            JobsCommand::Show { id } => {
                let job = client(&cli)?.job(parse_id(id)?).await?;
                print_job(&job, cli.json);
                Ok(exit::SUCCESS)
            }
        },
        Command::Logs { id, follow, after } => logs(&cli, parse_id(id)?, *follow, *after).await,
        Command::Cancel { id } => {
            let job = client(&cli)?.cancel(parse_id(id)?).await?;
            print_job(&job, cli.json);
            Ok(exit::SUCCESS)
        }
        Command::Retry { id, stage } => {
            let source = parse_id(id)?;
            let stage = stage.as_deref().map(|s| match s {
                "upload" => RetryStage::Upload,
                _ => RetryStage::Build,
            });
            let job = client(&cli)?.retry(source, stage).await?;
            if job.id != source {
                // An earlier retry of the same job is returned again, whatever became of it.
                if job.state.is_terminal() {
                    eprintln!("Already retried as {}; to try once more: jbb retry {}", job.id, job.id);
                } else {
                    eprintln!(
                        "Created job {} (retry of {source}); follow it with `jbb logs {} -f`",
                        job.id, job.id
                    );
                }
            }
            print_job(&job, cli.json);
            Ok(exit::SUCCESS)
        }
        Command::Resume { id, reupload, wait } => {
            let api = client(&cli)?;
            let id = parse_id(id)?;
            let job = api.resume(id, *reupload).await?;
            if !*wait {
                print_job(&job, cli.json);
                return Ok(exit::SUCCESS);
            }
            let after = job.last_event_seq;
            let done = api
                .follow_stream(id, after, Duration::from_millis(500), |e| {
                    eprintln!("{}", format_event(e))
                })
                .await?;
            print_job(&done, cli.json);
            Ok(exit_for_job(&done))
        }
        Command::Release { id, whats_new, confirm } => {
            let r = client(&cli)?
                .release(parse_id(id)?, whats_new.clone(), *confirm)
                .await?;
            if cli.json {
                print_json(&r);
            } else {
                println!(
                    "{}  App Store version {} ({})",
                    r.job_id,
                    printable(&r.version_id),
                    printable(&r.version_state)
                );
                let verb = if r.submitted { "done" } else { "would do" };
                for s in &r.steps {
                    println!("  {verb}: {}", printable(s));
                }
                if r.submitted {
                    println!(
                        "Submitted for review (submission {}). After approval, press Release in App Store Connect.",
                        printable(r.submission_id.as_deref().unwrap_or("?"))
                    );
                } else {
                    println!("Nothing was sent to Apple. Re-run with --confirm to submit for review.");
                }
            }
            Ok(exit::SUCCESS)
        }
        Command::Deployment { id } => {
            let d = client(&cli)?.deployment(parse_id(id)?).await?;
            if cli.json {
                print_json(&d);
            } else {
                println!(
                    "{}  {}  attempt {}  app {}  build {}  group {}{}",
                    d.job_id,
                    d.state,
                    d.attempt,
                    d.apple_app_id.as_deref().unwrap_or("-"),
                    d.apple_build_id.as_deref().unwrap_or("-"),
                    d.group_ref.as_deref().unwrap_or("-"),
                    d.detail
                        .as_deref()
                        .map_or(String::new(), |m| format!("  {}", printable(m)))
                );
            }
            Ok(exit::SUCCESS)
        }
        Command::Artifacts { action } => artifacts(&cli, action).await,
    }
}

fn validate(path: &Path, json: bool) -> CliResult {
    match jbb_client::read_manifest(path) {
        Ok((_, manifest)) => {
            if json {
                print_json(&serde_json::json!({"valid": true, "project": manifest.project.id}));
            } else {
                println!(
                    "OK: {} ({}, {})",
                    manifest.project.id, manifest.project.framework, manifest.project.bundle_id
                );
            }
            Ok(exit::SUCCESS)
        }
        Err(e) => {
            if json {
                print_json(&serde_json::json!({"valid": false, "error": e.to_string()}));
            }
            Err(CliError::invalid(e.to_string()))
        }
    }
}

struct BuildArgs<'a> {
    path: &'a Path,
    target: Option<&'a str>,
    deploy: &'a str,
    version: Option<&'a str>,
    build_number: Option<&'a str>,
    adapter_options: Option<&'a str>,
    unity_export_dir: Option<&'a Path>,
    unity_editor: Option<&'a Path>,
    wait: bool,
    queue: bool,
}

struct PackedSnapshot {
    file: tempfile::NamedTempFile,
    sha256: String,
    size: u64,
    files: u64,
}

fn manifest_base(manifest_path: &Path) -> PathBuf {
    if manifest_path.is_dir() {
        manifest_path.to_path_buf()
    } else {
        manifest_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    }
}

/// Packs the project source (respecting `source.root` / `source.exclude`) into a temporary archive.
async fn pack_snapshot(
    manifest_path: &Path,
    manifest: &jbb_config::Manifest,
    target: Target,
) -> CliResult<PackedSnapshot> {
    let root = manifest_base(manifest_path).join(&manifest.source.root);
    pack_root(root, snapshot_exclude_set(manifest, target)).await
}

/// Whether the Unity Editor runs on this machine for a job of `target`: a Unity iOS build exports locally and uploads
/// the Xcode project; an `export-ios` job instead uploads the Unity project itself for the worker's Editor.
fn exports_locally(manifest: &jbb_config::Manifest, target: Target) -> bool {
    manifest.project.framework == jbb_core::Framework::Unity
        && manifest.build.platform == jbb_core::Platform::Ios
        && target != Target::ExportIos
}

/// [`snapshot_excludes`] as a matcher; for Android it adds the built-in signing-material list, which matches
/// case-insensitively (`KEY.PROPERTIES` is `key.properties` on NTFS and APFS); for an `export-ios` job it adds the
/// Apple credential list, because the worker that exports must never hold Apple credentials.
fn snapshot_exclude_set(manifest: &jbb_config::Manifest, target: Target) -> jbb_transfer::ExcludeSet {
    let mut set = jbb_transfer::ExcludeSet::new(snapshot_excludes(manifest, target));
    if manifest.build.platform == jbb_core::Platform::Android {
        set = set.with_android_secrets();
    }
    if target == Target::ExportIos {
        set = set.with_apple_secrets();
    }
    set
}

/// What never travels in a snapshot: machine-local or generated trees per framework, the manifest's own
/// excludes, and for Android the signing material and machine paths (the keystore lives on the worker).
fn snapshot_excludes(manifest: &jbb_config::Manifest, target: Target) -> Vec<String> {
    // Generated or machine-local Flutter trees (and FVM's symlink to an SDK outside the
    // project) are rebuilt on the worker and must not travel.
    let framework: &[&str] = match manifest.project.framework {
        jbb_core::Framework::Flutter => &[
            "/build",
            "/.dart_tool",
            "/ios/Pods",
            "/ios/.symlinks",
            "/.fvm/flutter_sdk",
            "/.idea",
        ],
        // `local.properties` holds the Windows SDK path; build outputs and Gradle caches are rebuilt on the worker.
        jbb_core::Framework::Kmp => &[
            "/build",
            "/*/build",
            "/.gradle",
            "/.kotlin",
            "/.idea",
            "/local.properties",
            "/iosApp/Pods",
        ],
        _ => &[],
    };
    let mut out: Vec<String> = framework.iter().map(|s| (*s).to_string()).collect();
    if manifest.build.platform == jbb_core::Platform::Android {
        let android: &[&str] = &["/android/local.properties", "/android/.gradle", "/build", "/.gradle"];
        out.extend(android.iter().map(|s| (*s).to_string()));
    }
    // A Unity project snapshot (Android, or an `export-ios` job) leaves out the Editor's generated and machine-local
    // trees: the worker's Editor rebuilds `Library` itself.
    if manifest.project.framework == jbb_core::Framework::Unity
        && (manifest.build.platform == jbb_core::Platform::Android || target == Target::ExportIos)
    {
        let unity: &[&str] = &["/Library", "/Temp", "/Logs", "/obj", "/Builds"];
        out.extend(unity.iter().map(|s| (*s).to_string()));
        if target == Target::ExportIos {
            let local: &[&str] = &["/UserSettings", "/.vs"];
            out.extend(local.iter().map(|s| (*s).to_string()));
        }
    }
    out.extend(manifest.source.exclude.iter().cloned());
    out
}

/// Packs `root` (with the given excludes) into a temporary archive.
async fn pack_root(root: PathBuf, excludes: jbb_transfer::ExcludeSet) -> CliResult<PackedSnapshot> {
    let result = tokio::task::spawn_blocking(move || {
        let file = tempfile::NamedTempFile::new()?;
        let options = jbb_transfer::PackOptions {
            excludes,
            ..jbb_transfer::PackOptions::default()
        };
        let packed =
            jbb_transfer::pack_dir(&root, file.path(), &options).map_err(|e| std::io::Error::other(e.to_string()))?;
        Ok::<_, std::io::Error>(PackedSnapshot {
            file,
            sha256: packed.sha256,
            size: packed.compressed_bytes,
            files: packed.files,
        })
    })
    .await
    .map_err(|e| CliError::new(exit::UPLOAD_FAILED, format!("packing task failed: {e}")))?;
    result.map_err(|e| CliError::new(exit::UPLOAD_FAILED, format!("cannot pack the project: {e}")))
}

/// Produces the directory to upload for a Unity project: an explicit export, or a fresh
/// batch-mode export (returned with its scratch directory, which must outlive packing).
async fn unity_export(
    args: &BuildArgs<'_>,
    manifest: &jbb_config::Manifest,
) -> CliResult<(PathBuf, Option<tempfile::TempDir>)> {
    use jbb_client::unity;
    let bad = |e: unity::UnityError| CliError::invalid(e.to_string());
    let entry = manifest.build.entry.trim_start_matches("./");
    if let Some(dir) = args.unity_export_dir {
        if !dir.join(entry).exists() {
            return Err(CliError::invalid(format!(
                "--unity-export-dir {} does not contain `{entry}`",
                dir.display()
            )));
        }
        eprintln!("Using the existing Unity export at {}", dir.display());
        return Ok((dir.to_path_buf(), None));
    }
    let project = manifest_base(args.path).join(&manifest.source.root);
    let pinned = manifest
        .unity
        .as_ref()
        .map(|u| u.project_version.clone())
        .unwrap_or_default();
    let actual = unity::read_project_version(&project).map_err(bad)?;
    if actual != pinned {
        return Err(CliError::invalid(format!(
            "unity.projectVersion is `{pinned}` but ProjectVersion.txt says `{actual}`; update the manifest or the project"
        )));
    }
    let editor = unity::find_editor(&actual, args.unity_editor).map_err(bad)?;
    let scratch = tempfile::tempdir().map_err(|e| CliError::new(exit::UPLOAD_FAILED, e.to_string()))?;
    let output = scratch.path().join("export");
    let build_number = match args
        .build_number
        .map(str::parse::<BuildNumberSpec>)
        .transpose()
        .map_err(CliError::invalid)?
    {
        Some(BuildNumberSpec::Fixed(n)) => u64::from(n),
        // The reserved number is only known after the job exists; the worker applies it
        // to the export, so this value is not what ends up in the IPA.
        _ => 1,
    };
    let version = args
        .version
        .map_or_else(|| manifest.build.version.clone(), str::to_string);
    eprintln!("Exporting the Unity project with Editor {actual} (this can take several minutes)...");
    let started = std::time::Instant::now();
    let xcode_project = unity::export_xcode_project(&unity::ExportRequest {
        project,
        editor,
        output: output.clone(),
        version,
        build_number,
        expected_bundle_id: manifest.project.bundle_id.clone(),
        timeout: unity::DEFAULT_EXPORT_TIMEOUT,
    })
    .await
    .map_err(|e| match e {
        unity::UnityError::Invalid(m) => CliError::invalid(m),
        other => CliError::new(exit::PREFLIGHT_FAILED, other.to_string()),
    })?;
    if xcode_project != entry {
        return Err(CliError::invalid(format!(
            "Unity exported `{xcode_project}` but the manifest build.entry is `{entry}`"
        )));
    }
    eprintln!("Unity export finished in {}s", started.elapsed().as_secs());
    Ok((output, Some(scratch)))
}

async fn build(cli: &Cli, args: BuildArgs<'_>) -> CliResult {
    let job_target = match args.deploy {
        "none" | "build" => Target::Build,
        "testflight" => Target::Testflight,
        other => {
            return Err(CliError::invalid(format!(
                "unknown --deploy value `{other}` (use none or testflight)"
            )));
        }
    };
    let build_number = args
        .build_number
        .map(|s| s.parse::<BuildNumberSpec>().map_err(CliError::invalid))
        .transpose()?;
    let adapter_options = args
        .adapter_options
        .map(|s| {
            serde_json::from_str::<serde_json::Value>(s)
                .map_err(|e| CliError::invalid(format!("--adapter-options is not valid JSON: {e}")))
        })
        .transpose()?;

    // Validate locally first so mistakes are reported without a round trip.
    let (yaml, manifest) = jbb_client::read_manifest(args.path)?;
    // The platform comes from the manifest; `--target` is only a safety net that must agree with it.
    let platform = manifest.build.platform;
    if let Some(t) = args.target {
        let asked = t
            .parse::<jbb_core::Platform>()
            .map_err(|_| CliError::invalid(format!("unknown --target `{t}` (use ios or android)")))?;
        if asked != platform {
            return Err(CliError::invalid(format!(
                "--target {t} does not match the manifest, which builds for {}",
                platform.as_str()
            )));
        }
    }
    if platform == jbb_core::Platform::Android && job_target == Target::Testflight {
        return Err(CliError::invalid(
            "--deploy testflight is for iOS; an Android build has no TestFlight upload (use --deploy none)",
        ));
    }
    // `--queue` needs a saved profile: the queue records which worker the build is for, never a token.
    let queue_profile = if args.queue {
        Some(
            cli.profile
                .clone()
                .ok_or_else(|| CliError::invalid("--queue needs a saved worker profile (--profile NAME)"))?,
        )
    } else {
        None
    };
    let api = client(cli)?;
    let unreachable = |e: &ClientError| queue_profile.is_some() && e.is_transport();
    let mut offline = false;
    // Ask the worker first: a build for a platform it cannot run is refused here, before the manifest
    // is registered and before anything is packed or uploaded. Offline the worker cannot be asked, and
    // every adapter that builds real projects needs the snapshot, so assume it; the queue re-checks
    // when it is flushed.
    let mut needs_snapshot = true;
    match api.worker().await {
        Ok(w) => {
            if let Some(msg) = jbb_client::target_refusal(job_target, manifest.project.framework, platform, &w) {
                return Err(CliError::invalid(msg));
            }
            // Android builds always run from source; Unity's Editor export is an iOS-only step.
            needs_snapshot = platform == jbb_core::Platform::Android
                || job_target == Target::ExportIos
                || w.snapshot_frameworks.contains(&manifest.project.framework);
        }
        Err(e) if unreachable(&e) => {
            eprintln!("The worker is not reachable ({e}); the build will be queued.");
            offline = true;
        }
        Err(e) => return Err(e.into()),
    }
    if !offline {
        match api.register_project(&yaml).await {
            Ok(_) => {}
            Err(e) if unreachable(&e) => {
                eprintln!("The worker is not reachable ({e}); the build will be queued.");
                offline = true;
                needs_snapshot = true;
            }
            Err(e) => return Err(e.into()),
        }
    }

    // Unity: the Editor runs here and only the exported Xcode project travels to the worker.
    let mut unity_scratch: Option<tempfile::TempDir> = None;
    let snapshot = if !needs_snapshot {
        None
    } else if exports_locally(&manifest, job_target) {
        let (root, scratch) = unity_export(&args, &manifest).await?;
        unity_scratch = scratch;
        Some(pack_root(root, jbb_transfer::ExcludeSet::new(std::iter::empty::<&String>())).await?)
    } else {
        Some(pack_snapshot(args.path, &manifest, job_target).await?)
    };
    drop(unity_scratch);

    let request = CreateJobRequest {
        project_id: manifest.project.id.clone(),
        target: job_target,
        version: args.version.map(str::to_string),
        build_number,
        snapshot_sha256: snapshot.as_ref().map(|s| s.sha256.clone()),
        adapter_options,
    };
    let key = uuid::Uuid::new_v4().to_string();
    let meta = snapshot.as_ref().map(|s| SnapshotMeta {
        sha256: s.sha256.clone(),
        size: s.size,
        files: s.files,
    });
    let limits = Limits::from_env();
    let entry = Entry::draft(
        queue_profile.as_deref().unwrap_or(""),
        &yaml,
        request,
        &key,
        meta.clone(),
        limits.ttl_secs,
    );
    let snapshot_path = snapshot.as_ref().map(|s| s.file.path());
    let sent = if offline {
        None
    } else {
        match outbox::send(&api, &entry, snapshot_path, &mut |m| eprintln!("{m}")).await {
            Ok((job, _)) => Some(job),
            // The connection dropped part-way: the same key is queued, so a later send is a replay.
            Err(e) if unreachable(&e.error) => {
                eprintln!(
                    "Lost the connection to the worker ({}); the build will be queued.",
                    e.error
                );
                None
            }
            Err(e) if e.uploading => {
                return Err(CliError::new(
                    exit::UPLOAD_FAILED,
                    format!("snapshot upload failed: {}", e.error),
                ));
            }
            Err(e) => return Err(e.error.into()),
        }
    };
    let Some(job) = sent else {
        let profile = queue_profile.as_deref().unwrap_or_default();
        let queued = open_outbox(cli).enqueue(profile, &yaml, entry.request.clone(), &key, snapshot_path.zip(meta))?;
        eprintln!(
            "Queued offline as {} for profile `{profile}` (expires in {}). Send it with `jbb --profile {profile} queue flush` \
             once the worker is reachable, or leave `jbb --profile {profile} queue watch` running.",
            queued.id,
            describe_secs(queued.expires_at.saturating_sub(queued.queued_at)),
        );
        if cli.json {
            print_json(&serde_json::json!({ "queued": true, "entry": queued.id, "profile": profile }));
        }
        return Ok(exit::SUCCESS);
    };
    eprintln!(
        "Queued job {} ({} {} build {})",
        job.id,
        job.project_id,
        job.version,
        job.build_number.map_or("-".to_string(), |n| n.to_string())
    );

    if !args.wait {
        print_job(&job, cli.json);
        return Ok(exit::SUCCESS);
    }
    // Progress always goes to stderr so stdout stays machine-readable.
    let done = api
        .follow_stream(job.id, 0, Duration::from_millis(500), |e| {
            eprintln!("{}", format_event(e))
        })
        .await?;
    print_job(&done, cli.json);
    Ok(exit_for_job(&done))
}

struct ChainArgs<'a> {
    path: &'a Path,
    target: Option<&'a str>,
    deploy: &'a str,
    version: Option<&'a str>,
    build_number: Option<&'a str>,
    export_profile: Option<&'a str>,
    resume: Option<&'a str>,
    retry_stage: Option<&'a str>,
    keep_export: bool,
    detach: bool,
    /// Keep stage 1 in the offline queue when the Unity worker is unreachable.
    queue: bool,
    /// A flag of the single-job build that has no meaning for a chain was given.
    unity_flags: bool,
}

fn chains_root(cli: &Cli) -> PathBuf {
    cli.config_dir
        .clone()
        .unwrap_or_else(ProfileStore::default_dir)
        .join(chain::CHAINS_DIR)
}

/// `jbb build --chain`: stage 1 (`export-ios`) on the export profile's worker, stage 2 on this Mac.
async fn chain_build(cli: &Cli, args: ChainArgs<'_>) -> CliResult {
    use chain::{ChainState, Engine, Env, NewChain, Packed, Stage};
    if args.unity_flags {
        return Err(CliError::invalid(
            "--unity-export-dir, --unity-editor and --adapter-options do not apply to --chain",
        ));
    }
    let root = chains_root(cli);
    let mut held_lock = None;
    let (state, dir) = if let Some(raw) = args.resume {
        let dir = chain::resolve(&root, raw)?;
        // Before anything is read or changed: a second run on the same chain stops here (exit 2).
        held_lock = Some(chain::ChainLock::acquire(&dir)?);
        let mut state = ChainState::load(&dir)?;
        // The stored request is what continues; flags of this command line cannot change it.
        for (given, stored, what) in [
            (cli.profile.as_deref(), state.build_profile.as_str(), "--profile"),
            (args.export_profile, state.export_profile.as_str(), "--export-profile"),
        ] {
            if let Some(given) = given
                && given != stored
            {
                return Err(CliError::invalid(format!(
                    "chain {} was made with {what} `{stored}`, not `{given}`",
                    state.id8()
                )));
            }
        }
        if args.version.is_some() || args.build_number.is_some() || args.deploy != "none" {
            eprintln!(
                "Resuming chain {}: --version, --build-number and --deploy are ignored; the stored request is used.",
                state.id8()
            );
        }
        match args.retry_stage {
            Some("export") => {
                let manifest = jbb_config::Manifest::parse(&state.manifest_yaml)
                    .map_err(|e| CliError::invalid(format!("the stored manifest is invalid: {e}")))?;
                let packed = pack_snapshot(&state.project_dir, &manifest, Target::ExportIos).await?;
                state.begin_retry(
                    Stage::Export,
                    Some(&Packed {
                        path: packed.file.path(),
                        sha256: &packed.sha256,
                        size: packed.size,
                    }),
                    &dir,
                )?;
            }
            Some(_) => state.begin_retry(Stage::Build, None, &dir)?,
            None => {}
        }
        if state.phase == chain::Phase::PlannedQueued {
            let still_queued = open_outbox(cli)
                .list()
                .entries
                .iter()
                .any(|e| e.chain.as_ref().is_some_and(|c| c.id == state.id));
            if !still_queued {
                // The queued entry was removed (or never written): stage 1 is sent from the kept packed project
                // under the same idempotency key, so a delivery that already happened is only replayed.
                eprintln!(
                    "The queued export of chain {} is gone from the queue; sending it now.",
                    state.id8()
                );
                state.phase = chain::Phase::Planned;
                state.save(&dir)?;
            }
        }
        (state, dir)
    } else {
        let job_target = match args.deploy {
            "none" | "build" => Target::Build,
            "testflight" => Target::Testflight,
            other => {
                return Err(CliError::invalid(format!(
                    "unknown --deploy value `{other}` (use none or testflight)"
                )));
            }
        };
        let build_number = args
            .build_number
            .map(|s| s.parse::<BuildNumberSpec>().map_err(CliError::invalid))
            .transpose()?;
        let build_profile = cli
            .profile
            .as_deref()
            .ok_or_else(|| CliError::invalid("--chain needs --profile (the Mac that builds the final IPA)"))?;
        let export_profile = args
            .export_profile
            .ok_or_else(|| CliError::invalid("--chain needs --export-profile (the worker that runs Unity)"))?;
        if build_profile == export_profile {
            return Err(CliError::invalid(
                "--profile and --export-profile are the same worker; a chain needs two (the Unity worker and the Mac)",
            ));
        }
        let (yaml, manifest) = jbb_client::read_manifest(args.path)?;
        if manifest.project.framework != jbb_core::Framework::Unity
            || manifest.build.platform != jbb_core::Platform::Ios
        {
            return Err(CliError::invalid(
                "--chain is for Unity iOS projects (the export runs Unity, the build runs on the Mac)",
            ));
        }
        if let Some(t) = args.target
            && t != "ios"
        {
            return Err(CliError::invalid(format!(
                "--target {t} does not match the manifest, which builds for ios"
            )));
        }
        // Ask the Unity worker first: a refusal costs nothing, packing the project does. With --queue an
        // unreachable worker is not an error: stage 1 waits in the offline queue (capabilities are re-checked then).
        let mut offline = false;
        match client_for(cli, export_profile)?.worker().await {
            Ok(info) => {
                if let Some(msg) = jbb_client::target_refusal(
                    Target::ExportIos,
                    manifest.project.framework,
                    manifest.build.platform,
                    &info,
                ) {
                    return Err(CliError::new(exit::PREFLIGHT_FAILED, format!("export stage: {msg}")));
                }
            }
            Err(e) if args.queue && e.is_transport() => {
                eprintln!("The Unity worker `{export_profile}` is not reachable ({e}); stage 1 will be queued.");
                offline = true;
            }
            Err(e) => return Err(chain_stage_error(Stage::Export, e)),
        }
        eprintln!("Packing the Unity project...");
        let packed = pack_snapshot(args.path, &manifest, Target::ExportIos).await?;
        let base = manifest_base(args.path);
        let project_dir = std::fs::canonicalize(&base).unwrap_or(base);
        let (mut state, dir) = ChainState::create(
            &root,
            &NewChain {
                project_dir: &project_dir,
                export_profile,
                build_profile,
                project_id: &manifest.project.id,
                manifest_yaml: &yaml,
                deploy_target: job_target,
                version: args.version,
                build_number,
                keep_export: args.keep_export,
            },
            &Packed {
                path: packed.file.path(),
                sha256: &packed.sha256,
                size: packed.size,
            },
        )?;
        if offline {
            let meta = SnapshotMeta {
                sha256: packed.sha256.clone(),
                size: packed.size,
                files: packed.files,
            };
            let chain_ref = outbox::ChainRef {
                id: state.id.clone(),
                stage: Stage::Export.as_str().to_string(),
            };
            let queued = match open_outbox(cli).enqueue_for_chain(
                export_profile,
                &yaml,
                state.export.request.clone(),
                &state.export.key,
                Some((packed.file.path(), meta)),
                Some(chain_ref),
            ) {
                Ok(q) => q,
                Err(e) => {
                    // Nothing was queued: do not leave a chain that waits for an entry that does not exist.
                    let _ = std::fs::remove_dir_all(&dir);
                    return Err(e.into());
                }
            };
            state.mark_queued(&dir)?;
            eprintln!(
                "Chain {} planned; stage 1 queued offline as {} for profile `{export_profile}` (expires in {}). \
                 Send it with `jbb --profile {export_profile} queue flush` (or leave `queue watch` running), \
                 then continue with `jbb build --chain --resume {}`. Stage 2 is never started from the queue.",
                state.id,
                queued.id,
                describe_secs(queued.expires_at.saturating_sub(queued.queued_at)),
                state.id
            );
            if cli.json {
                print_json(&serde_json::json!({
                    "queued": true, "chain_id": state.id, "entry": queued.id, "profile": export_profile,
                    "phase": state.phase,
                }));
            }
            return Ok(exit::SUCCESS);
        }
        (state, dir)
    };

    let export_api = client_for(cli, &state.export_profile)?;
    let build_api = client_for(cli, &state.build_profile)?;
    let env = Env::real(args.detach);
    let mut engine = Engine::new(dir, state, &export_api, &build_api, &env);
    if let Some(lock) = held_lock {
        engine = engine.with_lock(lock);
    }
    eprintln!(
        "Chain {} ({}): stage 1 export on `{}`, stage 2 build on `{}`",
        engine.state.id, engine.state.project_id, engine.state.export_profile, engine.state.build_profile
    );
    let resume_hint = format!("jbb build --chain --resume {}", engine.state.id);
    match engine.drive().await {
        Ok(outcome) => {
            if cli.json {
                print_json(&engine.result_json(&outcome));
            } else {
                println!("chain {}: {:?}", engine.state.id, engine.state.phase);
            }
            if let Some(message) = &outcome.message {
                eprintln!("{message}");
            }
            if outcome.detached {
                eprintln!("Stage 1 is running. Continue with `{resume_hint}`.");
            } else if !engine.state.phase.is_final() {
                eprintln!("Continue with `{resume_hint}`.");
            } else if matches!(engine.state.phase, chain::Phase::Failed | chain::Phase::Cancelled)
                && !engine.state.failure.as_ref().is_some_and(|f| f.job_kept)
            {
                eprintln!("Run the failed stage again with `{resume_hint} --retry-stage export|build`.");
            }
            Ok(outcome.exit)
        }
        Err(e) => {
            if cli.json {
                let failed = chain::Outcome {
                    exit: e.code,
                    detached: false,
                    message: Some(e.message.clone()),
                };
                print_json(&engine.result_json(&failed));
            }
            eprintln!("The chain is saved; continue with `{resume_hint}`.");
            Err(e)
        }
    }
}

fn chain_stage_error(stage: chain::Stage, e: ClientError) -> CliError {
    let mut err = CliError::from(e);
    err.message = format!("{stage} stage: {}", err.message);
    err
}

fn chain_command(cli: &Cli, action: &ChainCommand) -> CliResult {
    let root = chains_root(cli);
    match action {
        ChainCommand::List => {
            let chains = chain::list(&root);
            if cli.json {
                let rows: Vec<_> = chains
                    .iter()
                    .map(|c| {
                        serde_json::json!({
                            "id": c.id, "phase": c.phase, "project_id": c.project_id,
                            "export_profile": c.export_profile, "build_profile": c.build_profile,
                            "export_job": c.export.job_id, "build_job": c.build.as_ref().and_then(|b| b.job_id),
                        })
                    })
                    .collect();
                print_json(&rows);
            } else if chains.is_empty() {
                println!("no chains");
            } else {
                for c in &chains {
                    println!(
                        "{}  {:<16} {}  export {} -> build {}",
                        c.id,
                        format!("{:?}", c.phase),
                        c.project_id,
                        c.export_profile,
                        c.build_profile
                    );
                }
            }
            Ok(exit::SUCCESS)
        }
        ChainCommand::Show { id } => {
            let state = chain::ChainState::load(&chain::resolve(&root, id)?)?;
            let mut value = serde_json::to_value(&state).unwrap_or_default();
            // The manifest is the project's own file; the state of the chain is what matters here.
            if let Some(map) = value.as_object_mut() {
                map.remove("manifest_yaml");
            }
            if cli.json {
                print_json(&value);
            } else {
                println!("chain {}  {:?}  project {}", state.id, state.phase, state.project_id);
                println!(
                    "  export on `{}`: job {}",
                    state.export_profile,
                    state.export.job_id.map_or("-".to_string(), |j| j.to_string())
                );
                println!(
                    "  build on `{}`: job {}",
                    state.build_profile,
                    state
                        .build
                        .as_ref()
                        .and_then(|b| b.job_id)
                        .map_or("-".to_string(), |j| j.to_string())
                );
                if let Some(f) = &state.failure {
                    println!("  failed: {} (exit {})", printable(&f.message), f.exit);
                }
            }
            Ok(exit::SUCCESS)
        }
        ChainCommand::Remove { id, force } => {
            let removed = chain::remove(&root, id, *force)?;
            eprintln!("Removed chain {}", removed.id);
            Ok(exit::SUCCESS)
        }
    }
}

fn open_outbox(cli: &Cli) -> Outbox {
    Outbox::new(
        cli.config_dir.clone().unwrap_or_else(ProfileStore::default_dir),
        Limits::from_env(),
    )
}

/// `90` -> `1m`, `7200` -> `2h`, `600000` -> `6d`: coarse and for people.
fn describe_secs(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86_399 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    }
}

fn clock() -> String {
    let s = outbox::now_secs() % 86_400;
    format!("{:02}:{:02}:{:02}Z", s / 3600, s % 3600 / 60, s % 60)
}

#[derive(Serialize)]
struct QueueRow {
    id: String,
    profile: String,
    project: String,
    status: &'static str,
    queued_secs_ago: u64,
    /// Negative when already expired.
    expires_in_secs: i64,
    snapshot_bytes: u64,
    attempts: u32,
    last_error: Option<String>,
}

async fn queue_command(cli: &Cli, action: &QueueCommand) -> CliResult {
    let outbox = open_outbox(cli);
    match action {
        QueueCommand::List => {
            let listing = outbox.list();
            let now = outbox::now_secs();
            let rows: Vec<QueueRow> = listing
                .entries
                .iter()
                .map(|e| QueueRow {
                    id: e.id.clone(),
                    profile: e.profile.clone(),
                    project: e.request.project_id.clone(),
                    status: match e.status {
                        outbox::Status::Queued if e.is_expired(now) => "expired",
                        outbox::Status::Queued => "queued",
                        outbox::Status::Rejected => "rejected",
                    },
                    queued_secs_ago: now.saturating_sub(e.queued_at),
                    expires_in_secs: i64::try_from(e.expires_at).unwrap_or(i64::MAX)
                        - i64::try_from(now).unwrap_or(i64::MAX),
                    snapshot_bytes: e.snapshot.as_ref().map_or(0, |s| s.size),
                    attempts: e.attempts,
                    last_error: e.last_error.clone(),
                })
                .collect();
            if cli.json {
                print_json(&rows);
                return Ok(exit::SUCCESS);
            }
            if rows.is_empty() {
                println!("The queue is empty.");
            }
            for r in &rows {
                let expiry = if r.expires_in_secs < 0 {
                    format!("expired {} ago", describe_secs(r.expires_in_secs.unsigned_abs()))
                } else {
                    format!("expires in {}", describe_secs(r.expires_in_secs.unsigned_abs()))
                };
                println!(
                    "{}  {:<9} {}  profile {}  {} MiB  queued {} ago, {}  tries {}",
                    r.id,
                    r.status,
                    printable(&r.project),
                    printable(&r.profile),
                    r.snapshot_bytes / (1024 * 1024),
                    describe_secs(r.queued_secs_ago),
                    expiry,
                    r.attempts
                );
                if let Some(err) = &r.last_error {
                    println!("    last error: {}", printable(err));
                }
            }
            for name in &listing.unreadable {
                println!("{name}  unreadable entry (damaged or unfinished); `jbb queue remove {name}` deletes it");
            }
            let used: u64 = rows.iter().map(|r| r.snapshot_bytes).sum();
            let limits = outbox.limits();
            eprintln!(
                "{} MiB of {} MiB used by queued snapshots.",
                used / (1024 * 1024),
                limits.max_total_bytes / (1024 * 1024)
            );
            if let Some(free) = jbb_core::disk::free_space(&ProfileStore::default_dir())
                && free < limits.disk_headroom_bytes.saturating_mul(2)
            {
                eprintln!(
                    "warning: only {} MiB are free on this disk; new queued builds may be refused",
                    free / (1024 * 1024)
                );
            }
            Ok(exit::SUCCESS)
        }
        QueueCommand::Remove { id } => {
            if outbox.remove(id)? {
                eprintln!("Removed {id} and its snapshot.");
                Ok(exit::SUCCESS)
            } else {
                Err(CliError::invalid(format!("no queued build {id}")))
            }
        }
        QueueCommand::Retry { id } => {
            if outbox.requeue(id)? {
                eprintln!("{id} is queued again; send it with `jbb queue flush`.");
                Ok(exit::SUCCESS)
            } else {
                Err(CliError::invalid(format!("no queued build {id}")))
            }
        }
        QueueCommand::Flush { send_expired } => {
            let tally = flush_queue(cli, &outbox, *send_expired).await?;
            Ok(if tally.stopped {
                exit::WORKER_UNAVAILABLE
            } else {
                exit::SUCCESS
            })
        }
        QueueCommand::Watch { interval, send_expired } => {
            let profile = require_profile(cli)?;
            let api = client(cli)?;
            let wait = Duration::from_secs((*interval).max(5));
            eprintln!(
                "[{}] watching the queue for profile `{profile}` every {}s (Ctrl-C to stop)",
                clock(),
                wait.as_secs()
            );
            let mut was_up: Option<bool> = None;
            loop {
                let waiting = outbox
                    .list()
                    .entries
                    .iter()
                    .filter(|e| e.profile == profile && e.status == outbox::Status::Queued)
                    .count();
                let up = api.health().await.is_ok();
                if was_up != Some(up) {
                    eprintln!(
                        "[{}] worker {}",
                        clock(),
                        if up { "reachable" } else { "not reachable; waiting" }
                    );
                    was_up = Some(up);
                }
                if up && waiting > 0 {
                    flush_queue(cli, &outbox, *send_expired).await?;
                }
                tokio::time::sleep(wait).await;
            }
        }
    }
}

fn require_profile(cli: &Cli) -> CliResult<String> {
    cli.profile
        .clone()
        .ok_or_else(|| CliError::invalid("this needs a saved worker profile (--profile NAME)"))
}

struct FlushTally {
    /// Stopped early because the worker is not reachable or is busy.
    stopped: bool,
}

/// Sends the queued builds of `--profile`, oldest first. A refused build does not hold up the next one;
/// an unreachable worker or a revoked token ends the pass (everything after it would fail the same way).
async fn flush_queue(cli: &Cli, outbox: &Outbox, send_expired: bool) -> CliResult<FlushTally> {
    let profile = require_profile(cli)?;
    let api = client(cli)?;
    let listing = outbox.list();
    let mut tally = FlushTally { stopped: false };
    let mine: Vec<&Entry> = listing.entries.iter().filter(|e| e.profile == profile).collect();
    let others = listing.entries.len() - mine.len();
    if mine.is_empty() {
        eprintln!("Nothing queued for profile `{profile}`.");
    }
    if others > 0 {
        eprintln!("({others} queued for other profiles; use --profile NAME to send those)");
    }
    for entry in mine {
        if entry.status == outbox::Status::Rejected {
            eprintln!(
                "[{}] {}: refused earlier ({}); fix it and `jbb queue retry {}`, or `jbb queue remove {}`",
                clock(),
                entry.id,
                printable(entry.last_error.as_deref().unwrap_or("no reason recorded")),
                entry.id,
                entry.id
            );
            continue;
        }
        eprintln!(
            "[{}] sending {} ({}, queued {} ago)",
            clock(),
            entry.id,
            printable(&entry.request.project_id),
            describe_secs(outbox::now_secs().saturating_sub(entry.queued_at))
        );
        match outbox
            .deliver(&api, entry, send_expired, &mut |m| eprintln!("    {m}"))
            .await
        {
            Outcome::Sent { job, replayed } => {
                eprintln!(
                    "    sent: job {} ({})",
                    job.id,
                    if replayed {
                        "the worker already had it"
                    } else {
                        "created"
                    }
                );
                if let Some(c) = &entry.chain {
                    // Only stage 1 is queued. Stage 2 needs the export, which is an hour away, so the queue (and
                    // an unattended `watch`) never starts it; the person continues the chain.
                    match chain::export_sent(&chains_root(cli), &c.id, job.id) {
                        Ok(Some(_)) => eprintln!(
                            "    chain {}: export job recorded; continue with: jbb build --chain --resume {}",
                            c.id.get(..8).unwrap_or(&c.id),
                            c.id
                        ),
                        Ok(None) => eprintln!(
                            "    chain {} is gone or already past the queue; the export job {} runs on its own",
                            c.id.get(..8).unwrap_or(&c.id),
                            job.id
                        ),
                        Err(e) => eprintln!("    cannot update chain {}: {}", c.id, printable(&e.message)),
                    }
                }
                if cli.json {
                    print_json(&serde_json::json!({
                        "entry": entry.id, "job": job.id.to_string(), "state": job.state,
                        "chain": entry.chain.as_ref().map(|c| &c.id),
                    }));
                }
            }
            Outcome::Expired => eprintln!(
                "    expired; not sent. `jbb queue flush --send-expired` sends it anyway, `jbb queue remove {}` discards it",
                entry.id
            ),
            Outcome::Rejected(message) => eprintln!(
                "    refused by the worker: {}\n    fix the cause and `jbb queue retry {}`, or `jbb queue remove {}`",
                printable(&message),
                entry.id,
                entry.id
            ),
            Outcome::Retry(message) => {
                eprintln!(
                    "    not sent, still queued: {}\n    it will be tried again on the next flush",
                    printable(&message)
                );
                tally.stopped = true;
                break;
            }
            Outcome::Forbidden(message) => eprintln!(
                "    no access, still queued: {}\n    flush again after the grant",
                printable(&message)
            ),
            Outcome::AuthRevoked(message) => {
                return Err(CliError::new(
                    exit::WORKER_UNAVAILABLE,
                    format!(
                        "the worker no longer accepts the token saved in profile `{profile}` ({}). \
                         Nothing was lost: pair again with `jbb worker pair` and flush",
                        printable(&message)
                    ),
                ));
            }
        }
    }
    Ok(tally)
}

async fn logs(cli: &Cli, id: JobId, follow: bool, after: u64) -> CliResult {
    let api = client(cli)?;
    let json = cli.json;
    let emit = move |e: &EventView| {
        if json {
            print_json(e);
        } else {
            println!("{}", format_event(e));
        }
    };
    if follow {
        let done = api.follow_stream(id, after, Duration::from_millis(500), emit).await?;
        return Ok(exit_for_job(&done));
    }
    let mut after = after;
    loop {
        let page = api.events(id, after, jbb_protocol::MAX_EVENTS_PER_PAGE).await?;
        page.events.iter().for_each(&emit);
        after = page.last_seq;
        if page.events.len() < jbb_protocol::MAX_EVENTS_PER_PAGE as usize {
            return Ok(exit::SUCCESS);
        }
    }
}

fn mib(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
}

async fn storage(cli: &Cli, action: &StorageCommand) -> CliResult {
    let api = client(cli)?;
    match action {
        StorageCommand::Status => {
            let s = api.storage_status().await?;
            if cli.json {
                print_json(&s);
            } else {
                println!("disk free     {}", s.disk_free_bytes.map_or("unknown".to_string(), mib));
                println!("workspaces    {}", mib(s.workspaces_bytes));
                println!("artifacts     {}", mib(s.artifacts_bytes));
                println!("incoming      {}", mib(s.incoming_bytes));
                let backup = match (s.backup_configured, s.backup_available) {
                    (false, _) => "not configured".to_string(),
                    (true, Some(true)) => "ready".to_string(),
                    (true, _) => "UNAVAILABLE".to_string(),
                };
                println!("backup        {backup}");
                println!(
                    "artifacts     {} backed up, {} pending, {} failed, {} pruned locally",
                    s.artifacts.backed_up, s.artifacts.pending, s.artifacts.failed, s.artifacts.pruned
                );
            }
            Ok(exit::SUCCESS)
        }
        StorageCommand::Backup => {
            let r = api.storage_backup().await?;
            if cli.json {
                print_json(&r);
            } else {
                if let Some(why) = &r.unavailable {
                    eprintln!("backup not possible: {why}");
                }
                println!(
                    "{} copied, {} already backed up, {} failed",
                    r.copied,
                    r.already_backed_up,
                    r.failed.len()
                );
                r.failed.iter().for_each(|f| eprintln!("  failed: {f}"));
            }
            Ok(if r.unavailable.is_some() || !r.failed.is_empty() {
                exit::FAILURE
            } else {
                exit::SUCCESS
            })
        }
        StorageCommand::Prune { apply } => {
            let r = api.storage_prune(!apply).await?;
            if cli.json {
                print_json(&r);
            } else {
                for i in &r.items {
                    println!("{:<9} {:>10}  {}  ({})", i.kind, mib(i.bytes), i.name, i.reason);
                }
                r.kept.iter().for_each(|k| eprintln!("kept: {k}"));
                if r.dry_run {
                    println!(
                        "plan: {} item(s), {} - nothing was deleted; run again with --apply",
                        r.items.len(),
                        mib(r.total_bytes)
                    );
                } else {
                    println!("removed {} item(s), freed {}", r.removed, mib(r.freed_bytes));
                    r.failed.iter().for_each(|f| eprintln!("  failed: {f}"));
                }
            }
            Ok(if r.failed.is_empty() {
                exit::SUCCESS
            } else {
                exit::FAILURE
            })
        }
    }
}

async fn artifacts(cli: &Cli, action: &ArtifactsCommand) -> CliResult {
    let api = client(cli)?;
    match action {
        ArtifactsCommand::List { id } => {
            let list = api.artifacts(parse_id(id)?).await?;
            if cli.json {
                print_json(&list);
            } else if list.artifacts.is_empty() {
                eprintln!("no artifacts");
            } else {
                for a in &list.artifacts {
                    println!(
                        "{}  {:<6} {:>12} bytes  sha256:{}  {}",
                        a.id,
                        a.kind,
                        a.size,
                        a.sha256,
                        printable(&a.name)
                    );
                }
            }
            Ok(exit::SUCCESS)
        }
        ArtifactsCommand::Pull { id, out } => {
            let list = api.artifacts(parse_id(id)?).await?;
            tokio::fs::create_dir_all(out)
                .await
                .map_err(|e| CliError::new(exit::FAILURE, e.to_string()))?;
            let mut pulled = Vec::new();
            for a in &list.artifacts {
                // The name is server-provided: keep only a plain file name.
                let name = Path::new(&a.name)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("artifact.bin");
                let dest = out.join(name);
                api.download_artifact(a, &dest).await?;
                eprintln!("Downloaded {} ({} bytes, sha256 verified)", dest.display(), a.size);
                pulled.push(dest.display().to_string());
            }
            if cli.json {
                print_json(&serde_json::json!({ "files": pulled }));
            }
            Ok(exit::SUCCESS)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANDROID: &str = include_str!("../../../configs/examples/flutter-android.yaml");
    const IOS: &str = include_str!("../../../configs/examples/flutter.yaml");

    const UNITY_IOS: &str = include_str!("../../../configs/examples/unity.yaml");

    fn excluded(yaml: &str) -> impl Fn(&str) -> bool {
        excluded_for(yaml, Target::Build)
    }

    fn excluded_for(yaml: &str, target: Target) -> impl Fn(&str) -> bool {
        let set = snapshot_exclude_set(&jbb_config::Manifest::parse(yaml).unwrap(), target);
        move |p| set.is_excluded(p)
    }

    #[test]
    fn android_snapshots_never_carry_signing_material_or_machine_paths() {
        let x = excluded(ANDROID);
        for p in [
            "android/key.properties",
            "key.properties",
            "app/upload.jks",
            "android/app/release.keystore",
            "android/local.properties",
            "android/.gradle/caches/x",
            "build/app/outputs/a.aab",
            ".gradle/x",
            "app/release.p12",
            "a/b/upload.pfx",
            "keystore.properties",
            "android/signing.properties",
            "android/app/upload-keystore.bks",
            "android/keystores/x",
        ] {
            assert!(x(p), "{p} must be excluded");
        }
        assert!(!x("lib/main.dart") && !x("android/app/build.gradle") && !x("android/app/google-services.json"));
    }

    #[test]
    fn android_snapshots_leave_out_signing_files_whatever_their_case() {
        let x = excluded(ANDROID);
        for p in [
            "android/KEY.PROPERTIES",
            "app/Release.JKS",
            "Keystore/a.bin",
            "android/app/UPLOAD-KEYSTORE.p12",
        ] {
            assert!(x(p), "{p} must be excluded");
        }
        // iOS has no secret list: a file named like one is an ordinary file there.
        let ios = excluded(IOS);
        assert!(!ios("KEY.PROPERTIES") && !ios("A.JKS"));
    }

    #[test]
    fn ios_snapshots_keep_their_excludes_unchanged() {
        let x = excluded(IOS);
        assert!(x("build/x") && x("ios/Pods/x") && x(".dart_tool/x"));
        // Android-only rules must not leak into iOS packing.
        assert!(!x("android/key.properties") && !x("a.jks") && !x("b.p12") && !x("keystore.properties"));
    }

    #[test]
    fn unity_android_snapshots_skip_editor_caches() {
        let yaml = include_str!("../../../configs/examples/unity-android.yaml");
        let x = excluded(yaml);
        for p in ["Library/x", "Temp/x", "Logs/x", "obj/x", "Builds/x", "a.keystore"] {
            assert!(x(p), "{p}");
        }
        assert!(!x("Assets/Main.unity"));
    }

    #[test]
    fn an_export_snapshot_leaves_out_editor_caches_and_every_apple_credential() {
        let x = excluded_for(UNITY_IOS, Target::ExportIos);
        for p in [
            "Library/x",
            "Temp/x",
            "Logs/x",
            "obj/x",
            "Builds/x",
            "UserSettings/x",
            ".vs/x",
            "Assets/Keys/AuthKey_ABC123.p8",
            "Assets/Keys/key.P8",
            "AuthKey_X",
            "a/b/Dev.mobileprovision",
            "a/b/Dev.provisionprofile",
            "ios/dist.cer",
            "ios/req.certSigningRequest",
            "ios/dist.p12",
            "ios/dist.pfx",
            "ExportOptions.plist",
            "ios/ExportOptionsAdHoc.plist",
        ] {
            assert!(x(p), "{p} must be excluded from an export snapshot");
        }
        assert!(!x("Assets/Main.unity") && !x("ProjectSettings/ProjectVersion.txt") && !x("Packages/manifest.json"));
        // Source folders that merely look similar stay.
        assert!(!x("Assets/Library/Foo.cs") && !x("Assets/Info.plist"));
    }

    #[test]
    fn a_unity_ios_build_is_unchanged_and_exports_locally_while_an_export_job_does_not() {
        // The ordinary build keeps its (empty) Unity excludes: it uploads the Editor's Xcode export, not the project.
        let x = excluded_for(UNITY_IOS, Target::Build);
        assert!(!x("Library/x") && !x("a.p8") && !x("a.mobileprovision"));
        let m = jbb_config::Manifest::parse(UNITY_IOS).unwrap();
        assert!(exports_locally(&m, Target::Build) && exports_locally(&m, Target::Testflight));
        assert!(!exports_locally(&m, Target::ExportIos));
        let android =
            jbb_config::Manifest::parse(include_str!("../../../configs/examples/unity-android.yaml")).unwrap();
        assert!(!exports_locally(&android, Target::Build));
        // Android keeps its secret list and ignores the iOS one.
        let a = excluded(include_str!("../../../configs/examples/unity-android.yaml"));
        assert!(a("Library/x") && a("a.keystore") && !a("a.mobileprovision") && !a("a.p8"));
    }

    #[tokio::test]
    async fn the_packed_export_snapshot_holds_the_project_but_no_cache_or_credential() {
        let project = tempfile::tempdir().unwrap();
        let write = |rel: &str, body: &str| {
            let f = project.path().join(rel);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, body).unwrap();
        };
        write("Assets/Main.unity", "scene");
        write("ProjectSettings/ProjectVersion.txt", "m_EditorVersion: 6000.0.1f1\n");
        write("Packages/manifest.json", "{}");
        write("Library/Bee/cache.bin", "cache");
        write("Temp/lock", "x");
        write("Logs/Editor.log", "x");
        write("Assets/Keys/AuthKey_ABC123.p8", "-----BEGIN PRIVATE KEY-----");
        write("profiles/App.mobileprovision", "profile");
        write("signing/dist.p12", "p12");
        write("ExportOptions.plist", "<plist/>");
        let m = jbb_config::Manifest::parse(UNITY_IOS).unwrap();
        let packed = pack_root(
            project.path().to_path_buf(),
            snapshot_exclude_set(&m, Target::ExportIos),
        )
        .await
        .unwrap_or_else(|e| panic!("pack failed: {}", e.message));

        let out = tempfile::tempdir().unwrap();
        jbb_transfer::unpack(
            packed.file.path(),
            out.path(),
            &jbb_transfer::UnpackLimits::default(),
            &std::sync::atomic::AtomicBool::new(false),
        )
        .unwrap();
        let mut names = Vec::new();
        let mut stack = vec![out.path().to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap() {
                let e = e.unwrap();
                if e.file_type().unwrap().is_dir() {
                    stack.push(e.path());
                } else {
                    names.push(
                        e.path()
                            .strip_prefix(out.path())
                            .unwrap()
                            .to_string_lossy()
                            .replace('\\', "/"),
                    );
                }
            }
        }
        names.sort();
        assert_eq!(
            names,
            [
                "Assets/Main.unity",
                "Packages/manifest.json",
                "ProjectSettings/ProjectVersion.txt"
            ],
            "{names:?}"
        );
    }
}
