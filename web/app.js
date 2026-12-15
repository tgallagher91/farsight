// The operator console: sign-in, machines, enrolment, assist codes and activity.
import init, { splitAssistCode, normalizeAccessKey } from "./pkg/farsight_proto.js";
import { Viewer } from "./viewer.js";
import { toDate, ago } from "./logic.js";

const $ = (id) => document.getElementById(id);
const KEY_PREFIX = "farsight.key.";
const savedKey = (id) => localStorage.getItem(KEY_PREFIX + id);

let machines = [];
let refreshTimer = 0;
let viewer;
let removing = null;

class HttpError extends Error {
  constructor(status) {
    super(`HTTP ${status}`);
    this.status = status;
  }
}

async function api(path, { method = "GET", body } = {}) {
  const res = await fetch(path, {
    method,
    credentials: "same-origin",
    headers: body ? { "content-type": "application/json" } : {},
    body: body && JSON.stringify(body),
  });
  if (res.status === 401 && path !== "/api/login") {
    showSignin();
    throw new HttpError(401);
  }
  if (!res.ok) throw new HttpError(res.status);
  return res.status === 204 ? null : res.json().catch(() => null);
}

const app = {
  show(view) {
    for (const v of ["signin", "console", "viewer"]) $(v).hidden = v !== view;
    $("boot").hidden = true;
    clearInterval(refreshTimer);
    // ponytail: polls every 10 s; push from the server if the list must be live.
    if (view === "console") refreshTimer = setInterval(refresh, 10000);
  },
  viewerClosed(then) {
    showConsole();
    if (then === "key" && viewer.opts) askKey(machines.find((m) => m.id === viewer.opts.target) ?? { id: viewer.opts.target, name: viewer.opts.name });
    if (then === "assist") $("assist-dialog").showModal();
  },
  async checkSignedIn() {
    try {
      await api("/api/me");
    } catch {}
  },
};

// Sign-in -----------------------------------------------------------------

function showSignin() {
  if (viewer?.ws) return;
  app.show("signin");
  $("password").value = "";
  $("password").focus();
}

$("signin-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const err = $("signin-error");
  const password = $("password").value;
  if (!password) {
    err.textContent = "Enter the password.";
    return;
  }
  err.textContent = "";
  try {
    await api("/api/login", { method: "POST", body: { password } });
    await showConsole();
  } catch (x) {
    err.textContent =
      x.status === 401 ? "That password is not right. Check it and try again." :
      x.status === 429 ? "Too many attempts. Wait a minute, then try again." :
      x.status ? `The server could not sign you in (${x.message}). Try again.` :
      "Could not reach the server. Check your network connection and try again.";
    $("password").select();
  }
});

$("signout").onclick = async () => {
  try {
    await api("/api/logout", { method: "POST" });
  } catch {}
  showSignin();
};

// Console -----------------------------------------------------------------

async function showConsole() {
  let me;
  try {
    me = await api("/api/me");
  } catch (x) {
    if (x.status !== 401) {
      $("boot").hidden = false;
      $("boot").textContent = "Could not reach the Farsight server. Check your network connection and reload the page.";
    }
    return;
  }
  $("operator").textContent = me?.operator ? `Signed in as ${me.operator}` : "";
  app.show("console");
  await refresh();
}

async function refresh() {
  await Promise.all([loadMachines(), loadActivity()]);
}

async function loadMachines() {
  try {
    machines = (await api("/api/machines")) ?? [];
    $("machines-status").dataset.error = "";
    renderMachines();
  } catch (x) {
    if (x.status !== 401) {
      $("machines-status").textContent = "Could not load the machine list. It will be tried again in a few seconds.";
      $("machines-status").dataset.error = "1";
    }
  }
}

function renderMachines() {
  const q = $("filter").value.trim().toLowerCase();
  const list = machines
    .filter((m) => !q || [m.name, m.os, m.version, m.id].some((v) => String(v ?? "").toLowerCase().includes(q)))
    .sort((a, b) => (b.online - a.online) || String(a.name).localeCompare(String(b.name)));
  const status = $("machines-status");
  status.textContent =
    !machines.length ? "No machines yet. Choose Add machine to enrol the first one." :
    !list.length ? `No machines match “${$("filter").value.trim()}”.` :
    `${machines.filter((m) => m.online).length} of ${machines.length} online`;
  // Keep focus on the same button across refreshes.
  const focused = document.activeElement?.closest?.("#machines li") ? [document.activeElement.closest("li").dataset.id, document.activeElement.dataset.act] : null;
  $("machines").replaceChildren(...list.map(machineRow));
  if (focused) document.querySelector(`#machines li[data-id="${CSS.escape(focused[0])}"] [data-act="${focused[1]}"]`)?.focus();
}

function el(tag, cls, text) {
  const e = document.createElement(tag);
  if (cls) e.className = cls;
  if (text !== undefined) e.textContent = text;
  return e;
}

function button(text, act, label, cls) {
  const b = el("button", cls, text);
  b.type = "button";
  b.dataset.act = act;
  if (label) b.setAttribute("aria-label", label);
  return b;
}

function machineRow(m) {
  const li = el("li", m.online ? "online" : "offline");
  li.dataset.id = m.id;
  const state = el("span", "conn", m.online ? "Online" : "Offline");
  const name = el("span", "name", m.name || "Unnamed machine");
  const sys = el("span", "sys", [m.os, m.version && `agent ${m.version}`].filter(Boolean).join(" · "));
  const seenDate = toDate(m.last_seen);
  const seen = el("span", "seen", m.online ? "Connected now" : `Seen ${ago(seenDate)}`);
  if (seenDate) seen.title = seenDate.toLocaleString();
  const actions = el("span", "row-actions");
  if (savedKey(m.id)) {
    const forget = button("Forget key", "forget", `Forget the saved key for ${m.name}`, "quiet");
    forget.title = "The access key for this machine is saved on this browser";
    forget.onclick = () => {
      localStorage.removeItem(KEY_PREFIX + m.id);
      renderMachines();
      $("machines-status").textContent = `Forgot the saved key for ${m.name}.`;
      $("filter").focus();
    };
    actions.append(forget);
  }
  const connect = button("Connect", "connect", `Connect to ${m.name}`);
  connect.disabled = !m.online;
  connect.onclick = () => connectTo(m);
  const remove = button("Remove", "remove", `Remove ${m.name}`, "quiet");
  remove.onclick = () => askRemove(m);
  actions.append(connect, remove);
  li.append(state, name, sys, seen, actions);
  return li;
}

$("filter").addEventListener("input", renderMachines);

async function loadActivity() {
  try {
    const entries = (await api("/api/audit?limit=20")) ?? [];
    $("activity-status").textContent = entries.length ? "" : "Nothing yet.";
    $("activity").replaceChildren(...entries.map((a) => {
      const li = el("li");
      const d = toDate(a.time);
      const t = el("time", "when", d ? fmtTime(d) : "");
      if (d) {
        t.dateTime = d.toISOString();
        t.title = d.toLocaleString();
      }
      li.append(t, el("span", "event", String(a.event ?? "").replaceAll("_", " ")), el("span", "details", details(a.details)));
      return li;
    }));
  } catch (x) {
    if (x.status !== 401) $("activity-status").textContent = "Could not load recent activity.";
  }
}

function fmtTime(d) {
  const sameDay = d.toDateString() === new Date().toDateString();
  return sameDay ? d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" }) : d.toLocaleString([], { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit" });
}

function details(v) {
  if (v === null || v === undefined) return "";
  if (typeof v !== "object") return String(v);
  return Object.entries(v).map(([k, x]) => `${k.replaceAll("_", " ")}: ${typeof x === "object" ? JSON.stringify(x) : x}`).join(", ");
}

// Dialogs ------------------------------------------------------------------

for (const b of document.querySelectorAll("dialog [data-close]")) b.onclick = () => b.closest("dialog").close();

function connectTo(m) {
  const key = savedKey(m.id);
  if (key) return openViewer(m, key, false, true);
  askKey(m);
}

let keyMachine = null;
function askKey(m) {
  keyMachine = m;
  $("key-name").textContent = m.name;
  $("key-user").value = m.id;
  $("key-input").value = "";
  $("key-remember").checked = false;
  $("key-error").textContent = "";
  $("key-dialog").showModal();
  $("key-input").focus();
}

$("key-form").addEventListener("submit", (e) => {
  e.preventDefault();
  const key = normalizeAccessKey($("key-input").value);
  if (!key) {
    $("key-error").textContent = "That is not an access key. A key has at least 20 letters and digits; spaces and dashes do not matter.";
    $("key-input").focus();
    return;
  }
  $("key-dialog").close();
  openViewer(keyMachine, key, $("key-remember").checked, false);
});

function openViewer(m, key, remember, saved) {
  viewer.open({
    mode: "unattended",
    target: m.id,
    secret: key,
    name: m.name,
    onLive: () => remember && localStorage.setItem(KEY_PREFIX + m.id, key),
    onWrongSecret: () => {
      if (saved) localStorage.removeItem(KEY_PREFIX + m.id);
    },
  });
}

$("assist-open").onclick = () => {
  $("assist-input").value = "";
  $("assist-error").textContent = "";
  $("assist-dialog").showModal();
};

$("assist-form").addEventListener("submit", (e) => {
  e.preventDefault();
  const parts = splitAssistCode($("assist-input").value);
  if (!parts) {
    $("assist-error").textContent = "An assist code has exactly 10 digits. Check it with the person at the machine.";
    $("assist-input").focus();
    return;
  }
  $("assist-dialog").close();
  viewer.open({ mode: "assist", target: parts[0], secret: parts[1], name: `the machine with code ${parts[0]}` });
});

$("enroll-open").onclick = async () => {
  const btn = $("enroll-open");
  btn.disabled = true;
  try {
    const t = await api("/api/enroll-tokens", { method: "POST" });
    $("enroll-command").textContent = t.command;
    $("enroll-copied").textContent = "";
    const exp = toDate(t.expires_at);
    $("enroll-expiry").textContent = exp
      ? `The command works once, until ${exp.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })}. After that, choose Add machine again for a new one.`
      : "The command works once.";
    const dl = $("enroll-download");
    dl.textContent = "Checking for a download…";
    $("enroll-dialog").showModal();
    $("enroll-copy").focus();
    const head = await fetch("/download/farsight.exe", { method: "HEAD" }).catch(() => null);
    if (head?.ok) {
      const a = el("a", "", "Download farsight.exe");
      a.href = "/download/farsight.exe";
      a.download = "farsight.exe";
      dl.replaceChildren(a, " and copy it to the machine.");
    } else {
      dl.textContent = "This server does not offer farsight.exe for download. Copy farsight.exe to the machine yourself.";
    }
  } catch (x) {
    if (x.status !== 401) {
      $("machines-status").textContent = "Could not create an enrolment command. Try again.";
    }
  } finally {
    btn.disabled = false;
  }
};

$("enroll-copy").onclick = async () => {
  const code = $("enroll-command");
  try {
    await navigator.clipboard.writeText(code.textContent);
    $("enroll-copied").textContent = "Copied.";
  } catch {
    getSelection().selectAllChildren(code);
    $("enroll-copied").textContent = "Selected. Press Ctrl+C to copy.";
  }
};

$("enroll-dialog").addEventListener("close", () => loadMachines());

function askRemove(m) {
  removing = m;
  $("remove-name").textContent = m.name;
  $("remove-error").textContent = "";
  $("remove-dialog").showModal();
  $("remove-dialog").querySelector("[data-close]").focus();
}

$("remove-dialog").querySelector("form").addEventListener("submit", async (e) => {
  e.preventDefault();
  try {
    await api(`/api/machines/${encodeURIComponent(removing.id)}`, { method: "DELETE" });
    localStorage.removeItem(KEY_PREFIX + removing.id);
    $("remove-dialog").close();
    await refresh();
    $("machines-status").textContent = `Removed ${removing.name}.`;
    $("filter").focus();
  } catch (x) {
    if (x.status !== 401) $("remove-error").textContent = `The server did not remove it (${x.message}). Try again.`;
  }
});

// Start -------------------------------------------------------------------

try {
  await init();
  viewer = new Viewer(app);
  await showConsole();
} catch (e) {
  console.error(e);
  $("boot").textContent = "Farsight could not start in this browser. It needs a current browser with WebAssembly. Reload to try again.";
}
