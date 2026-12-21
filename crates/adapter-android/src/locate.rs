//! Finding what Gradle produced, and naming it so that an AAB, an APK and a `mapping.txt` of one job can never
//! collide in the artifact store (which rejects duplicate names).

use crate::gradle::Variant;
use jbb_config::AndroidOutput;
use jbb_orchestrator::BuildError;
use std::path::{Path, PathBuf};

fn failed(msg: impl Into<String>) -> BuildError {
    BuildError::failed("build_failed", msg)
}

/// What a build left behind.
#[derive(Clone, Debug)]
pub struct Located {
    pub artifact: PathBuf,
    pub mapping: Option<PathBuf>,
}

/// The regular (not symlinked) files with extension `ext` directly in `dir`, sorted.
async fn files_with_extension(dir: &Path, ext: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    if let Ok(mut rd) = tokio::fs::read_dir(dir).await {
        while let Ok(Some(e)) = rd.next_entry().await {
            let p = e.path();
            let is_file = tokio::fs::symlink_metadata(&p).await.is_ok_and(|m| m.is_file());
            if is_file && p.extension().is_some_and(|x| x.eq_ignore_ascii_case(ext)) {
                found.push(p);
            }
        }
    }
    found.sort();
    found
}

/// Where the Android Gradle plugin puts `output` of `variant`, below `<module>/build`.
/// `outputs/bundle/<flavorBuildType>/*.aab`; `outputs/apk/<flavor>/<buildType>/*.apk` (or `outputs/apk/<flavorBuildType>`).
fn candidate_dirs(build_dir: &Path, output: AndroidOutput, variant: &Variant) -> Vec<PathBuf> {
    let outputs = build_dir.join("outputs");
    match output {
        AndroidOutput::Aab => vec![outputs.join("bundle").join(variant.dir_name())],
        AndroidOutput::Apk => {
            let mut v = Vec::new();
            if let Some(f) = &variant.flavor {
                v.push(outputs.join("apk").join(f).join(&variant.build_type));
            }
            v.push(outputs.join("apk").join(variant.dir_name()));
            v
        }
    }
}

/// Finds exactly one artifact of `output` for `variant` (an APK split or a second flavor is an error, not a guess)
/// and the variant's `mapping.txt` when the build produced one.
pub async fn locate(build_dir: &Path, output: AndroidOutput, variant: &Variant) -> Result<Located, BuildError> {
    let ext = match output {
        AndroidOutput::Aab => "aab",
        AndroidOutput::Apk => "apk",
    };
    let mut found = Vec::new();
    let dirs = candidate_dirs(build_dir, output, variant);
    for dir in &dirs {
        found = files_with_extension(dir, ext).await;
        if !found.is_empty() {
            break;
        }
    }
    let artifact = match found.len() {
        1 => found.remove(0),
        0 => {
            return Err(failed(format!(
                "Gradle finished but produced no .{ext} for variant `{}` (looked in {})",
                variant.dir_name(),
                dirs.iter()
                    .map(|d| d
                        .strip_prefix(build_dir)
                        .unwrap_or(d)
                        .to_string_lossy()
                        .replace('\\', "/"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        n => {
            return Err(failed(format!(
                "Gradle produced {n} .{ext} files for variant `{}`, expected one (are APK splits enabled?)",
                variant.dir_name()
            )));
        }
    };
    let mapping = build_dir
        .join("outputs")
        .join("mapping")
        .join(variant.dir_name())
        .join("mapping.txt");
    let mapping = tokio::fs::symlink_metadata(&mapping)
        .await
        .is_ok_and(|m| m.is_file())
        .then_some(mapping);
    Ok(Located { artifact, mapping })
}

/// The file names a job publishes: `<project>-<version>-<code>.aab|.apk` and `<...>.mapping.txt`. They differ in
/// their extensions, so an AAB, an APK and a mapping file of one job never share a name.
pub fn artifact_name(project: &str, version: &str, code: u32, output: AndroidOutput) -> String {
    let ext = match output {
        AndroidOutput::Aab => "aab",
        AndroidOutput::Apk => "apk",
    };
    format!("{project}-{version}-{code}.{ext}")
}

pub fn mapping_name(project: &str, version: &str, code: u32) -> String {
    format!("{project}-{version}-{code}.mapping.txt")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(p: &Path) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b"x").unwrap();
    }

    #[tokio::test]
    async fn finds_the_aab_and_its_mapping_for_the_variant() {
        let d = tempfile::tempdir().unwrap();
        let b = d.path();
        touch(&b.join("outputs/bundle/release/app-release.aab"));
        touch(&b.join("outputs/bundle/debug/app-debug.aab"));
        touch(&b.join("outputs/mapping/release/mapping.txt"));
        let v = Variant::new(None, "release").unwrap();
        let l = locate(b, AndroidOutput::Aab, &v).await.unwrap();
        assert!(l.artifact.ends_with("app-release.aab"));
        assert!(l.mapping.unwrap().ends_with("mapping.txt"));
        // No mapping is not an error.
        let v = Variant::new(None, "debug").unwrap();
        let l = locate(b, AndroidOutput::Aab, &v).await.unwrap();
        assert!(l.mapping.is_none());
    }

    #[tokio::test]
    async fn flavored_apks_are_found_in_either_layout() {
        let d = tempfile::tempdir().unwrap();
        let b = d.path();
        touch(&b.join("outputs/apk/free/release/app-free-release.apk"));
        let v = Variant::new(Some("free"), "release").unwrap();
        assert!(
            locate(b, AndroidOutput::Apk, &v)
                .await
                .unwrap()
                .artifact
                .ends_with("app-free-release.apk")
        );
        let d2 = tempfile::tempdir().unwrap();
        touch(&d2.path().join("outputs/apk/freeRelease/app-free-release.apk"));
        assert!(locate(d2.path(), AndroidOutput::Apk, &v).await.is_ok());
        // The other flavor's output is never taken for this one.
        let other = Variant::new(Some("paid"), "release").unwrap();
        assert!(locate(b, AndroidOutput::Apk, &other).await.is_err());
    }

    #[tokio::test]
    async fn nothing_or_several_is_an_error() {
        let d = tempfile::tempdir().unwrap();
        let v = Variant::new(None, "release").unwrap();
        let e = locate(d.path(), AndroidOutput::Aab, &v).await.unwrap_err().to_string();
        assert!(e.contains("no .aab") && e.contains("outputs/bundle/release"), "{e}");
        touch(&d.path().join("outputs/apk/release/a.apk"));
        touch(&d.path().join("outputs/apk/release/b.apk"));
        let e = locate(d.path(), AndroidOutput::Apk, &v).await.unwrap_err().to_string();
        assert!(e.contains("2 .apk files"), "{e}");
    }

    #[test]
    fn names_never_collide_across_kinds() {
        let names = [
            artifact_name("my-app", "1.0.0", 7, AndroidOutput::Aab),
            artifact_name("my-app", "1.0.0", 7, AndroidOutput::Apk),
            mapping_name("my-app", "1.0.0", 7),
        ];
        assert_eq!(names[0], "my-app-1.0.0-7.aab");
        assert_eq!(names[2], "my-app-1.0.0-7.mapping.txt");
        let mut sorted = names.to_vec();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), 3);
    }
}
