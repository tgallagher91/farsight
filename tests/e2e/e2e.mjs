// End to end on Linux: the real server, the agent with its test pattern, and the real web
// page in headless Chromium. Run through `./x e2e`, which builds everything first.
// `node e2e.mjs` runs the test; `node e2e.mjs measure` measures frame rate and delay,
// directly and through a proxy that delays or limits the agent's connections.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { createHash, randomBytes } from "node:crypto";
import { mkdtempSync, readFileSync, writeFileSync, existsSync, readdirSync } from "node:fs";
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
// `delay` ms added from agent to server, and that direction is limited to `kbps`. With
// `tap`, each WebSocket connection adds { path, down } to it, `down` being every chunk the
// server sent on it.
async function proxy(port, { delay = 0, kbps = 0, tap = null }) {
  const p = net.createServer((client) => {
    const up = net.connect(port, "127.0.0.1");
    client.once("data", (first) => {
      const head = first.toString("latin1", 0, 64);
      if (tap && /^GET \/ws\//.test(head)) {
        const c = { path: head.split(" ")[1], down: [] };
        tap.push(c);
        up.on("data", (d) => c.down.push(d));
      }
      const agent = /^GET \/ws\/(agent|relay\/)/.test(head);
      if (agent && (delay || kbps)) shape(client, up, first, delay, kbps);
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

// Colour conversion as an encoder or a decoder might do it, with matrix [Kr, Kb].
const MATRIX = { "BT.709": [0.2126, 0.0722], "BT.601": [0.299, 0.114] };
function toYuv(rgb, [kr, kb], full) {
  const [r, g, b] = rgb.map((v) => v / 255);
  const y = kr * r + (1 - kr - kb) * g + kb * b;
  const [pb, pr] = [(b - y) / (2 * (1 - kb)), (r - y) / (2 * (1 - kr))];
  const yuv = full ? [255 * y, 128 + 255 * pb, 128 + 255 * pr] : [16 + 219 * y, 128 + 224 * pb, 128 + 224 * pr];
  return yuv.map((v) => Math.min(255, Math.max(0, Math.round(v))));
}
function toRgb([Y, U, V], [kr, kb], full) {
  const [y, pb, pr] = full ? [Y / 255, (U - 128) / 255, (V - 128) / 255] : [(Y - 16) / 219, (U - 128) / 224, (V - 128) / 224];
  const r = y + 2 * (1 - kr) * pr;
  const b = y + 2 * (1 - kb) * pb;
  const g = (y - kr * r - kb * b) / (1 - kr - kb);
  return [r, g, b].map((v) => Math.min(255, Math.max(0, Math.round(255 * v))));
}
// Every way to encode with one matrix and range and decode with another.
const MISTAKES = [];
for (const [em, ek] of Object.entries(MATRIX)) {
  for (const ef of [false, true]) {
    for (const [dm, dk] of Object.entries(MATRIX)) {
      for (const df of [false, true]) {
        if (em === dm && ef === df) continue;
        const range = (f) => (f ? "full" : "limited");
        MISTAKES.push([`${em} ${range(ef)} decoded as ${dm} ${range(df)}`, (rgb) => toRgb(toYuv(rgb, ek, ef), dk, df)]);
      }
    }
  }
}

// The fake pattern's corners, grey, and mid tones along the bottom edge. Browsers round
// differently (headless Chromium draws exact BT.709 blue as 243), so the picture is not
// held to a fixed tolerance: summed over all patches, it must be nearer the true colours
// than to what any matrix or range mistake would show. The mid tones carry the range
// mistakes, which the saturated corners clip away.
async function checkColours(page, w, h) {
  await page.waitForFunction(([w, h]) => {
    const c = document.getElementById("v-canvas");
    return c.width === w && c.height === h;
  }, [w, h], { timeout: 10000 });
  await sleep(500);
  const mid = [[64, 64, 64], [192, 192, 192], [192, 64, 64], [64, 192, 192]];
  const want = [
    [32, 32, [255, 0, 0]],
    [w - 32, 32, [0, 255, 0]],
    [32, h - 32, [0, 0, 255]],
    [w - 32, h - 32, [255, 255, 255]],
    [w >> 1, 48, [128, 128, 128]],
    ...mid.map((rgb, i) => [(w >> 1) - 96 + 64 * i, h - 32, rgb]),
  ];
  const got = await page.evaluate((want) => {
    const ctx = document.getElementById("v-canvas").getContext("2d");
    return want.map(([x, y]) => [...ctx.getImageData(x, y, 1, 1).data.slice(0, 3)]);
  }, want);
  const sse = (predict) => want.reduce((n, [, , rgb], i) => n + predict(rgb).reduce((m, v, k) => m + (v - got[i][k]) ** 2, 0), 0);
  const right = sse((rgb) => rgb);
  const [name, nearest] = MISTAKES.map(([name, f]) => [name, sse(f)]).sort((a, b) => a[1] - b[1])[0];
  const detail = `${w}x${h}: got ${got.map((c) => c.join(",")).join(" ")}; squared error ${right}, nearest mistake ${name} ${nearest}`;
  assert.ok(right < nearest, `colours look like ${detail}`);
  want.forEach(([x, y, rgb], i) => {
    assert.ok(rgb.every((v, k) => Math.abs(v - got[i][k]) <= 40), `pixel (${x}, ${y}): want ${rgb}, ${detail}`);
  });
  console.log(`colours ${detail}`);
}

// Counts VP9 keyframe starts in records of a w x h picture: width and height, the
// capture time, then a profile 0 keyframe's first byte and the sync code (see vp9.rs).
function keyframes(buf, w, h) {
  const sync = Buffer.from([0x82, 0x49, 0x83, 0x42]);
  let n = 0;
  for (let i = buf.indexOf(sync, 8); i >= 0; i = buf.indexOf(sync, i + 1)) {
    if (buf.readUInt16LE(i - 8) === w && buf.readUInt16LE(i - 6) === h) n++;
  }
  return n;
}

async function test() {
  // Everything goes through a proxy that keeps what the server sends on each WebSocket.
  const port = await freePort();
  const tap = [];
  const tapped = await proxy(port, { tap });
  const origin = `http://127.0.0.1:${tapped.address().port}`;
  await server(port, origin);
  const browser = await chromium.launch();
  const ctx = await browser.newContext({ viewport: { width: 1600, height: 1000 } });
  await ctx.grantPermissions(["clipboard-read", "clipboard-write"], { origin });
  // Lets the test reach the page's own viewer, to send what its hidden buttons would.
  await ctx.route("**/viewer.js", async (route) => {
    const body = await (await route.fetch()).text();
    const hook = "    this.app = app;\n";
    assert.ok(body.includes(hook));
    await route.fulfill({ body: body.replace(hook, `${hook}    window.viewer = this;\n`), contentType: "text/javascript" });
  });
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
  await page.evaluate(() => document.getElementById("activity").replaceChildren());
  await v.disconnect();
  // The console shows the end at once, in words, not at its next poll.
  await page.waitForFunction(() => document.querySelector("#activity li .event")?.textContent === "Viewer disconnected", null, { timeout: 3000 });
  const ended = await page.textContent("#activity li .details");
  // The agent closes in reply to the viewer's goodbye, so either close can reach the server first.
  assert.match(ended, /^\S.* was connected to fake from 127\.0\.0\.1 for \d+ s\. The (viewer|machine) closed it/, ended);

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

  // Assist: allow, view only and decline, each from its own person. Nothing is captured
  // before the answer. Input, clipboard and a file sent from the page's own session reach
  // the machine with control, and are dropped by the agent in view only.
  const force = () => page.evaluate(() => {
    const v = window.viewer;
    v.send({ t: "key", code: "KeyQ", down: true });
    v.send({ t: "key", code: "KeyQ", down: false });
    v.send({ t: "clipboard", text: "forced clipboard" });
    v.send({ t: "file_begin", id: 77, name: "forced.txt", size: 5 });
    v.sendRecord(new Uint8Array([2, 77, 0, 0, 0, ...new TextEncoder().encode("hello")]));
    v.send({ t: "file_end", id: 77, sha256: "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824" });
  });
  for (const answer of ["control", "view", "decline"]) {
    const dir = mkdtempSync(join(tmp, `assist-${answer}-`));
    const a = start(`assist ${answer}`, `${BIN}/farsight`, ["fake-agent", "--assist", origin], {
      FARSIGHT_FAKE_ANSWER: answer,
      FARSIGHT_FAKE_LOG: join(dir, "input.jsonl"),
      FARSIGHT_FAKE_FILES: join(dir, "files"),
    });
    const code = await until(() => a.out.match(/^\d{4} \d{3} \d{3}$/m)?.[0], "an assist code");
    await v.assist(code);
    if (answer === "decline") {
      await v.stateIs("declined");
      await v.back();
    } else {
      await v.live();
      assert.equal(await page.isHidden("#v-keys"), answer === "view");
      await force();
      if (answer === "control") {
        await until(() => inputLog(dir).some((m) => m.code === "KeyQ") && a.log.includes("fake ui: clipboard received") && existsSync(join(dir, "files", "forced.txt")), "forced messages at the machine");
        assert.equal(readFileSync(join(dir, "files", "forced.txt"), "utf8"), "hello");
      } else {
        await sleep(1000);
        assert.deepEqual(inputLog(dir), [], "view only drops input");
        assert.ok(!a.log.includes("fake ui: clipboard received"), "view only drops clipboard");
        const files = join(dir, "files");
        assert.ok(!existsSync(files) || readdirSync(files).length === 0, "view only drops files");
      }
      await v.disconnect();
    }
    a.kill();
    await a.exited;
    const asked = a.log.indexOf("fake ui: answered");
    const captured = a.log.indexOf("fake screen: capture started");
    assert.ok(asked >= 0, a.log);
    if (answer === "decline") assert.equal(captured, -1, "declined, yet the screen was captured");
    else assert.ok(captured > asked, "captured before the person answered");
  }

  // What crossed the relay is unreadable. Clients mask what they send, so only the
  // server's side is searched; on the viewer and relay sockets together it carries both
  // directions of every session.
  const joined = (c) => Buffer.concat(c.down);
  const relayed = tap.filter((c) => /^\/ws\/(view|relay\/)/.test(c.path));
  assert.ok(relayed.length >= 10, `${relayed.length} relay sockets tapped`);
  const toAgent = relayed.filter((c) => c.path.startsWith("/ws/relay/")).reduce((n, c) => n + joined(c).length, 0);
  assert.ok(toAgent > data.length, `only ${toAgent} bytes to agents`);
  const plain = ["from the operator", "forced clipboard", '{"t":"ready"', '{"t":"mouse"', '{"t":"clipboard"', '"file_begin"', "report.bin"];
  for (const c of relayed) {
    const buf = joined(c);
    assert.doesNotMatch(buf.toString("latin1", 0, 1024), /sec-websocket-extensions/i, "compressed frames would hide plaintext");
    for (const p of plain) assert.equal(buf.indexOf(p), -1, `${JSON.stringify(p)} readable on ${c.path}`);
    assert.equal(keyframes(buf, 1280, 720) + keyframes(buf, 1001, 601), 0, `a VP9 keyframe readable on ${c.path}`);
  }
  // The same search finds plaintext where there is some: the agent's control socket.
  assert.ok(tap.some((c) => c.path === "/ws/agent" && joined(c).indexOf('{"t":"connect"') >= 0), "the tap sees plaintext");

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
