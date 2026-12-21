//! Native iOS build adapter: `xcodebuild archive` -> `-exportArchive` -> verified IPA.
//!
//! Runs only the allowlisted `xcodebuild` through the job runner (argv arrays,
//! cleared environment, workspace-confined cwd). It never handles Apple
//! credentials: signing is whatever the worker's keychain/profiles provide, and
//! API-key based authentication belongs to the distribution milestone.

use async_trait::async_trait;
use jbb_config::{Configuration, SigningMode};
use jbb_core::Framework;
use jbb_orchestrator::{ArtifactKind, ArtifactOutput, Artifacts, BuildAdapter, BuildContext, BuildError, RunSpec};
use jbb_xcode::{
    ArchiveSpec, AuthSpec, BuildConfiguration, ExportOptions, ExportSpec, IpaExpectation, SigningStyle, archive_args,
    auth_args, export_args, export_options_plist, valid_team_id, verify_ipa,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const ADAPTER_NAME: &str = "native-ios";
/// Allowlist key of the build tool.
pub const XCODEBUILD: &str = "xcodebuild";

const DERIVED_DATA: &str = "tmp/DerivedData";
const ARCHIVE: &str = "out/App.xcarchive";
const EXPORT_DIR: &str = "out/export";
const EXPORT_PLIST: &str = "tmp/export.plist";
/// The snapshot is extracted into `src/`; xcodebuild runs from the workspace root.
const SRC_PREFIX: &str = "src";

/// Resolves the App Store Connect API key used for automatic signing. Implemented
/// by the agent against its worker-side profile store; the adapter only ever sees
/// a file path and identifiers.
#[async_trait]
pub trait SigningAuth: Send + Sync {
    async fn api_key(&self, profile_ref: &str) -> Result<Option<AuthSpec>, String>;

    /// Apple team id of the signing profile, used for `automatic` signing when the project
    /// itself sets no team. `Ok(None)` (the default) leaves the project's settings alone.
    async fn team_id(&self, _profile_ref: &str) -> Result<Option<String>, String> {
        Ok(None)
    }
}

pub struct NativeIosAdapter {
    framework: Framework,
    name: &'static str,
    require_macos: bool,
    auth: Option<Arc<dyn SigningAuth>>,
}

impl NativeIosAdapter {
    /// Production adapter: refuses to run anywhere but macOS.
    pub fn new() -> Self {
        Self {
            framework: Framework::NativeIos,
            name: ADAPTER_NAME,
            require_macos: true,
            auth: None,
        }
    }

    /// Reuses the archive/export engine for another framework whose worker-side
    /// input is a complete Xcode project (e.g. a Unity export).
    pub fn for_framework(mut self, framework: Framework, name: &'static str) -> Self {
        self.framework = framework;
        self.name = name;
        self
    }

    /// Enables API-key authentication for `automatic` signing.
    pub fn with_signing_auth(mut self, auth: Arc<dyn SigningAuth>) -> Self {
        self.auth = Some(auth);
        self
    }

    /// Skips the macOS check. For tests with a fake `xcodebuild` only.
    pub fn without_os_check() -> Self {
        Self {
            framework: Framework::NativeIos,
            name: ADAPTER_NAME,
            require_macos: false,
            auth: None,
        }
    }
}

impl Default for NativeIosAdapter {
    fn default() -> Self {
        Self::new()
    }
}

fn archive_spec(ctx: &BuildContext, framework: Framework, signing_team: Option<String>) -> ArchiveSpec {
    let b = &ctx.job.manifest.build;
    ArchiveSpec {
        entry: format!("{SRC_PREFIX}/{}", b.entry.trim_start_matches("./")),
        scheme: b.scheme.clone(),
        configuration: match b.configuration {
            Configuration::Debug => BuildConfiguration::Debug,
            Configuration::Release => BuildConfiguration::Release,
        },
        flavor: if framework == Framework::Flutter {
            b.flavor.clone()
        } else {
            None
        },
        derived_data: DERIVED_DATA.into(),
        archive_path: ARCHIVE.into(),
        marketing_version: ctx.job.version.clone(),
        build_number: u64::from(ctx.job.build_number),
        signing_team,
    }
}

fn export_spec() -> ExportSpec {
    ExportSpec {
        archive_path: ARCHIVE.into(),
        export_path: EXPORT_DIR.into(),
        options_plist: EXPORT_PLIST.into(),
    }
}

fn xcode_env(ctx: &BuildContext) -> Vec<(String, String)> {
    let mut env = vec![
        ("PATH".to_string(), "/usr/bin:/bin:/usr/sbin:/sbin".to_string()),
        ("LANG".to_string(), "en_US.UTF-8".to_string()),
        (
            "TMPDIR".to_string(),
            ctx.workspace.scratch_dir().to_string_lossy().into_owned(),
        ),
    ];
    // Signing assets (keychain, provisioning profiles) live under the real home.
    for key in ["HOME", "USER"] {
        if let Ok(v) = std::env::var(key) {
            env.push((key.to_string(), v));
        }
    }
    env
}

fn run_spec(ctx: &BuildContext, args: Vec<String>, extra_env: &[(String, String)]) -> RunSpec {
    let mut spec = RunSpec::new(XCODEBUILD).args(args);
    for (k, v) in xcode_env(ctx).into_iter().chain(extra_env.iter().cloned()) {
        spec = spec.env(k, v);
    }
    spec
}

fn invalid(e: impl std::fmt::Display) -> BuildError {
    BuildError::Invalid(e.to_string())
}

#[async_trait]
impl BuildAdapter for NativeIosAdapter {
    fn name(&self) -> &'static str {
        self.name
    }

    fn requires_snapshot(&self) -> bool {
        true
    }

    async fn validate(&self, ctx: &BuildContext) -> Result<(), BuildError> {
        if self.require_macos && !cfg!(target_os = "macos") {
            return Err(BuildError::Invalid("iOS builds require a macOS worker".into()));
        }
        let m = &ctx.job.manifest;
        if m.project.framework != self.framework {
            return Err(BuildError::Invalid(format!(
                "the {} adapter cannot build `{}` projects",
                self.name, m.project.framework
            )));
        }
        match &ctx.job.adapter_options {
            serde_json::Value::Null => {}
            serde_json::Value::Object(o) if o.is_empty() => {}
            _ => {
                return Err(BuildError::Invalid(format!(
                    "the {} adapter takes no adapter options",
                    self.name
                )));
            }
        }
        if !ctx.runner.allows(XCODEBUILD) {
            return Err(BuildError::Invalid(
                "`xcodebuild` is not configured on this worker".into(),
            ));
        }
        // Dry run: reject unsafe entry/scheme/version values before any heavy work.
        archive_args(&archive_spec(ctx, self.framework, None)).map_err(invalid)?;
        ctx.events
            .info(&format!(
                "native-ios: {} {} build {} (scheme {})",
                m.project.bundle_id, ctx.job.version, ctx.job.build_number, m.build.scheme
            ))
            .await;
        Ok(())
    }

    async fn prepare(&self, ctx: &BuildContext) -> Result<(), BuildError> {
        let spec = archive_spec(ctx, self.framework, None);
        let entry = ctx.workspace.resolve(&spec.entry).map_err(invalid)?;
        let entry = ctx.workspace.ensure_inside(&entry).await.map_err(|_| {
            BuildError::Invalid(format!(
                "build entry `{}` was not found in the uploaded source",
                ctx.job.manifest.build.entry
            ))
        })?;
        ctx.events
            .info(&format!(
                "native-ios: using {}",
                entry
                    .file_name()
                    .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
            ))
            .await;

        let signing = match ctx.job.manifest.signing.mode.unwrap_or(SigningMode::Automatic) {
            SigningMode::Automatic => SigningStyle::Automatic,
            SigningMode::Manual => SigningStyle::Manual,
        };
        let plan = self.signing_plan(ctx).await?;
        let plist = export_options_plist(&ExportOptions {
            signing,
            team_id: plan.export_team,
        })
        .map_err(invalid)?;
        tokio::fs::write(ctx.workspace.dir().join(EXPORT_PLIST), plist).await?;
        Ok(())
    }

    async fn build(&self, ctx: &BuildContext) -> Result<Artifacts, BuildError> {
        self.build_with_env(ctx, &[]).await
    }
}

impl NativeIosAdapter {
    /// The archive/export/verify pipeline with extra environment variables for `xcodebuild`
    /// (and so for the Run Script phases it executes, e.g. `JAVA_HOME` for Gradle).
    pub async fn build_with_env(
        &self,
        ctx: &BuildContext,
        extra_env: &[(String, String)],
    ) -> Result<Artifacts, BuildError> {
        let auth = self.auth_flags(ctx).await?;
        let plan = self.signing_plan(ctx).await?;
        if let Some(t) = &plan.project_team {
            ctx.events
                .info(&format!(
                    "native-ios: project sets team {t}; the signing profile's team is ignored"
                ))
                .await;
        } else if let Some(t) = &plan.archive_team {
            ctx.events
                .info(&format!(
                    "native-ios: automatic signing with team {t} from the signing profile"
                ))
                .await;
        }

        // 1. archive
        ctx.events.info("native-ios: xcodebuild archive").await;
        let mut args = archive_args(&archive_spec(ctx, self.framework, plan.archive_team.clone())).map_err(invalid)?;
        // Options go before the `archive` action.
        let at = args.iter().position(|a| a == "archive").unwrap_or(args.len());
        args.splice(at..at, auth.clone());
        ctx.runner
            .run(run_spec(ctx, args, extra_env), &ctx.events, &ctx.cancel)
            .await?;
        ctx.check_cancelled()?;

        // 2. export
        ctx.events.info("native-ios: xcodebuild -exportArchive").await;
        let mut args = export_args(&export_spec()).map_err(invalid)?;
        args.extend(auth);
        ctx.runner
            .run(run_spec(ctx, args, extra_env), &ctx.events, &ctx.cancel)
            .await?;
        ctx.check_cancelled()?;

        // 3. find and verify the IPA
        let ipa = find_single_ipa(&ctx.workspace.dir().join(EXPORT_DIR)).await?;
        let m = &ctx.job.manifest;
        let ipa_name = format!(
            "{}-{}-{}.ipa",
            ctx.job.project_id, ctx.job.version, ctx.job.build_number
        );
        let final_ipa = ctx.workspace.out_dir().join(&ipa_name);
        tokio::fs::rename(&ipa, &final_ipa).await?;
        let expect = IpaExpectation {
            bundle_id: m.project.bundle_id.clone(),
            version: ctx.job.version.clone(),
            build: ctx.job.build_number.to_string(),
        };
        let verify_path = final_ipa.clone();
        let info = tokio::task::spawn_blocking(move || verify_ipa(&verify_path, &expect))
            .await
            .map_err(|e| BuildError::failed("build_failed", format!("IPA verification task failed: {e}")))?
            .map_err(|e| BuildError::failed("build_failed", e.to_string()))?;
        ctx.events
            .info(&format!(
                "native-ios: verified {} ({} {} build {})",
                ipa_name, info.bundle_id, info.version, info.build
            ))
            .await;

        let mut items = vec![ArtifactOutput {
            kind: ArtifactKind::Ipa,
            path: final_ipa,
        }];

        // 4. debugging symbols and the archive, as deterministic tar.zst
        let archive_dir = ctx.workspace.dir().join(ARCHIVE);
        let dsyms = archive_dir.join("dSYMs");
        let stem = format!("{}-{}-{}", ctx.job.project_id, ctx.job.version, ctx.job.build_number);
        if tokio::fs::metadata(&dsyms).await.is_ok_and(|m| m.is_dir()) {
            let names = dsym_bundles(&dsyms).await;
            let listed = if names.is_empty() {
                "(none)".to_string()
            } else {
                names.join(", ")
            };
            ctx.events.info(&format!("{}: dSYMs: {listed}", self.name)).await;
            let out = ctx.workspace.out_dir().join(format!("{stem}.dSYMs.tar.zst"));
            pack(&dsyms, &out).await?;
            items.push(ArtifactOutput {
                kind: ArtifactKind::Dsym,
                path: out,
            });
        } else {
            ctx.events.warn("native-ios: the archive contains no dSYMs").await;
        }
        let out = ctx.workspace.out_dir().join(format!("{stem}.xcarchive.tar.zst"));
        pack(&archive_dir, &out).await?;
        items.push(ArtifactOutput {
            kind: ArtifactKind::Archive,
            path: out,
        });
        Ok(Artifacts { items })
    }
}

/// Names of the `*.dSYM` bundles in an archive's `dSYMs` directory, sorted.
async fn dsym_bundles(dir: &Path) -> Vec<String> {
    let mut names = Vec::new();
    if let Ok(mut rd) = tokio::fs::read_dir(dir).await {
        while let Ok(Some(e)) = rd.next_entry().await {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.ends_with(".dSYM") {
                names.push(n);
            }
        }
    }
    names.sort();
    names
}

/// Exactly one `.ipa` must have been exported.
async fn find_single_ipa(dir: &Path) -> Result<PathBuf, BuildError> {
    let mut found = Vec::new();
    let mut rd = tokio::fs::read_dir(dir)
        .await
        .map_err(|_| BuildError::failed("build_failed", "export produced no output directory"))?;
    while let Some(e) = rd.next_entry().await? {
        if e.path().extension().is_some_and(|x| x == "ipa") {
            found.push(e.path());
        }
    }
    match found.len() {
        1 => Ok(found.remove(0)),
        0 => Err(BuildError::failed(
            "build_failed",
            "export finished but produced no .ipa",
        )),
        n => Err(BuildError::failed(
            "build_failed",
            format!("export produced {n} .ipa files, expected one"),
        )),
    }
}

async fn pack(dir: &Path, out: &Path) -> Result<(), BuildError> {
    let (dir, out) = (dir.to_path_buf(), out.to_path_buf());
    tokio::task::spawn_blocking(move || jbb_transfer::pack_dir(&dir, &out, &jbb_transfer::PackOptions::default()))
        .await
        .map_err(|e| BuildError::failed("build_failed", format!("packing task failed: {e}")))?
        .map(|_| ())
        .map_err(|e| BuildError::failed("build_failed", format!("cannot package artifact: {e}")))
}

impl NativeIosAdapter {
    /// `-authenticationKey*` flags when the job uses automatic signing and the
    /// worker has an API key for the manifest's signing profile.
    async fn auth_flags(&self, ctx: &BuildContext) -> Result<Vec<String>, BuildError> {
        let m = &ctx.job.manifest;
        let (Some(SigningMode::Automatic), Some(provider)) = (m.signing.mode, &self.auth) else {
            return Ok(Vec::new());
        };
        match provider.api_key(&m.signing.profile_ref).await {
            Ok(Some(auth)) => {
                ctx.events
                    .info(&format!(
                        "native-ios: automatic signing with App Store Connect API key {}",
                        auth.key_id
                    ))
                    .await;
                auth_args(&auth).map_err(invalid)
            }
            Ok(None) => Ok(Vec::new()),
            Err(e) => Err(BuildError::failed("preflight_failed", e)),
        }
    }
}

/// What to sign with, decided once for `prepare` (export plist) and `build` (archive arguments).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SigningPlan {
    /// `DEVELOPMENT_TEAM`/`CODE_SIGN_STYLE=Automatic` for `archive`; `None` keeps the project's settings.
    pub archive_team: Option<String>,
    /// `teamID` of the export options plist.
    pub export_team: Option<String>,
    /// A team the project file already sets (it wins over the profile's).
    pub project_team: Option<String>,
}

/// The profile's team applies only when the project sets none; when it does, the export
/// uses the project's team too, because that is what signs the archive.
pub fn decide_signing(profile_team: &str, project_team: Option<&str>) -> Result<SigningPlan, String> {
    if let Some(p) = project_team {
        return Ok(SigningPlan {
            archive_team: None,
            export_team: None,
            project_team: Some(p.to_string()),
        });
    }
    if !valid_team_id(profile_team) {
        return Err(format!(
            "the signing profile's team id `{}` is invalid: it must be 10 uppercase letters/digits",
            profile_team
                .chars()
                .filter(|c| !c.is_control())
                .take(32)
                .collect::<String>()
        ));
    }
    Ok(SigningPlan {
        archive_team: Some(profile_team.to_string()),
        export_team: Some(profile_team.to_string()),
        project_team: None,
    })
}

/// The first non-empty `DEVELOPMENT_TEAM = <id>;` build setting of a `project.pbxproj`.
pub fn pbxproj_team(text: &str) -> Option<String> {
    text.lines().find_map(|l| {
        let v = l.trim().strip_prefix("DEVELOPMENT_TEAM = ")?;
        let v = v.trim().trim_end_matches(';').trim().trim_matches('"').trim();
        (!v.is_empty()).then(|| v.to_string())
    })
}

/// `project.pbxproj` files that belong to a build entry: the project itself, or for a
/// workspace the sibling projects (not CocoaPods' `Pods.xcodeproj`).
async fn entry_pbxprojs(entry: &Path) -> Vec<PathBuf> {
    let name = entry.to_string_lossy();
    if name.ends_with(".xcodeproj") {
        return vec![entry.join("project.pbxproj")];
    }
    let mut out = Vec::new();
    if let Some(dir) = entry.parent()
        && let Ok(mut rd) = tokio::fs::read_dir(dir).await
    {
        while let Ok(Some(e)) = rd.next_entry().await {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.ends_with(".xcodeproj") && n != "Pods.xcodeproj" {
                out.push(e.path().join("project.pbxproj"));
            }
        }
    }
    out.sort();
    out
}

impl NativeIosAdapter {
    /// Signing decision for this job. Anything but `automatic` + a configured provider + a
    /// profile with an API key and a team id leaves signing exactly as it was.
    async fn signing_plan(&self, ctx: &BuildContext) -> Result<SigningPlan, BuildError> {
        let m = &ctx.job.manifest;
        let (Some(SigningMode::Automatic), Some(provider)) = (m.signing.mode, &self.auth) else {
            return Ok(SigningPlan::default());
        };
        let profile = &m.signing.profile_ref;
        match provider.api_key(profile).await {
            Ok(Some(_)) => {}
            Ok(None) => return Ok(SigningPlan::default()),
            Err(e) => return Err(BuildError::failed("preflight_failed", e)),
        }
        let team = match provider.team_id(profile).await {
            Ok(Some(t)) if !t.is_empty() => t,
            Ok(_) => return Ok(SigningPlan::default()),
            Err(e) => return Err(BuildError::failed("preflight_failed", e)),
        };
        let project_team = self.project_team(ctx).await;
        decide_signing(&team, project_team.as_deref()).map_err(|e| BuildError::failed("preflight_failed", e))
    }

    /// The team the project file itself sets; unreadable files count as "none".
    async fn project_team(&self, ctx: &BuildContext) -> Option<String> {
        let spec = archive_spec(ctx, self.framework, None);
        let entry = ctx.workspace.resolve(&spec.entry).ok()?;
        let entry = ctx.workspace.ensure_inside(&entry).await.ok()?;
        for pbx in entry_pbxprojs(&entry).await {
            if let Ok(text) = tokio::fs::read_to_string(&pbx).await
                && let Some(t) = pbxproj_team(&text)
            {
                return Some(t);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pbxproj_team_ignores_empty_values_and_other_lines() {
        assert_eq!(pbxproj_team("DEVELOPMENT_TEAM = \"\";"), None);
        assert_eq!(pbxproj_team("\t\t\t\tDEVELOPMENT_TEAM = ;"), None);
        assert_eq!(pbxproj_team("// DEVELOPMENT_TEAM = ABCDE12345;"), None);
        assert_eq!(pbxproj_team("DEVELOPMENT_TEAM[sdk=iphoneos*] = ABCDE12345;"), None);
        assert_eq!(
            pbxproj_team("OTHER = 1;\n\t\tDEVELOPMENT_TEAM = ABCDE12345;\n"),
            Some("ABCDE12345".into())
        );
        assert_eq!(
            pbxproj_team("DEVELOPMENT_TEAM = \"ABCDE12345\";"),
            Some("ABCDE12345".into())
        );
        assert_eq!(
            pbxproj_team("DEVELOPMENT_TEAM = \"\";\nDEVELOPMENT_TEAM = ZZZZZ99999;"),
            Some("ZZZZZ99999".into())
        );
    }

    #[test]
    fn profile_team_applies_to_archive_and_export_when_the_project_has_none() {
        let p = decide_signing("ABCDE12345", None).unwrap();
        assert_eq!(p.archive_team.as_deref(), Some("ABCDE12345"));
        assert_eq!(p.export_team.as_deref(), Some("ABCDE12345"));
        assert_eq!(p.project_team, None);
    }

    #[test]
    fn project_team_wins_and_the_export_options_stay_as_before() {
        let p = decide_signing("ABCDE12345", Some("ZZZZZ99999")).unwrap();
        assert_eq!(p.archive_team, None);
        assert_eq!(p.export_team, None);
        assert_eq!(p.project_team.as_deref(), Some("ZZZZZ99999"));
        let p = decide_signing("ABCDE12345", Some("$(TEAM)")).unwrap();
        assert_eq!((p.archive_team, p.export_team), (None, None));
    }

    #[test]
    fn malformed_profile_team_is_a_clear_error() {
        for bad in ["abcde12345", "ABC", "ABCDE-2345", "ABCDE12345\n"] {
            let e = decide_signing(bad, None).unwrap_err();
            assert!(e.contains("invalid"), "{e}");
        }
    }
}
