import { PORT, VERSION } from "./protocol.js";

const api = globalThis.browser ?? globalThis.chrome;

async function init() {
  const response = await fetch(api.runtime.getURL("strings.json"));
  if (!response.ok) throw new Error("load_failed");
  const locales = await response.json();
  const preferred = api.i18n.getUILanguage();
  const language = /^zh-(TW|HK|MO|Hant)/i.test(preferred) ? "zh-TW"
    : /^zh/i.test(preferred) ? "zh-CN" : /^ja/i.test(preferred) ? "ja-JP" : "en-US";
  const labels = locales[language];
  const label = (key) => labels[key] ?? locales["en-US"][key];
  document.documentElement.lang = language;
  document.title = label("page-title");
  document.querySelectorAll("[data-l10n]").forEach((element) => {
    element.textContent = label(element.dataset.l10n);
  });
  document.querySelector("main").hidden = false;
  const status = document.querySelector("#status");
  const result = document.querySelector("#result");
  let port;
  let connected = false;
  let busy = false;
  let timer;
  let idleTimer;

  const show = (code) => { status.textContent = label(`status-${code}`) ?? label("status-invalid_response"); };
  const controls = () => {
    for (const id of ["ping", "idle", "launch", "probe"]) {
      document.getElementById(id).setAttribute("aria-disabled", String(!connected || busy));
    }
    document.querySelector("#connect").setAttribute("aria-disabled", String(Boolean(port)));
    document.querySelector("#disconnect").setAttribute("aria-disabled", String(!port));
  };
  const reset = () => {
    clearTimeout(timer);
    clearTimeout(idleTimer);
    connected = false;
    busy = false;
    const previous = port;
    port = undefined;
    previous?.disconnect();
    controls();
  };
  const startTimeout = () => {
    clearTimeout(timer);
    timer = setTimeout(() => { reset(); show("timeout"); }, 15000);
  };
  const submit = (type, fields = {}) => {
    if (!connected) { show("connect_first"); return; }
    if (busy) { show("busy"); return; }
    busy = true;
    controls();
    show("waiting");
    startTimeout();
    try {
      port.postMessage({ v: VERSION, id: crypto.randomUUID(), type, ...fields });
    } catch { reset(); show("native_disconnected"); }
  };
  document.querySelector("#connect").addEventListener("click", () => {
    if (port) return;
    try {
      const connection = api.runtime.connect({ name: PORT });
      port = connection;
      busy = true;
      show("waiting");
      controls();
      startTimeout();
      connection.onMessage.addListener((message) => {
        if (port !== connection) return;
        if (message.type === "status") { show(message.code); return; }
        if (message.type !== "result") return;
        clearTimeout(timer);
        busy = false;
        if (message.summary.type === "hello") connected = true;
        result.textContent = JSON.stringify(message.summary, null, 2);
        show(message.summary.type === "error" ? message.summary.code
          : message.summary.ready === false ? "launch_failed" : "success");
        controls();
      });
      connection.onDisconnect.addListener(() => {
        void api.runtime.lastError;
        if (port === connection) { reset(); show("native_disconnected"); }
      });
    } catch { reset(); show("native_unavailable"); }
  });
  document.querySelector("#disconnect").addEventListener("click", () => { reset(); show("disconnected"); });
  document.querySelector("#ping").addEventListener("click", () => submit("ping"));
  document.querySelector("#launch").addEventListener("click", () => submit("launch_probe"));
  document.querySelector("#idle").addEventListener("click", () => {
    if (!connected) { show("connect_first"); return; }
    if (busy) { show("busy"); return; }
    busy = true;
    controls();
    show("idle_wait");
    // This page timer sends no traffic until 45 seconds have elapsed.
    idleTimer = setTimeout(() => { busy = false; submit("ping"); }, 45000);
  });
  document.querySelector("#probe-form").addEventListener("submit", (event) => {
    event.preventDefault();
    submit("probe", {
      payload_bytes: document.querySelector("#payload-bytes").valueAsNumber,
      reply_bytes: document.querySelector("#reply-bytes").valueAsNumber,
    });
  });
  window.addEventListener("pagehide", reset, { once: true });
  try {
    const saved = await api.storage.session.get("lastProbe");
    if (saved.lastProbe) result.textContent = JSON.stringify(saved.lastProbe, null, 2);
  } catch { show("storage_unavailable"); }
  show("disconnected");
  controls();
}

try { await init(); } catch {
  document.querySelector("#load-error").textContent = api.i18n.getMessage("loadError");
}
