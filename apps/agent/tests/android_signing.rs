#![allow(clippy::unwrap_used, clippy::expect_used)]
//! `jbb-agent signing android add|list|check|remove` with a throwaway keytool-made keystore.
//! Skipped when no JDK `keytool` is available.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const STORE_PW: &str = "Cli-Store-Pw-4417";
const KEY_PW: &str = "Cli-Key-Pw-9082";
const ALIAS: &str = "cli-upload-alias";

fn keytool() -> Option<PathBuf> {
    let exe = if cfg!(windows) { "keytool.exe" } else { "keytool" };
    if let Some(h) = std::env::var_os("JAVA_HOME") {
        let p = Path::new(&h).join("bin").join(exe);
        if p.is_file() {
            return Some(p);
        }
    }
    std::env::var_os("PATH").and_then(|path| std::env::split_paths(&path).map(|d| d.join(exe)).find(|p| p.is_file()))
}

fn agent(root: &Path, args: &[&std::ffi::OsStr]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_jbb-agent"))
        .arg("--root")
        .arg(root)
        .args(args)
        .env_remove("JBB_ROOT")
        .output()
        .expect("run jbb-agent")
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

#[test]
fn android_keystores_round_trip_through_the_cli_without_leaking() {
    let Some(kt) = keytool() else {
        eprintln!("skipped: no keytool (set JAVA_HOME)");
        return;
    };
    let work = tempfile::tempdir().unwrap();
    let ks = work.path().join("my-upload-key.jks");
    let st = Command::new(&kt)
        .args([
            "-genkeypair",
            "-keyalg",
            "RSA",
            "-keysize",
            "2048",
            "-validity",
            "30",
            "-dname",
            "CN=cli test",
        ])
        .args([
            "-storetype",
            "JKS",
            "-alias",
            ALIAS,
            "-storepass",
            STORE_PW,
            "-keypass",
            KEY_PW,
            "-keystore",
        ])
        .arg(&ks)
        .output()
        .unwrap();
    assert!(st.status.success());
    let sp = work.path().join("store.pw");
    let kp = work.path().join("key.pw");
    std::fs::write(&sp, format!("{STORE_PW}\r\n")).unwrap();
    std::fs::write(&kp, format!("{KEY_PW}\n")).unwrap();

    let root = tempfile::tempdir().unwrap();
    let add = agent(
        root.path(),
        &[
            "signing".as_ref(),
            "android".as_ref(),
            "add".as_ref(),
            "--ref".as_ref(),
            "release".as_ref(),
            "--keystore".as_ref(),
            ks.as_os_str(),
            "--alias".as_ref(),
            ALIAS.as_ref(),
            "--store-password-file".as_ref(),
            sp.as_os_str(),
            "--key-password-file".as_ref(),
            kp.as_os_str(),
            "--keytool".as_ref(),
            kt.as_os_str(),
        ],
    );
    assert!(add.status.success(), "{}", text(&add));
    let mut all = text(&add);

    let list = agent(root.path(), &["signing".as_ref(), "android".as_ref(), "list".as_ref()]);
    assert!(list.status.success(), "{}", text(&list));
    assert!(text(&list).contains("release"), "{}", text(&list));
    assert!(text(&list).contains("certificate SHA-256"), "{}", text(&list));
    all.push_str(&text(&list));

    let check = agent(
        root.path(),
        &[
            "signing".as_ref(),
            "android".as_ref(),
            "check".as_ref(),
            "release".as_ref(),
            "--keytool".as_ref(),
            kt.as_os_str(),
        ],
    );
    assert!(check.status.success(), "{}", text(&check));
    all.push_str(&text(&check));

    // Wrong password is refused and also leaks nothing.
    std::fs::write(&sp, "Definitely-Wrong-1\n").unwrap();
    let bad = agent(
        root.path(),
        &[
            "signing".as_ref(),
            "android".as_ref(),
            "add".as_ref(),
            "--ref".as_ref(),
            "other".as_ref(),
            "--keystore".as_ref(),
            ks.as_os_str(),
            "--alias".as_ref(),
            ALIAS.as_ref(),
            "--store-password-file".as_ref(),
            sp.as_os_str(),
            "--key-password-file".as_ref(),
            kp.as_os_str(),
            "--keytool".as_ref(),
            kt.as_os_str(),
        ],
    );
    assert!(!bad.status.success());
    all.push_str(&text(&bad));

    for needle in [STORE_PW, KEY_PW, ALIAS, "my-upload-key", "Definitely-Wrong-1"] {
        assert!(!all.contains(needle), "{needle} leaked in CLI output:\n{all}");
    }
    let root_str = root.path().to_string_lossy().into_owned();
    assert!(!all.contains(&root_str), "store path leaked:\n{all}");

    let rm = agent(
        root.path(),
        &[
            "signing".as_ref(),
            "android".as_ref(),
            "remove".as_ref(),
            "release".as_ref(),
        ],
    );
    assert!(rm.status.success(), "{}", text(&rm));
    let list = agent(root.path(), &["signing".as_ref(), "android".as_ref(), "list".as_ref()]);
    assert!(!text(&list).contains("release"));
}
