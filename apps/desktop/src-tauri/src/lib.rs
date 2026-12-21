//! Desktop shell. Every command is a typed wrapper around `jbb-client`; the UI never gets a shell,
//! arbitrary file access or Apple credentials. Profiles/tokens are shared with the `jbb` CLI.
#![forbid(unsafe_code)]

use jbb_client::{ApiClient, Profile, ProfileStore};
use jbb_core::JobId;
use serde::Serialize;
use serde_json::{Value, json};
use std::path::PathBuf;

type CmdResult = Result<Value, String>;

fn store() -> ProfileStore {
    ProfileStore::for_user(ProfileStore::default_dir())
}

fn client(profile: &str) -> Result<ApiClient, String> {
    let (p, token) = store().load(profile).map_err(|e| e.to_string())?;
    p.client(&token).map_err(|e| e.to_string())
}

fn val<T: Serialize>(v: T) -> CmdResult {
    serde_json::to_value(v).map_err(|e| e.to_string())
}

fn job_id(s: &str) -> Result<JobId, String> {
    s.parse().map_err(|_| "invalid job id".to_string())
}

/// Maps transport failures to a stable marker the UI turns into the "worker offline" state.
fn err(e: jbb_client::ClientError) -> String {
    if e.is_transport() {
        format!("OFFLINE: worker unreachable ({e})")
    } else if e.is_auth() && !e.is_forbidden() {
        "AUTH: the worker rejected this client; pair again or ask for a new token".to_string()
    } else {
        e.to_string()
    }
}

#[tauri::command]
fn list_profiles() -> CmdResult {
    let profiles = store().list().map_err(|e| e.to_string())?;
    val(profiles
        .into_iter()
        .map(|p| json!({"name": p.name, "url": p.url, "fingerprint": p.fingerprint}))
        .collect::<Vec<_>>())
}

#[tauri::command]
async fn discover_workers() -> CmdResult {
    val(jbb_client::discover_workers(4).await.map_err(err)?)
}

#[tauri::command]
async fn pair_worker(url: String, code: String, profile_name: String) -> CmdResult {
    let paired = jbb_client::pair_with_code(&url, &code).await.map_err(err)?;
    let profile = Profile {
        name: profile_name.clone(),
        url: url.trim_end_matches('/').to_string(),
        ca_pem: Some(paired.ca_pem.clone()),
        fingerprint: Some(paired.fingerprint.clone()),
    };
    store().save(&profile, &paired.token).map_err(|e| e.to_string())?;
    Ok(json!({"profile": profile_name, "worker": paired.worker_name, "client": paired.client_name}))
}

#[tauri::command]
fn delete_profile(profile: String) -> CmdResult {
    val(store().delete(&profile).map_err(|e| e.to_string())?)
}

#[tauri::command]
async fn worker_info(profile: String) -> CmdResult {
    val(client(&profile)?.worker().await.map_err(err)?)
}

#[tauri::command]
async fn doctor(profile: String) -> CmdResult {
    val(client(&profile)?.doctor().await.map_err(err)?)
}

#[tauri::command]
async fn projects(profile: String) -> CmdResult {
    val(client(&profile)?.projects().await.map_err(err)?)
}

#[tauri::command]
async fn jobs(profile: String, state: Option<String>, project: Option<String>) -> CmdResult {
    val(client(&profile)?
        .jobs(state.as_deref(), project.as_deref(), 50, None)
        .await
        .map_err(err)?)
}

#[tauri::command]
async fn job(profile: String, id: String) -> CmdResult {
    val(client(&profile)?.job(job_id(&id)?).await.map_err(err)?)
}

#[tauri::command]
async fn events(profile: String, id: String, after: u64) -> CmdResult {
    val(client(&profile)?
        .events(job_id(&id)?, after, 200)
        .await
        .map_err(err)?)
}

#[tauri::command]
async fn cancel_job(profile: String, id: String) -> CmdResult {
    val(client(&profile)?.cancel(job_id(&id)?).await.map_err(err)?)
}

#[tauri::command]
async fn retry_job(profile: String, id: String) -> CmdResult {
    val(client(&profile)?.retry(job_id(&id)?, None).await.map_err(err)?)
}

#[tauri::command]
async fn resume_job(profile: String, id: String) -> CmdResult {
    val(client(&profile)?.resume(job_id(&id)?, false).await.map_err(err)?)
}

#[tauri::command]
async fn deployment(profile: String, id: String) -> CmdResult {
    val(client(&profile)?.deployment(job_id(&id)?).await.map_err(err)?)
}

#[tauri::command]
async fn artifacts(profile: String, id: String) -> CmdResult {
    val(client(&profile)?.artifacts(job_id(&id)?).await.map_err(err)?)
}

/// Downloads (size + SHA-256 verified) into `<Downloads>/JBB/<job>/`. The UI cannot choose the path.
#[tauri::command]
async fn download_artifact(profile: String, id: String, artifact_id: String) -> CmdResult {
    let api = client(&profile)?;
    let jid = job_id(&id)?;
    let list = api.artifacts(jid).await.map_err(err)?;
    let art = list
        .artifacts
        .iter()
        .find(|a| a.id == artifact_id)
        .ok_or("unknown artifact")?;
    let name = std::path::Path::new(&art.name)
        .file_name()
        .ok_or("invalid artifact name")?;
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .ok_or("cannot find the home directory")?;
    let dir = home.join("Downloads").join("JBB").join(jid.to_string());
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let dest = dir.join(name);
    api.download_artifact(art, &dest).await.map_err(err)?;
    Ok(json!({"path": dest.to_string_lossy()}))
}

#[tauri::command]
async fn storage_status(profile: String) -> CmdResult {
    val(client(&profile)?.storage_status().await.map_err(err)?)
}

#[tauri::command]
async fn storage_backup(profile: String) -> CmdResult {
    val(client(&profile)?.storage_backup().await.map_err(err)?)
}

/// `apply == false` is a dry run. Deleting requires the UI's explicit confirmation step.
#[tauri::command]
async fn storage_prune(profile: String, apply: bool) -> CmdResult {
    val(client(&profile)?.storage_prune(!apply).await.map_err(err)?)
}

pub fn run() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            list_profiles,
            discover_workers,
            pair_worker,
            delete_profile,
            worker_info,
            doctor,
            projects,
            jobs,
            job,
            events,
            cancel_job,
            retry_job,
            resume_job,
            deployment,
            artifacts,
            download_artifact,
            storage_status,
            storage_backup,
            storage_prune,
        ])
        .run(tauri::generate_context!())
        .unwrap_or_else(|e| eprintln!("error while running the desktop app: {e}"));
}

#[cfg(test)]
mod tests {
    use super::*;
    use jbb_protocol::JobList;

    /// A stage-1 `export-ios` job must parse into the typed list the desktop relays, and the
    /// target must reach the UI as the plain string it displays (`job.target`).
    #[test]
    fn job_list_with_export_ios_target_round_trips() {
        let id = "01890000-0000-7000-8000-000000000000";
        let raw = serde_json::json!({
            "jobs": [{
                "id": id, "project_id": "game", "state": "COMPLETED", "target": "export-ios",
                "version": "1.0.0", "build_number": null, "cancel_requested": false,
                "created_at": "2026-01-01T00:00:00Z", "queued_at": null, "started_at": null,
                "finished_at": null, "error_code": null, "error_message": null,
                "last_event_seq": 3
            }],
            "next_cursor": null
        });
        let list: JobList = serde_json::from_value(raw).expect("export-ios job parses");
        let shown = val(&list).expect("serialises");
        assert_eq!(shown["jobs"][0]["target"], "export-ios");
    }
}
