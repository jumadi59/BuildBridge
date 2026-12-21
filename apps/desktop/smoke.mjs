import { chromium } from "playwright";
import assert from "node:assert/strict";
import { join } from "node:path";

// Exercise the production web bundle without credentials or a running agent.
const browser = await chromium.launch({ channel: process.env.BROWSER_CHANNEL || "chrome" });
try {
  const page = await browser.newPage({ reducedMotion: "reduce" });
  page.setDefaultTimeout(4500);
  const errors = [];
  page.on("pageerror", (e) => errors.push(e.message));
  await page.route("**/*", (route) => {
    const url = new URL(route.request().url());
    if (url.origin !== "https://desktop.test") return route.abort();
    return route.fulfill({ path: join("dist", url.pathname === "/" ? "index.html" : url.pathname) });
  });
  await page.addInitScript(() => {
    let profiles = [];
    const sample = { name: "Build Mac", url: "https://worker.example.invalid" };
    const jobs = ["BUILDING", "QUEUED", "COMPLETED", "FAILED"].map((state, i) => ({
      id: "build-00" + i,
      project_id: ["Example Game", "Photo Studio", "Notes", "Game Tools"][i],
      version: "1.0." + i,
      build_number: 20 - i,
      state,
      created_at: "2026-01-12T11:11:00Z",
      target: "build",
    }));
    window.calls = [];
    window.__TAURI_INTERNALS__ = {
      invoke: async (cmd, args) => {
        window.calls.push(cmd);
        switch (cmd) {
          case "list_profiles":
            return profiles;
          case "discover_workers":
            return [sample];
          case "pair_worker":
            profiles = [
              { ...sample, name: args.profileName },
              { ...sample, name: "Unavailable" },
            ];
            return { profile: args.profileName };
          case "worker_info":
            if (args.profile === "Unavailable") throw "OFFLINE: unavailable";
            return {
              name: "Build Mac",
              os: "macos",
              version: "0.1.0",
              network_mode: "home",
              distribution: false,
              platforms: ["ios"],
              adapters: ["native-ios", "unity", "flutter", "kmp"],
              uptime_secs: 21725,
              disk_free_bytes: 52428800000,
              queue: { active: 1, queued: 1 },
            };
          case "jobs":
            return { jobs };
          case "job":
            return jobs.find((j) => j.id === args.id);
          case "events":
            return { last_seq: 0, events: [] };
          case "artifacts":
            return { artifacts: [] };
          case "doctor":
            return { checks: [{ name: "Example check", status: "pass", message: "Check complete" }] };
          case "projects":
            return [
              { name: "Example Game", id: "example", framework: "unity", bundle_id: "com.example.game" },
            ];
          case "storage_status":
            return {
              disk_free_bytes: 52428800000,
              workspaces_bytes: 3200000000,
              artifacts_bytes: 8300000000,
              incoming_bytes: 0,
              backup_configured: true,
              backup_available: true,
            };
          case "storage_prune":
            if (args.apply) throw Error("Unexpected removal");
            return { items: [], kept: [], total_bytes: 0 };
          default:
            throw Error("Unexpected command " + cmd);
        }
      },
    };
  });
  const click = (name) => page.getByRole("button", { name, exact: true }).click();
  for (const [width, height] of [
    [1100, 760],
    [800, 520],
  ]) {
    await page.setViewportSize({ width, height });
    await page.goto("https://desktop.test/");
    async function check(name) {
      await page.evaluate(() => document.fonts.ready);
      assert.ok(
        await page.evaluate(() =>
          [
            document.documentElement,
            document.querySelector("main"),
            ...document.querySelectorAll(".panel,.metric,.rail"),
          ].every((el) => el.scrollWidth <= el.clientWidth + 1),
        ),
        name + " overflow at " + width,
      );
      if (process.env.JBB_SHOTS)
        await page.screenshot({ path: join(process.env.JBB_SHOTS, "jbb-" + name + width + ".png") });
    }
    await page.getByText("Connect your first worker").waitFor();
    await check("welcome");
    await page.locator("main").getByRole("button", { name: "Pair a worker" }).click();
    await check("pair");
    assert.deepEqual(await page.evaluate(() => window.calls), ["list_profiles"]);
    assert.ok(await page.getByRole("button", { name: "Pair worker", exact: true }).isDisabled());
    await click("Find on network");
    await page.getByLabel("Pairing code").fill("TEST-ONLY");
    await click("Pair worker");
    await page.getByText("Recent builds").waitFor();
    await page.locator("tbody tr").first().waitFor();
    await check("overview");
    await click("Run doctor");
    await page.getByText("Check complete").waitFor();
    await click("View queue");
    await page.locator("tbody tr").first().waitFor();
    await check("queue");
    await page.getByRole("searchbox").fill("notes");
    assert.equal(await page.locator("tbody tr").count(), 1);
    await click("Details for Notes");
    await page.locator(".log").waitFor();
    await check("job");
    await page.locator("main").getByRole("button", { name: "Build queue" }).click();
    assert.equal(await page.getByRole("searchbox").inputValue(), "notes");
    await click("Projects");
    await page.getByText("com.example.game").waitFor();
    await check("projects");
    await click("Storage");
    await click("Preview cleanup");
    await page.getByText(/No items eligible/).waitFor();
    await check("storage");
    await page.getByLabel("Worker profile").selectOption("Unavailable");
    await click("Overview");
    await page.getByRole("alert").waitFor();
    assert.equal(await page.getByText("Recent builds").count(), 0);
    await check("offline");
    console.log("Desktop UI passed", width, height);
  }
  assert.deepEqual(errors, []);
} finally {
  await browser.close();
}
