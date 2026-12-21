use crate::events::EventSink;
use crate::job::JobSpec;
use crate::runner::{Runner, RunnerError};
use crate::workspace::Workspace;
use async_trait::async_trait;
use jbb_core::{Framework, Platform, Target};
use jbb_transfer::UnpackLimits;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    /// The job cannot run as configured (reported as a preflight failure when
    /// raised from `validate`).
    #[error("{0}")]
    Invalid(String),
    #[error("{message}")]
    Failed { code: String, message: String },
    #[error("cancelled")]
    Cancelled,
    #[error("timed out after {0:?}")]
    Timeout(Duration),
    #[error(transparent)]
    Runner(#[from] RunnerError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

impl BuildError {
    pub fn failed(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Failed {
            code: code.into(),
            message: message.into(),
        }
    }
}

/// Kinds of build output the core knows how to publish.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArtifactKind {
    Ipa,
    Archive,
    Dsym,
    /// Exported Xcode project (`export-ios`), packed like a client snapshot.
    XcodeProject,
    /// Android App Bundle.
    Aab,
    /// Android package.
    Apk,
    /// R8/ProGuard `mapping.txt`; belongs to (and is kept as long as) its aab or apk.
    Mapping,
    /// Native debug symbols of an Android build.
    Symbols,
    Log,
    Other(String),
}

impl ArtifactKind {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Ipa => "ipa",
            Self::Archive => "archive",
            Self::Dsym => "dsym",
            Self::XcodeProject => "xcode-project",
            Self::Aab => "aab",
            Self::Apk => "apk",
            Self::Mapping => "mapping",
            Self::Symbols => "symbols",
            Self::Log => "log",
            Self::Other(s) => s,
        }
    }
}

/// A build output file, located inside the job workspace.
#[derive(Clone, Debug)]
pub struct ArtifactOutput {
    pub kind: ArtifactKind,
    pub path: PathBuf,
}

#[derive(Clone, Debug, Default)]
pub struct Artifacts {
    pub items: Vec<ArtifactOutput>,
}

/// Everything an adapter needs, and nothing more: immutable job config, the
/// job's workspace, a bounded event sink, a scoped allowlisted runner and a
/// cancellation token. Adapters have no access to the database or other jobs.
#[derive(Clone)]
pub struct BuildContext {
    pub job: Arc<JobSpec>,
    pub workspace: Workspace,
    pub events: EventSink,
    pub runner: Runner,
    pub cancel: CancellationToken,
}

impl BuildContext {
    /// Returns `Err(Cancelled)` once cancellation was requested.
    pub fn check_cancelled(&self) -> Result<(), BuildError> {
        if self.cancel.is_cancelled() {
            Err(BuildError::Cancelled)
        } else {
            Ok(())
        }
    }
}

/// Framework-specific build logic (spec §9). Core owns workspace lifecycle,
/// queueing, cancellation, publishing and retention; adapters own dependency
/// resolution and artifact generation.
#[async_trait]
pub trait BuildAdapter: Send + Sync {
    fn name(&self) -> &'static str;
    /// Whether jobs need an uploaded source snapshot (extracted into `workspace/src`).
    fn requires_snapshot(&self) -> bool {
        false
    }
    /// How long a job of this adapter may run, when it needs longer (or shorter) than the worker's generic
    /// `job_timeout`. Honoured for `export-ios` jobs only (every other target keeps the generic limit).
    fn timeout(&self) -> Option<Duration> {
        None
    }
    /// The limits for extracting this job's uploaded snapshot. `max` is what the worker allows: an adapter may only
    /// tighten it (for a job whose size class it knows), never raise it. The default is `max`. An `Err` fails the
    /// job before anything is extracted.
    fn snapshot_limits(&self, _job: &JobSpec, max: UnpackLimits) -> Result<UnpackLimits, BuildError> {
        Ok(max)
    }
    /// Cheap checks that explain problems before any heavy work starts.
    async fn validate(&self, ctx: &BuildContext) -> Result<(), BuildError>;
    /// Dependency resolution and workspace preparation.
    async fn prepare(&self, ctx: &BuildContext) -> Result<(), BuildError>;
    /// Produces artifacts inside the workspace.
    async fn build(&self, ctx: &BuildContext) -> Result<Artifacts, BuildError>;
    /// Called by the pipeline itself, whatever the adapter's own cleanup did, after a job ended without artifacts
    /// (failure, timeout, cancellation, shutdown): deletes what this adapter generated in the workspace that may
    /// hold secret values. The adapter's own futures are dropped when a job times out or is cancelled, so cleanup
    /// that lives only inside them may never run, and a failed job's workspace is kept for inspection. Bounded by
    /// the orchestrator (`secret_cleanup_timeout`). Returns false when something that may hold a secret could not
    /// be deleted; the pipeline then deletes the whole workspace. Default: nothing generated, so `true`.
    async fn cleanup_secrets(&self, _ctx: &BuildContext) -> bool {
        true
    }
}

type Entry = (Framework, Platform, Arc<dyn BuildAdapter>);

/// Adapters registered at start-up, keyed by (framework, platform). There is no dynamic plugin
/// loading.
#[derive(Clone, Default)]
pub struct AdapterRegistry {
    adapters: BTreeMap<(&'static str, &'static str), Entry>,
    /// Adapters for the `export-ios` job role, in their own slot: an exporter produces an Xcode project, not
    /// an app for its platform, so it must not make the worker advertise that platform nor enable
    /// distribution (both derive from `adapters` only).
    exporters: BTreeMap<(&'static str, &'static str), Entry>,
}

impl AdapterRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, framework: Framework, platform: Platform, adapter: Arc<dyn BuildAdapter>) -> &mut Self {
        self.adapters
            .insert((framework.as_str(), platform.as_str()), (framework, platform, adapter));
        self
    }

    /// Registers the adapter that runs `export-ios` jobs of (`framework`, `platform`).
    pub fn register_exporter(
        &mut self,
        framework: Framework,
        platform: Platform,
        adapter: Arc<dyn BuildAdapter>,
    ) -> &mut Self {
        self.exporters
            .insert((framework.as_str(), platform.as_str()), (framework, platform, adapter));
        self
    }

    /// The exporter for (`framework`, `platform`), if any. Never returns a build adapter.
    pub fn get_exporter(&self, framework: Framework, platform: Platform) -> Option<Arc<dyn BuildAdapter>> {
        self.exporters
            .get(&(framework.as_str(), platform.as_str()))
            .map(|(_, _, a)| Arc::clone(a))
    }

    /// The adapter that runs a job of `target`: the exporter for `export-ios`, the build adapter for every
    /// other target. A `build` or `testflight` job is never handed an exporter, and the reverse.
    pub fn get_for(&self, target: Target, framework: Framework, platform: Platform) -> Option<Arc<dyn BuildAdapter>> {
        match target {
            Target::ExportIos => self.get_exporter(framework, platform),
            Target::Build | Target::Testflight => self.get(framework, platform),
        }
    }

    /// Platforms with an exporter, in `Platform::ALL` order.
    pub fn exporter_platforms(&self) -> Vec<Platform> {
        Platform::ALL
            .into_iter()
            .filter(|p| self.exporters.values().any(|(_, q, _)| q == p))
            .collect()
    }

    /// `export-ios` when an exporter is registered, else nothing. (`build` and `testflight` depend on the
    /// build adapters and the distributor, which the server adds.)
    pub fn exporter_targets(&self) -> Vec<Target> {
        if self.exporters.is_empty() {
            Vec::new()
        } else {
            vec![Target::ExportIos]
        }
    }

    pub fn get(&self, framework: Framework, platform: Platform) -> Option<Arc<dyn BuildAdapter>> {
        self.adapters
            .get(&(framework.as_str(), platform.as_str()))
            .map(|(_, _, a)| Arc::clone(a))
    }

    /// Distinct registered frameworks (any platform).
    pub fn frameworks(&self) -> Vec<Framework> {
        let mut out: Vec<Framework> = Vec::new();
        for (f, _, _) in self.adapters.values() {
            if !out.contains(f) {
                out.push(*f);
            }
        }
        out
    }

    /// Distinct registered platforms, in `Platform::ALL` order.
    pub fn platforms(&self) -> Vec<Platform> {
        Platform::ALL
            .into_iter()
            .filter(|p| self.adapters.values().any(|(_, q, _)| q == p))
            .collect()
    }

    /// Frameworks with at least one adapter that needs an uploaded source snapshot.
    pub fn snapshot_frameworks(&self) -> Vec<Framework> {
        let mut out: Vec<Framework> = Vec::new();
        for (f, _, a) in self.adapters.values() {
            if a.requires_snapshot() && !out.contains(f) {
                out.push(*f);
            }
        }
        out
    }

    /// Distinct adapter names (build adapters and exporters), sorted. The doctor judges the toolchain of each.
    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .adapters
            .values()
            .chain(self.exporters.values())
            .map(|(_, _, a)| a.name().to_string())
            .collect();
        names.sort();
        names.dedup();
        names
    }
}

#[cfg(test)]
mod registry_tests {
    use super::*;

    struct Stub(bool);
    #[async_trait]
    impl BuildAdapter for Stub {
        fn name(&self) -> &'static str {
            "stub"
        }
        fn requires_snapshot(&self) -> bool {
            self.0
        }
        async fn validate(&self, _: &BuildContext) -> Result<(), BuildError> {
            Ok(())
        }
        async fn prepare(&self, _: &BuildContext) -> Result<(), BuildError> {
            Ok(())
        }
        async fn build(&self, _: &BuildContext) -> Result<Artifacts, BuildError> {
            unreachable!()
        }
    }

    #[test]
    fn exporters_live_in_their_own_slot() {
        let mut r = AdapterRegistry::new();
        r.register(Framework::Unity, Platform::Android, Arc::new(Stub(true)));
        r.register_exporter(Framework::Unity, Platform::Ios, Arc::new(Stub(true)));
        // The exporter does not make the worker an iOS builder.
        assert_eq!(r.platforms(), vec![Platform::Android]);
        assert!(r.get(Framework::Unity, Platform::Ios).is_none());
        assert!(r.get_exporter(Framework::Unity, Platform::Ios).is_some());
        assert!(r.get_exporter(Framework::Unity, Platform::Android).is_none());
        assert_eq!(r.exporter_platforms(), vec![Platform::Ios]);
        assert_eq!(r.exporter_targets(), vec![Target::ExportIos]);
        assert!(r.get_for(Target::ExportIos, Framework::Unity, Platform::Ios).is_some());
        assert!(r.get_for(Target::Build, Framework::Unity, Platform::Ios).is_none());
        assert!(r.get_for(Target::Testflight, Framework::Unity, Platform::Ios).is_none());
        assert!(r.get_for(Target::Build, Framework::Unity, Platform::Android).is_some());
        assert!(
            r.get_for(Target::ExportIos, Framework::Unity, Platform::Android)
                .is_none()
        );
        assert!(AdapterRegistry::new().exporter_targets().is_empty());
    }

    #[test]
    fn an_exporter_only_worker_still_lists_its_adapter_for_the_doctor() {
        let mut r = AdapterRegistry::new();
        r.register_exporter(Framework::Unity, Platform::Ios, Arc::new(Stub(true)));
        assert_eq!(r.names(), vec!["stub".to_string()]);
        assert!(r.platforms().is_empty());
    }

    #[test]
    fn xcode_project_kind_name_is_stable() {
        assert_eq!(ArtifactKind::XcodeProject.as_str(), "xcode-project");
    }

    #[test]
    fn keyed_by_framework_and_platform() {
        let mut r = AdapterRegistry::new();
        r.register(Framework::Flutter, Platform::Android, Arc::new(Stub(true)));
        r.register(Framework::NativeIos, Platform::Ios, Arc::new(Stub(false)));
        assert!(r.get(Framework::Flutter, Platform::Android).is_some());
        assert!(r.get(Framework::Flutter, Platform::Ios).is_none());
        assert!(r.get(Framework::NativeIos, Platform::Android).is_none());
        assert_eq!(r.platforms(), vec![Platform::Ios, Platform::Android]);
        assert_eq!(r.snapshot_frameworks(), vec![Framework::Flutter]);
        assert_eq!(r.frameworks().len(), 2);
        // The same framework on both platforms does not hide either entry.
        r.register(Framework::Flutter, Platform::Ios, Arc::new(Stub(true)));
        assert!(r.get(Framework::Flutter, Platform::Ios).is_some());
        assert!(r.get(Framework::Flutter, Platform::Android).is_some());
        assert_eq!(r.frameworks().len(), 2);
        assert_eq!(r.names(), vec!["stub".to_string()]);
    }
}
