#![allow(clippy::unwrap_used, clippy::expect_used)]
//! `jbb-agent access` against a database another process (the running agent) holds open.

use jbb_database::{Db, NewProject};
use jbb_orchestrator::ManagedRoot;
use std::path::Path;
use std::process::{Command, Output};

fn agent(root: &Path, args: &[&str]) -> Output {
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

#[tokio::test]
async fn access_is_listed_granted_and_revoked_from_the_command_line() {
    let dir = tempfile::tempdir().unwrap();
    let root = ManagedRoot::init(dir.path()).await.unwrap();
    let db = Db::open(&root.db_path()).await.unwrap();
    let client = db.create_client("laptop").await.unwrap().0.id;
    for id in ["one", "two"] {
        db.upsert_project(&NewProject {
            id: id.into(),
            name: id.into(),
            framework: "native-ios".into(),
            bundle_id: format!("com.example.{id}"),
            manifest_json: "{}".into(),
            profile_ref: "local".into(),
        })
        .await
        .unwrap();
    }
    let id = client.to_string();

    let listed = agent(dir.path(), &["access", "list"]);
    assert!(listed.status.success(), "{}", text(&listed));
    assert!(text(&listed).contains("one  (no members"), "{}", text(&listed));

    let granted = agent(dir.path(), &["access", "grant", &id, "one"]);
    assert!(granted.status.success(), "{}", text(&granted));
    assert!(db.has_access(client, "one").await.unwrap());
    assert!(!db.has_access(client, "two").await.unwrap());

    let all = agent(dir.path(), &["access", "grant", &id, "--all"]);
    assert!(all.status.success(), "{}", text(&all));
    assert!(db.has_access(client, "two").await.unwrap());
    let listed = text(&agent(dir.path(), &["access", "list"]));
    assert!(listed.contains(&format!("two  {id}  laptop")), "{listed}");
    assert!(listed.contains("profile local, bundle com.example.two"), "{listed}");

    let revoked = agent(dir.path(), &["access", "revoke", &id, "two"]);
    assert!(revoked.status.success(), "{}", text(&revoked));
    assert!(text(&revoked).contains("no members left"), "{}", text(&revoked));
    assert!(!db.has_access(client, "two").await.unwrap());

    // Refusals: nothing to revoke, unknown project, and neither or both of project and --all.
    for args in [
        &["access", "revoke", &id, "two"][..],
        &["access", "grant", &id, "ghost"],
        &["access", "grant", &id],
        &["access", "grant", &id, "one", "--all"],
    ] {
        assert!(!agent(dir.path(), args).status.success(), "{args:?}");
    }
}
