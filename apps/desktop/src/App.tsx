import { useState, useEffect, useCallback, useRef } from "react";
import {
  Activity,
  ArrowRight,
  ChevronDown,
  CircleHelp,
  Clock3,
  FolderKanban,
  HardDrive,
  Layers,
  LayoutDashboard,
  Link2,
  ListOrdered,
  Monitor,
  Plus,
  RefreshCw,
  Server,
  Stethoscope,
  Terminal,
  type LucideIcon,
} from "lucide-react";
import { api, classify, type Profile, type WorkerInfo, type DoctorCheck, type Job } from "./api";
import { bytes } from "./format";
import { Banner, Heading, Loading, Metric, Status, useErr, usePoll } from "./ui";
import { Queue, JobTable, Projects, Storage, JobDetails } from "./Workspace";
import { Pairing } from "./Pairing";

const views = {
  worker: { label: "Overview", icon: LayoutDashboard },
  queue: { label: "Build queue", icon: ListOrdered },
  projects: { label: "Projects", icon: FolderKanban },
  storage: { label: "Storage", icon: HardDrive },
  pairing: { label: "Pairing", icon: Link2 },
};
type View = keyof typeof views;

export function App() {
  const [profiles, setProfiles] = useState<Profile[]>();
  const [profile, setProfile] = useState("");
  const [view, setView] = useState<View>("worker");
  const [job, setJob] = useState<string>();
  const { error, run } = useErr();
  const main = useRef<HTMLElement>(null);
  const reload = useCallback(
    async (preferred?: string) => {
      const list = await run(api.profiles);
      if (!list) return;
      setProfiles(list);
      setProfile(
        (current) => list.find((p) => p.name === (preferred ?? current))?.name ?? list[0]?.name ?? "",
      );
    },
    [run],
  );
  useEffect(() => {
    void reload();
  }, [reload]);
  useEffect(() => {
    main.current?.scrollTo(0, 0);
  }, [view, profile, job]);
  function navigate(next: View, id?: string) {
    setJob(id);
    setView(next);
  }
  function navItem(key: View) {
    const { label, icon: Icon } = views[key];
    return (
      <button key={key} aria-current={view === key ? "page" : undefined} onClick={() => navigate(key)}>
        <Icon />
        {label}
      </button>
    );
  }
  const pair = () => navigate("pairing");
  const open = (id: string) => navigate("queue", id);
  return (
    <div className="app">
      <aside className="rail">
        <div className="brand">
          <img src="/build-bridge.svg" alt="" width="39" height="39" />
          <div>
            Build Bridge<small>Jumbox Studio</small>
          </div>
        </div>
        <div className="profile">
          {profile ? (
            <label>
              <Monitor />
              <select
                aria-label="Worker profile"
                value={profile}
                onChange={(e) => {
                  setProfile(e.target.value);
                  setJob(undefined);
                }}
              >
                {profiles?.map((p) => (
                  <option key={p.name}>{p.name}</option>
                ))}
              </select>
              <ChevronDown />
            </label>
          ) : (
            <button onClick={pair}>
              <Plus />
              Pair a worker
            </button>
          )}
        </div>
        <nav aria-label="Desktop">
          <div className="eyebrow">Workspace</div>
          {navItem("worker")}
          {navItem("queue")}
          {navItem("projects")}
          {navItem("storage")}
          <div className="eyebrow">Connection</div>
          {navItem("pairing")}
        </nav>
        <div className="rail-end">
          <Terminal size={16} /> Desktop <span>v{__APP_VERSION__}</span>
        </div>
      </aside>
      <main ref={main}>
        <div className="content" key={profile + "|" + view}>
          <Banner error={error} />
          {error && (
            <button onClick={() => void reload()}>
              <RefreshCw />
              Reload profiles
            </button>
          )}
          {!profiles ? (
            !error && <Loading />
          ) : view === "pairing" ? (
            <Pairing
              profiles={profiles}
              onChanged={async (name) => {
                await reload(name);
                if (name) navigate("worker");
              }}
            />
          ) : !profile ? (
            <Welcome title={views[view].label} pair={pair} />
          ) : view === "worker" ? (
            <Worker profile={profile} open={open} queue={() => navigate("queue")} pair={pair} />
          ) : view === "queue" ? (
            <>
              <div hidden={!!job}>
                <Queue profile={profile} open={open} paused={!!job} />
              </div>
              {job && (
                <JobDetails
                  key={job}
                  profile={profile}
                  id={job}
                  onBack={() => setJob(undefined)}
                  onOpen={open}
                />
              )}
            </>
          ) : view === "projects" ? (
            <Projects profile={profile} />
          ) : (
            <Storage profile={profile} />
          )}
        </div>
      </main>
    </div>
  );
}

function Welcome({ title, pair }: { title: string; pair: () => void }) {
  const tips: [LucideIcon, string, string][] = [
    [
      Server,
      "Start the agent",
      "Run jbb-agent on your build machine. For iOS, use a Mac with Xcode installed.",
    ],
    [Link2, "Pair your devices", "Connect over a trusted network using a one-time code from the worker."],
    [
      Terminal,
      "Submit a build",
      "Run jbb build --wait in your project folder, then track its progress here.",
    ],
  ];
  return (
    <>
      <Heading title={title}>
        <Status value="Not paired" />
      </Heading>
      <div className="hero welcome">
        <div className="eyebrow">Jumbox Build Bridge</div>
        <h2>Connect your first worker</h2>
        <p>Monitor builds, check worker health and download artifacts from your desktop.</p>
        <button className="primary" onClick={pair}>
          Pair a worker
          <ArrowRight />
        </button>
      </div>
      <h2 className="section-title">Getting started</h2>
      <div className="panel guide">
        {tips.map(([Icon, title, text]) => (
          <div key={title}>
            <span className="tile">
              <Icon />
            </span>
            <div>
              <b>{title}</b>
              <p>{text}</p>
            </div>
          </div>
        ))}
      </div>
    </>
  );
}

function Worker({
  profile,
  open,
  queue,
  pair,
}: {
  profile: string;
  open: (id: string) => void;
  queue: () => void;
  pair: () => void;
}) {
  const [info, setInfo] = useState<WorkerInfo>();
  const [jobs, setJobs] = useState<Job[]>();
  const [checks, setChecks] = useState<DoctorCheck[]>();
  const [busy, setBusy] = useState(false);
  const [checking, setChecking] = useState(false);
  const { error, run } = useErr();
  const doctor = useErr(),
    history = useErr();
  const inFlight = useRef(false);
  async function refresh(manual = false) {
    if (inFlight.current) return;
    inFlight.current = true;
    if (manual) setBusy(true);
    const w = await run(() => api.worker(profile));
    if (w) {
      setInfo(w);
      const list = await history.run(() => api.jobs(profile));
      if (list) setJobs(list.jobs.slice(0, 4));
    }
    setBusy(false);
    inFlight.current = false;
  }
  usePoll(refresh, 5000);
  async function diagnose() {
    setChecking(true);
    const result = await doctor.run(() => api.doctor(profile));
    setChecks(result?.checks);
    setChecking(false);
  }
  const platforms = info?.platforms?.length ? info.platforms : info?.targets?.length ? [] : ["ios"];
  return (
    <>
      <Heading title="Worker overview">
        <button
          aria-label="Refresh worker"
          title="Refresh worker"
          disabled={busy}
          onClick={() => void refresh(true)}
        >
          <RefreshCw className={busy ? "spin" : ""} />
        </button>
        <button className="primary" disabled={checking || !info || !!error} onClick={diagnose}>
          <Stethoscope />
          {checking ? "Checking…" : "Run doctor"}
        </button>
      </Heading>
      <Banner error={error} />
      {error && !info && (
        <div className="hero welcome">
          <div className="row name">
            <h2>{profile}</h2>
            <Status value={classify(error)} />
          </div>
          <p>
            Build Bridge checks the connection every five seconds. You can switch workers in the sidebar or
            review your saved profile.
          </p>
          <button onClick={pair}>
            <Link2 />
            Manage pairing
          </button>
        </div>
      )}
      {error && info && (
        <div className="row toolbar">
          <span>Last known worker data</span>
          <button onClick={pair}>
            <Link2 />
            Manage pairing
          </button>
        </div>
      )}
      {!info && !error && <Loading />}
      {info && (
        <>
          <div className="hero identity">
            <div className="row name">
              <h2>{info.name}</h2>
              <Status value={error ? classify(error) : "Online"} />
            </div>
            <p>
              {[
                info.os === "macos" ? "macOS" : info.os,
                "Agent v" + info.version,
                info.network_mode && info.network_mode + " mode",
              ]
                .filter(Boolean)
                .join("  ·  ")}
            </p>
            <div className="tags">
              {platforms.map((p) => (
                <span key={p}>{p === "ios" ? "iOS" : p === "android" ? "Android" : p}</span>
              ))}
              {platforms.includes("ios") && (
                <span>TestFlight {info.distribution ? "available" : "not configured"}</span>
              )}
            </div>
            <div className="adapters">
              Adapters <b>{info.adapters.join(", ") || "None"}</b>
            </div>
          </div>
          <div className="metrics">
            <Metric icon={Activity} label="Active builds" value={info.queue.active} tone="green" />
            <Metric icon={Layers} label="Queued" value={info.queue.queued} />
            <Metric icon={HardDrive} label="Free disk" value={bytes(info.disk_free_bytes)} tone="violet" />
            <Metric icon={Clock3} label="Uptime" value={uptime(info.uptime_secs)} tone="amber" />
          </div>
        </>
      )}
      <Banner error={doctor.error} />
      {checks && (
        <>
          <h2 className="section-title">Diagnostics</h2>
          <div className="panel">
            {checks.map((c, i) => (
              <div className="check" key={i}>
                <Status value={c.status} />
                <div>
                  <b>{c.name}</b>
                  <p>{c.message}</p>
                  {c.hint && (
                    <p>
                      <CircleHelp size={14} /> {c.hint}
                    </p>
                  )}
                </div>
              </div>
            ))}
          </div>
        </>
      )}
      {info && (
        <>
          <div className="row section-title">
            <h2>Recent builds</h2>
            <button className="link" onClick={queue}>
              View queue
              <ArrowRight />
            </button>
          </div>
          <Banner error={history.error} />
          {jobs && <JobTable jobs={jobs} open={open} />}
        </>
      )}
    </>
  );
}
function uptime(seconds: number) {
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return minutes + "m";
  const hours = Math.floor(minutes / 60);
  return hours >= 24
    ? Math.floor(hours / 24) + "d " + (hours % 24) + "h"
    : hours + "h " + (minutes % 60) + "m";
}
