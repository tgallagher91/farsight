// Pure logic for the viewer and console: no DOM, so plain Node can test it.

export const MAX_MESSAGE = 4 * 1024 * 1024;
export const TAG = 16;
export const MAX_FIELD = 1024;
export const MAX_CLIPBOARD = 1024 * 1024;
export const FILE_CHUNK = 64 * 1024;
export const MAX_FILE_SIZE = 2 * 1024 * 1024 * 1024;
// file_ack comes at least every 1 MiB, so the window must be larger than that.
export const FILE_WINDOW = 2 * 1024 * 1024;
// One chunk, so mouse and keyboard records never queue behind much file data.
export const FILE_BUFFERED = FILE_CHUNK;
// Either side gives up when the handshake has not finished by then.
export const HANDSHAKE_MS = 30000;

export const CLOSE = { ENDED: 4000, OFFLINE: 4001, NO_ANSWER: 4002, NOT_ALLOWED: 4003, REPLACED: 4004 };

const enc = new TextEncoder();
const dec = new TextDecoder("utf-8", { fatal: true });

export const utf8Len = (s) => enc.encode(s).length;

// A JSON record, or null if it would not fit in one sealed message.
export function jsonRecord(msg) {
  const body = enc.encode(JSON.stringify(msg));
  if (body.length + 1 + TAG > MAX_MESSAGE) return null;
  const r = new Uint8Array(body.length + 1);
  r.set(body, 1);
  return r;
}

export function parseJson(record) {
  return JSON.parse(dec.decode(record.subarray(1)));
}

export function fileRecord(id, data) {
  const r = new Uint8Array(5 + data.length);
  r[0] = 2;
  new DataView(r.buffer).setUint32(1, id, true);
  r.set(data, 5);
  return r;
}

// Kind 1: codec u8, flags u8, reserved u8, frame u32, width u16, height u16, time u32, data.
export function parseVideo(r) {
  if (r.length < 16) return null;
  const v = new DataView(r.buffer, r.byteOffset, r.byteLength);
  return {
    codec: r[1],
    key: (r[2] & 1) === 1,
    frame: v.getUint32(4, true),
    width: v.getUint16(8, true),
    height: v.getUint16(10, true),
    time: v.getUint32(12, true),
    data: r.subarray(16),
  };
}

// Kind 3: hot x, hot y, width, height as u16, then RGBA.
export function parseCursor(r) {
  if (r.length < 9) return null;
  const v = new DataView(r.buffer, r.byteOffset, r.byteLength);
  const c = { hotX: v.getUint16(1, true), hotY: v.getUint16(3, true), width: v.getUint16(5, true), height: v.getUint16(7, true) };
  c.rgba = r.subarray(9);
  return c.rgba.length === c.width * c.height * 4 ? c : null;
}

// VP9 profile 0, 8 bit, at the lowest level that fits the size at 60 frames per second.
// Levels from https://www.webmproject.org/vp9/levels/: [name, sample rate, picture size, dimension].
const LEVELS = [
  ["10", 829440, 36864, 512], ["11", 2764800, 73728, 768], ["20", 4608000, 122880, 960],
  ["21", 9216000, 245760, 1344], ["30", 20736000, 552960, 2048], ["31", 36864000, 983040, 2752],
  ["40", 83558400, 2228224, 4160], ["41", 160432128, 2228224, 4160], ["50", 311951360, 8912896, 8384],
  ["51", 588251136, 8912896, 8384], ["52", 1176502272, 8912896, 8384], ["60", 1176502272, 35651584, 16832],
  ["61", 2353004544, 35651584, 16832], ["62", 4706009088, 35651584, 16832],
];
export function vp9Codec(width, height) {
  const size = width * height;
  const level = LEVELS.find(([, rate, pic, dim]) => size <= pic && size * 60 <= rate && Math.max(width, height) <= dim);
  return `vp09.00.${level ? level[0] : "62"}.08`;
}

// Where an image of srcW x srcH drawn "contain" in rect is, in client pixels.
export function drawnRect(rect, srcW, srcH) {
  const scale = Math.min(rect.width / srcW, rect.height / srcH);
  const width = srcW * scale, height = srcH * scale;
  return { left: rect.left + (rect.width - width) / 2, top: rect.top + (rect.height - height) / 2, width, height };
}

// A client point to whole remote pixels of a dstW x dstH monitor, clamped to it. The
// image may have another size than the monitor; only the drawn rectangle matters.
export function toRemote(clientX, clientY, rect, srcW, srcH, dstW, dstH) {
  const d = drawnRect(rect, srcW, srcH);
  const clamp = (v, max) => Math.min(max - 1, Math.max(0, Math.floor(v)));
  return {
    x: clamp(((clientX - d.left) / d.width) * dstW, dstW),
    y: clamp(((clientY - d.top) / d.height) * dstH, dstH),
  };
}

// The centre of remote pixel (x, y) in client pixels.
export function toClient(x, y, rect, srcW, srcH, dstW, dstH) {
  const d = drawnRect(rect, srcW, srcH);
  return { x: d.left + ((x + 0.5) / dstW) * d.width, y: d.top + ((y + 0.5) / dstH) * d.height };
}

// Wheel deltas to 120ths of a notch. One notch is 100 pixels in Chromium on Windows and
// 3 lines in Firefox; a page counts as one notch, as Windows does in page-scroll mode.
const PER_MODE = [120 / 100, 120 / 3, 120];
export class Wheel {
  x = 0;
  y = 0;
  add(deltaX, deltaY, deltaMode) {
    const k = PER_MODE[deltaMode] ?? PER_MODE[0];
    this.x += deltaX * k;
    this.y += deltaY * k;
  }
  // Whole steps to send, keeping the remainder for next time; null if none.
  take() {
    const dx = Math.trunc(this.x), dy = Math.trunc(this.y);
    if (!dx && !dy) return null;
    this.x -= dx;
    this.y -= dy;
    return { dx, dy };
  }
}

// MouseEvent.buttons bits in MouseEvent.button order: main, middle, secondary, back, forward.
const BUTTON_BITS = [1, 4, 2, 8, 16];
export function buttonChanges(before, after) {
  const out = [];
  BUTTON_BITS.forEach((bit, button) => {
    if ((before & bit) !== (after & bit)) out.push({ t: "button", button, down: (after & bit) !== 0 });
  });
  return out;
}

// Keys by KeyboardEvent.code. Only codes sent down are sent up. On Windows, AltGr arrives
// as a phantom ControlLeft and then AltRight at the same moment; the remote Windows makes
// its own phantom, so ours is dropped. ControlLeft waits until the next key or flush().
// ponytail: a fixed window; a slow machine could split the pair and leak a ControlLeft.
export const ALTGR_MS = 50;
export class Keys {
  pressed = new Set();
  held = null;
  constructor(windows) {
    this.windows = windows;
  }
  down(code, time) {
    const out = [];
    if (this.held !== null) {
      const phantom = code === "AltRight" && time - this.held < ALTGR_MS;
      if (!phantom) out.push(...this.flush());
      this.held = null;
    }
    if (this.windows && code === "ControlLeft" && !this.pressed.has(code)) {
      this.held = time;
      return out;
    }
    this.pressed.add(code);
    out.push({ t: "key", code, down: true });
    return out;
  }
  up(code) {
    const out = this.flush();
    if (this.pressed.delete(code)) out.push({ t: "key", code, down: false });
    return out;
  }
  flush() {
    if (this.held === null) return [];
    this.held = null;
    this.pressed.add("ControlLeft");
    return [{ t: "key", code: "ControlLeft", down: true }];
  }
  clear() {
    this.held = null;
    this.pressed.clear();
  }
}

// Text in pieces of at most max UTF-8 bytes, split between code points.
export function splitText(text, max = MAX_FIELD) {
  const out = [];
  let cur = "", len = 0;
  for (const ch of text.toWellFormed()) {
    const n = utf8Len(ch);
    if (len + n > max) {
      out.push(cur);
      cur = "";
      len = 0;
    }
    cur += ch;
    len += n;
  }
  if (cur) out.push(cur);
  return out;
}

// A file name that fits a field, keeping its extension when it can.
export function fitName(name, max = MAX_FIELD) {
  name = name.toWellFormed();
  if (utf8Len(name) <= max) return name;
  const dot = name.lastIndexOf(".");
  const ext = dot > 0 && utf8Len(name.slice(dot)) <= 32 ? name.slice(dot) : "";
  return (splitText(name.slice(0, name.length - ext.length), max - utf8Len(ext))[0] ?? "") + ext;
}

export const mayClipboard = (text) => utf8Len(text) <= MAX_CLIPBOARD && jsonRecord({ t: "clipboard", text }) !== null;

// Whether another file chunk may go now.
export const maySendChunk = (sent, acked, buffered) => sent - acked < FILE_WINDOW && buffered < FILE_BUFFERED;

// Delay of frames above the lowest seen. Capture times are on the machine's clock in
// u32 milliseconds, so only differences between offsets mean anything.
export class DelayMeter {
  first = null;
  best = Infinity;
  sample(localMs, captureMs) {
    const offset = (Math.floor(localMs) - captureMs) >>> 0;
    if (this.first === null) this.first = offset;
    const rel = (offset - this.first) | 0;
    this.best = Math.min(this.best, rel);
    return rel - this.best;
  }
}

// What the viewer shows after the socket closes. phase: "socket" (relay not yet answering),
// "handshake" (sent message 1), "confirm" (sent confirm_a), "rejected" (confirm_b did not
// verify), "live" (handshake done). bye: the agent said goodbye. The server turns a
// dropped agent into 4000 as well, so only a goodbye tells an ended session from a lost one.
export function closedState(code, phase, mode, bye = false) {
  // Only the agent's refusal of confirm_a, or a confirm_b that fails, means a wrong secret.
  if (phase === "rejected" || (phase === "confirm" && code === CLOSE.NOT_ALLOWED)) return "wrong_secret";
  if (code === CLOSE.OFFLINE) return mode === "assist" ? "no_code" : "offline";
  if (code === CLOSE.NO_ANSWER) return "no_answer";
  if (code === CLOSE.REPLACED) return "replaced";
  if (phase === "confirm") return "lost";
  if (phase === "live") return bye ? "ended" : "lost";
  // The relay opened but the agent closed it without answering, as it does while paused.
  if (code === CLOSE.NOT_ALLOWED || (phase === "handshake" && code === CLOSE.ENDED)) return "not_allowed";
  return "unreachable";
}

// One audit log entry in plain words: [what happened, details]. Entries are flat objects
// with time, event and fields such as operator, machine, name, addr, code, by and seconds.
// names maps machine ids to names, for entries that carry none. The result is plain text.
const EVENTS = {
  login_ok: "Signed in",
  login_failed: "Wrong password",
  token_created: "Enrolment command",
  enroll: "Machine enrolled",
  machine_removed: "Machine removed",
  viewer_connected: "Viewer connected",
  viewer_disconnected: "Viewer disconnected",
};
export function activity(a, names = new Map()) {
  const text = (v) => (v === undefined || v === null || v === "" ? "" : String(v));
  const who = text(a.operator) || "The operator";
  const from = a.addr ? ` from ${text(a.addr)}` : "";
  const machine =
    a.machine === "assist" ? `${text(a.name) || "a machine"} (assist)` :
    text(a.name) || text(names.get(a.machine)) || (a.machine ? `machine ${text(a.machine)}` : "a machine");
  const label = EVENTS[a.event] ?? text(a.event).replaceAll("_", " ");
  switch (a.event) {
    case "login_ok": return [label, `${who} signed in${from}.`];
    case "login_failed": return [label, `Someone tried a wrong password${from}.`];
    case "token_created": return [label, `${who} created an enrolment command${from}.`];
    case "enroll": return [label, `${machine} enrolled${from}.`];
    case "machine_removed": return [label, `${who} removed ${machine}${from}.`];
    case "viewer_connected": return [label, `${who} connected to ${machine}${from}.`];
    case "viewer_disconnected":
      return [label, `${who} was connected to ${machine}${from} for ${duration(a.seconds)}. ${endReason(a.code, a.by)}`];
  }
  const rest = Object.entries(a).filter(([k]) => k !== "time" && k !== "event");
  return [label, rest.map(([k, v]) => `${k.replaceAll("_", " ")}: ${typeof v === "object" ? JSON.stringify(v) : v}`).join(", ")];
}

// Why a relay closed, from the close code and the side that closed it.
export function endReason(code, by) {
  if (code === CLOSE.REPLACED) return "Another viewer took over.";
  if (by === "viewer") return "The viewer closed it or lost its connection.";
  if (by === "machine") {
    return code === CLOSE.NOT_ALLOWED
      ? "The machine refused: a wrong key or code, a pause after wrong keys, or the person declined."
      : "The machine closed it or lost its connection.";
  }
  if (by === "server") return code === CLOSE.NOT_ALLOWED ? "The machine was removed." : "The server stopped.";
  return code ? `Close code ${code}.` : "";
}

export function duration(seconds) {
  const s = Math.max(0, Math.round(Number(seconds) || 0));
  if (s < 60) return `${s} s`;
  if (s < 3600) return `${Math.floor(s / 60)} min`;
  return `${Math.floor(s / 3600)} h ${Math.floor((s % 3600) / 60)} min`;
}

// Times from the API: seconds or milliseconds since 1970, or an ISO string.
export function toDate(v) {
  if (v === null || v === undefined || v === "") return null;
  const d = typeof v === "number" ? new Date(v < 1e12 ? v * 1000 : v) : new Date(v);
  return isNaN(d) ? null : d;
}

export function ago(date, now = Date.now()) {
  if (!date) return "never";
  const s = Math.round((now - date.getTime()) / 1000);
  if (s < 45) return "just now";
  const m = Math.round(s / 60);
  if (m < 60) return `${m} min ago`;
  const h = Math.round(m / 60);
  if (h < 36) return `${h} h ago`;
  return `${Math.round(h / 24)} days ago`;
}

export function bytes(n) {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(0)} KiB`;
  if (n < 1024 ** 3) return `${(n / 1024 ** 2).toFixed(1)} MiB`;
  return `${(n / 1024 ** 3).toFixed(2)} GiB`;
}
