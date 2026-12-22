"use strict";

// Talks to BlobTerm's localhost bridge (src/blobterm/ipc_server.py).
const BRIDGE_URL = "http://127.0.0.1:47321/send";
const ACTIONS = new Set(["load", "run", "save_file"]);

const MENU = [
  { id: "blobterm-load", title: "Load into BlobTerm Input", action: "load", done: "Loaded into BlobTerm" },
  { id: "blobterm-run", title: "Run Immediately in BlobTerm", action: "run", done: "Running in BlobTerm" },
  { id: "blobterm-save", title: "Save Blob to File in BlobTerm", action: "save_file", done: "Saved to a file by BlobTerm" },
];

async function sendToBlobTerm(code, action) {
  if (!ACTIONS.has(action)) return { ok: false, error: "Unknown action" };
  if (typeof code !== "string" || !code.trim()) return { ok: false, error: "Nothing to send" };
  try {
    const res = await fetch(BRIDGE_URL, {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        // Required by the bridge; web pages cannot send it cross-origin.
        "X-BlobTerm-Client": "firefox-extension",
      },
      body: JSON.stringify({ code, action }),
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
  browser.contextMenus.removeAll().then(() => {
    for (const item of MENU) {
      browser.contextMenus.create({ id: item.id, title: item.title, contexts: ["selection"] });
    }
  });
}

browser.runtime.onInstalled.addListener(createMenus);
browser.runtime.onStartup.addListener(createMenus);

browser.contextMenus.onClicked.addListener(async (info, tab) => {
  const item = MENU.find((m) => m.id === info.menuItemId);
  if (!item) return;
  const target = tab && tab.id !== undefined && tab.id >= 0 ? tab.id : null;
  const frame = { frameId: info.frameId || 0 };

  // info.selectionText can collapse newlines; prefer the live selection.
  let code = info.selectionText || "";
  if (target !== null) {
    try {
      const sel = await browser.tabs.sendMessage(target, { type: "BLOBTERM_GET_SELECTION" }, frame);
      if (typeof sel === "string" && sel.trim()) code = sel;
    } catch (_) { /* page without our content script (e.g. about:) */ }
  }

  const result = await sendToBlobTerm(code, item.action);
  if (target !== null) {
    browser.tabs.sendMessage(target, {
      type: "BLOBTERM_TOAST",
      ok: result.ok,
      text: result.ok ? `✓ ${item.done}` : `✗ ${result.error}`,
    }, frame).catch(() => {});
  }
});

browser.runtime.onMessage.addListener((msg) => {
  if (msg && msg.type === "SEND_TO_BLOBTERM") {
    return sendToBlobTerm(String(msg.code ?? ""), msg.action);
  }
  return undefined;
});
