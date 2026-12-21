use super::*;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

fn no_cancel() -> AtomicBool {
    AtomicBool::new(false)
}

fn write(root: &Path, rel: &str, data: &[u8]) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, data).unwrap();
}

fn list(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        for e in fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            let p = e.path();
            if p.is_dir() {
                walk(root, &p, out);
            } else {
                let rel = p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
                out.push((rel, fs::read(&p).unwrap()));
            }
        }
    }
    walk(root, root, &mut out);
    out.sort();
    out
}

fn sample_tree() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "App.xcodeproj/project.pbxproj", b"// pbx");
    write(d.path(), "Sources/main.swift", b"print(\"hi\")");
    write(d.path(), "Sources/deep/er/file.txt", &vec![7u8; 100_000]);
    write(d.path(), "gradlew", b"#!/bin/sh\necho hi\n");
    write(d.path(), "empty.txt", b"");
    write(d.path(), ".git/config", b"secret-ish");
    write(d.path(), "build/out.o", b"obj");
    write(d.path(), "notes.log", b"log");
    fs::create_dir_all(d.path().join("emptydir")).unwrap();
    d
}

#[test]
fn roundtrip_preserves_content_and_applies_default_excludes() {
    let src = sample_tree();
    let work = tempfile::tempdir().unwrap();
    let archive = work.path().join("s.tar.zst");
    let res = pack_dir(src.path(), &archive, &PackOptions::default()).unwrap();
    assert_eq!(res.compressed_bytes, fs::metadata(&archive).unwrap().len());
    assert_eq!(sha256_file(&archive).unwrap().0, res.sha256);

    let dest = work.path().join("out");
    fs::create_dir(&dest).unwrap();
    let un = unpack(&archive, &dest, &UnpackLimits::default(), &no_cancel()).unwrap();
    assert_eq!(un.files, res.files);
    assert!(dest.join("emptydir").is_dir());
    let got = list(&dest);
    assert!(
        got.iter().all(|(p, _)| !p.starts_with(".git")),
        ".git is excluded by default"
    );
    let mut want = list(src.path());
    want.retain(|(p, _)| !p.starts_with(".git"));
    assert_eq!(got, want);
}

#[test]
fn user_excludes_apply() {
    let src = sample_tree();
    let work = tempfile::tempdir().unwrap();
    let archive = work.path().join("s.tar.zst");
    let opts = PackOptions {
        excludes: ExcludeSet::new(["build", "*.log", "Sources/deep"]),
        ..PackOptions::default()
    };
    pack_dir(src.path(), &archive, &opts).unwrap();
    let dest = work.path().join("out");
    fs::create_dir(&dest).unwrap();
    unpack(&archive, &dest, &UnpackLimits::default(), &no_cancel()).unwrap();
    let names: Vec<String> = list(&dest).into_iter().map(|(p, _)| p).collect();
    assert!(
        !names
            .iter()
            .any(|p| p.starts_with("build") || p.ends_with(".log") || p.contains("deep")),
        "{names:?}"
    );
    assert!(names.contains(&"Sources/main.swift".to_string()));
}

#[test]
fn packing_is_deterministic() {
    let src = sample_tree();
    let work = tempfile::tempdir().unwrap();
    let a = pack_dir(src.path(), &work.path().join("a.tar.zst"), &PackOptions::default()).unwrap();
    let b = pack_dir(src.path(), &work.path().join("b.tar.zst"), &PackOptions::default()).unwrap();
    assert_eq!(a.sha256, b.sha256, "same tree must give the same snapshot identity");
    write(src.path(), "Sources/main.swift", b"changed");
    let c = pack_dir(src.path(), &work.path().join("c.tar.zst"), &PackOptions::default()).unwrap();
    assert_ne!(a.sha256, c.sha256);
}

#[cfg(unix)]
#[test]
fn executable_bit_is_restored_only_for_scripts() {
    use std::os::unix::fs::PermissionsExt;
    let src = sample_tree();
    let work = tempfile::tempdir().unwrap();
    let archive = work.path().join("s.tar.zst");
    pack_dir(src.path(), &archive, &PackOptions::default()).unwrap();
    let dest = work.path().join("out");
    fs::create_dir(&dest).unwrap();
    unpack(&archive, &dest, &UnpackLimits::default(), &no_cancel()).unwrap();
    assert_eq!(
        fs::metadata(dest.join("gradlew")).unwrap().permissions().mode() & 0o777,
        0o755
    );
    assert_eq!(
        fs::metadata(dest.join("empty.txt")).unwrap().permissions().mode() & 0o777,
        0o644
    );
}

#[test]
fn pack_limits() {
    let src = sample_tree();
    let work = tempfile::tempdir().unwrap();
    let opts = PackOptions {
        max_files: 2,
        ..PackOptions::default()
    };
    assert!(matches!(
        pack_dir(src.path(), &work.path().join("a"), &opts),
        Err(TransferError::Limit(_))
    ));
    let opts = PackOptions {
        max_bytes: 10,
        ..PackOptions::default()
    };
    assert!(matches!(
        pack_dir(src.path(), &work.path().join("b"), &opts),
        Err(TransferError::Limit(_))
    ));
}

// ---------------------------------------------------------------- hostile archives

enum Kind {
    File,
    Dir,
    Sym(&'static str),
    Hard(&'static str),
    Fifo,
}

/// Builds a tar.zst with raw (unvalidated) entry names.
fn evil(dir: &Path, entries: &[(&str, Kind, &[u8])]) -> PathBuf {
    let path = dir.join("evil.tar.zst");
    let enc = zstd::stream::write::Encoder::new(fs::File::create(&path).unwrap(), 1).unwrap();
    let mut b = tar::Builder::new(enc);
    for (name, kind, data) in entries {
        let mut h = tar::Header::new_gnu();
        h.as_gnu_mut().unwrap().name[..name.len()].copy_from_slice(name.as_bytes());
        h.set_mode(0o644);
        h.set_size(if matches!(kind, Kind::File) {
            data.len() as u64
        } else {
            0
        });
        match kind {
            Kind::File => h.set_entry_type(tar::EntryType::Regular),
            Kind::Dir => h.set_entry_type(tar::EntryType::Directory),
            Kind::Sym(t) => {
                h.set_entry_type(tar::EntryType::Symlink);
                h.set_link_name(t).unwrap();
            }
            Kind::Hard(t) => {
                h.set_entry_type(tar::EntryType::Link);
                h.set_link_name(t).unwrap();
            }
            Kind::Fifo => h.set_entry_type(tar::EntryType::Fifo),
        }
        h.set_cksum();
        b.append(&h, if matches!(kind, Kind::File) { *data } else { &b""[..] })
            .unwrap();
    }
    b.into_inner().unwrap().finish().unwrap();
    path
}

fn try_unpack(entries: &[(&str, Kind, &[u8])]) -> (Result<UnpackResult>, tempfile::TempDir) {
    let work = tempfile::tempdir().unwrap();
    let archive = evil(work.path(), entries);
    let dest = work.path().join("out");
    fs::create_dir(&dest).unwrap();
    let r = unpack(&archive, &dest, &UnpackLimits::default(), &no_cancel());
    (r, work)
}

#[test]
fn traversal_and_absolute_paths_are_rejected_and_nothing_escapes() {
    for bad in [
        "../evil.txt",
        "a/../../evil.txt",
        "/abs/evil.txt",
        "C:/evil.txt",
        "a\\b.txt",
        "x/../../../etc/passwd",
    ] {
        let (r, work) = try_unpack(&[(bad, Kind::File, b"x")]);
        assert!(matches!(r, Err(TransferError::Unsafe { .. })), "{bad}: {r:?}");
        assert!(!work.path().join("evil.txt").exists(), "{bad} escaped");
    }
}

#[test]
fn links_and_special_files_are_rejected() {
    let (r, _w) = try_unpack(&[("a", Kind::File, b"x"), ("b", Kind::Hard("a"), b"")]);
    assert!(
        matches!(
            r,
            Err(TransferError::Unsafe {
                reason: "hard links are not allowed",
                ..
            })
        ),
        "{r:?}"
    );
    let (r, _w) = try_unpack(&[("fifo", Kind::Fifo, b"")]);
    assert!(matches!(r, Err(TransferError::Unsafe { .. })), "{r:?}");
    for target in ["/etc/passwd", "../../outside", "C:\\x"] {
        let (r, _w) = try_unpack(&[("link", Kind::Sym(target), b"")]);
        assert!(matches!(r, Err(TransferError::Unsafe { .. })), "{target:?}: {r:?}");
    }
}

#[cfg(unix)]
#[test]
fn writing_through_a_symlink_is_blocked() {
    // A safe-looking relative link to a sibling dir, then a file "through" it.
    let (r, w) = try_unpack(&[
        ("real", Kind::Dir, b""),
        ("alias", Kind::Sym("real"), b""),
        ("alias/pwn.txt", Kind::File, b"x"),
    ]);
    assert!(
        matches!(
            r,
            Err(TransferError::Unsafe {
                reason: "path traverses a symlink",
                ..
            })
        ),
        "{r:?}"
    );
    assert!(!w.path().join("out/real/pwn.txt").exists());
    // Safe relative symlinks themselves are fine.
    let (r, w) = try_unpack(&[("real", Kind::Dir, b""), ("alias", Kind::Sym("real"), b"")]);
    r.unwrap();
    assert!(
        w.path()
            .join("out/alias")
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[cfg(windows)]
#[test]
fn windows_hazardous_names_are_rejected() {
    for bad in ["a.txt:s", "CON", "dir/nul.txt", "x.", "y "] {
        let (r, _w) = try_unpack(&[(bad, Kind::File, b"x")]);
        assert!(matches!(r, Err(TransferError::Unsafe { .. })), "{bad}: {r:?}");
    }
    let (r, _w) = try_unpack(&[("ok/a.txt", Kind::File, b"x")]);
    r.unwrap();
}

#[cfg(windows)]
#[test]
fn windows_symlinks_are_skipped_in_generated_dirs_and_fail_elsewhere() {
    let (r, w) = try_unpack(&[
        ("ios/.symlinks/plugins/x", Kind::Sym("../../y"), b""),
        ("keep.txt", Kind::File, b"k"),
    ]);
    let r = r.unwrap();
    assert_eq!((r.skipped_links, r.files), (1, 1));
    assert!(w.path().join("out/keep.txt").exists());
    let (r, _w) = try_unpack(&[("src", Kind::Dir, b""), ("src/link", Kind::Sym("other"), b"")]);
    assert!(matches!(r, Err(TransferError::Unsafe { .. })), "{r:?}");
}

#[test]
fn duplicate_entries_are_rejected() {
    let (r, _w) = try_unpack(&[("a.txt", Kind::File, b"1"), ("a.txt", Kind::File, b"2")]);
    assert!(
        matches!(
            r,
            Err(TransferError::Unsafe {
                reason: "duplicate entry",
                ..
            })
        ),
        "{r:?}"
    );
}

#[test]
fn file_count_and_expanded_size_limits() {
    let work = tempfile::tempdir().unwrap();
    let many: Vec<(String, Kind, &[u8])> = (0..50).map(|i| (format!("f{i}"), Kind::File, &b"x"[..])).collect();
    let refs: Vec<(&str, Kind, &[u8])> = many
        .iter()
        .map(|(n, k, d)| {
            (
                n.as_str(),
                match k {
                    Kind::File => Kind::File,
                    _ => Kind::Dir,
                },
                *d,
            )
        })
        .collect();
    let archive = evil(work.path(), &refs);
    let dest = work.path().join("out");
    fs::create_dir(&dest).unwrap();
    let limits = UnpackLimits {
        max_files: 10,
        ..UnpackLimits::default()
    };
    assert!(matches!(
        unpack(&archive, &dest, &limits, &no_cancel()),
        Err(TransferError::Limit(_))
    ));
}

#[test]
fn directory_entries_count_against_max_files() {
    let work = tempfile::tempdir().unwrap();
    let dirs: Vec<(String, Kind, &[u8])> = (0..6).map(|i| (format!("d{i}"), Kind::Dir, &b""[..])).collect();
    let refs: Vec<(&str, Kind, &[u8])> = dirs.iter().map(|(n, _, d)| (n.as_str(), Kind::Dir, *d)).collect();
    let archive = evil(work.path(), &refs);
    let dest = work.path().join("out");
    fs::create_dir(&dest).unwrap();
    let limits = UnpackLimits {
        max_files: 5,
        ..UnpackLimits::default()
    };
    assert!(matches!(
        unpack(&archive, &dest, &limits, &no_cancel()),
        Err(TransferError::Limit("too many files"))
    ));
    // Directories and files share the budget.
    let mixed = evil(
        work.path(),
        &[
            ("d", Kind::Dir, b""),
            ("d/a", Kind::File, b"x"),
            ("d/b", Kind::File, b"x"),
        ],
    );
    let dest = work.path().join("out2");
    fs::create_dir(&dest).unwrap();
    let limits = UnpackLimits {
        max_files: 2,
        ..UnpackLimits::default()
    };
    assert!(matches!(
        unpack(&mixed, &dest, &limits, &no_cancel()),
        Err(TransferError::Limit("too many files"))
    ));
    let limits = UnpackLimits {
        max_files: 3,
        ..UnpackLimits::default()
    };
    let dest = work.path().join("out3");
    fs::create_dir(&dest).unwrap();
    unpack(&mixed, &dest, &limits, &no_cancel()).unwrap();
}

#[cfg(unix)]
#[test]
fn a_symlink_that_escapes_through_earlier_symlinks_is_rejected() {
    // `d/a -> ..` is the root; `d/b -> a/..` looks like it stays inside d/ but is root/.. once `a` is followed.
    let (r, _w) = try_unpack(&[
        ("d", Kind::Dir, b""),
        ("d/a", Kind::Sym(".."), b""),
        ("d/b", Kind::Sym("a/.."), b""),
    ]);
    assert!(
        matches!(
            r,
            Err(TransferError::Unsafe {
                reason: "symlink target is unsafe",
                ..
            })
        ),
        "{r:?}"
    );
    // A chain of links that stays inside is fine, and so is a link to a link.
    let (r, w) = try_unpack(&[
        ("d", Kind::Dir, b""),
        ("real", Kind::Dir, b""),
        ("d/a", Kind::Sym(".."), b""),
        ("d/b", Kind::Sym("a/real"), b""),
        ("c", Kind::Sym("d/b"), b""),
    ]);
    r.unwrap();
    assert!(
        w.path()
            .join("out/c")
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[cfg(unix)]
#[test]
fn a_later_symlink_cannot_redirect_an_earlier_one_outside() {
    // `a/L -> b/../../z` is inside while `a/b` is a directory; the later `a/b -> .` makes it root/../z.
    let (r, _w) = try_unpack(&[
        ("a", Kind::Dir, b""),
        ("a/L", Kind::Sym("b/../../z"), b""),
        ("a/b", Kind::Sym("."), b""),
    ]);
    assert!(matches!(r, Err(TransferError::Unsafe { .. })), "{r:?}");
}

#[cfg(unix)]
#[test]
fn symlink_loops_and_symlinks_count_against_the_limits() {
    let (r, _w) = try_unpack(&[
        ("d", Kind::Dir, b""),
        ("d/x", Kind::Sym("y"), b""),
        ("d/y", Kind::Sym("x"), b""),
    ]);
    assert!(matches!(r, Err(TransferError::Unsafe { .. })), "{r:?}");
    let work = tempfile::tempdir().unwrap();
    let archive = evil(
        work.path(),
        &[
            ("real", Kind::Dir, b""),
            ("l1", Kind::Sym("real"), b""),
            ("l2", Kind::Sym("real"), b""),
        ],
    );
    let dest = work.path().join("out");
    fs::create_dir(&dest).unwrap();
    let limits = UnpackLimits {
        max_files: 2,
        ..UnpackLimits::default()
    };
    assert!(matches!(
        unpack(&archive, &dest, &limits, &no_cancel()),
        Err(TransferError::Limit("too many files"))
    ));
}
#[test]
fn decompression_bombs_are_stopped_by_the_expanded_size_limit() {
    // 64 MiB of zeros compresses to a few KiB.
    let src = tempfile::tempdir().unwrap();
    let f = fs::File::create(src.path().join("zeros.bin")).unwrap();
    f.set_len(64 * 1024 * 1024).unwrap();
    let work = tempfile::tempdir().unwrap();
    let archive = work.path().join("bomb.tar.zst");
    let packed = pack_dir(src.path(), &archive, &PackOptions::default()).unwrap();
    assert!(packed.compressed_bytes < 1024 * 1024, "{}", packed.compressed_bytes);
    let dest = work.path().join("out");
    fs::create_dir(&dest).unwrap();
    let limits = UnpackLimits {
        max_bytes: 1024 * 1024,
        ..UnpackLimits::default()
    };
    assert!(matches!(
        unpack(&archive, &dest, &limits, &no_cancel()),
        Err(TransferError::Limit(_))
    ));
    let written: u64 = list(&dest).iter().map(|(_, d)| d.len() as u64).sum();
    assert!(written <= 1024 * 1024, "bomb wrote {written} bytes");
}

#[test]
fn truncated_and_garbage_archives_fail_cleanly() {
    let src = sample_tree();
    let work = tempfile::tempdir().unwrap();
    let archive = work.path().join("s.tar.zst");
    pack_dir(src.path(), &archive, &PackOptions::default()).unwrap();
    let bytes = fs::read(&archive).unwrap();
    let dest = work.path().join("out");
    fs::create_dir(&dest).unwrap();
    fs::write(&archive, &bytes[..bytes.len() / 2]).unwrap();
    assert!(unpack(&archive, &dest, &UnpackLimits::default(), &no_cancel()).is_err());
    fs::write(&archive, b"this is not zstd at all").unwrap();
    assert!(unpack(&archive, &dest, &UnpackLimits::default(), &no_cancel()).is_err());
}

#[test]
fn cancellation_stops_extraction() {
    let src = sample_tree();
    let work = tempfile::tempdir().unwrap();
    let archive = work.path().join("s.tar.zst");
    pack_dir(src.path(), &archive, &PackOptions::default()).unwrap();
    let dest = work.path().join("out");
    fs::create_dir(&dest).unwrap();
    let cancel = AtomicBool::new(true);
    assert!(matches!(
        unpack(&archive, &dest, &UnpackLimits::default(), &cancel),
        Err(TransferError::Cancelled)
    ));
}

#[test]
fn exclude_matching_rules() {
    let e = ExcludeSet::new(["build", "*.log", "Sources/deep", "**/node_modules/"]);
    for yes in [
        ".git",
        "a/.git/x",
        "build",
        "x/build/y",
        "a.log",
        "d/b.log",
        "Sources/deep",
        "Sources/deep/x",
        "n/node_modules/m",
        ".DS_Store",
    ] {
        assert!(e.is_excluded(yes), "{yes}");
    }
    for no in ["builds", "Sources/deeper", "src/main.rs", "log", "mybuild"] {
        assert!(!e.is_excluded(no), "{no}");
    }
}

#[test]
fn rooted_excludes_only_match_at_the_archive_root() {
    let e = ExcludeSet::new(["/build/", "/.fvm/flutter_sdk", "/ios/Pods"]);
    for yes in ["build", "build/x/y", ".fvm/flutter_sdk", "ios/Pods/Manifest.lock"] {
        assert!(e.is_excluded(yes), "{yes}");
    }
    for no in [
        "lib/build/x.dart",
        "lib/build",
        ".fvm/fvm_config.json",
        "ios/Runner/Pods",
        "x/ios/Pods",
    ] {
        assert!(!e.is_excluded(no), "{no}");
    }
}

#[test]
fn rooted_star_segments_match_one_directory_level() {
    let e = ExcludeSet::new(["/*/build", "/local.properties"]);
    for yes in [
        "shared/build",
        "shared/build/x/y",
        "androidApp/build/outputs",
        "local.properties",
    ] {
        assert!(e.is_excluded(yes), "{yes}");
    }
    for no in [
        "build",
        "shared/src/build/Foo.kt",
        "a/b/build",
        "shared/builds",
        "sub/local.properties",
    ] {
        assert!(!e.is_excluded(no), "{no}");
    }
}

#[test]
fn android_secret_patterns_match_signing_material_only() {
    let e = ExcludeSet::only_android_secrets();
    for p in [
        "key.properties",
        "android/key.properties",
        "keystore.properties",
        "app/signing.properties",
        "a/b/up.jks",
        "x.keystore",
        ".keystore",
        "a/r.p12",
        "r.pfx",
        "a/b/c.jceks",
        "upload-keystore.jks",
        "app/upload-keystore.bks",
        "upload-keystore.p12",
        "keystore/any.bin",
        "keystores/any.bin",
        "android/app/keystore/x",
        "android/keystores",
    ] {
        assert!(e.is_excluded(p), "{p} must match");
    }
    for p in [
        "app/google-services.json",
        "app/src/main/java/com/x/keystore/Store.kt",
        "lib/keystore_helper.dart",
        "android/app/build.gradle",
        ".git/config",
        "upload-keystore-notes.txt",
        "my-upload-keystore.txt",
    ] {
        let hit = e.is_excluded(p);
        // `upload-keystore-notes.txt` starts with `upload-keystore` but has no `.` right after it.
        assert!(!hit, "{p} must not match");
    }
}

#[test]
fn remove_matching_deletes_matches_and_leaves_everything_else() {
    let d = tempfile::tempdir().unwrap();
    for (rel, body) in [
        ("a/key.properties", "x"),
        ("a/b/c.p12", "x"),
        ("keystore/k.bin", "x"),
        (".git/HEAD", "ref"),
        ("a/keep.txt", "k"),
        ("app/src/main/java/keystore/S.kt", "k"),
    ] {
        let f = d.path().join(rel);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, body).unwrap();
    }
    let set = ExcludeSet::only_android_secrets();
    assert_eq!(set.remove_matching(d.path()).unwrap(), 3);
    assert!(!d.path().join("a/key.properties").exists());
    assert!(!d.path().join("a/b/c.p12").exists());
    assert!(!d.path().join("keystore").exists());
    for keep in ["a/keep.txt", ".git/HEAD", "app/src/main/java/keystore/S.kt"] {
        assert!(d.path().join(keep).exists(), "{keep}");
    }
}

#[test]
fn android_secret_patterns_match_ascii_case_insensitively() {
    // NTFS and APFS: these are the same files as their lower-case names.
    let e = ExcludeSet::only_android_secrets();
    for p in [
        "KEY.PROPERTIES",
        "android/Key.Properties",
        "Keystore.Properties",
        "app/Release.JKS",
        "a/b/UP.Keystore",
        "A.P12",
        "x/R.PFX",
        "Upload-Keystore.BKS",
        "Keystore/any.bin",
        "KEYSTORES/x",
        "Android/App/Keystore",
    ] {
        assert!(e.is_excluded(p), "{p} must match");
    }
    assert!(!e.is_excluded("app/src/main/java/Keystore/Store.kt"));
    // Removal deletes the differently-cased files too.
    let d = tempfile::tempdir().unwrap();
    for rel in ["a/KEY.PROPERTIES", "Keystore/k.bin", "b/Release.JKS", "a/keep.txt"] {
        let f = d.path().join(rel);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, "x").unwrap();
    }
    assert_eq!(e.remove_matching(d.path()).unwrap(), 3);
    assert!(d.path().join("a/keep.txt").exists());
    // User excludes stay case-sensitive.
    let user = ExcludeSet::new(["Build", "*.LOG"]);
    assert!(user.is_excluded("Build/x") && user.is_excluded("a.LOG"));
    assert!(!user.is_excluded("build/x") && !user.is_excluded("a.log"));
}

#[test]
fn user_excludes_keep_their_exact_old_glob_semantics_and_only_the_secret_list_globs_freely() {
    // An iOS `source.exclude` of `Build*` was the literal name `Build*`, never a prefix glob.
    let e = ExcludeSet::new(["Build*", "a*b", "*.log"]);
    assert!(!e.is_excluded("BuildOutput/x"));
    assert!(!e.is_excluded("axb"));
    assert!(e.is_excluded("Build*"));
    assert!(e.is_excluded("x/y.log"));
    // The built-in secret list globs in the middle of a name (`upload-keystore.*`), but only when asked for.
    assert!(!e.is_excluded("upload-keystore.jks"));
    let with = ExcludeSet::new(["Build*"]).with_android_secrets();
    assert!(with.is_excluded("upload-keystore.jks"));
    assert!(!with.is_excluded("BuildOutput/x"));
}

// ---- pack_xcode_export -------------------------------------------------------------------------------------

const MACHO_ARM64: &[u8] = &[0xcf, 0xfa, 0xed, 0xfe, 0x0c, 0x00, 0x00, 0x01, 1, 2, 3, 4];

fn export_tree() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    write(
        d.path(),
        "Unity-iPhone.xcodeproj/project.pbxproj",
        b"// pbx\r\nkeep crlf\r\n",
    );
    write(
        d.path(),
        "Il2CppOutputProject/IL2CPP/build/deploy_arm64/il2cpp",
        MACHO_ARM64,
    );
    write(
        d.path(),
        "Il2CppOutputProject/IL2CPP/build/deploy_arm64/data.bin",
        &[1, 2, 3, 4, 5, 6, 7, 8, 9],
    );
    write(d.path(), "MapFileParser.sh", b"#!/bin/sh\r\necho one\r\necho two\r\n");
    write(d.path(), "tools/process_symbols_x.sh", b"echo lf only\n");
    write(d.path(), "tools/noext", b"#!/usr/bin/env python3\r\nprint(1)\r\n");
    write(d.path(), "Classes/Native.cpp", b"int x;\r\n");
    d
}

fn pack_export_to(src: &Path, name: &str) -> (tempfile::TempDir, PathBuf, PackResult, ExportReport) {
    let work = tempfile::tempdir().unwrap();
    let archive = work.path().join(name);
    let (res, report) = pack_xcode_export(src, &archive, &PackOptions::default()).unwrap();
    (work, archive, res, report)
}

#[test]
fn an_export_packed_twice_has_the_same_sha256() {
    let src = export_tree();
    let (_w1, _a1, one, _) = pack_export_to(src.path(), "xcode-project.tar.zst");
    let (_w2, _a2, two, _) = pack_export_to(src.path(), "xcode-project.tar.zst");
    assert_eq!(one.sha256, two.sha256);
    assert_eq!(sha256_file(&_a1).unwrap().0, one.sha256);
}

#[test]
fn the_report_lists_executables_and_normalised_scripts_but_never_binaries_or_other_text() {
    let src = export_tree();
    let (_w, archive, _, report) = pack_export_to(src.path(), "x.tar.zst");
    let mut exec = report.executables.clone();
    exec.sort();
    assert_eq!(
        exec,
        [
            "Il2CppOutputProject/IL2CPP/build/deploy_arm64/il2cpp",
            "MapFileParser.sh",
            "tools/noext",
            "tools/process_symbols_x.sh",
        ]
    );
    let mut crlf = report.crlf_normalised.clone();
    crlf.sort();
    assert_eq!(crlf, ["MapFileParser.sh", "tools/noext"]);

    let dest = _w.path().join("out");
    fs::create_dir(&dest).unwrap();
    unpack(&archive, &dest, &UnpackLimits::default(), &no_cancel()).unwrap();
    let read = |p: &str| fs::read(dest.join(p)).unwrap();
    assert_eq!(read("MapFileParser.sh"), b"#!/bin/sh\necho one\necho two\n");
    assert_eq!(read("tools/noext"), b"#!/usr/bin/env python3\nprint(1)\n");
    // Other text and binaries are byte for byte what the export had.
    assert_eq!(
        read("Unity-iPhone.xcodeproj/project.pbxproj"),
        b"// pbx\r\nkeep crlf\r\n"
    );
    assert_eq!(read("Classes/Native.cpp"), b"int x;\r\n");
    assert_eq!(
        read("Il2CppOutputProject/IL2CPP/build/deploy_arm64/il2cpp"),
        MACHO_ARM64
    );
}

#[cfg(unix)]
#[test]
fn unpacking_restores_the_executable_bits_of_a_mode_less_export() {
    use std::os::unix::fs::PermissionsExt;
    let src = export_tree();
    let (w, archive, _, _) = pack_export_to(src.path(), "x.tar.zst");
    let dest = w.path().join("out");
    fs::create_dir(&dest).unwrap();
    unpack(&archive, &dest, &UnpackLimits::default(), &no_cancel()).unwrap();
    let mode = |p: &str| fs::metadata(dest.join(p)).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode("Il2CppOutputProject/IL2CPP/build/deploy_arm64/il2cpp"), 0o755);
    assert_eq!(mode("Il2CppOutputProject/IL2CPP/build/deploy_arm64/data.bin"), 0o644);
    assert_eq!(mode("tools/noext"), 0o755);
    assert_eq!(mode("Classes/Native.cpp"), 0o644);
}

#[test]
fn native_binary_magic_is_recognised() {
    let head = |b: &[u8]| {
        let mut h = [0u8; 8];
        h[..b.len()].copy_from_slice(b);
        h
    };
    assert!(super::pack::is_native_binary_for_tests(&head(&[
        0xcf, 0xfa, 0xed, 0xfe
    ])));
    assert!(super::pack::is_native_binary_for_tests(&head(&[
        0xfe, 0xed, 0xfa, 0xce
    ])));
    assert!(super::pack::is_native_binary_for_tests(&head(&[
        0x7f, b'E', b'L', b'F'
    ])));
    // fat Mach-O (2 architectures) yes; a Java class (version 52) no
    assert!(super::pack::is_native_binary_for_tests(&head(&[
        0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 2
    ])));
    assert!(!super::pack::is_native_binary_for_tests(&head(&[
        0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 52
    ])));
    assert!(!super::pack::is_native_binary_for_tests(&head(b"MZ")));
}

fn export_error(src: &Path) -> String {
    let work = tempfile::tempdir().unwrap();
    let archive = work.path().join("x.tar.zst");
    let err = pack_xcode_export(src, &archive, &PackOptions::default()).unwrap_err();
    assert!(!archive.exists(), "a failed check must not leave an archive");
    err.to_string()
}

#[test]
fn a_513_character_relative_path_fails_before_packing_and_512_passes() {
    let src = tempfile::tempdir().unwrap();
    let make = |total: usize| {
        // directories of 100 characters, then a file name making the whole relative path `total` long
        let mut rel = String::new();
        while total - rel.len() > 101 {
            rel.push_str(&"d".repeat(100));
            rel.push('/');
        }
        rel.push_str(&"f".repeat(total - rel.len()));
        rel
    };
    let ok = make(512);
    assert_eq!(ok.len(), 512);
    write(src.path(), &ok, b"x");
    let work = tempfile::tempdir().unwrap();
    pack_xcode_export(src.path(), &work.path().join("a.tar.zst"), &PackOptions::default()).unwrap();

    let bad = make(513);
    assert_eq!(bad.len(), 513);
    let src2 = tempfile::tempdir().unwrap();
    write(src2.path(), &bad, b"x");
    let msg = export_error(src2.path());
    assert!(msg.contains("513 characters") && msg.contains("512"), "{msg}");
}

#[test]
fn apple_secrets_in_an_export_fail_the_pack() {
    for name in [
        "AuthKey_ABC123.p8",
        "key.P8",
        "embedded.mobileprovision",
        "dist.p12",
        "dist.cer",
        "ExportOptions.plist",
        "exportoptions-appstore.plist",
        "deep/er/AuthKey_X",
    ] {
        let src = export_tree();
        write(src.path(), name, b"secret");
        let msg = export_error(src.path());
        assert!(
            msg.contains("Apple signing") && msg.contains(name.rsplit('/').next().unwrap()),
            "{name}: {msg}"
        );
    }
    // Look-alikes are fine.
    let src = export_tree();
    write(src.path(), "Info.plist", b"<plist/>");
    write(src.path(), "p8.txt", b"x");
    let work = tempfile::tempdir().unwrap();
    pack_xcode_export(src.path(), &work.path().join("a.tar.zst"), &PackOptions::default()).unwrap();
}

#[test]
fn case_only_collisions_fail_the_pack() {
    let src = tempfile::tempdir().unwrap();
    write(src.path(), "Classes/Foo.h", b"a");
    // A case-insensitive host (Windows, default macOS) cannot hold both files, so the second write overwrites the
    // first there; the check is then not reachable and nothing is asserted.
    write(src.path(), "Classes/foo.h", b"b");
    if fs::read_dir(src.path().join("Classes")).unwrap().count() == 2 {
        let msg = export_error(src.path());
        assert!(msg.contains("differs only in case"), "{msg}");
    }
}

#[cfg(unix)]
#[test]
fn control_characters_and_outside_symlinks_fail_the_pack() {
    let src = export_tree();
    write(src.path(), "bad\u{7}name", b"x");
    assert!(export_error(src.path()).contains("control characters"));

    let src = export_tree();
    std::os::unix::fs::symlink("../../etc/passwd", src.path().join("link")).unwrap();
    assert!(export_error(src.path()).contains("symlink points outside"));
}

#[test]
fn the_unpack_limits_are_checked_before_packing() {
    let src = export_tree();
    let work = tempfile::tempdir().unwrap();
    let opts = PackOptions {
        max_files: 2,
        ..PackOptions::default()
    };
    let err = pack_xcode_export(src.path(), &work.path().join("a.tar.zst"), &opts).unwrap_err();
    assert!(matches!(err, TransferError::Limit("too many files")), "{err}");
    let opts = PackOptions {
        max_bytes: 10,
        ..PackOptions::default()
    };
    let err = pack_xcode_export(src.path(), &work.path().join("b.tar.zst"), &opts).unwrap_err();
    assert!(matches!(err, TransferError::Limit(_)), "{err}");
    assert!(!work.path().join("a.tar.zst").exists() && !work.path().join("b.tar.zst").exists());
}

#[test]
fn apple_secret_patterns_match_credentials_whatever_their_case_and_leave_sources_alone() {
    let e = ExcludeSet::only_apple_secrets();
    for p in [
        "AuthKey_ABC123.p8",
        "a/b/authkey_x",
        "k.P8",
        "x/App.mobileprovision",
        "App.MobileProvision",
        "a.provisionprofile",
        "d.cer",
        "r.certSigningRequest",
        "R.CERTSIGNINGREQUEST",
        "a/d.p12",
        "d.pfx",
        "ExportOptions.plist",
        "ios/exportoptionsadhoc.plist",
    ] {
        assert!(e.is_excluded(p), "{p} must match");
    }
    for p in [
        "Info.plist",
        "Assets/Plugins/iOS/Export.mm",
        "Assets/p8.txt",
        "notes/Options.plist",
        "Assets/key.properties",
        ".git/config",
    ] {
        assert!(!e.is_excluded(p), "{p} must not match");
    }
    // The Android list is independent: neither implies the other.
    assert!(!e.is_excluded("key.properties") && !e.is_excluded("a.jks"));
    assert!(!ExcludeSet::only_android_secrets().is_excluded("AuthKey_X.p8"));
    // Both can be combined.
    let both = ExcludeSet::only_android_secrets().with_apple_secrets();
    assert!(both.is_excluded("key.properties") && both.is_excluded("a.p8"));
}

#[test]
fn remove_matching_deletes_apple_credentials_and_keeps_the_project() {
    let d = tempfile::tempdir().unwrap();
    for (rel, body) in [
        ("Assets/Keys/AuthKey_ABC.p8", "k"),
        ("profiles/A.mobileprovision", "p"),
        ("ExportOptions.plist", "e"),
        ("Assets/Main.unity", "scene"),
        ("ProjectSettings/ProjectVersion.txt", "v"),
    ] {
        let f = d.path().join(rel);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, body).unwrap();
    }
    assert_eq!(ExcludeSet::only_apple_secrets().remove_matching(d.path()).unwrap(), 3);
    assert!(!d.path().join("Assets/Keys/AuthKey_ABC.p8").exists());
    assert!(!d.path().join("profiles/A.mobileprovision").exists());
    assert!(!d.path().join("ExportOptions.plist").exists());
    assert!(d.path().join("Assets/Main.unity").exists());
    assert!(d.path().join("ProjectSettings/ProjectVersion.txt").exists());
}
