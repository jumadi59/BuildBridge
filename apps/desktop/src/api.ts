import { invoke } from "@tauri-apps/api/core";

export interface Profile { name: string; url: string; fingerprint?: string | null }
export interface Job {
  id: string; project_id: string; state: string; target: string; version: string;
  build_number: number | null; cancel_requested: boolean; created_at: string;
  started_at: string | null; finished_at: string | null; error_code: string | null; error_message: string | null;
}
export interface EventView { seq: number; level: string; stage: string; message: string; time: string }
export interface Artifact { id: string; job_id: string; name: string; kind: string; size: number; sha256: string; backup_state: string; pruned: boolean }
export interface WorkerInfo {
  name: string; version: string; adapters: string[]; distribution: boolean;
  /** Absent or empty from a worker older than Android support, which only builds iOS. */
  targets?: string[]; platforms?: string[]; os?: string;
  queue: { queued: number; active: number }; disk_free_bytes: number | null; uptime_secs: number; network_mode?: string | null;
}
export interface DoctorCheck { name: string; status: string; message: string; hint?: string | null }
export interface StorageStatus {
  disk_free_bytes: number | null; workspaces_bytes: number; artifacts_bytes: number; incoming_bytes: number;
  backup_configured: boolean; backup_available: boolean | null;
}
export interface PruneItem { kind: string; job_id?: string | null; name: string; bytes: number; reason: string }
export interface PruneReport { dry_run: boolean; items: PruneItem[]; total_bytes: number; kept: string[]; removed: number; freed_bytes: number; failed: string[] }

export type ConnState = "ready" | "offline" | "auth" | "error";

/** Classifies an error string coming from the Rust side (see `err()` in src-tauri). */
export function classify(message: string): ConnState {
  if (message.startsWith("OFFLINE:")) return "offline";
  if (message.startsWith("AUTH:")) return "auth";
  return "error";
}

const call = <T,>(cmd: string, args?: Record<string, unknown>) => invoke<T>(cmd, args);

export const api = {
  profiles: () => call<Profile[]>("list_profiles"),
  discover: () => call<{ name: string; url: string; addresses: string[] }[]>("discover_workers"),
  pair: (url: string, code: string, profileName: string) =>
    call<{ profile: string; worker: string }>("pair_worker", { url, code, profileName }),
  deleteProfile: (profile: string) => call<boolean>("delete_profile", { profile }),
  worker: (profile: string) => call<WorkerInfo>("worker_info", { profile }),
  doctor: (profile: string) => call<{ ok: boolean; checks: DoctorCheck[] }>("doctor", { profile }),
  projects: (profile: string) => call<{ id: string; name: string; framework: string; bundle_id: string }[]>("projects", { profile }),
  jobs: (profile: string, state?: string, project?: string) => call<{ jobs: Job[] }>("jobs", { profile, state, project }),
  job: (profile: string, id: string) => call<Job>("job", { profile, id }),
  events: (profile: string, id: string, after: number) =>
    call<{ events: EventView[]; last_seq: number; complete: boolean }>("events", { profile, id, after }),
  cancel: (profile: string, id: string) => call<Job>("cancel_job", { profile, id }),
  retry: (profile: string, id: string) => call<Job>("retry_job", { profile, id }),
  resume: (profile: string, id: string) => call<Job>("resume_job", { profile, id }),
  deployment: (profile: string, id: string) => call<Record<string, unknown>>("deployment", { profile, id }),
  artifacts: (profile: string, id: string) => call<{ artifacts: Artifact[] }>("artifacts", { profile, id }),
  download: (profile: string, id: string, artifactId: string) =>
    call<{ path: string }>("download_artifact", { profile, id, artifactId }),
  storage: (profile: string) => call<StorageStatus>("storage_status", { profile }),
  backup: (profile: string) => call<{copied:number; already_backed_up:number; failed:string[]; unavailable?:string|null; database?:string|null}>("storage_backup", { profile }),
  prune: (profile: string, apply: boolean) => call<PruneReport>("storage_prune", { profile, apply }),
};
