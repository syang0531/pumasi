// The phase 39 gate (1.23): result checks in the browser (a honeypot made
// from a finished job and removed, a cheating provider's held earnings
// released, the score trend), retries from the submit form and a rerun of
// failed tasks, the cluster.toml editor with an attached job file,
// url_env and prune after its diff, your own binary uploaded for a canary,
// and a test alert that reaches the service worker through a push
// subscription.
const crypto = require("node:crypto");
const fs = require("node:fs");
const http = require("node:http");
const path = require("node:path");
const { spawn, execFileSync } = require("node:child_process");
const { test, expect } = require("@playwright/test");
const { state, signIn } = require("./helpers");

test.describe.configure({ mode: "serial" });
// Chromium's new headless mode: the headless shell refuses notifications,
// which the push test needs.
test.use({ channel: "chromium" });

const api = (request, p, opts = {}) =>
  request.fetch(`${state().base}/api/v1${p}`, {
    ...opts,
    headers: { Authorization: `Bearer ${state().adminTicket}`, ...(opts.headers || {}) },
  });

/// Any admin call through `POST /api/v1/op`; answers its payload.
const op = async (request, call) =>
  (await api(request, "/op", { method: "POST", data: JSON.stringify(call), headers: { "Content-Type": "application/json" } })).json();

/// (module (import "wasi_snapshot_preview1" "proc_exit" (func (param i32)))
///   (memory (export "memory") 1) (func (export "_start") i32.const 3 call 0))
const FAIL_WASM = [
  0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00,
  0x01, 0x08, 0x02, 0x60, 0x01, 0x7f, 0x00, 0x60, 0x00, 0x00,
  0x02, 0x24, 0x01, 0x16, ...Buffer.from("wasi_snapshot_preview1"), 0x09, ...Buffer.from("proc_exit"), 0x00, 0x00,
  0x03, 0x02, 0x01, 0x01,
  0x05, 0x03, 0x01, 0x00, 0x01,
  0x07, 0x13, 0x02, 0x06, ...Buffer.from("memory"), 0x02, 0x00, 0x06, ...Buffer.from("_start"), 0x00, 0x01,
  0x0a, 0x08, 0x01, 0x06, 0x00, 0x41, 0x03, 0x10, 0x00, 0x0b,
];

async function until(what, fn, ms = 60_000) {
  const end = Date.now() + ms;
  for (;;) {
    const v = await fn().catch(() => null);
    if (v) return v;
    if (Date.now() > end) throw new Error(`timed out waiting for ${what}`);
    await new Promise((r) => setTimeout(r, 500));
  }
}

function pumasi(...args) {
  return execFileSync(state().pumasi, ["--home", state().clusterHome, ...args]).toString();
}

async function jobState(request, id) {
  const r = await api(request, `/jobs/${id}`);
  return (await r.json()).summary.state;
}

/// Submits a job from the form with extra lines in its job.toml and
/// extra form fields; returns its id.
async function submit(page, lines, fields = {}, module = state().module) {
  await page.goto(state().base + "/jobs/new");
  const head = [`module = "${path.basename(module)}"`, "deterministic = false"];
  await page.locator("#job").fill([...head, ...lines, ""].join("\n"));
  await page.locator("#files").setInputFiles(module);
  for (const [k, v] of Object.entries(fields)) await page.locator(`#${k}`).fill(v);
  await page.getByRole("button", { name: "Submit", exact: true }).click();
  await page.waitForURL(/\/jobs\/[0-9a-f]{16}$/);
  return page.url().split("/").pop();
}

test("checks: a honeypot from a finished job, the score trend, then removed", async ({ page, request }) => {
  await signIn(page);
  const id = await submit(page, ['name = "e2e-honey"', 'args = ["1"]']);
  await until("the job to succeed", async () => (await jobState(request, id)) === "Succeeded", 90_000);
  await page.goto(`${state().base}/jobs/${id}`);
  page.once("dialog", (d) => d.accept());
  await page.locator("#make-honeypots").click();
  await expect(page.locator("#flash .flash.ok")).toContainText("Honeypots made: 1");

  await page.getByRole("link", { name: "Checks", exact: true }).click();
  const row = page.locator("tr[data-honeypot]", { hasText: "e2e-honey" });
  await expect(row).toBeVisible();
  // One of the owner's machines runs it again before it is used.
  await expect(row).toContainText("confirmed", { timeout: 90_000 });
  // Every node has a score and, once the monitor has flushed (every
  // 15 s), a point of its trend.
  await expect(page.locator('tr[data-score="node-a"]')).toBeVisible();
  const scores = await until("both nodes' scores this hour", async () => {
    const s = await (await api(request, "/scores?days=1")).json();
    const names = s.filter((x) => x.points.length > 0).map((x) => x.name);
    return names.includes("node-a") && names.includes("node-b") && s;
  });
  expect(scores.every((s) => s.points.every(([t, v]) => t > 0 && v <= 1000))).toBe(true);
  await page.reload();
  expect(Number(await page.locator("#score-trend").getAttribute("data-points"))).toBeGreaterThanOrEqual(2);
  expect(await page.locator("#score-trend svg path.line").count()).toBeGreaterThanOrEqual(2);

  page.once("dialog", (d) => d.accept());
  await row.getByRole("button", { name: "Remove" }).click();
  await expect(page.locator("#flash .flash.ok")).toContainText("Honeypot removed");
  await expect(page.locator("tr[data-honeypot]", { hasText: "e2e-honey" })).toHaveCount(0);
});

test("checks: a cheating provider's earnings are held, then released", async ({ page, request }) => {
  test.setTimeout(300_000);
  const st = state();
  // A provider for account mallory whose results come back altered.
  const invite = execFileSync(st.pumasi, ["--home", st.clusterHome, "invite", "mallory", "--ttl", "1h"], {
    stdio: ["ignore", "pipe", "pipe"],
  });
  const ticket = invite.toString().match(/pumasijoin[a-z0-9]+/)[0];
  const home = path.join(st.work, "cheat");
  const log = fs.openSync(path.join(st.work, "cheat.log"), "w");
  const cheat = spawn(st.pumasi, ["--home", home, "agent", "join", ticket, "--net", "local", "--name", "cheat", "--slots", "1"], {
    stdio: ["ignore", log, log],
    env: { ...process.env, PUMASI_TEST_CORRUPT_RESULTS: "1" },
  });
  const owned = [];
  try {
    await until("the cheat online", async () => / online/.test(pumasi("status").split("\n").find((l) => l.includes("cheat")) || ""), 120_000);
    // Only the cheat takes work while this runs (the owner's machines
    // would take the honeypot too); the owner pays for it.
    const status = await (await api(request, "/status")).json();
    owned.push(...status.nodes.filter((n) => n.info.name !== "cheat" && !n.config.cordoned).map((n) => n.info.name));
    for (const n of owned) expect((await api(request, `/nodes/${n}/cordon`, { method: "POST" })).ok()).toBe(true);
    pumasi("cu", "add", "owner", "100");

    // A honeypot after every task of a provider, set from the Checks page.
    await signIn(page);
    await page.goto(st.base + "/checks");
    const policy = page.locator("#verify-policy");
    await policy.locator('input[name="new"]').fill("100");
    await policy.locator('input[name="provider"]').fill("100");
    await policy.getByRole("button", { name: "Save policy" }).click();
    await expect(page.locator("#flash .flash.ok")).toContainText("Policy saved");
    const v = await op(request, "Verify");
    expect(v.policy.new_permille).toBe(1000);

    const id = await submit(page, ['name = "e2e-cheat"', 'args = ["1"]', 'selector = { name = "cheat" }']);
    await until("the cheat's job", async () => (await jobState(request, id)) === "Succeeded", 120_000);
    await page.goto(st.base + "/checks");
    const held = page.locator('tr[data-held="mallory"]');
    await expect(held).toBeVisible({ timeout: 120_000 });
    await expect(page.locator("#honeypot-runs")).toContainText("FAILED");
    await expect(page.locator('tr[data-score="cheat"]')).toBeVisible();

    page.once("dialog", (d) => d.accept());
    await held.getByRole("button", { name: "Release" }).click();
    await expect(page.locator("#flash .flash.ok")).toContainText("mallory");
    await expect(page.locator('tr[data-held="mallory"]')).toHaveCount(0);

    // The defaults again.
    await policy.locator('input[name="new"]').fill("10");
    await policy.locator('input[name="provider"]').fill("2");
    await policy.getByRole("button", { name: "Save policy" }).click();
    await expect(page.locator("#flash .flash.ok")).toContainText("Policy saved");
  } finally {
    for (const n of owned) await api(request, `/nodes/${n}/uncordon`, { method: "POST" });
    cheat.kill();
    await until("the cheat offline", async () => !/ online/.test(pumasi("status").split("\n").find((l) => l.includes("cheat")) || ""), 60_000).catch(() => {});
    try {
      pumasi("remove-node", "cheat");
    } catch (_) {}
  }
});

test("jobs: retries from the form, then a rerun of the failed task", async ({ page, request }) => {
  await signIn(page);
  // A WASI module that only exits with code 3: the first run, one retry,
  // then the task fails.
  const fail = path.join(fs.mkdtempSync(path.join(require("node:os").tmpdir(), "pumasi-fail-")), "fail.wasm");
  fs.writeFileSync(fail, Buffer.from(FAIL_WASM));
  const id = await submit(page, ['name = "e2e-retry"'], { retries: "1", retry_on: "exit" }, fail);
  await until("the job to fail", async () => (await jobState(request, id)) === "Failed", 120_000);
  await page.goto(`${state().base}/jobs/${id}`);
  await expect(page.locator("tr[data-attempt]")).toHaveCount(2);
  await expect(page.locator("tr[data-attempt]", { hasText: "retried" })).toHaveCount(1);
  const runs = await (await api(request, `/jobs/${id}/runs`)).json();
  expect(runs.run.retry.retries).toBe(1);

  await page.locator("#rerun-failed").click();
  await expect(page.locator("#flash .flash.ok")).toBeVisible();
  await expect(page.locator("tr[data-attempt]", { hasText: "rerun" })).toHaveCount(1, { timeout: 60_000 });
});

test("cluster.toml: a schedule's job file attached, url_env, and prune after its diff", async ({ page, request }) => {
  await signIn(page);
  const dir = path.join(state().work, "nightly");
  fs.mkdirSync(dir, { recursive: true });
  fs.writeFileSync(path.join(dir, "job.toml"), ['name = "e2e-from-file"', 'module = "ticker.wasm"', 'args = ["1"]', "deterministic = false", ""].join("\n"));
  fs.copyFileSync(state().module, path.join(dir, "ticker.wasm"));

  await page.goto(state().base + "/settings");
  const text = page.locator('#apply-form textarea[name="text"]');
  const before = await text.inputValue();
  const added = [
    "",
    "[schedules.e2e-file]",
    'cron = "0 5 * * *"',
    'job = "nightly/job.toml"',
    "",
    "[webhooks.e2e-env]",
    'url_env = "PUMASI_E2E_HOOK"',
    'format = "json"',
    "",
  ].join("\n");
  await text.fill(before + added);
  await page.locator("#apply-folder").setInputFiles(dir);
  await page.getByRole("button", { name: "Preview" }).click();
  const preview = page.locator('#apply-result [data-applied="preview"]');
  await expect(preview).toContainText("schedule e2e-file: created");
  await expect(preview).toContainText("webhook e2e-env: created");
  page.once("dialog", (d) => d.accept());
  await page.getByRole("button", { name: "Apply", exact: true }).click();
  await expect(page.locator('#apply-result [data-applied="applied"]')).toContainText("e2e-file");
  const scheds = await op(request, "Schedules");
  expect(scheds.find((s) => s.name === "e2e-file").job_name).toBe("e2e-from-file");

  // The exported file lists the new schedule (keeping its job) and the
  // webhook (keeping its URL); take both out and prune.
  await page.goto(state().base + "/settings");
  const exported = await text.inputValue();
  expect(exported).toContain("[schedules.e2e-file]");
  expect(exported).toMatch(/\[webhooks\.e2e-env\]\nkeep = true/);
  const pruned = exported
    .replace(/\n\[schedules\.e2e-file\]\n(?:[^[\n][^\n]*\n)*/, "\n")
    .replace(/\n\[webhooks\.e2e-env\]\n(?:[^[\n][^\n]*\n)*/, "\n");
  await text.fill(pruned);
  await page.locator('#apply-form input[name="prune"]').check();
  // Not without a preview of this text.
  page.once("dialog", (d) => d.accept());
  await page.getByRole("button", { name: "Apply", exact: true }).click();
  await expect(page.locator("#flash .flash.bad")).toContainText("Preview first");
  await page.getByRole("button", { name: "Preview" }).click();
  const removed = page.locator("#apply-result [data-removed]");
  await expect(removed).toHaveCount(2);
  await expect(page.locator('#apply-result [data-removed="schedule e2e-file: removed"]')).toBeVisible();
  await expect(page.locator('#apply-result [data-removed="webhook e2e-env: removed"]')).toBeVisible();
  page.once("dialog", (d) => d.accept());
  await page.getByRole("button", { name: "Apply", exact: true }).click();
  await expect(page.locator('#apply-result [data-applied="applied"]')).toContainText("Removed");
  const after = await op(request, "Schedules");
  expect(after.find((s) => s.name === "e2e-file")).toBeUndefined();
  const alerts = await (await api(request, "/alerts")).json();
  expect(alerts.webhooks.find((w) => w.name === "e2e-env")).toBeUndefined();
});

/// A pumasi binary for a platform no test node runs (macOS on ARM), so
/// nothing installs it: the rollout and its canary show, then are
/// cancelled.
function otherPlatformBinary(file, protocol) {
  const header = Buffer.alloc(64);
  Buffer.from([0xcf, 0xfa, 0xed, 0xfe]).copy(header);
  header.writeUInt32LE(0x0100000c, 4);
  const marker = Buffer.from(`pumasi-build-info:v=9.9.9-e2e;p=${protocol};\n`);
  fs.writeFileSync(file, Buffer.concat([header, marker]));
}

test("upgrade: your own binary uploaded for a canary", async ({ page, request }) => {
  await signIn(page);
  const bin = path.join(state().work, "pumasi-macos-aarch64");
  otherPlatformBinary(bin, 0);
  await page.goto(state().base + "/nodes");
  const own = page.locator("#own-binaries");
  await own.locator("summary").click();
  const form = page.locator("#own-form");
  await form.locator("#own-files").setInputFiles(bin);
  await form.locator('input[name="canary.node-a"]').check();
  page.once("dialog", (d) => d.accept());
  await form.getByRole("button", { name: "Upload and roll out" }).click();
  // Another protocol needs the box checked.
  await expect(page.locator("#flash .flash.bad")).toContainText("protocol 0");
  await form.locator('input[name="force"]').check();
  page.once("dialog", (d) => d.accept());
  await form.getByRole("button", { name: "Upload and roll out" }).click();
  await expect(page.locator("#flash .flash.ok")).toContainText("macos/aarch64 9.9.9-e2e");
  const canary = await until("the canary", async () => (await (await api(request, "/upgrade/canary")).json()) || null);
  expect(canary.canaries.map((c) => c.name)).toEqual(["node-a"]);
  const rollout = await op(request, "RolloutStatus");
  expect(rollout.releases.map((r) => r.release.file.version)).toContain("9.9.9-e2e");
  await page.goto(state().base + "/nodes");
  await expect(page.locator("#canary")).toContainText("node-a", { timeout: 30_000 });

  page.once("dialog", (d) => d.accept());
  await page.locator("#upgrade").getByRole("button", { name: "Cancel rollout" }).click();
  await expect(page.locator("#flash .flash.ok")).toContainText("cancelled");
  await until("the canary to end", async () => (await (await api(request, "/upgrade/canary")).json()) === null);
});

/// RFC 8291 decryption with the browser's keys, as a push service's
/// client would do it.
function decrypt(body, ecdh, auth) {
  const salt = body.subarray(0, 16);
  const idlen = body[20];
  const asPublic = body.subarray(21, 21 + idlen);
  const record = body.subarray(21 + idlen);
  const secret = ecdh.computeSecret(asPublic);
  const uaPublic = ecdh.getPublicKey();
  const keyInfo = Buffer.concat([Buffer.from("WebPush: info\0"), uaPublic, asPublic]);
  const ikm = Buffer.from(crypto.hkdfSync("sha256", secret, auth, keyInfo, 32));
  const cek = Buffer.from(crypto.hkdfSync("sha256", ikm, salt, Buffer.from("Content-Encoding: aes128gcm\0"), 16));
  const nonce = Buffer.from(crypto.hkdfSync("sha256", ikm, salt, Buffer.from("Content-Encoding: nonce\0"), 12));
  const d = crypto.createDecipheriv("aes-128-gcm", cek, nonce);
  d.setAuthTag(record.subarray(record.length - 16));
  const plain = Buffer.concat([d.update(record.subarray(0, record.length - 16)), d.final()]);
  expect(plain[plain.length - 1]).toBe(2);
  return plain.subarray(0, plain.length - 1).toString("utf8");
}

/// Checks the VAPID token against the key it names (RFC 8292).
function checkVapid(header, audience) {
  const m = header.match(/^vapid t=([^,]+), k=(.+)$/);
  expect(m).not.toBeNull();
  const [h, c, sig] = m[1].split(".");
  const claims = JSON.parse(Buffer.from(c, "base64url").toString());
  expect(claims.aud).toBe(audience);
  expect(claims.exp * 1000).toBeGreaterThan(Date.now());
  const raw = Buffer.from(m[2], "base64url");
  const key = crypto.createPublicKey({
    key: { kty: "EC", crv: "P-256", x: raw.subarray(1, 33).toString("base64url"), y: raw.subarray(33).toString("base64url") },
    format: "jwk",
  });
  const ok = crypto.verify("sha256", Buffer.from(`${h}.${c}`), { key, dsaEncoding: "ieee-p1363" }, Buffer.from(sig, "base64url"));
  expect(ok).toBe(true);
  return m[2];
}

test("push: a test alert reaches the service worker through a push subscription", async ({ page, context, request }) => {
  // A stand-in push service on this machine, and the browser's keys.
  const got = [];
  const server = http.createServer((req, res) => {
    const chunks = [];
    req.on("data", (c) => chunks.push(c));
    req.on("end", () => {
      got.push({ path: req.url, headers: req.headers, body: Buffer.concat(chunks) });
      res.writeHead(201);
      res.end();
    });
  });
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  const port = server.address().port;
  const endpoint = `http://127.0.0.1:${port}/push/e2e-subscription`;
  const ecdh = crypto.createECDH("prime256v1");
  ecdh.generateKeys();
  const auth = crypto.randomBytes(16);
  try {
    await context.grantPermissions(["notifications"], { origin: state().base });
    // Chromium's real push service is not reachable from CI: the
    // subscription the page gets points at the stand-in instead.
    await page.addInitScript(
      ({ endpoint, p256dh, auth }) => {
        const sub = {
          endpoint,
          expirationTime: null,
          toJSON: () => ({ endpoint, expirationTime: null, keys: { p256dh, auth } }),
          unsubscribe: async () => true,
        };
        let made = false;
        PushManager.prototype.subscribe = async function () {
          made = true;
          return sub;
        };
        PushManager.prototype.getSubscription = async function () {
          return made ? sub : null;
        };
      },
      { endpoint, p256dh: ecdh.getPublicKey().toString("base64url"), auth: auth.toString("base64url") },
    );
    await signIn(page);
    // Installable: a manifest with icons, and the worker at the root.
    const manifest = await (await request.get(state().base + "/manifest.webmanifest")).json();
    expect(manifest.display).toBe("standalone");
    expect(manifest.icons.some((i) => i.sizes === "512x512")).toBe(true);
    expect((await request.get(state().base + "/static/icon-192.png")).headers()["content-type"]).toBe("image/png");

    await page.goto(state().base + "/events");
    const box = page.locator("#push");
    await expect(box).toHaveAttribute("data-push-key", /^[A-Za-z0-9_-]{87}$/);
    const key = await box.getAttribute("data-push-key");
    await box.locator('input[name="name"]').fill("e2e-phone");
    await box.locator("[data-push-on]").click();
    await expect(page.locator("#flash .flash.ok")).toContainText("e2e-phone");
    await expect(page.locator("#flash .flash.ok")).toContainText("test notice is on its way");
    await expect(box).toHaveAttribute("data-state", "msgOn");
    await expect(page.locator("li", { hasText: "e2e-phone" })).toContainText("webpush");

    // The control plane encrypted the test alert for this subscription
    // and signed the request with the key the page subscribed with.
    const req = await until("the push request", async () => got.find((g) => g.path === "/push/e2e-subscription"));
    expect(req.headers["content-encoding"]).toBe("aes128gcm");
    expect(Number(req.headers.ttl)).toBeGreaterThan(0);
    expect(checkVapid(req.headers.authorization, `http://127.0.0.1:${port}`)).toBe(key);
    const notice = decrypt(req.body, ecdh, auth);
    const n = JSON.parse(notice);
    expect(n.title).toContain("test");
    expect(n.body).toContain("test alert");

    // The push service hands it to the browser: the worker shows it.
    // Like a push service, hand it over again until the worker (which
    // may still be starting) has shown it.
    await page.evaluate(() => navigator.serviceWorker.ready.then(() => true));
    const cdp = await context.newCDPSession(page);
    let registrationId = null;
    cdp.on("ServiceWorker.workerVersionUpdated", (e) => {
      const v = e.versions.find((x) => x.scriptURL === state().base + "/sw.js" && x.status === "activated");
      if (v) registrationId = v.registrationId;
    });
    await cdp.send("ServiceWorker.enable");
    let last = 0;
    const titles = await until("the notification", async () => {
      if (registrationId !== null && Date.now() - last > 3_000) {
        last = Date.now();
        await cdp.send("ServiceWorker.deliverPushMessage", { origin: state().base, registrationId, data: notice });
      }
      const t = await page.evaluate(async () => {
        const r = await navigator.serviceWorker.ready;
        return (await r.getNotifications()).map((x) => x.title);
      });
      return t.length ? t : null;
    });
    expect(titles).toContain(n.title);

    // Removing the webhook stops the notices.
    page.once("dialog", (d) => d.accept());
    await page.locator("li", { hasText: "e2e-phone" }).getByRole("button", { name: "Remove" }).click();
    // The page is shown again without it.
    await expect(page.locator("li", { hasText: "e2e-phone" })).toHaveCount(0);
    const alerts = await (await api(request, "/alerts")).json();
    expect(alerts.webhooks.map((w) => w.name)).not.toContain("e2e-phone");
  } finally {
    server.close();
  }
});
