// End to end on Linux: the real server, the agent with its test pattern, and the real web
// page in headless Chromium. Run through `./x e2e`, which builds everything first.
// `node e2e.mjs` runs the test; `node e2e.mjs measure` measures frame rate and delay,
// directly and through a proxy that delays or limits the agent's connections.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { createHash, randomBytes } from "node:crypto";
import { mkdtempSync, readFileSync, writeFileSync, existsSync } from "node:fs";
import net from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { chromium } from "playwright-core";

const BIN = process.env.FARSIGHT_BIN ?? "/cache/target/release";
const WEB = new URL("../../web", import.meta.url).pathname;
const PASSWORD = "e2e password that is long enough";
const KEY_A = "AAAA-BBBB-CCCC-DDDD-EEEE-FF";
const KEY_B = "GGGG-HHHH-JJJJ-KKKK-MMMM-NN";
const tmp = mkdtempSync(join(tmpdir(), "farsight-e2e-"));
const children = new Set();
const started = [];
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

process.on("exit", () => children.forEach((c) => c.kill("SIGKILL")));

async function freePort() {
  const s = net.createServer().listen(0, "127.0.0.1");
  await new Promise((r) => s.once("listening", r));
  const { port } = s.address();
  await new Promise((r) => s.close(r));
  return port;
}

// Starts a program and keeps its output, which is printed if the test fails.
function start(name, file, args, env = {}) {
  const c = spawn(file, args, { env: { ...process.env, ...env }, stdio: ["ignore", "pipe", "pipe"] });
  c.out = "";
  c.log = "";
  c.stdout.on("data", (d) => (c.out += d));
  c.stderr.on("data", (d) => (c.log += d));
  c.exited = new Promise((r) => c.once("exit", (code, signal) => r(code ?? signal)));
  c.exited.then(() => children.delete(c));
  c.label = name;
  children.add(c);
  started.push(c);
  return c;
}

async function until(fn, what, ms = 15000) {
  const end = Date.now() + ms;
  for (;;) {
    const v = await fn();
    if (v) return v;
    if (Date.now() > end) throw new Error(`timed out waiting for ${what}`);
    await sleep(50);
  }
}

async function server(port, origin) {
  const data = mkdtempSync(join(tmp, "data-"));
  const s = start("server", `${BIN}/farsight-server`, [], {
    FARSIGHT_ORIGIN: origin,
    FARSIGHT_LISTEN: `127.0.0.1:${port}`,
    FARSIGHT_ADMIN_PASSWORD: PASSWORD,
    FARSIGHT_DATA: data,
    FARSIGHT_WEB: WEB,
  });
  await until(() => fetch(`http://127.0.0.1:${port}/healthz`).then((r) => r.ok, () => false), "the server");
  return s;
}

// A TCP proxy to `port`. Connections that open /ws/agent or /ws/relay/ (the agent's) get
// `delay` ms added from agent to server, and that direction is limited to `kbps`.
async function proxy(port, { delay = 0, kbps = 0 }) {
  const p = net.createServer((client) => {
    const up = net.connect(port, "127.0.0.1");
    client.once("data", (first) => {
      const agent = /^GET \/ws\/(agent|relay\/)/.test(first.toString("latin1", 0, 32));
      if (agent) shape(client, up, first, delay, kbps);
      else {
        up.write(first);
        client.pipe(up);
      }
      up.pipe(client);
    });
    const end = () => (client.destroy(), up.destroy());
    client.on("error", end).on("close", end);
    up.on("error", end).on("close", end);
  });
  p.listen(0, "127.0.0.1");
  await new Promise((r) => p.once("listening", r));
  return p;
}

// Holds at most 256 KiB, like a modest router queue; beyond that TCP pushes back.
// One queue drained in order: separate timers can fire out of order.
function shape(src, dst, first, delay, kbps) {
  const queue = [];
  let queued = 0;
  let free = 0;
  let timer = null;
  const drain = () => {
    timer = null;
    while (queue.length && queue[0].at <= Date.now()) {
      const { chunk } = queue.shift();
      queued -= chunk.length;
      if (!dst.destroyed) dst.write(chunk);
    }
    if (queued <= 256 * 1024) src.resume();
    if (queue.length) timer = setTimeout(drain, Math.max(0, queue[0].at - Date.now()));
  };
  const push = (chunk) => {
    const now = Date.now();
    // On the wire after the bytes ahead of it, then `delay` on the way.
    free = kbps ? Math.max(free, now) + (chunk.length * 8) / kbps : now;
    queue.push({ chunk, at: free + delay });
    queued += chunk.length;
    if (queued > 256 * 1024) src.pause();
    if (!timer) timer = setTimeout(drain, Math.max(0, queue[0].at - now));
  };
  push(first);
  src.on("data", push);
}

// Reads the capture time the fake screen draws into the top rows at each drawn frame
// (null when the bits and their inverse disagree), and notes each video chunk's size.
function watchDelay() {
  const proto = CanvasRenderingContext2D.prototype;
  const draw = proto.drawImage;
  window.delays = [];
  window.chunks = [];
  proto.drawImage = function (...args) {
    const r = draw.apply(this, args);
    if (this.canvas.id === "v-canvas" && args[0] instanceof VideoFrame) {
      const px = this.getImageData(96, 8, 768, 1).data;
      const bit = (i) => px[(i * 16 + 8) * 4 + 1] > 128;
      let t = 0;
      let ok = true;
      for (let i = 0; i < 24; i++) {
        if (bit(i)) t |= 1 << i;
        ok &&= bit(i) !== bit(i + 24);
      }
      window.delays.push(ok ? ((Date.now() & 0xffffff) - t + 0x1000000) % 0x1000000 : null);
    }
    return r;
  };
  const Chunk = window.EncodedVideoChunk;
  window.EncodedVideoChunk = class extends Chunk {
    constructor(init) {
      super(init);
      window.chunks.push([Date.now(), init.type, init.data.byteLength]);
    }
  };
}

async function signIn(page, origin) {
  await page.goto(origin);
  await page.waitForSelector("#signin:not([hidden])");
  await page.fill("#password", "not the password");
  await page.click("#signin-form button[type=submit]");
  await page.waitForSelector("#signin-error:text('not right')");
  await page.fill("#password", PASSWORD);
  await page.click("#signin-form button[type=submit]");
  await page.waitForSelector("#console:not([hidden])");
}

// Adds a machine through the page and enrols a fake agent with the command it shows.
async function addMachine(page, origin, key, file) {
  await page.click("#enroll-open");
  await page.waitForSelector("#enroll-dialog[open] #enroll-command:text('--token')");
  const command = await page.textContent("#enroll-command");
  assert.match(command, new RegExp(`^farsight\\.exe install --server ${origin} --token [0-9a-f]{32}$`));
  await page.click("#enroll-dialog [data-close]");
  const token = command.split(" ").pop();
  const e = start("enroll", `${BIN}/farsight`, ["fake-agent", "--enroll", origin, token, key, file]);
  assert.equal(await e.exited, 0, e.log);
  return JSON.parse(readFileSync(file, "utf8")).machine;
}

function agent(name, config, dir, env = {}) {
  return start(name, `${BIN}/farsight`, ["fake-agent", "--config", config], {
    FARSIGHT_FAKE_LOG: join(dir, "input.jsonl"),
    FARSIGHT_FAKE_FILES: join(dir, "files"),
    ...env,
  });
}

function inputLog(dir) {
  const f = join(dir, "input.jsonl");
  return existsSync(f) ? readFileSync(f, "utf8").trim().split("\n").filter(Boolean).map(JSON.parse) : [];
}

async function online(page, id) {
  await until(async () => {
    await page.reload();
    await page.waitForSelector("#machines li");
    return page.locator(`#machines li.online[data-id="${id}"]`).count();
  }, `machine ${id} online`);
}

const viewerFns = (page) => ({
  stateIs: (s) =>
    page.waitForFunction((s) => !document.getElementById("v-state").hidden && document.getElementById("v-state").dataset.state === s, s, { timeout: 20000 }),
  live: () => page.waitForFunction(() => document.getElementById("v-state").hidden && document.getElementById("v-canvas").width > 0, null, { timeout: 20000 }),
  connect: async (id, key) => {
    await page.click(`#machines li[data-id="${id}"] [data-act=connect]`);
    await page.fill("#key-input", key);
    await page.click("#key-form button[type=submit]");
  },
  assist: async (code) => {
    await page.click("#assist-open");
    await page.fill("#assist-input", code);
    await page.click("#assist-form button[type=submit]");
  },
  back: async () => {
    await page.click("#v-state-actions button:text('Back to machines')");
    await page.waitForSelector("#console:not([hidden])");
  },
  disconnect: async () => {
    await page.click("#v-disconnect");
    await page.waitForSelector("#console:not([hidden])");
  },
});

// Where the canvas's picture is on the page, for a W x H picture drawn with object-fit: contain.
async function picture(page) {
  return page.evaluate(() => {
    const c = document.getElementById("v-canvas");
    const r = c.getBoundingClientRect();
    const s = Math.min(r.width / c.width, r.height / c.height);
    return { left: r.left + (r.width - c.width * s) / 2, top: r.top + (r.height - c.height * s) / 2, scale: s, w: c.width, h: c.height };
  });
}

// The fake pattern: squares in the corners, grey elsewhere away from the moving bar.
// The BT.709 matrix shows in red (BT.601 would decode it as 233). Blue arrives as about
// 241: headless Chromium draws exact BT.709 blue (Y 32, Cb 240, Cr 118) as 243 itself.
async function checkColours(page, w, h) {
  await page.waitForFunction(([w, h]) => {
    const c = document.getElementById("v-canvas");
    return c.width === w && c.height === h;
  }, [w, h], { timeout: 10000 });
  await sleep(500);
  const want = [
    [32, 32, [255, 0, 0]],
    [w - 32, 32, [0, 255, 0]],
    [32, h - 32, [0, 0, 255]],
    [w - 32, h - 32, [255, 255, 255]],
    [w >> 1, 48, [128, 128, 128]],
  ];
  const got = await page.evaluate((want) => {
    const ctx = document.getElementById("v-canvas").getContext("2d");
    return want.map(([x, y]) => [...ctx.getImageData(x, y, 1, 1).data.slice(0, 3)]);
  }, want);
  let worst = 0;
  want.forEach(([x, y, rgb], i) => {
    const err = Math.max(...rgb.map((v, k) => Math.abs(v - got[i][k])));
    worst = Math.max(worst, err);
    assert.ok(err <= 16, `pixel (${x}, ${y}) of ${w}x${h}: want ${rgb}, got ${got[i]}`);
  });
  console.log(`colours ${w}x${h}: ${got.map((c) => c.join(",")).join(" ")} (largest error ${worst})`);
}

async function test() {
  const port = await freePort();
  const origin = `http://127.0.0.1:${port}`;
  await server(port, origin);
  const browser = await chromium.launch();
  const ctx = await browser.newContext({ viewport: { width: 1600, height: 1000 } });
  await ctx.grantPermissions(["clipboard-read", "clipboard-write"], { origin });
  const page = await ctx.newPage();
  const errors = [];
  page.on("pageerror", (e) => errors.push(String(e)));
  page.on("console", (m) => m.type() === "error" && !/status of 40[14]/.test(m.text()) && errors.push(m.text()));
  const v = viewerFns(page);

  await signIn(page, origin);
  const dirA = mkdtempSync(join(tmp, "a-"));
  const dirB = mkdtempSync(join(tmp, "b-"));
  const cfgA = join(dirA, "config.json");
  const cfgB = join(dirB, "config.json");
  const idA = await addMachine(page, origin, KEY_A, cfgA);
  const idB = await addMachine(page, origin, KEY_B, cfgB);
  // Machine B may only be watched.
  const b = JSON.parse(readFileSync(cfgB, "utf8"));
  b.scope = { control: false, clipboard: false, files: false };
  writeFileSync(cfgB, JSON.stringify(b));
  let agentA = agent("agent A", cfgA, dirA);
  agent("agent B", cfgB, dirB);
  await online(page, idA);
  await online(page, idB);

  // Connect, then check real decoded pixels on both monitors.
  await v.connect(idA, KEY_A.toLowerCase());
  await v.live();
  await checkColours(page, 1280, 720);
  await page.selectOption("#v-monitor", "1");
  await checkColours(page, 1001, 601);
  await page.selectOption("#v-monitor", "0");
  await checkColours(page, 1280, 720);

  // Mouse, buttons, wheel, keys and text, as the agent received them.
  const d = await picture(page);
  const at = (x, y) => [d.left + (x + 0.5) * d.scale, d.top + (y + 0.5) * d.scale];
  await page.mouse.move(...at(0, 0));
  await page.mouse.down();
  await page.mouse.move(...at(1279, 719), { steps: 4 });
  await page.mouse.up();
  await page.mouse.click(...at(640, 360), { button: "right" });
  await page.mouse.click(...at(640, 360), { button: "middle" });
  await page.mouse.wheel(0, 100);
  await page.keyboard.press("Shift+KeyA");
  await page.keyboard.insertText("héllo \u{1F600}");
  let log = await until(() => {
    const l = inputLog(dirA);
    return l.some((m) => m.t === "text") && l;
  }, "input at the agent");
  const mice = log.filter((m) => m.t === "mouse");
  assert.deepEqual(mice[0], { t: "mouse", monitor: 0, x: 0, y: 0 });
  assert.deepEqual(mice.at(-1), { t: "mouse", monitor: 0, x: 640, y: 360 });
  assert.ok(mice.some((m) => m.x === 1279 && m.y === 719), JSON.stringify(mice));
  const firstUp = log.findIndex((m) => m.t === "button" && !m.down);
  assert.deepEqual(log[firstUp - 1], { t: "mouse", monitor: 0, x: 1279, y: 719 });
  const short = (m) =>
    m.t === "button" ? `b${m.button}${m.down ? "d" : "u"}` :
    m.t === "key" ? `${m.code}${m.down ? "d" : "u"}` :
    m.t === "wheel" ? `wheel ${m.dx},${m.dy}` :
    m.t === "text" ? `text ${m.text}` : null;
  assert.deepEqual(log.map(short).filter(Boolean), [
    "b0d", "b0u", "b2d", "b2u", "b1d", "b1u", "wheel 0,120",
    "ShiftLeftd", "KeyAd", "KeyAu", "ShiftLeftu", "text héllo \u{1F600}",
  ]);

  // Clipboard both ways: the fake machine hands back what it is given, as a change.
  await page.click("#v-clip");
  await page.fill("#v-clip-local", "from the operator");
  await page.click("#v-clip-send");
  await page.waitForFunction(() => document.getElementById("v-clip-remote").value === "from the operator", null, { timeout: 10000 });
  await page.keyboard.press("Escape");

  // A file, checked by its hash at the machine and on disk.
  const data = randomBytes(3 * 1024 * 1024 + 123);
  await page.setInputFiles("#v-file-input", [{ name: "report.bin", mimeType: "application/octet-stream", buffer: data }]);
  await page.waitForSelector("#v-transfers-list li[data-state='done']", { timeout: 20000 });
  const sha = (b) => createHash("sha256").update(b).digest("hex");
  assert.equal(sha(readFileSync(join(dirA, "files", "report.bin"))), sha(data));

  // A second viewer replaces the first.
  const page2 = await ctx.newPage();
  await page2.goto(origin);
  await page2.waitForSelector("#machines li");
  const v2 = viewerFns(page2);
  await v2.connect(idA, KEY_A);
  await v2.live();
  await v.stateIs("replaced");
  await v.back();

  // The agent dies and comes back; the viewer reconnects by itself.
  agentA.kill("SIGKILL");
  await agentA.exited;
  await v2.stateIs("lost");
  agentA = agent("agent A", cfgA, dirA);
  await v2.live();
  await v2.disconnect();
  await page2.close();

  // Machine B allows watching only: no input controls, and nothing reaches the machine.
  await page.bringToFront();
  await v.connect(idB, KEY_B);
  await v.live();
  assert.ok((await page.isHidden("#v-keys")) && (await page.isHidden("#v-clip")) && (await page.isHidden("#v-files")));
  const pb = await picture(page);
  await page.mouse.click(pb.left + 30, pb.top + 30);
  await page.keyboard.press("KeyA");
  await sleep(500);
  assert.deepEqual(inputLog(dirB), [], "view only sends no input");
  await v.disconnect();

  // A page changed to ignore the scope sends input anyway; the agent drops it.
  const ctx3 = await browser.newContext({ viewport: { width: 1600, height: 1000 } });
  const page3 = await ctx3.newPage();
  let patched = false;
  await page3.route("**/viewer.js", async (route) => {
    const body = await (await route.fetch()).text();
    const all = "this.applyScope({ control: true, clipboard: true, files: true });";
    const send = "  send(msg) {\n";
    patched = body.includes("this.applyScope(m.scope);") && body.includes(send);
    const changed = body.replace("this.applyScope(m.scope);", all).replace(send, `${send}    (window.sent ??= []).push(msg.t);\n`);
    await route.fulfill({ body: changed, contentType: "text/javascript" });
  });
  await signIn(page3, origin);
  const v3 = viewerFns(page3);
  await v3.connect(idB, KEY_B);
  await v3.live();
  assert.ok(patched && (await page3.isVisible("#v-keys")), "the patched page offers control");
  const p3 = await picture(page3);
  await page3.mouse.click(p3.left + 30, p3.top + 30);
  await page3.keyboard.press("KeyA");
  await sleep(500);
  const sent = await page3.evaluate(() => window.sent);
  assert.ok(sent.includes("mouse") && sent.includes("button") && sent.includes("key"), String(sent));
  assert.deepEqual(inputLog(dirB), [], "the agent refuses input outside the scope");
  await v3.disconnect();
  await ctx3.close();

  // Wrong keys are refused; after five the machine pauses, and even the right key waits.
  for (let i = 0; i < 5; i++) {
    await v.connect(idB, "ZZZZ-ZZZZ-ZZZZ-ZZZZ-ZZZZ");
    await v.stateIs("wrong_key");
    await v.back();
  }
  await v.connect(idB, KEY_B);
  await v.stateIs("not_allowed");
  await v.back();

  // Assist: allow, view only and decline, each from its own person.
  for (const answer of ["control", "view", "decline"]) {
    const a = start(`assist ${answer}`, `${BIN}/farsight`, ["fake-agent", "--assist", origin], { FARSIGHT_FAKE_ANSWER: answer });
    const code = await until(() => a.out.match(/^\d{4} \d{3} \d{3}$/m)?.[0], "an assist code");
    await v.assist(code);
    if (answer === "decline") {
      await v.stateIs("declined");
      await v.back();
    } else {
      await v.live();
      assert.equal(await page.isHidden("#v-keys"), answer === "view");
      await v.disconnect();
    }
    a.kill();
  }

  assert.deepEqual(errors, []);
  await browser.close();
  console.log("e2e: ok");
}

// Frame rate and capture-to-picture delay over `seconds`, with the viewer at `origin`.
async function measure(label, browser, origin, env, seconds) {
  const dir = mkdtempSync(join(tmp, "m-"));
  const ctx = await browser.newContext({ viewport: { width: 1600, height: 1000 } });
  const page = await ctx.newPage();
  await page.addInitScript(watchDelay);
  await signIn(page, origin);
  const cfg = join(dir, "config.json");
  const id = await addMachine(page, origin, KEY_A, cfg);
  const a = agent(label, cfg, dir, env);
  await online(page, id);
  const v = viewerFns(page);
  await v.connect(id, KEY_A);
  await v.live();
  await sleep(3000);
  const t0 = await page.evaluate(() => ((window.delays = []), (window.chunks = []), Date.now()));
  await sleep(seconds * 1000);
  const all = await page.evaluate(() => window.delays);
  const chunks = await page.evaluate(() => window.chunks);
  const delays = all.filter((x) => x !== null).sort((x, y) => x - y);
  const q = (f) => delays[Math.min(delays.length - 1, Math.floor(delays.length * f))];
  const kbit = chunks.reduce((n, c) => n + c[2], 0) * 8 / 1000 / seconds;
  const keys = chunks.filter((c) => c[1] === "key").map((c) => `${((c[0] - t0) / 1000).toFixed(1)} s ${c[2]} B`);
  console.log(
    `${label}: ${(all.length / seconds).toFixed(1)} fps, ${(kbit / 1000).toFixed(2)} Mbit/s, ` +
      `delay median ${q(0.5)} ms, p95 ${q(0.95)} ms, max ${delays.at(-1)} ms, ` +
      `${all.length - delays.length} unreadable, keyframes [${keys.join(", ")}], ` +
      `largest frame ${Math.max(...chunks.map((c) => c[2]))} B`,
  );
  if (seconds > 10) {
    const slots = [];
    for (const [t, , b] of chunks) (slots[Math.floor((t - t0) / 5000)] ??= []).push(b);
    console.log(`  kbit/s per 5 s: ${slots.map((s) => Math.round((s.reduce((a, b) => a + b, 0) * 8) / 5000)).join(" ")}`);
  }
  a.kill();
  await ctx.close();
}

async function measureAll() {
  const browser = await chromium.launch();
  const full = { FARSIGHT_FAKE_NOISE: "1280x360" };
  const block = { FARSIGHT_FAKE_NOISE: "320x180" };
  const cases = [
    ["pattern, direct", {}, {}],
    ["noise 320x180, direct", {}, block],
    ["noise 320x180, 2 Mbit/s", { kbps: 2000 }, block, 60],
    ["noise 1280x360, direct", {}, full],
    ["noise 1280x360, +100 ms", { delay: 100 }, full],
    ["noise 1280x360, 2 Mbit/s", { kbps: 2000 }, full, 60],
    ["noise 1280x360, 2 Mbit/s and +100 ms", { kbps: 2000, delay: 100 }, full],
  ];
  for (const [label, shaping, env, seconds = 10] of cases) {
    const port = await freePort();
    let origin = `http://127.0.0.1:${port}`;
    if (!shaping.delay && !shaping.kbps) await server(port, origin);
    else {
      // The agent signs for the origin it uses, so the server must be configured with
      // the proxy's address, and the browser goes through the proxy too (unshaped).
      const p = await proxy(port, shaping);
      origin = `http://127.0.0.1:${p.address().port}`;
      await server(port, origin);
    }
    await measure(label, browser, origin, env, seconds);
  }
  await browser.close();
}

try {
  await (process.argv[2] === "measure" ? measureAll() : test());
  process.exit(0);
} catch (e) {
  for (const c of started) console.error(`--- ${c.label}\n${c.log}`);
  console.error(e);
  process.exit(1);
}
