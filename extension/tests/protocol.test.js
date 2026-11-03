import assert from "node:assert/strict";
import test from "node:test";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { HOST, MAX_INBOUND, MAX_OUTBOUND, MAX_PAYLOAD, allowedSender, makeNativeRequest, summarizeReply } from "../src/protocol.js";

test("the bundled public key produces the registered Chromium probe ID", () => {
  const identity = JSON.parse(readFileSync(new URL("../probe-identity.json", import.meta.url), "utf8"));
  const digest = createHash("sha256").update(Buffer.from(identity.chromium_key, "base64")).digest("hex");
  const id = digest.slice(0, 32).replace(/[0-9a-f]/g, (digit) => "abcdefghijklmnop"[Number.parseInt(digit, 16)]);
  assert.equal(id, identity.chromium_id);
});

test("only the extension's own probe page may connect", () => {
  const runtime = { id: "probe", getURL: (path) => `chrome-extension://probe/${path}` };
  assert(allowedSender({ id: "probe", url: runtime.getURL("probe.html") }, runtime));
  for (const sender of [undefined, { id: "other", url: runtime.getURL("probe.html") },
    { id: "probe", url: "https://example.invalid/probe.html" },
    { id: "probe", url: runtime.getURL("probe.html?unexpected") }]) {
    assert.equal(allowedSender(sender, runtime), false);
  }
});

test("maximum payload stays inside the native inbound frame limit", () => {
  const request = makeNativeRequest({ v: 1, id: "a".repeat(64), type: "probe", payload_bytes: MAX_PAYLOAD, reply_bytes: MAX_OUTBOUND });
  assert.equal(request.payload.length, MAX_PAYLOAD);
  assert(new TextEncoder().encode(JSON.stringify(request)).length <= MAX_INBOUND);
});

test("rejects malformed requests and never accepts an arbitrary payload or host", () => {
  const valid = { v: 1, id: "probe", type: "probe", payload_bytes: 4, reply_bytes: 0 };
  for (const change of [{ v: 2 }, { id: "line\nbreak" }, { type: "other" },
    { payload: "private" }, { host: "another.host" }, { payload_bytes: MAX_PAYLOAD + 1 },
    { payload_bytes: -1 }, { payload_bytes: 1.5 }, { reply_bytes: MAX_OUTBOUND + 2 }, { reply_bytes: NaN }]) {
    assert.throws(() => makeNativeRequest({ ...valid, ...change }));
  }
  assert.equal(makeNativeRequest({ ...valid, reply_bytes: MAX_OUTBOUND + 1 }).reply_bytes, MAX_OUTBOUND + 1);
});

test("a large reply is validated and reduced to a small summary", () => {
  const request = { v: 1, id: "test", type: "probe", payload_bytes: 4, reply_bytes: MAX_OUTBOUND };
  const reply = { v: 1, id: "test", type: "probe", host_pid: 12, received_bytes: 4, payload: "" };
  reply.payload = "x".repeat(MAX_OUTBOUND - JSON.stringify(reply).length);
  const summary = summarizeReply(reply, request);
  assert.equal(summary.response_bytes, MAX_OUTBOUND);
  assert.equal(summary.received_bytes, 4);
  assert(!Object.hasOwn(summary, "payload"));
  assert(JSON.stringify(summary).length < 256);
  assert.throws(() => summarizeReply({ ...reply, id: "wrong" }, request));
  assert.throws(() => summarizeReply({ ...reply, payload: "private" }, request));
});

test("validates hello capabilities and recognized errors without copying extra fields", () => {
  const request = { v: 1, id: "test", type: "hello" };
  const reply = { v: 1, id: "test", type: "hello", host_pid: 1, host: HOST, max_inbound: MAX_INBOUND, max_outbound: MAX_OUTBOUND };
  assert.equal(summarizeReply(reply, request).type, "hello");
  assert.throws(() => summarizeReply({ ...reply, max_outbound: 100 }, request));
  const summary = summarizeReply({ v: 1, id: "test", type: "error", code: "reply_too_large", extra: "private" }, request);
  assert(!JSON.stringify(summary).includes("private"));
  assert.throws(() => summarizeReply({ v: 1, id: "test", type: "error", code: "private" }, request));
});
