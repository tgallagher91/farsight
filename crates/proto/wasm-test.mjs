// Runs the viewer's WebAssembly against the agent side built into the same module.
// Usage: node wasm-test.mjs DIR, where DIR holds wasm-bindgen --target web output
// of farsight-proto built with --features test-agent.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

const dir = resolve(process.argv[2]);
const m = await import(pathToFileURL(join(dir, "farsight_proto.js")).href);
m.initSync({ module: readFileSync(join(dir, "farsight_proto_bg.wasm")) });

assert.deepEqual(m.splitAssistCode(" 0042-583 920 "), ["0042", "583920"]);
assert.equal(m.splitAssistCode("0042 583 92"), undefined);
assert.equal(m.normalizeAccessKey("abcd efgh-jkmn-pqrs-tvwx"), "ABCDEFGHJKMNPQRSTVWX");
assert.equal(m.normalizeAccessKey("short"), undefined);
assert.throws(() => new m.Session("teleport", "0042", "583920"));
assert.throws(() => new m.Session("assist", "0042", "58392"));

function handshake(viewer, agent) {
  const v = new m.Session(...viewer);
  const a = m.Session.testAgent(...agent);
  const confirmA = v.feed(a.feed(v.start()));
  assert.equal(confirmA.length, 32);
  const confirmB = a.feed(confirmA);
  assert.equal(v.feed(confirmB), undefined);
  assert.ok(v.ready && a.ready);
  return [v, a];
}

const key = "ABCD-EFGH-JKMN-PQRS-TVWX-YZ01";
const machine = "0123456789abcdef0123456789abcdef";
const [v, a] = handshake(["unattended", machine, key.toLowerCase()], ["unattended", machine, key]);
const text = new TextEncoder().encode('\0{"t":"hello"}');
assert.deepEqual(a.open(v.seal(text)), text);
const reply = a.seal(new Uint8Array([1, 2, 3]));
assert.deepEqual(v.open(reply), new Uint8Array([1, 2, 3]));
assert.throws(() => v.open(reply), "a replayed record must fail");
const tampered = v.seal(text);
tampered[0] ^= 1;
assert.throws(() => a.open(tampered));

const v2 = new m.Session("assist", "0042", "111111");
const a2 = m.Session.testAgent("assist", "0042", "111112");
const confirmA = v2.feed(a2.feed(v2.start()));
assert.throws(() => a2.feed(confirmA), /key confirmation failed/);
assert.ok(!a2.ready && !v2.ready);
assert.throws(() => v2.seal(text));

const h = new m.Sha256();
h.update(new TextEncoder().encode("a"));
h.update(new TextEncoder().encode("bc"));
assert.equal(h.finishHex(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");

console.log("wasm-test: ok");
