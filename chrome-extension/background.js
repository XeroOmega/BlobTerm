"use strict";
// Chrome/Chromium: same extension as the Firefox one, on the chrome.* API.
const api = globalThis.browser ?? globalThis.chrome;

// Talks to BlobTerm's localhost bridge (src/blobterm/ipc_server.py).
//
// Every request is authenticated with the pairing code shown by BlobTerm's
// "🔗 Pair browser" button.  The code itself is never sent:
//   1. GET /health?challenge=<random>  -> BlobTerm must answer with
//      HMAC(code, "blobterm-server:" + challenge), proving it is the real,
//      paired BlobTerm (not another program squatting on the port);
//   2. POST /send with X-BlobTerm-Signature = HMAC(code, "blobterm-send:" + time + ":" + body).
const BASE_URL = "http://127.0.0.1:47321";
const ACTIONS = new Set(["load", "run", "save_file"]);
const CLIENT = { "X-BlobTerm-Client": "firefox-extension" };

const MENU = [
  { id: "blobterm-load", title: "Load into BlobTerm Input", action: "load", done: "Loaded into BlobTerm" },
  { id: "blobterm-run", title: "Run in BlobTerm (asks first)", action: "run", done: "Sent to BlobTerm – confirm there" },
  { id: "blobterm-save", title: "Save Blob to File in BlobTerm", action: "save_file", done: "Saved to a file by BlobTerm" },
];

const encoder = new TextEncoder();

function toHex(buffer) {
  return Array.from(new Uint8Array(buffer), (b) => b.toString(16).padStart(2, "0")).join("");
}

async function hmacHex(secret, message) {
  const key = await crypto.subtle.importKey("raw", encoder.encode(secret),
    { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
  return toHex(await crypto.subtle.sign("HMAC", key, encoder.encode(message)));
}

async function getToken() {
  const { token } = await api.storage.local.get("token");
  return typeof token === "string" ? token : "";
}

// Returns null if BlobTerm proved it knows the pairing code, else an error string.
async function verifyBlobTerm(token) {
  const challenge = toHex(crypto.getRandomValues(new Uint8Array(16)));
  let res;
  try {
    res = await fetch(`${BASE_URL}/health?challenge=${challenge}`, { headers: CLIENT, cache: "no-store" });
  } catch (_) {
    return "BlobTerm closed";
  }
  if (!res.ok) return `BlobTerm refused (HTTP ${res.status})`;
  let body;
  try { body = await res.json(); } catch (_) { return "Not BlobTerm (bad reply)"; }
  const expected = await hmacHex(token, "blobterm-server:" + challenge);
  if (!body || body.proof !== expected) {
    return "Pairing code mismatch – re-pair in the extension settings";
  }
  return null;
}

async function sendToBlobTerm(code, action) {
  if (!ACTIONS.has(action)) return { ok: false, error: "Unknown action" };
  if (typeof code !== "string" || !code.trim()) return { ok: false, error: "Nothing to send" };
  const token = await getToken();
  if (!token) {
    api.runtime.openOptionsPage();
    return { ok: false, error: "Not paired – paste the code from BlobTerm's 🔗 Pair browser button" };
  }
  const problem = await verifyBlobTerm(token);
  if (problem) return { ok: false, error: problem };

  const body = JSON.stringify({ code, action });
  const ts = String(Math.floor(Date.now() / 1000));
  const signature = await hmacHex(token, `blobterm-send:${ts}:${body}`);
  try {
    const res = await fetch(`${BASE_URL}/send`, {
      method: "POST",
      cache: "no-store",
      headers: { ...CLIENT, "Content-Type": "application/json", "X-BlobTerm-Time": ts, "X-BlobTerm-Signature": signature },
      body,
    });
    if (!res.ok) {
      let detail = `HTTP ${res.status}`;
      try { detail = (await res.json()).error || detail; } catch (_) { /* ignore */ }
      return { ok: false, error: `BlobTerm refused: ${detail}` };
    }
    return { ok: true };
  } catch (_) {
    return { ok: false, error: "BlobTerm closed" };
  }
}

function createMenus() {
  api.contextMenus.removeAll().then(() => {
    for (const item of MENU) {
      api.contextMenus.create({ id: item.id, title: item.title, contexts: ["selection"] });
    }
  });
}

api.runtime.onInstalled.addListener((details) => {
  createMenus();
  if (details.reason === "install") api.runtime.openOptionsPage();
});
api.runtime.onStartup.addListener(createMenus);
api.action.onClicked.addListener(() => api.runtime.openOptionsPage());

api.contextMenus.onClicked.addListener(async (info, tab) => {
  const item = MENU.find((m) => m.id === info.menuItemId);
  if (!item) return;
  const target = tab && tab.id !== undefined && tab.id >= 0 ? tab.id : null;
  const frame = { frameId: info.frameId || 0 };

  // info.selectionText can collapse newlines; prefer the live selection.
  let code = info.selectionText || "";
  if (target !== null) {
    try {
      const sel = await api.tabs.sendMessage(target, { type: "BLOBTERM_GET_SELECTION" }, frame);
      if (typeof sel === "string" && sel.trim()) code = sel;
    } catch (_) { /* page without our content script (e.g. about:) */ }
  }

  const result = await sendToBlobTerm(code, item.action);
  if (target !== null) {
    api.tabs.sendMessage(target, {
      type: "BLOBTERM_TOAST",
      ok: result.ok,
      text: result.ok ? `✓ ${item.done}` : `✗ ${result.error}`,
    }, frame).catch(() => {});
  }
});

api.runtime.onMessage.addListener((msg, sender, sendResponse) => {
  if (!msg || sender.id !== api.runtime.id) return false;
  let work = null;
  if (msg.type === "SEND_TO_BLOBTERM") {
    work = sendToBlobTerm(String(msg.code ?? ""), msg.action);
  } else if (msg.type === "BLOBTERM_TEST_PAIRING") {
    work = getToken().then((token) => (token ? verifyBlobTerm(token) : "Not paired"))
      .then((problem) => ({ ok: !problem, error: problem || "" }));
  }
  if (!work) return false;
  work.then(sendResponse, (e) => sendResponse({ ok: false, error: String(e) }));
  return true; // keep the channel open for the async answer
});
