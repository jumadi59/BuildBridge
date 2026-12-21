//! Job orchestration: the single-slot pipeline, adapter contract, cancellable
//! subprocess runner, workspace management and bounded event streaming.

pub mod adapter;
pub mod disk;
pub mod distribute;
pub mod events;
pub mod job;
mod pipeline;
pub mod runner;
pub mod workspace;

pub use adapter::{AdapterRegistry, ArtifactKind, ArtifactOutput, Artifacts, BuildAdapter, BuildContext, BuildError};
pub use distribute::{DeployContext, DistError, Distributor, ReleaseError, ReleaseReport, ReleaseRequest, ResumeMode};
pub use events::{EventSink, EventWriter, SinkLimits};
pub use job::{AndroidKeystoreSecrets, JobConfig, JobSecretSource, JobSecretValues, JobSpec};
pub use pipeline::{Orchestrator, OrchestratorConfig};
pub use runner::{RunOutcome, RunSpec, Runner, RunnerError, join_path_dirs};
pub use workspace::{
    KEYSTORE_COPY_PREFIX, ManagedRoot, STALE_MIN_AGE, Workspace, strip_verbatim, sweep_orphan_keystore_copies,
    sweep_orphan_keystore_copies_in,
};
