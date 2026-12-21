//! Client-side Unity support: locate the Editor matching the project, run the
//! batch-mode exporter and verify what it produced. Unity never runs on the Mac.
//!
//! The project is never modified silently: the exporter script is installed by an
//! explicit `jbb unity install`, and version/build are set inside the Editor for
//! the export only (the script restores them).

use std::path::{Path, PathBuf};
use std::time::Duration;

// Editor lookup, argument vectors and result parsing are shared with the worker's Android build.
use jbb_unity_editor::log_tail;
pub use jbb_unity_editor::{
    EXPORT_METHOD, EXPORTER_RELATIVE, EXPORTER_SOURCE, ExportResult, UnityError, check_result, editor_candidates,
    find_editor, parse_project_version, read_project_version,
};

pub const DEFAULT_EXPORT_TIMEOUT: Duration = jbb_core::EXPORT_IOS_TIMEOUT;

/// Writes the exporter into the project (explicit user action). Returns the file path.
pub fn install_exporter(project: &Path) -> Result<PathBuf, UnityError> {
    read_project_version(project)?;
    let dest = project.join(EXPORTER_RELATIVE);
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&dest, EXPORTER_SOURCE)?;
    Ok(dest)
}

pub fn exporter_installed(project: &Path) -> bool {
    project.join(EXPORTER_RELATIVE).is_file()
}

#[derive(Debug, Clone)]
pub struct ExportRequest {
    pub project: PathBuf,
    pub editor: PathBuf,
    /// Empty directory (or not yet existing) that receives the Xcode project.
    pub output: PathBuf,
    pub version: String,
    pub build_number: u64,
    pub expected_bundle_id: String,
    pub timeout: Duration,
}

/// Arguments for the batch-mode export (an argv array, never a shell string).
pub fn export_args(req: &ExportRequest, log: &Path, result: &Path) -> Vec<String> {
    jbb_unity_editor::ios_args(&req.project, &req.output, &req.version, req.build_number, log, result)
}

/// Runs the Editor in batch mode and returns the exported project's directory entry name.
pub async fn export_xcode_project(req: &ExportRequest) -> Result<String, UnityError> {
    if !exporter_installed(&req.project) {
        return Err(UnityError::Invalid(format!(
            "the exporter is not installed in this project; run `jbb unity install {}` first",
            req.project.display()
        )));
    }
    if req.project.join("Temp/UnityLockfile").exists() {
        return Err(UnityError::Invalid(
            "Unity seems to have this project open (Temp/UnityLockfile exists); close it, or delete the file if it is stale"
                .into(),
        ));
    }
    std::fs::create_dir_all(&req.output)?;
    if std::fs::read_dir(&req.output)?.next().is_some() {
        return Err(UnityError::Invalid(format!(
            "the export directory {} is not empty",
            req.output.display()
        )));
    }
    let scratch = tempfile::tempdir()?;
    let log = scratch.path().join("unity.log");
    let result_file = scratch.path().join("result.json");
    let mut cmd = tokio::process::Command::new(&req.editor);
    cmd.args(export_args(req, &log, &result_file))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let mut child = cmd.spawn()?;
    let status = match tokio::time::timeout(req.timeout, child.wait()).await {
        Ok(s) => s?,
        Err(_) => {
            let _ = child.kill().await;
            return Err(UnityError::Failed(format!(
                "Unity did not finish within {} minutes and was stopped",
                req.timeout.as_secs() / 60
            )));
        }
    };
    let parsed = std::fs::read(&result_file)
        .ok()
        .and_then(|b| serde_json::from_slice::<ExportResult>(&b).ok());
    match (status.success(), parsed) {
        (true, Some(r)) => check_result(&r, &req.expected_bundle_id),
        (_, Some(r)) if !r.ok => check_result(&r, &req.expected_bundle_id),
        _ => Err(UnityError::Failed(format!(
            "Unity exited with {status} without a usable result. Last log lines:\n{}",
            log_tail(&log, 25)
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_editor_is_an_actionable_error() {
        let e = find_editor("1.2.3f1", Some(Path::new("/definitely/not/here"))).unwrap_err();
        assert!(e.to_string().contains("not found at"), "{e}");
    }

    #[test]
    fn results_are_checked_against_the_manifest() {
        let ok = ExportResult {
            ok: true,
            unity_version: Some("6000.0.23f1".into()),
            bundle_id: Some("com.example.app".into()),
            xcode_project: Some("Unity-iPhone.xcodeproj".into()),
            ..ExportResult::default()
        };
        assert_eq!(check_result(&ok, "com.example.app").unwrap(), "Unity-iPhone.xcodeproj");
        assert!(
            check_result(&ok, "com.other")
                .unwrap_err()
                .to_string()
                .contains("com.example.app")
        );
        let failed = ExportResult {
            ok: false,
            error: Some("no enabled scenes".into()),
            ..ok.clone()
        };
        assert!(
            check_result(&failed, "com.example.app")
                .unwrap_err()
                .to_string()
                .contains("no enabled scenes")
        );
        let no_bundle = ExportResult { bundle_id: None, ..ok };
        assert!(check_result(&no_bundle, "x").is_err());
    }
    #[test]
    fn install_writes_the_exporter_only_into_unity_projects() {
        let dir = tempfile::tempdir().unwrap();
        assert!(install_exporter(dir.path()).is_err(), "not a Unity project");
        assert!(!dir.path().join("Assets").exists(), "nothing was created");
        std::fs::create_dir_all(dir.path().join("ProjectSettings")).unwrap();
        std::fs::write(
            dir.path().join("ProjectSettings/ProjectVersion.txt"),
            "m_EditorVersion: 6000.0.1f1\n",
        )
        .unwrap();
        let p = install_exporter(dir.path()).unwrap();
        assert!(exporter_installed(dir.path()));
        assert!(
            std::fs::read_to_string(p)
                .unwrap()
                .contains(EXPORT_METHOD.rsplit_once('.').unwrap().0)
        );
    }

    #[test]
    fn export_args_are_a_plain_argv_with_the_job_values() {
        let req = ExportRequest {
            project: "/p".into(),
            editor: "/e".into(),
            output: "/o".into(),
            version: "1.2.3".into(),
            build_number: 42,
            expected_bundle_id: "com.example.app".into(),
            timeout: Duration::from_secs(1),
        };
        let a = export_args(&req, Path::new("/l"), Path::new("/r"));
        let pos = |k: &str| a.iter().position(|x| x == k).unwrap();
        assert_eq!(a[pos("-jbbVersion") + 1], "1.2.3");
        assert_eq!(a[pos("-jbbBuild") + 1], "42");
        assert_eq!(a[pos("-executeMethod") + 1], EXPORT_METHOD);
        assert!(a.contains(&"-batchmode".to_string()) && a.contains(&"-quit".to_string()));
    }
}
