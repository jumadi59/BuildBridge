//! Unity adapter. Unity itself runs on the *client* (Windows) and exports an Xcode
//! project; the worker only receives that export, so no Unity install is needed on
//! the Mac. Archive/export/IPA verification is the shared native engine; this
//! crate adds the Unity-specific checks and the version propagation step.

use async_trait::async_trait;
use jbb_adapter_native_ios::NativeIosAdapter;
use jbb_core::Framework;
use jbb_orchestrator::{Artifacts, BuildAdapter, BuildContext, BuildError, JobSpec};
use jbb_transfer::UnpackLimits;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const ADAPTER_NAME: &str = "unity";

const MARKETING_VAR: &str = "$(MARKETING_VERSION)";
const BUILD_VAR: &str = "$(CURRENT_PROJECT_VERSION)";

pub struct UnityAdapter {
    inner: NativeIosAdapter,
}

impl UnityAdapter {
    /// Wraps a configured native engine (signing auth, OS check) for Unity exports.
    pub fn new(engine: NativeIosAdapter) -> Self {
        Self {
            inner: engine.for_framework(Framework::Unity, ADAPTER_NAME),
        }
    }
}

#[async_trait]
impl BuildAdapter for UnityAdapter {
    fn name(&self) -> &'static str {
        ADAPTER_NAME
    }

    fn requires_snapshot(&self) -> bool {
        true
    }

    fn snapshot_limits(&self, job: &JobSpec, max: UnpackLimits) -> Result<UnpackLimits, BuildError> {
        limits_from_options(&job.adapter_options, max).map_err(BuildError::Invalid)
    }

    async fn validate(&self, ctx: &BuildContext) -> Result<(), BuildError> {
        // The native engine takes no options; the only one this adapter knows is read by `snapshot_limits`.
        limits_from_options(&ctx.job.adapter_options, UnpackLimits::default()).map_err(BuildError::Invalid)?;
        let mut job = (*ctx.job).clone();
        job.adapter_options = Value::Null;
        let inner = BuildContext {
            job: Arc::new(job),
            ..ctx.clone()
        };
        self.inner.validate(&inner).await
    }

    async fn prepare(&self, ctx: &BuildContext) -> Result<(), BuildError> {
        let entry = ctx.job.manifest.build.entry.trim_start_matches("./").to_string();
        let entry_path = ctx
            .workspace
            .resolve(&format!("src/{entry}"))
            .map_err(|e| BuildError::Invalid(e.to_string()))?;
        let root = entry_path
            .parent()
            .map_or_else(|| ctx.workspace.src_dir(), Path::to_path_buf);
        if tokio::fs::metadata(&entry_path).await.is_err() {
            return Err(BuildError::Invalid(format!(
                "`{entry}` was not found in the uploaded Unity export (upload the exported Xcode project, not the Unity project)"
            )));
        }
        if !tokio::fs::metadata(root.join("Data")).await.is_ok_and(|m| m.is_dir()) {
            return Err(BuildError::Invalid(
                "the upload does not look like a Unity iOS export (no `Data` folder next to the Xcode project)".into(),
            ));
        }
        let patched = tokio::task::spawn_blocking(move || propagate_version_variables(&root))
            .await
            .map_err(|e| BuildError::failed("build_failed", format!("version propagation task failed: {e}")))?
            .map_err(|e| BuildError::failed("build_failed", format!("cannot prepare Info.plist files: {e}")))?;
        ctx.events
            .info(&format!(
                "unity: version/build now follow the build settings in {} Info.plist file(s)",
                patched.len()
            ))
            .await;
        self.inner.prepare(ctx).await
    }

    async fn build(&self, ctx: &BuildContext) -> Result<Artifacts, BuildError> {
        self.inner.build(ctx).await
    }
}

/// The adapter option that tightens snapshot extraction for one job: `{"snapshotLimits": {"maxFiles": N,
/// "maxBytes": N}}`, both keys optional. A client that knows the size class of what it uploads (the chain's Xcode
/// export is about 0.5 GiB and 3 000 files) asks for less than the worker's maximum, so a hostile or broken archive
/// fails early. The worker only ever lowers its own limits: a larger value is clamped, never honoured.
pub const SNAPSHOT_LIMITS_OPTION: &str = "snapshotLimits";

/// Reads [`SNAPSHOT_LIMITS_OPTION`] from the job's adapter options and clamps it to `max`. No options means `max`;
/// any other option or a malformed value is an error with a message that holds no job data.
pub fn limits_from_options(options: &Value, max: UnpackLimits) -> Result<UnpackLimits, String> {
    let obj = match options {
        Value::Null => return Ok(max),
        Value::Object(o) => o,
        _ => return Err("the unity adapter takes adapter options as an object".into()),
    };
    let mut out = max;
    for (key, value) in obj {
        if key != SNAPSHOT_LIMITS_OPTION {
            return Err(format!("the unity adapter does not know the adapter option `{key}`"));
        }
        let Value::Object(limits) = value else {
            return Err(format!("`{SNAPSHOT_LIMITS_OPTION}` must be an object"));
        };
        for (name, v) in limits {
            let field = match name.as_str() {
                "maxFiles" => &mut out.max_files,
                "maxBytes" => &mut out.max_bytes,
                other => return Err(format!("unknown `{SNAPSHOT_LIMITS_OPTION}` field `{other}`")),
            };
            let n = v
                .as_u64()
                .filter(|n| *n > 0)
                .ok_or_else(|| format!("`{SNAPSHOT_LIMITS_OPTION}.{name}` must be a positive integer"))?;
            *field = n.min(*field);
        }
    }
    Ok(out)
}

/// Unity writes literal `CFBundleShortVersionString`/`CFBundleVersion` values into its
/// Info.plist files. The job's version and build number are passed to `xcodebuild`
/// as build settings, so literals would silently win. This rewrites literal values to
/// `$(MARKETING_VERSION)` / `$(CURRENT_PROJECT_VERSION)` in the export's own plists
/// (the app and any extension folder directly below the export root); the IPA is
/// verified against the job afterwards. Returns the files that changed.
pub fn propagate_version_variables(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut candidates = vec![root.join("Info.plist")];
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        if ft.is_dir() && !ft.is_symlink() {
            let name = entry.file_name().to_string_lossy().into_owned();
            // Generated/third-party trees never hold the app's own Info.plist.
            if matches!(name.as_str(), "Libraries" | "Data" | "Frameworks" | "Pods" | "Classes")
                || name.ends_with(".xcodeproj")
                || name.ends_with(".xcworkspace")
            {
                continue;
            }
            candidates.push(entry.path().join("Info.plist"));
        }
    }
    let mut changed = Vec::new();
    for path in candidates {
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Ok(mut value) = plist::Value::from_file(&path) else {
            continue;
        };
        let Some(dict) = value.as_dictionary_mut() else {
            continue;
        };
        let mut touched = false;
        for (key, var) in [
            ("CFBundleShortVersionString", MARKETING_VAR),
            ("CFBundleVersion", BUILD_VAR),
        ] {
            if dict
                .get(key)
                .and_then(plist::Value::as_string)
                .is_some_and(|s| s != var)
            {
                dict.insert(key.into(), var.into());
                touched = true;
            }
        }
        if touched {
            value
                .to_file_xml(&path)
                .map_err(|e| std::io::Error::other(e.to_string()))?;
            changed.push(path);
        }
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn max() -> UnpackLimits {
        UnpackLimits::default()
    }

    #[test]
    fn snapshot_limits_default_tighten_and_never_exceed_the_workers_maximum() {
        assert_eq!(
            limits_from_options(&Value::Null, max()).unwrap().max_files,
            max().max_files
        );
        let tight = json!({"snapshotLimits": {"maxFiles": 100_000, "maxBytes": 4u64 << 30}});
        let l = limits_from_options(&tight, max()).unwrap();
        assert_eq!((l.max_files, l.max_bytes), (100_000, 4 << 30));
        assert_eq!(l.max_window_log, max().max_window_log);
        // One field alone leaves the other at the worker's maximum.
        let l = limits_from_options(&json!({"snapshotLimits": {"maxFiles": 5}}), max()).unwrap();
        assert_eq!((l.max_files, l.max_bytes), (5, max().max_bytes));
        // A client cannot raise the limits.
        let l = limits_from_options(
            &json!({"snapshotLimits": {"maxFiles": u64::MAX, "maxBytes": u64::MAX}}),
            max(),
        )
        .unwrap();
        assert_eq!((l.max_files, l.max_bytes), (max().max_files, max().max_bytes));
    }

    #[test]
    fn unknown_or_malformed_options_are_refused_with_a_clear_message() {
        for bad in [
            json!(["x"]),
            json!({"other": 1}),
            json!({"snapshotLimits": 3}),
            json!({"snapshotLimits": {"maxFiles": 0}}),
            json!({"snapshotLimits": {"maxFiles": "9"}}),
            json!({"snapshotLimits": {"maxFiles": -1}}),
            json!({"snapshotLimits": {"windowLog": 30}}),
        ] {
            assert!(limits_from_options(&bad, max()).is_err(), "{bad}");
        }
    }

    fn write_plist(path: &Path, version: &str, build: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut d = plist::Dictionary::new();
        d.insert("CFBundleShortVersionString".into(), version.into());
        d.insert("CFBundleVersion".into(), build.into());
        d.insert("CFBundleIdentifier".into(), "com.example.app".into());
        plist::Value::Dictionary(d).to_file_xml(path).unwrap();
    }

    fn read(path: &Path) -> plist::Dictionary {
        plist::Value::from_file(path).unwrap().into_dictionary().unwrap()
    }

    #[test]
    fn literal_versions_become_build_setting_variables_in_app_and_extensions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_plist(&root.join("Info.plist"), "1.0", "7");
        write_plist(&root.join("ShareExt/Info.plist"), "1.0", "7");
        write_plist(&root.join("Libraries/Plugin/Info.plist"), "9.9", "9");
        write_plist(&root.join("Pods/X/Info.plist"), "3", "3");
        let changed = propagate_version_variables(root).unwrap();
        assert_eq!(changed.len(), 2);
        for p in ["Info.plist", "ShareExt/Info.plist"] {
            let d = read(&root.join(p));
            assert_eq!(d["CFBundleShortVersionString"].as_string(), Some(MARKETING_VAR));
            assert_eq!(d["CFBundleVersion"].as_string(), Some(BUILD_VAR));
            assert_eq!(
                d["CFBundleIdentifier"].as_string(),
                Some("com.example.app"),
                "other keys survive"
            );
        }
        assert_eq!(
            read(&root.join("Libraries/Plugin/Info.plist"))["CFBundleVersion"].as_string(),
            Some("9")
        );
        assert_eq!(
            read(&root.join("Pods/X/Info.plist"))["CFBundleVersion"].as_string(),
            Some("3")
        );
    }

    #[test]
    fn already_variable_missing_or_broken_plists_are_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_plist(&root.join("Info.plist"), MARKETING_VAR, BUILD_VAR);
        std::fs::create_dir_all(root.join("Ext")).unwrap();
        std::fs::write(root.join("Ext/Info.plist"), b"not a plist").unwrap();
        assert!(propagate_version_variables(root).unwrap().is_empty());
        assert_eq!(std::fs::read(root.join("Ext/Info.plist")).unwrap(), b"not a plist");
        // No Info.plist at all is fine too.
        let empty = tempfile::tempdir().unwrap();
        assert!(propagate_version_variables(empty.path()).unwrap().is_empty());
    }
}
