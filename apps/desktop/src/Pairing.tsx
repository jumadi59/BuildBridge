import { useState } from "react";
import { Check, Copy, Link2, Monitor, Radio, Trash2 } from "lucide-react";
import { api, type Profile } from "./api";
import { Banner, Heading, useErr } from "./ui";

const command = "jbb-agent pair-code create --name windows";
type Found = Awaited<ReturnType<typeof api.discover>>[number];
export function Pairing({
  profiles,
  onChanged,
}: {
  profiles: Profile[];
  onChanged: (name?: string) => Promise<void>;
}) {
  const [found, setFound] = useState<Found[]>();
  const [searching, setSearching] = useState(false);
  const [pairing, setPairing] = useState(false);
  const [url, setUrl] = useState("");
  const [code, setCode] = useState("");
  const [name, setName] = useState("mac");
  const [copyState, setCopyState] = useState("");
  const { error, run } = useErr();
  const normalized = code.replace(/[\s-]/g, "").toUpperCase();
  const codeOk = /^[A-Z0-9]{8}$/.test(normalized);
  const address = url.trim();
  const profile = name.trim();
  const valid = /^https:\/\/[^\s/?#@]+\/?$/i.test(address);
  const canPair = valid && codeOk && !!profile && !pairing && !searching;
  function select(worker: Found) {
    setName(worker.name);
    setUrl(worker.url);
  }
  async function search() {
    setSearching(true);
    const list = await run(api.discover);
    setFound(list);
    if (list?.length === 1 && !address) select(list[0]);
    setSearching(false);
  }
  async function submit() {
    if (!canPair) return;
    if (profiles.some((p) => p.name === profile) && !confirm("Replace the saved profile “" + profile + "”?"))
      return;
    setPairing(true);
    const r = await run(() => api.pair(address, normalized, profile));
    setPairing(false);
    if (r) {
      setCode("");
      await onChanged(r.profile);
    }
  }
  return (
    <>
      <Heading title="Pairing" />
      <Banner error={error} />
      <form
        className="panel setup"
        onSubmit={(e) => {
          e.preventDefault();
          void submit();
        }}
      >
        <h2>Pair a worker</h2>
        <p>Run this command on your worker to create a one-time code. It expires in two minutes.</p>
        <div className="command">
          <code>{command}</code>
          <button
            type="button"
            className="link"
            aria-label="Copy command"
            onClick={async () => {
              try {
                await navigator.clipboard.writeText(command);
                setCopyState("Copied");
              } catch {
                setCopyState("Select the command and copy it manually.");
              }
            }}
          >
            {copyState === "Copied" ? <Check /> : <Copy />}
          </button>
        </div>
        {copyState && <small role="status">{copyState}</small>}
        <div className="row">
          <label htmlFor="address">Worker address</label>
          <button type="button" className="link" disabled={searching || pairing} onClick={search}>
            <Radio />
            {searching ? "Searching…" : "Find on network"}
          </button>
        </div>
        {found?.length === 0 && (
          <p role="status">No workers found. Check your trusted network or enter the address manually.</p>
        )}
        {found?.map((w) => (
          <button
            className="discovered"
            type="button"
            key={w.url}
            onClick={() => select(w)}
            aria-pressed={address === w.url}
          >
            <Monitor />
            {w.name}
            <span>{w.url}</span>
          </button>
        ))}
        <input
          id="address"
          type="url"
          autoComplete="off"
          placeholder="HTTPS address of your worker"
          value={url}
          onChange={(e) => setUrl(e.target.value)}
          disabled={searching || pairing}
        />
        {address && !valid && <small>Use an HTTPS address with the worker port.</small>}
        <div className="fields">
          <label>
            Profile name
            <input
              value={name}
              disabled={pairing || searching}
              onChange={(e) => setName(e.target.value)}
              autoComplete="off"
            />
          </label>
          <label>
            Pairing code
            <input
              type="password"
              autoComplete="one-time-code"
              placeholder="XXXX-XXXX"
              maxLength={9}
              value={code}
              disabled={pairing}
              onChange={(e) => setCode(e.target.value)}
            />
          </label>
        </div>
        <div className="row">
          <p>{code && !codeOk ? "Enter eight letters or numbers." : "Only pair with a worker you trust."}</p>
          <button className="primary" disabled={!canPair}>
            <Link2 />
            {pairing ? "Connecting…" : "Pair worker"}
          </button>
        </div>
      </form>
      {profiles.length > 0 && (
        <>
          <h2 className="section-title">Saved workers</h2>
          <div className="panel">
            {profiles.map((p) => (
              <div className="saved row" key={p.name}>
                <Monitor />
                <div>
                  <b>{p.name}</b>
                  <p>{p.url}</p>
                </div>
                <button
                  className="danger"
                  disabled={pairing}
                  onClick={async () => {
                    if (!confirm("Forget " + p.name + " and remove its token from this computer?")) return;
                    if ((await run(() => api.deleteProfile(p.name))) !== undefined) await onChanged();
                  }}
                >
                  <Trash2 />
                  Forget
                </button>
              </div>
            ))}
          </div>
        </>
      )}
    </>
  );
}
