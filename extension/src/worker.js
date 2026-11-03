import { HOST, PORT, VERSION, allowedSender, makeNativeRequest, summarizeReply } from "./protocol.js";

export function installProbeWorker(api) {
  // Register listeners synchronously; no global connection or mutable session state.
  api.action.onClicked.addListener(async () => {
    try {
      await api.tabs.create({ url: api.runtime.getURL("probe.html") });
    } catch {
      console.error("Unable to open the P0 probe page.");
    }
  });

  api.runtime.onConnect.addListener((page) => {
    if (page.name !== PORT || !allowedSender(page.sender, api.runtime)) {
      page.disconnect();
      return;
    }
    let native;
    let closed = false;
    let pending;
    const send = (message) => {
      if (closed) return;
      try { page.postMessage(message); } catch { close(); }
    };
    const close = () => {
      if (closed) return;
      closed = true;
      pending = undefined;
      native?.disconnect();
      page.disconnect();
    };
    const submit = (message) => {
      if (closed) return;
      if (pending) { send({ type: "status", code: "busy" }); return; }
      try {
        const request = makeNativeRequest(message);
        pending = { ...message, started: performance.now() };
        native.postMessage(request);
      } catch {
        pending = undefined;
        send({ type: "status", code: "invalid_message" });
      }
    };
    page.onDisconnect.addListener(() => {
      // Reading lastError consumes Chromium's diagnostic without logging its text.
      void api.runtime.lastError;
      close();
    });
    try {
      native = api.runtime.connectNative(HOST);
    } catch {
      send({ type: "status", code: "native_unavailable" });
      close();
      return;
    }
    native.onDisconnect.addListener(() => {
      void api.runtime.lastError;
      send({ type: "status", code: "native_disconnected" });
      close();
    });
    native.onMessage.addListener(async (reply) => {
      if (closed) return;
      let summary;
      try {
        if (!pending) throw new Error("invalid_response");
        summary = summarizeReply(reply, pending);
        summary.elapsed_ms = Math.round(performance.now() - pending.started);
        summary.completed_at = new Date().toISOString();
        pending = undefined;
      } catch {
        send({ type: "status", code: "invalid_response" });
        close();
        return;
      }
      send({ type: "result", summary });
      try {
        // Session storage is small, local, and cleared by the browser on restart.
        await api.storage.session.set({ lastProbe: summary });
      } catch {
        send({ type: "status", code: "storage_unavailable" });
      }
    });
    page.onMessage.addListener(submit);
    submit({ v: VERSION, id: "hello", type: "hello" });
  });
}

const api = globalThis.browser ?? globalThis.chrome;
if (api) installProbeWorker(api);
