import { useState, useRef, useCallback } from "react";
import {
  ArrowLeft,
  Archive,
  ArrowDownToLine,
  Boxes,
  ChevronRight,
  Database,
  Folders,
  HardDrive,
  ListFilter,
  PackageOpen,
  Terminal,
} from "lucide-react";
import { api, type Artifact, type EventView, type Job, type PruneReport, type StorageStatus } from "./api";
import { bytes, isActive, isTerminal, scrub } from "./format";
import { Banner, Empty, Heading, Loading, Metric, Search, Status, useErr, usePoll } from "./ui";

type OpenJob = (id: string) => void;
function dateTime(raw: string) {
  const time = new Date(raw);
  return Number.isNaN(time.valueOf())
    ? raw
    : time.toLocaleString(undefined, { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit" });
}
export function JobTable({
  jobs,
  open,
  filtered = false,
}: {
  jobs: Job[];
  open: OpenJob;
  filtered?: boolean;
}) {
  if (!jobs.length)
    return (
      <Empty icon={PackageOpen} title={filtered ? "No matching builds" : "No builds yet"}>
        {filtered ? (
          "Try another search or filter."
        ) : (
          <>
            Start a build from your project with <code>jbb build --wait</code>.
          </>
        )}
      </Empty>
    );
  return (
    <div className="panel">
      <table className="jobs">
        <thead>
          <tr>
            <th>Project</th>
            <th>Version</th>
            <th>Status</th>
            <th>Created</th>
            <th aria-label="Details" />
          </tr>
        </thead>
        <tbody>
          {jobs.map((j) => (
            <tr key={j.id} onClick={() => open(j.id)}>
              <td>
                <b>{j.project_id}</b>
              </td>
              <td>
                {j.version}
                {j.build_number != null && " (" + j.build_number + ")"}
              </td>
              <td>
                <Status value={j.state} />
              </td>
              <td>
                <time dateTime={j.created_at}>{dateTime(j.created_at)}</time>
              </td>
              <td>
                <button
                  className="link"
                  aria-label={"Details for " + j.project_id}
                  onClick={(e) => {
                    e.stopPropagation();
                    open(j.id);
                  }}
                >
                  <ChevronRight />
                </button>
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}
export function Queue({ profile, open, paused }: { profile: string; open: OpenJob; paused: boolean }) {
  const [jobs, setJobs] = useState<Job[]>();
  const [query, setQuery] = useState("");
  const [state, setState] = useState("");
  const { error, run } = useErr();
  usePoll(async () => {
    if (paused) return;
    const r = await run(() => api.jobs(profile));
    if (r) setJobs(r.jobs);
  }, 3000);
  const filtered = jobs?.filter(
    (j) =>
      (!state || state === j.state) &&
      [j.project_id, j.version, j.id].join(" ").toLowerCase().includes(query.trim().toLowerCase()),
  );
  const states = new Set(jobs?.map((j) => j.state));
  if (state) states.add(state);
  return (
    <>
      <Heading title="Build queue" />
      <div className="row toolbar">
        <Search value={query} set={setQuery} placeholder="Search recent builds" />
        <label className="filter">
          <ListFilter />
          <select aria-label="Filter by state" value={state} onChange={(e) => setState(e.target.value)}>
            <option value="">All states</option>
            {[...states].sort().map((s) => (
              <option key={s} value={s}>
                {s.replaceAll("_", " ").toLowerCase()}
              </option>
            ))}
          </select>
        </label>
      </div>
      <Banner error={error} />
      {filtered ? (
        <JobTable jobs={filtered} open={open} filtered={!!(state || query)} />
      ) : (
        !error && <Loading />
      )}
    </>
  );
}

export function Projects({ profile }: { profile: string }) {
  const [rows, setRows] = useState<Awaited<ReturnType<typeof api.projects>>>();
  const [query, setQuery] = useState("");
  const { error, run } = useErr();
  usePoll(async () => {
    const r = await run(() => api.projects(profile));
    if (r) setRows(r);
  }, 10000);
  const list = rows?.filter((p) =>
    [p.id, p.name, p.framework, p.bundle_id].join(" ").toLowerCase().includes(query.toLowerCase().trim()),
  );
  return (
    <>
      <Heading title="Projects">
        <Search value={query} set={setQuery} placeholder="Search projects" />
      </Heading>
      <Banner error={error} />
      {!list ? (
        !error && <Loading />
      ) : list.length === 0 ? (
        <Empty icon={Folders} title={query ? "No matching projects" : "No projects yet"} />
      ) : (
        <div className="panel">
          <table>
            <thead>
              <tr>
                <th>Project</th>
                <th>Framework</th>
                <th>Bundle ID</th>
              </tr>
            </thead>
            <tbody>
              {list.map((p) => (
                <tr key={p.id}>
                  <td>
                    <b>{p.name}</b>
                    <small>{p.id}</small>
                  </td>
                  <td>
                    <code>{p.framework}</code>
                  </td>
                  <td>{p.bundle_id}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
      <div className="tip">
        <Terminal />
        <div>
          Submit builds with <code>jbb build --wait</code> from your project folder. Manage Apple signing
          profiles on your Mac with <code>jbb-agent signing</code>.
        </div>
      </div>
    </>
  );
}

export function JobDetails({
  profile,
  id,
  onBack,
  onOpen,
}: {
  profile: string;
  id: string;
  onBack: () => void;
  onOpen: (id: string) => void;
}) {
  const [job, setJob] = useState<Job>();
  const [events, setEvents] = useState<EventView[]>([]);
  const [arts, setArts] = useState<Artifact[]>([]);
  const [note, setNote] = useState("");
  const after = useRef(0);
  const { error, run } = useErr();
  const poll = useErr();
  usePoll(async () => {
    const j = await poll.run(() => api.job(profile, id));
    if (!j) return;
    setJob(j);
    const page = await poll.run(() => api.events(profile, id, after.current));
    if (page && page.events.length) {
      after.current = page.last_seq;
      setEvents((e) => [...e, ...page.events].slice(-2000));
    }
    if (isTerminal(j.state)) {
      const a = await poll.run(() => api.artifacts(profile, id));
      if (a) setArts(a.artifacts);
    }
  }, 1500);
  const act = (f: () => Promise<Job>) => async () => {
    const j = await run(f);
    if (j) setJob(j);
  };
  return (
    <>
      <button className="link" onClick={onBack}>
        <ArrowLeft />
        Build queue
      </button>
      <Heading title={"Job " + id.slice(0, 8)}>{job && <Status value={job.state} />}</Heading>
      <Banner error={error || poll.error} />
      {job?.error_message && (
        <div className="banner error">
          {job.error_code}: {scrub(job.error_message)}
        </div>
      )}
      {job?.state === "NEEDS_ACTION" && (
        <div className="banner offline">
          Action required on App Store Connect (e.g. export compliance). Resolve it there, then Resume.
        </div>
      )}
      {job && (
        <div className="card">
          {job.project_id} {job.version} · {job.target}
        </div>
      )}
      {job && isActive(job.state) && (
        <button className="danger" onClick={act(() => api.cancel(profile, id))}>
          Cancel
        </button>
      )}
      {job && ["FAILED", "INTERRUPTED", "CANCELLED"].includes(job.state) && (
        <button
          className="primary"
          onClick={async () => {
            const j = await run(() => api.retry(profile, id));
            if (j) {
              if (j.id === id) setJob(j);
              else onOpen(j.id);
            }
          }}
        >
          Retry
        </button>
      )}
      {job?.state === "NEEDS_ACTION" && (
        <button className="primary" onClick={act(() => api.resume(profile, id))}>
          Resume
        </button>
      )}
      <h2 className="section-title">Build log</h2>
      <pre className="log">
        {events.map((e) => `${e.time} [${e.stage}] ${scrub(e.message)}`).join("\n") || "No events yet."}
      </pre>
      {arts.length > 0 && (
        <>
          <h2 className="section-title">Artifacts</h2>
          <div className="panel">
            <table>
              <tbody>
                {arts.map((a) => (
                  <tr key={a.id}>
                    <td>{a.name}</td>
                    <td>{bytes(a.size)}</td>
                    <td className="muted">backup: {a.backup_state}</td>
                    <td>
                      {a.pruned ? (
                        <span className="pill bad">pruned (restore from backup)</span>
                      ) : (
                        <button
                          onClick={async () => {
                            const r = await run(() => api.download(profile, id, a.id));
                            if (r) setNote(`Saved and verified: ${r.path}`);
                          }}
                        >
                          <ArrowDownToLine />
                          Download
                        </button>
                      )}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
          {note && <p>{note}</p>}
        </>
      )}
    </>
  );
}

export function Storage({ profile }: { profile: string }) {
  const [st, setSt] = useState<StorageStatus>();
  const [plan, setPlan] = useState<PruneReport>();
  const [msg, setMsg] = useState("");
  const { error, run } = useErr();
  const poll = useErr();
  const refresh = useCallback(async () => {
    const s = await poll.run(() => api.storage(profile));
    if (s) setSt(s);
  }, [profile, poll.run]);
  usePoll(refresh, 10000);
  return (
    <>
      <Heading title="Storage" />
      <Banner error={error || poll.error} />
      {!st && !poll.error && <Loading />}
      {st && (
        <>
          <div className="metrics storage">
            <Metric icon={HardDrive} label="Free disk" value={bytes(st.disk_free_bytes)} />
            <Metric icon={Boxes} label="Workspaces" value={bytes(st.workspaces_bytes)} tone="violet" />
            <Metric icon={Archive} label="Artifacts" value={bytes(st.artifacts_bytes)} tone="green" />
            <Metric icon={ArrowDownToLine} label="Incoming" value={bytes(st.incoming_bytes)} tone="amber" />
          </div>
          <div className="panel backup">
            <Database />
            <div>
              <h2>Worker backup</h2>
              <p>
                {!st.backup_configured
                  ? "No backup destination configured."
                  : st.backup_available
                    ? "Backup destination available."
                    : "Destination unavailable. Check the backup volume before cleanup."}
              </p>
            </div>
          </div>
        </>
      )}
      <div className="actions">
        <button
          className="primary"
          disabled={!st?.backup_configured}
          onClick={async () => {
            const r = await run(() => api.backup(profile));
            if (r) {
              setMsg(
                r.unavailable
                  ? "Backup unavailable. " + scrub(r.unavailable)
                  : `Backup finished. ${r.copied} copied, ${r.already_backed_up} already backed up, ${r.failed.length} failed.`,
              );
              await refresh();
            }
          }}
        >
          Back up now
        </button>{" "}
        <button
          onClick={async () => {
            const r = await run(() => api.prune(profile, false));
            if (r) setPlan(r);
          }}
        >
          Preview cleanup
        </button>
      </div>
      {msg && <p role="status">{msg}</p>}
      {plan && (
        <div className="card">
          <b>
            {plan.items.length === 0
              ? "No items eligible for cleanup."
              : `${plan.items.length} item(s), ${bytes(plan.total_bytes)} would be removed.`}
          </b>
          <ul>
            {plan.items.map((i, n) => (
              <li key={n}>
                {i.kind}: {i.name} — {i.reason} ({bytes(i.bytes)})
              </li>
            ))}
          </ul>
          {plan.kept.length > 0 && (
            <details>
              <summary>Kept ({plan.kept.length})</summary>
              <ul>
                {plan.kept.map((k, n) => (
                  <li key={n}>{k}</li>
                ))}
              </ul>
            </details>
          )}
          {plan.items.length > 0 && (
            <button
              className="danger"
              onClick={async () => {
                if (
                  !confirm(
                    `Permanently delete ${plan.items.length} item(s) (${bytes(plan.total_bytes)}) on the worker?`,
                  )
                )
                  return;
                const r = await run(() => api.prune(profile, true));
                if (r) {
                  setMsg(
                    `Removed ${r.removed}, freed ${bytes(r.freed_bytes)}${r.failed.length ? `, ${r.failed.length} failed` : ""}`,
                  );
                  setPlan(undefined);
                  await refresh();
                }
              }}
            >
              Delete these items...
            </button>
          )}
        </div>
      )}
    </>
  );
}
