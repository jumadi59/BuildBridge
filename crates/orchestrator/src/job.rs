use jbb_config::Manifest;
use jbb_core::{JobId, Target};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The immutable snapshot of configuration stored with every job
/// (`jobs.config_json`): later manifest edits never affect existing jobs.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JobConfig {
    pub manifest: Manifest,
    #[serde(default)]
    pub adapter_options: Value,
}

/// Everything an adapter may know about the job it is executing.
#[derive(Clone, Debug)]
pub struct JobSpec {
    pub job_id: JobId,
    pub project_id: String,
    pub version: String,
    pub build_number: u32,
    pub target: Target,
    pub manifest: Manifest,
    pub adapter_options: Value,
}

/// What a [`JobSecretSource`] knows about one job.
#[derive(Default)]
pub struct JobSecretValues {
    pub secrets: Vec<String>,
    pub passwords: Vec<String>,
}

/// Supplies the secret values of one job (for example an Android keystore's passwords) so the
/// orchestrator can mask them in every event and error message of that job. The source only
/// returns values; it never logs them.
#[async_trait::async_trait]
pub trait JobSecretSource: Send + Sync {
    async fn secrets_for(&self, manifest: &jbb_config::Manifest) -> Vec<String>;

    /// The subset of secrets that are passwords: masked even when very short. Default: none.
    async fn passwords_for(&self, _manifest: &jbb_config::Manifest) -> Vec<String> {
        Vec::new()
    }

    /// Both lists at once, telling "this job has no secrets" (`Ok`, possibly empty) from "the secrets exist but cannot
    /// be read now" (`Err`, a message that holds no secret). The pipeline retries an `Err` and then fails the job before
    /// it builds: a job whose passwords are unknown must not run with a redactor that cannot mask them.
    async fn load(&self, manifest: &jbb_config::Manifest) -> Result<JobSecretValues, String> {
        Ok(JobSecretValues {
            secrets: self.secrets_for(manifest).await,
            passwords: self.passwords_for(manifest).await,
        })
    }
}

/// Masks an Android keystore's alias and passwords in the events and errors of the jobs that
/// sign with it (the reference is the manifest's `signing.profileRef`).
pub struct AndroidKeystoreSecrets {
    store: jbb_signing::android::AndroidKeystoreStore,
}

impl AndroidKeystoreSecrets {
    pub fn new(root: &std::path::Path) -> Self {
        Self {
            store: jbb_signing::android::AndroidKeystoreStore::new(root),
        }
    }
}

#[async_trait::async_trait]
impl JobSecretSource for AndroidKeystoreSecrets {
    async fn load(&self, manifest: &Manifest) -> Result<JobSecretValues, String> {
        if manifest.build.platform != jbb_core::Platform::Android {
            return Ok(JobSecretValues::default());
        }
        let store = self.store.clone();
        let reference = manifest.signing.profile_ref.clone();
        // Loading may run DPAPI through a helper process: keep it off the async threads.
        let loaded = tokio::task::spawn_blocking(move || store.load(&reference))
            .await
            .map_err(|_| "the signing profile could not be read".to_string())?;
        match loaded {
            Ok(s) => Ok(JobSecretValues {
                secrets: s.redaction_values(),
                passwords: s.password_values(),
            }),
            // No such profile: nothing to mask, and the build refuses the job with its own message.
            Err(jbb_signing::SigningError::Missing(_) | jbb_signing::SigningError::InvalidRef(_)) => {
                Ok(JobSecretValues::default())
            }
            // The profile exists but cannot be read (a transient DPAPI failure, a locked file): the details could
            // name a path, so only the profile reference is said.
            Err(_) => Err(format!(
                "the signing profile `{}` exists but could not be read",
                manifest.signing.profile_ref
            )),
        }
    }

    async fn secrets_for(&self, manifest: &Manifest) -> Vec<String> {
        if manifest.build.platform != jbb_core::Platform::Android {
            return Vec::new();
        }
        let store = self.store.clone();
        let reference = manifest.signing.profile_ref.clone();
        // Loading may run DPAPI through a helper process: keep it off the async threads.
        tokio::task::spawn_blocking(move || store.load(&reference).map(|s| s.redaction_values()).unwrap_or_default())
            .await
            .unwrap_or_default()
    }

    async fn passwords_for(&self, manifest: &Manifest) -> Vec<String> {
        if manifest.build.platform != jbb_core::Platform::Android {
            return Vec::new();
        }
        let store = self.store.clone();
        let reference = manifest.signing.profile_ref.clone();
        tokio::task::spawn_blocking(move || store.load(&reference).map(|s| s.password_values()).unwrap_or_default())
            .await
            .unwrap_or_default()
    }
}
