// The viewer: handshake, records, video, input, clipboard and files for one machine.
import { Session, Sha256 } from "./pkg/farsight_proto.js";
import * as L from "./logic.js";

const $ = (id) => document.getElementById(id);
const platform = navigator.userAgentData?.platform ?? navigator.platform ?? "";
const WINDOWS = /win/i.test(platform);
const RECONNECT_S = [1, 2, 4, 8, 15];
const BUSY = ["connecting", "checking_key", "checking_code", "starting", "waiting", "lost"];

const NOTICES = {
  secure_desktop: "The machine is showing the lock screen or an administrator prompt, which this session cannot see or control. Ask the person at the machine to answer it.",
  input_blocked: "Windows blocked mouse or keyboard input, for example into a window running as administrator. Ask the person at the machine for help.",
  no_monitor: "The machine has no monitor attached, so there is nothing to show. Attach a monitor or a display emulator plug.",
  capture_failed: "Capturing the screen failed. Farsight is trying again.",
  clipboard_too_large: "The machine's clipboard holds more than 1 MiB of text, so it was not copied here.",
};

// [title, detail]; {name} is replaced.
const STATES = {
  connecting: ["Connecting to {name}", "Waiting for the machine to answer."],
  checking_key: ["Checking the access key", "The machine is checking the key."],
  checking_code: ["Checking the code", "The machine is checking the code."],
  starting: ["Starting the session", ""],
  waiting: ["Waiting for approval", "The person at the machine has been asked to allow this connection."],
  declined: ["The person at the machine declined", "Ask them to try again. They will read out a new code."],
  wrong_key: ["The access key was not accepted", "Check the key and enter it again. After 5 wrong keys in a minute, the machine waits a minute before it accepts another try."],
  wrong_code: ["The code was not accepted", "Check the 10 digits with the person at the machine. After 3 wrong tries their code changes."],
  offline: ["{name} is offline", "The machine is not connected to this server. Check that it is switched on and has a network connection, then try again."],
  no_code: ["No machine is waiting with this code", "Codes work once and last 10 minutes. Ask the person to read out the code Farsight shows now."],
  no_answer: ["The machine did not answer", "It is connected to the server but did not open the session in time. Try again in a moment."],
  replaced: ["Another viewer took over", "Someone opened a session to this machine from another window or browser, so this one ended."],
  not_allowed: ["The connection was refused", "The machine may be pausing after several wrong keys. Wait a minute, then try again."],
  unreachable: ["Could not reach the server", "Check this computer's network connection, then try again."],
  lost: ["Connection lost", "The connection to the machine dropped."],
  ended: ["The session ended", "The machine, or the person at it, ended the session."],
  broken: ["The connection was closed for safety", "A message from the machine could not be verified, so Farsight closed the connection. Try again. If it keeps happening, something between you and the machine may be changing the traffic."],
  unsupported: ["This browser cannot show the video", "It has no VP9 video decoder. Use a current version of Chrome, Edge, Firefox or Safari."],
};

// Whether a VP9 config works, cached by codec string: "prefer-hardware" first.
const decoderConfigs = new Map();
async function decoderConfig(width, height, avoidHardware) {
  const codec = L.vp9Codec(width, height);
  const key = `${codec}/${avoidHardware}`;
  if (!decoderConfigs.has(key)) {
    let found = null;
    for (const hardwareAcceleration of avoidHardware ? ["prefer-software"] : ["prefer-hardware", "no-preference", "prefer-software"]) {
      const c = { codec, hardwareAcceleration, optimizeForLatency: true };
      try {
        if ((await VideoDecoder.isConfigSupported({ ...c, codedWidth: width, codedHeight: height })).supported) {
          found = c;
          break;
        }
      } catch {}
    }
    decoderConfigs.set(key, found);
  }
  const c = decoderConfigs.get(key);
  return c && { ...c, codedWidth: width, codedHeight: height };
}

export class Viewer {
  constructor(app) {
    this.app = app;
    this.canvas = $("v-canvas");
    this.ctx = this.canvas.getContext("2d", { alpha: false, desynchronized: true });
    this.stage = $("v-stage");
    this.sink = $("v-keyboard");
    this.pointerImg = $("v-pointer");
    this.ws = null;
    this.files = [];
    this.nextFileId = 1;
    this.listen();
  }

  // opts: { mode: "unattended"|"assist", target, secret, name, onLive, onWrongSecret }
  open(opts) {
    this.opts = opts;
    this.everLive = false;
    this.attempt = 0;
    this.actual = false;
    $("v-name").textContent = opts.mode === "assist" ? `Assist code ${opts.target}` : opts.name;
    $("v-os").textContent = "";
    $("v-transfers-list").replaceChildren();
    $("v-transfers").hidden = true;
    $("v-notice").hidden = true;
    this.files = [];
    // Hidden until this machine's first frame; a reconnect keeps the last one.
    this.canvas.hidden = true;
    this.canvas.width = this.canvas.height = 0;
    this.applyScope(null);
    this.setMonitors([], 0);
    this.setFit(false);
    this.app.show("viewer");
    this.connect();
  }

  connect() {
    this.closeSocket();
    this.resetSession();
    this.phase = "socket";
    this.state("connecting");
    const q = this.opts.mode === "assist" ? `assist=${encodeURIComponent(this.opts.target)}` : `machine=${encodeURIComponent(this.opts.target)}`;
    const ws = new WebSocket(`${location.protocol === "https:" ? "wss" : "ws"}://${location.host}/ws/view?${q}`);
    ws.binaryType = "arraybuffer";
    this.ws = ws;
    ws.onopen = () => this.guard(() => {
      this.session = new Session(this.opts.mode, this.opts.target, this.opts.secret);
      ws.send(this.session.start());
      this.phase = "handshake";
      this.handshakeTimer = setTimeout(() => this.closed(L.CLOSE.NO_ANSWER), L.HANDSHAKE_MS);
    });
    ws.onmessage = (e) => this.guard(() => this.receive(new Uint8Array(e.data)));
    ws.onclose = (e) => {
      if (ws === this.ws) this.closed(e.code);
    };
  }

  resetSession() {
    this.session?.free();
    this.session = null;
    this.scope = null;
    this.monitors = [];
    this.active = 0;
    this.denied = false;
    this.bye = false;
    this.needKey = true;
    this.inFlight = new Set();
    this.decoderErrors = 0;
    this.looking = false;
    this.keys = new L.Keys(WINDOWS);
    this.wheel = new L.Wheel();
    this.buttons = 0;
    this.pendingMove = null;
    this.lastMove = null;
    this.cursor = { x: 0, y: 0, visible: true };
    this.shape = null;
    this.cursorUrl = null;
    this.localMoveAt = 0;
    this.machineClip = null;
    this.paste = null;
    this.delay = new L.DelayMeter();
    this.stats = { frames: 0, bytes: 0, delay: 0 };
    this.closeDecoder();
    this.pointerImg.hidden = true;
    clearTimeout(this.retryTimer);
    clearInterval(this.statsTimer);
    $("v-stats").textContent = "";
  }

  // Any exception from the session or a malformed message closes the connection.
  guard(fn) {
    try {
      fn();
    } catch (e) {
      console.warn("closing the connection:", e);
      this.closeSocket();
      this.failFiles();
      this.state("broken", this.opts.mode === "assist" ? [this.backAction(true)] : this.retryActions());
    }
  }

  receive(u8) {
    if (this.phase === "handshake") {
      this.ws.send(this.session.feed(u8));
      this.phase = "confirm";
      this.state(this.opts.mode === "assist" ? "checking_code" : "checking_key");
      return;
    }
    if (this.phase === "confirm") {
      let ok = false;
      try {
        ok = this.session.feed(u8) === undefined && this.session.ready;
      } catch {}
      if (!ok) {
        this.phase = "rejected";
        return this.closed(null);
      }
      this.phase = "live";
      clearTimeout(this.handshakeTimer);
      this.send({ t: "hello" });
      this.state("starting");
      return;
    }
    if (this.phase !== "live") throw new Error("message before the handshake");
    const r = this.session.open(u8);
    switch (r[0]) {
      case 0: return this.message(L.parseJson(r));
      case 1: return this.video(L.parseVideo(r) ?? bad());
      case 3: return this.setShape(L.parseCursor(r) ?? bad());
      default: bad();
    }
  }

  message(m) {
    switch (m.t) {
      case "waiting": return this.state("waiting", [this.backAction()]);
      case "denied":
        this.denied = true;
        return this.state("declined", [this.backAction()]);
      case "ready": return this.ready(m);
      case "monitors": return this.setMonitors(m.monitors, m.active);
      case "cursor":
        this.cursor = m;
        this.applyCursor();
        return this.moveOverlay();
      case "clipboard":
        this.machineClip = m.text;
        $("v-clip-remote").value = m.text;
        if (document.hasFocus()) navigator.clipboard?.writeText(m.text).catch(() => {});
        return;
      case "file_ack": {
        const f = this.files.find((x) => x.id === m.id);
        if (f) f.acked = Math.max(f.acked, m.received);
        return;
      }
      case "file_done": return this.fileDone(m.id, m.ok);
      case "notice": return this.notice(NOTICES[m.code] ?? `The machine reported: ${m.code}`);
      case "bye":
        this.bye = true;
        return;
      default: bad();
    }
  }

  ready(m) {
    this.everLive = true;
    this.attempt = 0;
    this.applyScope(m.scope);
    $("v-name").textContent = m.name;
    $("v-os").textContent = m.os;
    this.setMonitors(m.monitors, m.active);
    this.state(null);
    this.opts.onLive?.();
    this.statsTimer = setInterval(() => this.showStats(), 1000);
    if (m.scope.control) this.sink.focus({ preventScroll: true });
    this.pumpFiles();
  }

  closed(code) {
    const phase = this.phase;
    this.closeSocket();
    this.failFiles();
    let s = L.closedState(code, phase, this.opts.mode, this.bye);
    if (this.denied) s = "declined";
    if (s === "wrong_secret") {
      this.opts.onWrongSecret?.();
      return this.state(this.opts.mode === "assist" ? "wrong_code" : "wrong_key", [
        { label: this.opts.mode === "assist" ? "Enter the code again" : "Enter the key again", primary: true, fn: () => this.exit(this.opts.mode === "assist" ? "assist" : "key") },
        this.backAction(),
      ]);
    }
    if (s === "not_allowed") this.app.checkSignedIn();
    // Only a session that worked comes back by itself; handshake failures count against the key.
    if (this.opts.mode === "unattended" && this.everLive && (s === "lost" || (this.attempt > 0 && ["offline", "no_answer", "unreachable"].includes(s)))) {
      return this.retry();
    }
    // An assist code works once, so a session that was live cannot be retried with it.
    const terminal = ["declined", "ended", "replaced", "no_code", "broken"].includes(s) || (this.opts.mode === "assist" && s === "lost");
    this.state(s, terminal ? [this.backAction(true)] : this.retryActions());
  }

  retry() {
    const wait = RECONNECT_S[Math.min(this.attempt, RECONNECT_S.length - 1)];
    this.attempt++;
    const until = Date.now() + wait * 1000;
    const tick = () => {
      const left = Math.ceil((until - Date.now()) / 1000);
      if (left <= 0) return this.connect();
      this.state("lost", [{ label: "Reconnect now", primary: true, fn: () => this.connect() }, { label: "Stop", fn: () => this.exit() }],
        `Reconnecting in ${left} s (attempt ${this.attempt}). The access key is kept only in this page.`);
      this.retryTimer = setTimeout(tick, Math.min(1000, until - Date.now()));
    };
    tick();
  }

  retryActions() {
    return [{ label: "Try again", primary: true, fn: () => this.connect() }, this.backAction()];
  }
  backAction(primary = false) {
    return { label: "Back to machines", primary, fn: () => this.exit() };
  }

  state(name, actions = [], detail) {
    const box = $("v-state");
    box.hidden = !name;
    this.stage.classList.toggle("dimmed", !!name);
    if (!name) return (this.stateKey = null);
    const [title, text] = STATES[name];
    const fill = (s) => s.replace("{name}", this.opts.name);
    // A countdown only changes the detail; rebuilding would move focus every second.
    const key = name + actions.map((a) => a.label).join();
    if (key === this.stateKey && detail !== undefined) {
      $("v-state-detail").textContent = detail;
      return;
    }
    this.stateKey = key;
    box.dataset.state = name;
    box.dataset.kind = BUSY.includes(name) ? "busy" : ["ended", "replaced", "declined"].includes(name) ? "done" : "problem";
    $("v-state-title").textContent = fill(title);
    $("v-state-detail").textContent = detail ?? fill(text);
    $("v-state-actions").replaceChildren(...actions.map((a) => {
      const b = document.createElement("button");
      b.type = "button";
      b.textContent = a.label;
      if (a.primary) b.className = "primary";
      b.onclick = a.fn;
      return b;
    }));
    $("v-state-actions").querySelector("button")?.focus();
  }

  exit(then) {
    const ws = this.ws;
    if (ws && this.phase === "live") {
      this.releaseAll();
      this.send({ t: "bye" });
    }
    this.closeSocket();
    this.resetSession();
    if (document.fullscreenElement) document.exitFullscreen().catch(() => {});
    this.app.viewerClosed(then);
    ws?.addEventListener("close", () => this.app.relayClosed());
  }

  closeSocket() {
    clearTimeout(this.retryTimer);
    clearTimeout(this.handshakeTimer);
    clearInterval(this.statsTimer);
    if (this.ws) {
      this.ws.onclose = this.ws.onmessage = this.ws.onopen = null;
      try { this.ws.close(1000); } catch {}
      this.ws = null;
    }
    this.phase = "closed";
    this.closeDecoder();
  }

  // Sealing and sending happen in one go, so records leave in counter order.
  sendRecord(plain) {
    if (this.phase !== "live" || this.ws?.readyState !== WebSocket.OPEN) return false;
    this.ws.send(this.session.seal(plain));
    return true;
  }
  send(msg) {
    const r = L.jsonRecord(msg);
    return r ? this.guardSend(r) : false;
  }
  guardSend(r) {
    try {
      return this.sendRecord(r);
    } catch (e) {
      this.guard(() => { throw e; });
      return false;
    }
  }

  // Scope: hide what the machine does not allow. null before ready.
  applyScope(scope) {
    this.scope = scope;
    for (const el of document.querySelectorAll("#viewer [data-scope]")) el.hidden = !scope?.[el.dataset.scope];
    this.stage.classList.toggle("view-only", !scope?.control);
    if (!scope?.files) $("v-drop").hidden = true;
    for (const p of document.querySelectorAll("#viewer [popover]")) if (p.matches(":popover-open")) p.hidePopover();
  }

  setMonitors(list, active) {
    this.monitors = list;
    this.active = active;
    const sel = $("v-monitor");
    sel.replaceChildren(...list.map((m) => {
      const o = document.createElement("option");
      o.value = m.id;
      o.textContent = `${m.name}${m.primary ? " (main)" : ""}`;
      o.title = `${m.width}×${m.height}`;
      o.selected = m.id === active;
      return o;
    }));
    $("v-monitor-wrap").hidden = list.length < 2;
    // Look the decoders up early, so the first keyframe need not wait for it.
    if ("VideoDecoder" in window) for (const m of list) decoderConfig(m.width, m.height, false);
  }

  monitorSize() {
    const m = this.monitors.find((x) => x.id === this.active);
    return m ? [m.width, m.height] : [this.canvas.width, this.canvas.height];
  }

  // Video ------------------------------------------------------------------

  video(v) {
    this.stats.bytes += v.data.length;
    this.stats.delay = this.delay.sample(performance.timeOrigin + performance.now(), v.time);
    if (v.codec !== 0) return this.ack(v.frame);
    // Frames the decoder cannot use are acked anyway, or the machine stops sending.
    if (this.needKey && !v.key) return this.ack(v.frame);
    if (v.key && (!this.decoder || v.width !== this.codedW || v.height !== this.codedH)) {
      if (!this.configure(v.width, v.height)) return this.ack(v.frame);
    }
    if (!this.decoder) return this.ack(v.frame);
    this.needKey = false;
    this.inFlight.add(v.frame);
    this.decoder.decode(new EncodedVideoChunk({ type: v.key ? "key" : "delta", timestamp: v.frame, data: v.data }));
  }

  // Returns false while the decoder for this size is being looked up; a keyframe is
  // asked for once it is known.
  configure(width, height) {
    const avoidHw = this.decoderErrors > 1;
    const key = `${L.vp9Codec(width, height)}/${avoidHw}`;
    if (!decoderConfigs.has(key)) {
      this.closeDecoder();
      this.needKey = true;
      if (!this.looking) {
        this.looking = true;
        if (!("VideoDecoder" in window)) return this.unsupported();
        decoderConfig(width, height, avoidHw).then(() => {
          this.looking = false;
          if (this.phase === "live") this.send({ t: "keyframe" });
        });
      }
      return false;
    }
    const config = decoderConfigs.get(key) && { ...decoderConfigs.get(key), codedWidth: width, codedHeight: height };
    if (!config) return this.unsupported();
    if (!this.decoder || this.decoder.state === "closed") {
      const d = new VideoDecoder({ output: (f) => this.frame(f), error: (e) => this.decodeError(d, e) });
      this.decoder = d;
    }
    this.decoder.configure(config);
    this.codedW = width;
    this.codedH = height;
    return true;
  }

  unsupported() {
    this.send({ t: "bye" });
    this.closeSocket();
    this.failFiles();
    this.state("unsupported", [this.backAction(true)]);
    return false;
  }

  frame(f) {
    const id = f.timestamp;
    try {
      if (this.canvas.width !== f.displayWidth || this.canvas.height !== f.displayHeight) {
        this.canvas.width = f.displayWidth;
        this.canvas.height = f.displayHeight;
        this.sizeChanged();
      }
      this.ctx.drawImage(f, 0, 0);
      this.canvas.hidden = false;
    } finally {
      f.close();
    }
    this.stats.frames++;
    if (this.inFlight.delete(id)) this.ack(id);
  }

  ack(frame) {
    this.send({ t: "ack", frame });
  }

  decodeError(d, e) {
    console.warn("decoder error", e);
    if (d !== this.decoder) return;
    this.decoderErrors++;
    this.closeDecoder();
    this.needKey = true;
    this.send({ t: "keyframe" });
  }

  // Frames lost with the decoder are acked, so the machine's count of them stays right.
  closeDecoder() {
    if (this.decoder && this.decoder.state !== "closed") this.decoder.close();
    this.decoder = null;
    for (const id of this.inFlight ?? []) this.ack(id);
    this.inFlight?.clear();
    this.codedW = this.codedH = 0;
  }

  showStats() {
    const s = this.stats;
    $("v-stats").textContent = `${s.frames} fps · ${(s.bytes * 8 / 1e6).toFixed(1)} Mbit/s · +${s.delay} ms`;
    s.frames = s.bytes = 0;
  }

  // Display ----------------------------------------------------------------

  setFit(actual) {
    this.actual = actual;
    this.stage.classList.toggle("actual", actual);
    $("v-fit").textContent = actual ? "Fit to window" : "Actual size";
    this.sizeChanged();
  }

  sizeChanged() {
    const c = this.canvas;
    if (this.actual) {
      c.style.width = `${c.width / devicePixelRatio}px`;
      c.style.height = `${c.height / devicePixelRatio}px`;
    } else {
      c.style.width = c.style.height = "";
    }
    this.cursorUrl = null;
    this.applyCursor();
    this.moveOverlay();
  }

  drawn() {
    return L.drawnRect(this.canvas.getBoundingClientRect(), this.canvas.width || 1, this.canvas.height || 1);
  }

  // Remote pointer: its shape as the CSS cursor, and an overlay when someone else moves it.
  setShape(c) {
    const cv = document.createElement("canvas");
    cv.width = c.width;
    cv.height = c.height;
    if (c.width && c.height) cv.getContext("2d").putImageData(new ImageData(new Uint8ClampedArray(c.rgba), c.width, c.height), 0, 0);
    this.shape = { ...c, canvas: cv };
    this.cursorUrl = null;
    this.applyCursor();
    this.moveOverlay();
  }

  // The shape at the screen's scale, not below half size and at most 128 px.
  scaledShape() {
    if (this.cursorUrl) return this.cursorUrl;
    const s = this.shape;
    if (!s || !s.width || !s.height || !this.canvas.width) return null;
    const scale = this.drawn().width / this.monitorSize()[0];
    const k = Math.min(Math.max(scale, 0.5), 128 / Math.max(s.width, s.height));
    const w = Math.max(1, Math.round(s.width * k)), h = Math.max(1, Math.round(s.height * k));
    const cv = document.createElement("canvas");
    cv.width = w;
    cv.height = h;
    const ctx = cv.getContext("2d");
    ctx.imageSmoothingQuality = "high";
    ctx.drawImage(s.canvas, 0, 0, w, h);
    this.cursorUrl = { url: cv.toDataURL(), x: Math.min(w - 1, Math.round(s.hotX * k)), y: Math.min(h - 1, Math.round(s.hotY * k)) };
    return this.cursorUrl;
  }

  applyCursor() {
    const c = this.scaledShape();
    let css = "default";
    if (!this.scope?.control) css = "default";
    else if (!this.cursor.visible) css = "none";
    else if (c) css = `url("${c.url}") ${c.x} ${c.y}, default`;
    this.canvas.style.cursor = css;
  }

  moveOverlay() {
    const img = this.pointerImg;
    const c = this.scaledShape();
    // ponytail: "someone else moved it" is a guess from 400 ms without local movement.
    const personMoving = this.scope?.control && performance.now() - this.localMoveAt > 400 &&
      (!this.lastMove || Math.abs(this.cursor.x - this.lastMove.x) > 1 || Math.abs(this.cursor.y - this.lastMove.y) > 1);
    const show = this.scope && this.cursor.visible && c && this.canvas.width && (!this.scope.control || personMoving);
    img.hidden = !show;
    if (!show) return;
    if (img.dataset.url !== c.url) {
      img.src = c.url;
      img.dataset.url = c.url;
    }
    const [mw, mh] = this.monitorSize();
    const rect = this.canvas.getBoundingClientRect();
    const p = L.toClient(this.cursor.x, this.cursor.y, rect, this.canvas.width, this.canvas.height, mw, mh);
    const s = this.stage.getBoundingClientRect();
    img.style.transform = `translate(${Math.round(p.x - s.left + this.stage.scrollLeft - c.x)}px, ${Math.round(p.y - s.top + this.stage.scrollTop - c.y)}px)`;
  }

  // Input ------------------------------------------------------------------

  control() {
    return this.phase === "live" && this.scope?.control;
  }

  remotePoint(e) {
    const [mw, mh] = this.monitorSize();
    return L.toRemote(e.clientX, e.clientY, this.canvas.getBoundingClientRect(), this.canvas.width || mw, this.canvas.height || mh, mw, mh);
  }

  pointer(e) {
    if (!this.control() || !this.canvas.width) return;
    this.pendingMove = this.remotePoint(e);
    this.localMoveAt = performance.now();
    if (!this.pointerImg.hidden) this.pointerImg.hidden = true;
    if (e.buttons !== this.buttons) {
      this.flush();
      for (const m of L.buttonChanges(this.buttons, e.buttons)) this.send(m);
      this.buttons = e.buttons;
    } else if (!this.raf) {
      this.raf = requestAnimationFrame(() => {
        this.raf = 0;
        this.flush();
      });
    }
  }

  // The latest position, then any wheel steps. Runs before every button or key.
  flush() {
    const p = this.pendingMove;
    this.pendingMove = null;
    if (p && (p.x !== this.lastMove?.x || p.y !== this.lastMove?.y)) {
      this.send({ t: "mouse", monitor: this.active, x: p.x, y: p.y });
      this.lastMove = p;
    }
    const w = this.wheel.take();
    if (w) this.send({ t: "wheel", ...w });
  }

  sendKeys(list) {
    if (!list.length) return;
    this.flush();
    for (const m of list) this.send(m);
  }

  keyDown(e) {
    if (!this.control()) return;
    // Every other key goes to the machine, so this is the way out for keyboard users.
    if (e.code === "Home" && e.ctrlKey && e.altKey) {
      e.preventDefault();
      return document.querySelector("#viewer .toolbar button:not([hidden])")?.focus();
    }
    // IME and keys without a code arrive as text. Dead keys go by code like any other key,
    // so the machine's own layout composes them.
    if (e.isComposing || e.keyCode === 229 || !e.code || e.code === "Unidentified") return;
    if (this.paste) {
      e.preventDefault();
      return this.paste.queue.push(["down", e.code, e.timeStamp]);
    }
    // Ctrl+V: let the browser fire paste, send that text, then the keystroke.
    if (e.code === "KeyV" && e.ctrlKey && !e.altKey && this.scope.clipboard) {
      this.paste = { queue: [["down", e.code, e.timeStamp]], timer: setTimeout(() => this.pasted(null), 300) };
      return;
    }
    e.preventDefault();
    this.sendKeys(this.keys.down(e.code, e.timeStamp));
    if (this.keys.held !== null) setTimeout(() => this.sendKeys(this.keys.flush()), L.ALTGR_MS);
  }

  keyUp(e) {
    if (!this.control() || !e.code) return;
    e.preventDefault();
    if (this.paste) return this.paste.queue.push(["up", e.code]);
    this.sendKeys(this.keys.up(e.code));
  }

  pasted(text) {
    const p = this.paste;
    if (!p) return;
    clearTimeout(p.timer);
    this.paste = null;
    if (text) this.sendClipboard(text);
    for (const [kind, code, time] of p.queue) this.sendKeys(kind === "down" ? this.keys.down(code, time) : this.keys.up(code));
  }

  sendClipboard(text) {
    text = text.toWellFormed();
    if (text === this.machineClip) return true;
    if (!L.mayClipboard(text)) {
      this.notice("The text is larger than 1 MiB, so it was not sent to the machine's clipboard.");
      return false;
    }
    if (!this.send({ t: "clipboard", text })) return false;
    this.machineClip = text;
    return true;
  }

  sendText(text) {
    if (!this.control() || !text) return;
    this.flush();
    for (const part of L.splitText(text)) this.send({ t: "text", text: part });
  }

  releaseAll() {
    if (this.paste) this.pasted(null);
    if (this.phase !== "live" || !this.scope?.control) return;
    this.keys.clear();
    this.buttons = 0;
    this.send({ t: "release_all" });
  }

  sendCombo(spec) {
    if (!this.control()) return;
    if (spec === "cad") return this.send({ t: "cad" });
    const codes = spec.split(" ");
    this.releaseAll();
    for (const code of codes) this.send({ t: "key", code, down: true });
    for (const code of codes.reverse()) this.send({ t: "key", code, down: false });
  }

  notice(text) {
    $("v-notice-text").textContent = text;
    $("v-notice").hidden = false;
  }

  // Files ------------------------------------------------------------------

  addFiles(list) {
    if (!this.scope?.files) return;
    for (const file of list) {
      const f = { id: this.nextFileId++, file, size: file.size, sent: 0, acked: 0, state: "queued", hash: null };
      f.li = document.createElement("li");
      f.label = document.createElement("span");
      f.label.className = "t-name";
      f.label.textContent = file.name;
      f.bar = document.createElement("progress");
      f.bar.max = Math.max(1, file.size);
      f.bar.value = 0;
      f.bar.setAttribute("aria-label", `Progress of ${file.name}`);
      f.status = document.createElement("span");
      f.status.className = "t-status";
      f.cancel = document.createElement("button");
      f.cancel.type = "button";
      f.cancel.className = "quiet";
      f.cancel.textContent = "Cancel";
      f.cancel.setAttribute("aria-label", `Cancel sending ${file.name}`);
      f.cancel.onclick = () => this.cancelFile(f);
      f.li.append(f.label, f.bar, f.status, f.cancel);
      $("v-transfers-list").append(f.li);
      this.files.push(f);
      if (file.size > L.MAX_FILE_SIZE) this.endFile(f, "failed", "Too large: the limit is 2 GiB.");
      else this.fileStatus(f, "Waiting");
    }
    $("v-transfers").hidden = false;
    this.pumpFiles();
  }

  fileStatus(f, text) {
    f.status.textContent = text;
    f.li.dataset.state = f.state;
  }

  endFile(f, state, text) {
    f.state = state;
    f.hash?.free();
    f.hash = null;
    f.cancel.hidden = true;
    if (state === "done") f.bar.value = f.bar.max;
    this.fileStatus(f, text);
  }

  cancelFile(f) {
    if (f.state === "sending" || f.state === "checking") this.send({ t: "file_cancel", id: f.id });
    if (f.state === "queued" || f.state === "sending" || f.state === "checking") this.endFile(f, "cancelled", "Cancelled");
  }

  fileDone(id, ok) {
    const f = this.files.find((x) => x.id === id);
    if (f && f.state === "checking") this.endFile(f, ok ? "done" : "failed", ok ? "Saved in Downloads\\Farsight" : "The machine could not save it. Try again.");
  }

  failFiles() {
    for (const f of this.files) {
      if (["queued", "sending", "checking"].includes(f.state)) this.endFile(f, "failed", "Not sent: the connection ended.");
    }
  }

  // One file at a time, a chunk at a time, read from disk only as it is sent.
  async pumpFiles() {
    if (this.pumping) return;
    this.pumping = true;
    try {
      while (this.phase === "live") {
        let f = this.files.find((x) => x.state === "sending");
        if (!f) {
          f = this.files.find((x) => x.state === "queued");
          if (!f) break;
          if (!this.send({ t: "file_begin", id: f.id, name: L.fitName(f.file.name), size: f.size })) break;
          f.state = "sending";
          f.hash = new Sha256();
        }
        if (f.sent === f.size) {
          this.send({ t: "file_end", id: f.id, sha256: f.hash.finishHex() });
          f.state = "checking";
          this.fileStatus(f, "Checking");
          continue;
        }
        if (!L.maySendChunk(f.sent, f.acked, this.ws.bufferedAmount)) {
          // ponytail: WebSocket has no bufferedamountlow event, so this polls; one file at a time.
          await new Promise((r) => setTimeout(r, 15));
          continue;
        }
        const end = Math.min(f.size, f.sent + L.FILE_CHUNK);
        let data;
        try {
          data = new Uint8Array(await f.file.slice(f.sent, end).arrayBuffer());
        } catch {
          if (f.state === "sending") {
            this.send({ t: "file_cancel", id: f.id });
            this.endFile(f, "failed", "Could not read the file on this computer.");
          }
          continue;
        }
        if (f.state !== "sending" || this.phase !== "live" || data.length !== end - f.sent) continue;
        f.hash.update(data);
        if (!this.guardSend(L.fileRecord(f.id, data))) break;
        f.sent = end;
        f.bar.value = end;
        this.fileStatus(f, `${L.bytes(end)} of ${L.bytes(f.size)}`);
      }
    } finally {
      this.pumping = false;
    }
  }

  // Wiring -----------------------------------------------------------------

  listen() {
    const c = this.canvas;
    c.addEventListener("pointerdown", (e) => {
      if (!this.control()) return;
      e.preventDefault();
      this.sink.focus({ preventScroll: true });
      c.setPointerCapture(e.pointerId);
      this.pointer(e);
    });
    c.addEventListener("pointermove", (e) => this.pointer(e));
    c.addEventListener("pointerup", (e) => {
      if (this.control()) e.preventDefault();
      this.pointer(e);
    });
    c.addEventListener("pointercancel", () => this.releaseAll());
    // Back and forward buttons would leave the page; the middle button would autoscroll.
    for (const t of ["mousedown", "mouseup", "auxclick", "contextmenu"]) c.addEventListener(t, (e) => this.scope && e.preventDefault());
    c.addEventListener("wheel", (e) => {
      if (!this.control()) return;
      e.preventDefault();
      this.wheel.add(e.deltaX, e.deltaY, e.deltaMode);
      this.pointer(e);
    }, { passive: false });

    const k = this.sink;
    k.addEventListener("keydown", (e) => this.keyDown(e));
    k.addEventListener("keyup", (e) => this.keyUp(e));
    k.addEventListener("paste", (e) => {
      e.preventDefault();
      this.pasted(e.clipboardData?.getData("text/plain") ?? null);
    });
    k.addEventListener("compositionend", (e) => {
      this.sendText(e.data);
      k.value = "";
    });
    k.addEventListener("input", (e) => {
      if (e.isComposing) return;
      this.sendText(k.value);
      k.value = "";
    });
    k.addEventListener("blur", () => this.releaseAll());
    window.addEventListener("blur", () => this.releaseAll());
    document.addEventListener("visibilitychange", () => document.hidden && this.releaseAll());
    window.addEventListener("pagehide", () => {
      if (this.phase === "live") {
        this.releaseAll();
        this.send({ t: "bye" });
      }
    });

    new ResizeObserver(() => {
      this.cursorUrl = null;
      this.applyCursor();
      this.moveOverlay();
    }).observe(this.stage);
    this.stage.addEventListener("scroll", () => this.moveOverlay());

    $("v-disconnect").onclick = () => this.exit();
    $("v-fit").onclick = () => this.setFit(!this.actual);
    $("v-full").onclick = () => {
      if (document.fullscreenElement) document.exitFullscreen();
      else $("viewer").requestFullscreen({ navigationUI: "hide" }).catch(() => this.notice("This browser did not allow full screen."));
    };
    document.addEventListener("fullscreenchange", () => {
      const on = !!document.fullscreenElement;
      $("v-full").textContent = on ? "Exit full screen" : "Full screen";
      // Keyboard Lock lets Windows key, Alt+Tab and Esc reach the machine (Chromium only).
      if (on) navigator.keyboard?.lock?.().catch(() => {});
      else navigator.keyboard?.unlock?.();
      if (on && this.control()) this.sink.focus({ preventScroll: true });
    });
    $("v-monitor").onchange = (e) => {
      this.send({ t: "monitor", id: Number(e.target.value) });
    };
    for (const b of document.querySelectorAll("#v-keys-menu [data-keys]")) {
      b.onclick = () => {
        this.sendCombo(b.dataset.keys);
        $("v-keys-menu").hidePopover();
        if (this.control()) this.sink.focus({ preventScroll: true });
      };
    }
    $("v-clip-send").onclick = () => {
      if (this.sendClipboard($("v-clip-local").value)) $("v-clip-status").textContent = "Sent. Paste on the machine with Ctrl+V.";
    };
    $("v-clip-copy").onclick = () => {
      navigator.clipboard.writeText($("v-clip-remote").value).then(
        () => ($("v-clip-status").textContent = "Copied to this computer's clipboard."),
        () => ($("v-clip-status").textContent = "This browser did not allow copying. Select the text and press Ctrl+C."),
      );
    };
    // Popovers open under their button, kept inside the window.
    for (const p of document.querySelectorAll("#viewer [popover]")) {
      p.addEventListener("beforetoggle", (e) => {
        if (e.newState !== "open") return;
        const b = document.querySelector(`[popovertarget="${p.id}"]`).getBoundingClientRect();
        p.style.top = `${b.bottom + 4}px`;
        p.style.left = `${b.left}px`;
        requestAnimationFrame(() => (p.style.left = `${Math.max(8, Math.min(b.left, innerWidth - p.offsetWidth - 8))}px`));
      });
    }
    $("v-notice-close").onclick = () => ($("v-notice").hidden = true);
    $("v-files").onclick = () => $("v-file-input").click();
    $("v-file-input").onchange = (e) => {
      this.addFiles([...e.target.files]);
      e.target.value = "";
    };
    $("v-transfers-clear").onclick = () => {
      this.files = this.files.filter((f) => {
        const keep = ["queued", "sending", "checking"].includes(f.state);
        if (!keep) f.li.remove();
        return keep;
      });
      if (!this.files.length) $("v-transfers").hidden = true;
    };
    // A file dropped anywhere on the viewer must not open in the browser and end the session.
    const viewer = $("viewer"), drop = $("v-drop");
    viewer.addEventListener("dragover", (e) => {
      if (!e.dataTransfer.types.includes("Files")) return;
      e.preventDefault();
      const ok = this.phase === "live" && !!this.scope?.files;
      e.dataTransfer.dropEffect = ok ? "copy" : "none";
      drop.hidden = !ok;
    });
    viewer.addEventListener("dragleave", (e) => {
      if (!viewer.contains(e.relatedTarget)) drop.hidden = true;
    });
    viewer.addEventListener("drop", (e) => {
      if (!e.dataTransfer.types.includes("Files")) return;
      e.preventDefault();
      drop.hidden = true;
      if (this.phase === "live" && this.scope?.files) this.addFiles([...e.dataTransfer.files]);
    });
  }
}

function bad() {
  throw new Error("malformed message");
}
