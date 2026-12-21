// Build with --locked first. Package only the native, extracted and tested tool.
import { execFileSync, spawn } from "node:child_process";
import { copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir, homedir } from "node:os";
import { resolve, join } from "node:path";
import { createHash } from "node:crypto";
import { createServer, connect } from "node:net";
import { once } from "node:events";
import { setTimeout as delay } from "node:timers/promises";
import assert from "node:assert/strict";

const windows = process.platform === "win32";
assert.ok(windows ? process.arch === "x64" : process.platform === "darwin" && process.arch === "arm64");
const args = process.argv.slice(2);
const macTarget = !windows && args.length === 1 && args[0] === "--mac-target";
assert.ok(!args.length || macTarget, "Unexpected packaging arguments for this platform");
const version = readFileSync("Cargo.toml", "utf8").match(
  /^version = "(\d+\.\d+\.\d+-beta\.\d+)"$/m,
)?.[1];
assert.ok(version, "Expected a beta workspace version");
const tag = "v" + version;
const asset = "jbb-" + tag + (windows ? "-windows-x64-cli" : "-macos-arm64-worker") + ".zip";
const binary = windows ? "jbb.exe" : "jbb-agent";
const work = mkdtempSync(join(tmpdir(), "jbb-smoke-"));
const stage = join(work, "stage"),
  clean = join(work, "extract");
const release = resolve(macTarget ? "target/aarch64-apple-darwin/release" : "target/release"),
  archive = join(work, asset);
const env = Object.fromEntries(
  Object.entries(process.env).filter(([k]) => !/^JBB_|^(?:ALL|HTTP|HTTPS)_PROXY$/i.test(k)),
);
env.JBB_CONFIG_DIR = join(work, "client");
env.JBB_ROOT = join(work, "worker");
env.TMP = env.TEMP = env.TMPDIR = work;
env.NO_PROXY = "*";
function run(tool, args, cwd = clean) {
  try {
    return execFileSync(tool, args, {
      env,
      cwd,
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
      timeout: 60000,
    });
  } catch {
    throw Error("Failed " + tool.split(/[\\/]/).at(-1) + " check (arguments and output suppressed)");
  }
}

async function pair(cli, agent) {
  const server = createServer();
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const addr = server.address();
  await new Promise((done) => server.close(done));
  const endpoint = "127.0.0.1:" + addr.port;
  const child = spawn(agent, ["run", "--adapter", "mock", "--listen", endpoint], {
    cwd: clean,
    env,
    stdio: "ignore",
  });
  try {
    let ready = false;
    for (let i = 0; i < 120 && child.exitCode === null; i++) {
      await delay(100);
      const sock = connect(addr.port, "127.0.0.1");
      try {
        await once(sock, "connect");
        ready = true;
        break;
      } catch {
      } finally {
        sock.destroy();
      }
    }
    assert.ok(ready && child.exitCode === null, "Isolated mock worker unavailable");
    const code = run(agent, ["pair-code", "create", "--name", "smoke"]).trim();
    run(cli, ["--url", "https://" + endpoint, "worker", "pair", "--name", "smoke", "--code", code]);
    run(cli, ["--profile", "smoke", "worker", "status"]);
  } finally {
    if (child.exitCode === null) {
      child.kill();
      await once(child, "exit");
    }
  }
}
try {
  mkdirSync(join(stage, "examples"), { recursive: true });
  mkdirSync(clean);
  for (const f of ["LICENSE", "docs/BETA.md", "docs/BETA-NOTES.md"])
    copyFileSync(f, join(stage, f.split("/").at(-1)));
  for (const f of ["native-ios", "unity", "flutter", "kmp"])
    copyFileSync("configs/examples/" + f + ".yaml", join(stage, "examples", f + ".yaml"));
  copyFileSync(join(release, binary), join(stage, binary));
  if (windows)
    run(
      "tar.exe",
      ["-a", "-cf", archive, binary, "examples", "LICENSE", "BETA.md", "BETA-NOTES.md"],
      stage,
    );
  else
    run(
      "/usr/bin/zip",
      ["-q", "-X", "-r", archive, binary, "examples", "LICENSE", "BETA.md", "BETA-NOTES.md"],
      stage,
    );
  if (windows) run("tar.exe", ["-xf", archive]);
  else run("/usr/bin/unzip", ["-q", archive]);
  const exe = join(clean, binary);
  const bytes = readFileSync(exe);
  assert.ok(bytes.equals(readFileSync(join(release, binary))));
  const paths = [homedir(), process.cwd()];
  if (macTarget) paths.push(process.env.CARGO_HOME, process.cwd().replace(/^\/private\/tmp\//, "/tmp/"));
  for (const path of paths) {
    for (const encoding of ["utf8", "utf16le"])
      assert.ok(!bytes.includes(Buffer.from(path, encoding)), "Local path embedded in binary");
  }
  if (windows) assert.equal(bytes.readUInt16LE(bytes.readUInt32LE(60) + 4), 0x8664);
  else assert.equal(run("/usr/bin/lipo", ["-archs", exe]).trim(), "arm64");
  assert.equal(run(exe, ["--version"]).trim(), (windows ? "jbb" : "jbb-agent") + " " + version);
  assert.ok(run(exe, ["--help"]).includes("Usage:"));
  const cli = windows ? exe : join(release, "jbb");
  for (const f of ["native-ios", "unity", "flutter", "kmp"])
    run(cli, ["validate", "examples/" + f + ".yaml"]);
  await pair(cli, windows ? join(release, "jbb-agent.exe") : exe);
  mkdirSync("dist", { recursive: true });
  copyFileSync(archive, join("dist", asset));
  const hash = createHash("sha256").update(readFileSync(archive)).digest("hex");
  writeFileSync(join("dist", asset + ".sha256"), hash + "  " + asset + "\n");
  console.log(
    asset + " passed architecture, extraction, version, help, validation and HTTPS mock pairing",
  );
} finally {
  rmSync(work, { recursive: true, force: true });
}
