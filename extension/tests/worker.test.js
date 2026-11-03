import assert from "node:assert/strict";
import test from "node:test";
import { HOST, MAX_INBOUND, MAX_OUTBOUND, PORT } from "../src/protocol.js";
import { installProbeWorker } from "../src/worker.js";

function event() {
  const listeners = [];
  return { addListener: (listener) => listeners.push(listener),
    async emit(...args) { for (const listener of listeners) await listener(...args); } };
}

function port() {
  return { name: PORT, sender: { id: "probe", url: "chrome-extension://probe/probe.html" },
    onMessage: event(), onDisconnect: event(), sent: [], closed: false,
    postMessage(message) { this.sent.push(message); }, disconnect() { this.closed = true; } };
}

function setup() {
  const hosts = [];
  const saved = [];
  const api = { action: { onClicked: event() }, tabs: { async create() {} },
    runtime: { id: "probe", getURL: (path) => `chrome-extension://probe/${path}`, onConnect: event(),
      connectNative(name) { assert.equal(name, HOST); const host = port(); hosts.push(host); return host; } },
    storage: { session: { async set(value) { saved.push(value); } } } };
  installProbeWorker(api);
  return { api, hosts, saved };
}

test("rejects an untrusted page before opening a native host", async () => {
  const { api, hosts } = setup();
  const page = port();
  page.sender.url = "https://example.invalid/";
  await api.runtime.onConnect.emit(page);
  assert(page.closed);
  assert.equal(hosts.length, 0);
});

test("connections are independent and page closure disconnects only its own host", async () => {
  const { api, hosts, saved } = setup();
  const first = port();
  const second = port();
  await api.runtime.onConnect.emit(first);
  await api.runtime.onConnect.emit(second);
  assert.equal(hosts.length, 2);
  assert.equal(hosts[0].sent[0].type, "hello");
  await hosts[0].onMessage.emit({ v: 1, id: "hello", type: "hello", host: HOST, host_pid: 12,
    max_inbound: MAX_INBOUND, max_outbound: MAX_OUTBOUND });
  assert.equal(saved[0].lastProbe.host_pid, 12);
  await first.onDisconnect.emit();
  assert(hosts[0].closed);
  assert.equal(hosts[1].closed, false);
  assert.equal(second.closed, false);
});

test("unexpected replies close the channel and do not enter session storage", async () => {
  const { api, hosts, saved } = setup();
  const page = port();
  await api.runtime.onConnect.emit(page);
  await hosts[0].onMessage.emit({ v: 9, id: "hello", type: "hello", payload: "private" });
  assert(page.closed);
  assert(hosts[0].closed);
  assert.equal(saved.length, 0);
  assert(!JSON.stringify(page.sent).includes("private"));
});
