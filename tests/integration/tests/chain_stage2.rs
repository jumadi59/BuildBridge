#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Stage 2 of `jbb build --chain` on the Mac: the uploaded export goes through the worker's hardened unpack, with
//! the tighter limits the chain asks for. Hostile archives are built in memory and uploaded over loopback only.

use jbb_core::{JobId, JobState, Target};
use jbb_integration_tests::{ApiFixture, Harness, MANIFEST_YAML, default_cfg, registry_with_unity_like_snapshot_mock};
use jbb_protocol::CreateJobRequest;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

type Case<'a> = (&'a str, Vec<(&'a str, Entry<'a>)>, &'a str);

enum Entry<'a> {
    File(&'a [u8]),
    Sym(&'a str),
    Hard(&'a str),
}

/// Writes a `.tar.zst` with the given raw entries (names are not checked by the builder).
fn archive(dir: &Path, name: &str, entries: &[(&str, Entry<'_>)]) -> (PathBuf, String, u64) {
    let path = dir.join(name);
    let enc = zstd::stream::write::Encoder::new(std::fs::File::create(&path).unwrap(), 1).unwrap();
    let mut b = tar::Builder::new(enc);
    for (entry_name, entry) in entries {
        let mut h = tar::Header::new_gnu();
        h.as_gnu_mut().unwrap().name[..entry_name.len()].copy_from_slice(entry_name.as_bytes());
        h.set_mode(0o644);
        let data: &[u8] = match entry {
            Entry::File(d) => {
                h.set_entry_type(tar::EntryType::Regular);
                d
            }
            Entry::Sym(t) => {
                h.set_entry_type(tar::EntryType::Symlink);
                h.set_link_name(t).unwrap();
                b""
            }
            Entry::Hard(t) => {
                h.set_entry_type(tar::EntryType::Link);
                h.set_link_name(t).unwrap();
                b""
            }
        };
        h.set_size(data.len() as u64);
        h.set_cksum();
        b.append(&h, data).unwrap();
    }
    b.into_inner().unwrap().finish().unwrap();
    let (sha, size) = jbb_transfer::sha256_file(&path).unwrap();
    (path, sha, size)
}

async fn setup() -> (Harness, ApiFixture) {
    let h = Harness::start_with(default_cfg(), registry_with_unity_like_snapshot_mock()).await;
    let api = ApiFixture::start(&h).await;
    api.client.register_project(MANIFEST_YAML).await.unwrap();
    (h, api)
}

/// Creates the stage-2 job the way the chain does (`adapter_options` with the limits), uploads and runs it.
async fn run(h: &Harness, api: &ApiFixture, key: &str, options: Value, file: &(PathBuf, String, u64)) -> JobId {
    let req = CreateJobRequest {
        project_id: "native-fixture".into(),
        target: Target::Build,
        version: None,
        build_number: None,
        snapshot_sha256: Some(file.1.clone()),
        adapter_options: Some(options),
    };
    let id = api.client.create_job(key, &req).await.unwrap().0.id;
    api.client.upload_snapshot(id, &file.0, &file.1, file.2).await.unwrap();
    api.client.commit_job(id, Some(&file.1)).await.unwrap();
    h.wait_terminal(id).await;
    id
}

fn chain_options(max_files: u64, max_bytes: u64) -> Value {
    json!({"snapshotLimits": {"maxFiles": max_files, "maxBytes": max_bytes}})
}

#[tokio::test]
async fn a_hostile_export_is_refused_by_the_unpack_and_the_job_fails_with_a_clear_reason() {
    let (h, api) = setup().await;
    let tmp = tempfile::tempdir().unwrap();
    let opts = chain_options(100_000, 4 << 30);
    let cases: Vec<Case<'_>> = vec![
        (
            "traversal",
            vec![("../escape.txt", Entry::File(b"x"))],
            "unsafe archive entry",
        ),
        (
            "symlink-escape",
            vec![("Data/link", Entry::Sym("../../../outside"))],
            "unsafe archive entry",
        ),
        (
            "hardlink",
            vec![("a.txt", Entry::File(b"x")), ("b.txt", Entry::Hard("a.txt"))],
            "unsafe archive entry",
        ),
        (
            "duplicate",
            vec![("a.txt", Entry::File(b"1")), ("a.txt", Entry::File(b"2"))],
            "unsafe archive entry",
        ),
    ];
    for (n, (name, entries, expect)) in cases.iter().enumerate() {
        let file = archive(tmp.path(), &format!("{name}.tar.zst"), entries);
        let id = run(&h, &api, &format!("hostile-{n}"), opts.clone(), &file).await;
        let job = api.client.job(id).await.unwrap();
        assert_eq!(job.state, JobState::Failed, "{name}");
        assert_eq!(job.error_code.as_deref(), Some("build_failed"), "{name}");
        let msg = job.error_message.unwrap();
        assert!(
            msg.contains("cannot extract source snapshot") && msg.contains(expect),
            "{name}: {msg}"
        );
        let ws = h.root.workspaces_dir().join(id.to_string());
        assert!(
            !ws.join("escape.txt").exists() && !ws.join("src/escape.txt").exists(),
            "{name}"
        );
    }
}

#[tokio::test]
async fn an_archive_over_the_chains_tighter_cap_is_refused_but_fits_without_it() {
    let (h, api) = setup().await;
    let tmp = tempfile::tempdir().unwrap();
    // 8 MiB of zeros: a few KiB on the wire, a bomb against a 1 MiB cap.
    let zeros = vec![0u8; 8 << 20];
    let bomb = archive(tmp.path(), "bomb.tar.zst", &[("Data/zeros.bin", Entry::File(&zeros))]);
    assert!(bomb.2 < 1 << 20, "the archive itself is small: {}", bomb.2);
    let id = run(&h, &api, "cap-bytes", chain_options(100, 1 << 20), &bomb).await;
    let job = api.client.job(id).await.unwrap();
    assert_eq!(job.state, JobState::Failed);
    let msg = job.error_message.unwrap();
    assert!(msg.contains("cannot extract source snapshot"), "{msg}");

    // Too many files for a cap of 3.
    let many: Vec<(String, Entry<'_>)> = (0..5).map(|i| (format!("f{i}.txt"), Entry::File(b"x"))).collect();
    let refs: Vec<(&str, Entry<'_>)> = many
        .iter()
        .map(|(n, e)| {
            (
                n.as_str(),
                match e {
                    Entry::File(d) => Entry::File(d),
                    _ => unreachable!(),
                },
            )
        })
        .collect();
    let five = archive(tmp.path(), "five.tar.zst", &refs);
    let id = run(&h, &api, "cap-files", chain_options(3, 1 << 20), &five).await;
    assert_eq!(api.client.job(id).await.unwrap().state, JobState::Failed);

    // The same archives are fine under the worker's own limits (no option at all).
    let id = run(&h, &api, "no-cap", json!({}), &five).await;
    assert_eq!(api.client.job(id).await.unwrap().state, JobState::Completed);
    // And a client cannot raise the worker's limit: a huge request is clamped to what the worker allows.
    let id = run(&h, &api, "clamped", chain_options(u64::MAX, u64::MAX), &five).await;
    assert_eq!(api.client.job(id).await.unwrap().state, JobState::Completed);
}

#[tokio::test]
async fn an_unknown_option_fails_before_anything_is_extracted() {
    let (h, api) = setup().await;
    let tmp = tempfile::tempdir().unwrap();
    let file = archive(tmp.path(), "ok.tar.zst", &[("Data/a.txt", Entry::File(b"x"))]);
    let id = run(
        &h,
        &api,
        "bad-option",
        json!({"snapshotLimits": {"maxFiles": 0}}),
        &file,
    )
    .await;
    let job = api.client.job(id).await.unwrap();
    assert_eq!(job.state, JobState::Failed);
    assert!(job.error_message.unwrap().contains("snapshotLimits"));
    let messages: Vec<String> = h.events(id).await.into_iter().map(|e| e.message).collect();
    assert!(!messages.iter().any(|m| m.starts_with("snapshot-file")), "{messages:?}");
}
