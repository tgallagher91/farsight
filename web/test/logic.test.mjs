// node --test web/test/logic.test.mjs
import test from "node:test";
import assert from "node:assert/strict";
import * as L from "../logic.js";

test("pointer maps to whole remote pixels, exact at the edges", () => {
  // 1000x600 element showing a 1920x1080 image: drawn 1000x562.5, 18.75 px bars above and below.
  const rect = { left: 10, top: 20, width: 1000, height: 600 };
  const map = (x, y) => L.toRemote(x, y, rect, 1920, 1080, 1920, 1080);
  assert.deepEqual(map(10, 20 + 18.75), { x: 0, y: 0 });
  assert.deepEqual(map(1010, 20 + 18.75 + 562.5), { x: 1919, y: 1079 });
  assert.deepEqual(map(1009.99, 601.2), { x: 1919, y: 1079 });
  assert.deepEqual(map(-50, 5), { x: 0, y: 0 }, "outside clamps");
  assert.deepEqual(map(510, 320), { x: 960, y: 540 });
  // A half-size image of a 2560x1440 monitor still maps to monitor pixels.
  assert.deepEqual(L.toRemote(1010, 620, rect, 1280, 720, 2560, 1440), { x: 2559, y: 1439 });
  const c = L.toClient(960, 540, rect, 1920, 1080, 1920, 1080);
  assert.deepEqual(map(c.x, c.y), { x: 960, y: 540 });
  for (const v of Object.values(map(333.3, 444.4))) assert.ok(Number.isInteger(v));
});

test("wheel in 120ths for every deltaMode, keeping remainders", () => {
  const w = new L.Wheel();
  w.add(0, 100, 0);
  assert.deepEqual(w.take(), { dx: 0, dy: 120 });
  w.add(0, 3, 1);
  assert.deepEqual(w.take(), { dx: 0, dy: 120 });
  w.add(-1, 0, 2);
  assert.deepEqual(w.take(), { dx: -120, dy: 0 });
  w.add(0, 0.4, 0);
  assert.equal(w.take(), null);
  w.add(0, 0.6, 0);
  assert.deepEqual(w.take(), { dx: 0, dy: 1 });
  w.add(0, -0.5, 0);
  assert.equal(w.take(), null);
});

test("button bits map to button numbers", () => {
  assert.deepEqual(L.buttonChanges(0, 1), [{ t: "button", button: 0, down: true }]);
  assert.deepEqual(L.buttonChanges(1, 3), [{ t: "button", button: 2, down: true }]);
  assert.deepEqual(L.buttonChanges(4, 24), [
    { t: "button", button: 1, down: false },
    { t: "button", button: 3, down: true },
    { t: "button", button: 4, down: true },
  ]);
});

test("keys: AltGr phantom dropped on Windows, repeats passed, ups only after downs", () => {
  const k = new L.Keys(true);
  assert.deepEqual(k.down("ControlLeft", 0), []);
  assert.deepEqual(k.down("AltRight", 0), [{ t: "key", code: "AltRight", down: true }]);
  assert.deepEqual(k.up("ControlLeft"), []);
  assert.deepEqual(k.up("AltRight"), [{ t: "key", code: "AltRight", down: false }]);

  assert.deepEqual(k.down("ControlLeft", 100), []);
  assert.deepEqual(k.down("KeyC", 300), [
    { t: "key", code: "ControlLeft", down: true },
    { t: "key", code: "KeyC", down: true },
  ]);
  assert.deepEqual(k.down("KeyC", 330), [{ t: "key", code: "KeyC", down: true }], "repeat");
  k.up("KeyC");
  assert.deepEqual(k.up("ControlLeft"), [{ t: "key", code: "ControlLeft", down: false }]);

  assert.deepEqual(k.down("ControlLeft", 500), []);
  assert.deepEqual(k.flush(), [{ t: "key", code: "ControlLeft", down: true }]);
  assert.deepEqual(k.down("AltRight", 510), [{ t: "key", code: "AltRight", down: true }], "already flushed");

  const other = new L.Keys(false);
  assert.deepEqual(other.down("ControlLeft", 0), [{ t: "key", code: "ControlLeft", down: true }]);
  assert.deepEqual(other.up("KeyQ"), []);
});

test("text splits between code points within the byte limit", () => {
  const s = "a".repeat(1023) + "\u{1F600}" + "é".repeat(600);
  const parts = L.splitText(s);
  assert.equal(parts.join(""), s);
  for (const p of parts) assert.ok(L.utf8Len(p) <= 1024);
  assert.equal(parts[0], "a".repeat(1023));
  assert.equal(L.splitText("x\uD800y").join(""), "x�y", "lone surrogate replaced");
  assert.deepEqual(L.splitText(""), []);
  const name = "n".repeat(2000) + ".pdf";
  const fitted = L.fitName(name);
  assert.ok(fitted.endsWith(".pdf") && L.utf8Len(fitted) <= 1024);
  assert.equal(L.fitName("ok\uDC00.txt"), "ok�.txt");
});

test("file pacing: window and buffer", () => {
  assert.ok(L.maySendChunk(0, 0, 0));
  assert.ok(!L.maySendChunk(L.FILE_WINDOW, 0, 0), "window full");
  assert.ok(L.maySendChunk(L.FILE_WINDOW, 1024 * 1024, 0), "an ack every 1 MiB keeps it moving");
  assert.ok(!L.maySendChunk(0, 0, L.FILE_BUFFERED), "socket buffer full");
  assert.ok(L.FILE_WINDOW > 1024 * 1024);
});

test("records", () => {
  const r = L.jsonRecord({ t: "mouse", monitor: 1, x: 2, y: 3 });
  assert.equal(r[0], 0);
  assert.deepEqual(L.parseJson(r), { t: "mouse", monitor: 1, x: 2, y: 3 });
  assert.equal(L.jsonRecord({ t: "clipboard", text: "\u0001".repeat(1024 * 1024) }), null, "escaping overflows");
  assert.ok(!L.mayClipboard("\u0001".repeat(1024 * 1024)));
  assert.ok(L.mayClipboard("x".repeat(1024 * 1024)));
  const v = new Uint8Array([1, 0, 1, 0, 7, 0, 0, 0, 0x80, 2, 0xd0, 2, 9, 0, 0, 0, 0xaa]);
  assert.deepEqual({ ...L.parseVideo(v), data: [...L.parseVideo(v).data] }, {
    codec: 0, key: true, frame: 7, width: 640, height: 720, time: 9, data: [0xaa],
  });
  const f = L.fileRecord(258, new Uint8Array([5]));
  assert.deepEqual([...f], [2, 2, 1, 0, 0, 5]);
  const c = new Uint8Array(9 + 4);
  c.set([3, 1, 0, 2, 0, 1, 0, 1, 0]);
  assert.equal(L.parseCursor(c).hotY, 2);
  assert.equal(L.parseCursor(c.subarray(0, 12)), null);
});

test("codec level follows the size", () => {
  assert.equal(L.vp9Codec(1280, 720), "vp09.00.40.08");
  assert.equal(L.vp9Codec(1920, 1080), "vp09.00.41.08");
  assert.equal(L.vp9Codec(2560, 1440), "vp09.00.50.08");
  assert.equal(L.vp9Codec(3840, 2160), "vp09.00.51.08");
  assert.equal(L.vp9Codec(7680, 4320), "vp09.00.61.08");
});

test("delay meter survives clock wrap", () => {
  const d = new L.DelayMeter();
  assert.equal(d.sample(1000, 2 ** 32 - 10), 0);
  assert.equal(d.sample(1050, 20), 20);
  assert.equal(d.sample(1100, 100), 0);
  assert.equal(d.sample(1300, 150), 150);
});

test("close codes by phase", () => {
  assert.equal(L.closedState(4003, "confirm", "unattended"), "wrong_secret");
  assert.equal(L.closedState(null, "rejected", "assist"), "wrong_secret");
  // Anything else during key confirmation is a lost connection, not a wrong key.
  assert.equal(L.closedState(1006, "confirm", "assist"), "lost");
  assert.equal(L.closedState(4000, "confirm", "unattended"), "lost");
  assert.equal(L.closedState(4002, "confirm", "unattended"), "no_answer");
  assert.equal(L.closedState(4003, "socket", "unattended"), "not_allowed");
  assert.equal(L.closedState(4000, "handshake", "unattended"), "not_allowed");
  assert.equal(L.closedState(1006, "handshake", "unattended"), "unreachable");
  assert.equal(L.closedState(4001, "socket", "assist"), "no_code");
  assert.equal(L.closedState(4004, "live", "unattended"), "replaced");
  assert.equal(L.closedState(1006, "live", "unattended"), "lost");
  assert.equal(L.closedState(4000, "live", "unattended"), "lost");
  assert.equal(L.closedState(4000, "live", "unattended", true), "ended");
  assert.equal(L.closedState(1006, "live", "unattended", true), "ended");
});

test("activity entries in plain words, as text", () => {
  const names = new Map([["ab".repeat(16), "Front desk"]]);
  const id = "ab".repeat(16);
  const at = (e) => L.activity(e, names);
  assert.deepEqual(at({ time: 1, event: "login_failed", addr: "203.0.113.9" }), ["Wrong password", "Someone tried a wrong password from 203.0.113.9."]);
  assert.deepEqual(at({ event: "viewer_connected", operator: "Op", machine: id, addr: "203.0.113.9" }),
    ["Viewer connected", "Op connected to Front desk from 203.0.113.9."]);
  assert.deepEqual(at({ event: "viewer_disconnected", operator: "Op", machine: id, name: "PC-7", addr: "2001:db8::1", code: 4003, by: "machine", seconds: 3 }),
    ["Viewer disconnected", "Op was connected to PC-7 from 2001:db8::1 for 3 s. The machine refused: a wrong key or code, a pause after wrong keys, or the person declined."]);
  assert.equal(at({ event: "viewer_disconnected", operator: "Op", machine: "assist", name: "<b>x</b>", code: 4000, by: "viewer", seconds: 3725 })[1],
    "Op was connected to <b>x</b> (assist) for 1 h 2 min. The viewer closed it or lost its connection.");
  assert.equal(at({ event: "viewer_disconnected", machine: id, code: 4004, by: "server", seconds: 61 })[1],
    "The operator was connected to Front desk for 1 min. Another viewer took over.");
  assert.equal(at({ event: "machine_removed", operator: "Op", machine: "cd".repeat(16), addr: "10.0.0.1" })[1],
    `Op removed machine ${"cd".repeat(16)} from 10.0.0.1.`);
  assert.deepEqual(at({ time: 1, event: "something_new", count: 2 }), ["something new", "count: 2"]);
  assert.equal(L.endReason(4003, "server"), "The machine was removed.");
  assert.equal(L.endReason(4000, "server"), "The server stopped.");
});

test("times", () => {
  assert.equal(L.toDate(1700000000).getTime(), 1700000000000);
  assert.equal(L.toDate("2026-12-15T10:00:00Z").getTime(), Date.UTC(2026, 11, 15, 10));
  assert.equal(L.toDate("nonsense"), null);
  assert.equal(L.ago(new Date(0), 3 * 60000), "3 min ago");
});
