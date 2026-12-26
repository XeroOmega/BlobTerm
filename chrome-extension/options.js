"use strict";
// Chrome/Chromium: same extension as the Firefox one, on the chrome.* API.
const api = globalThis.browser ?? globalThis.chrome;

const PERMS = { origins: ["<all_urls>", "http://127.0.0.1:47321/*"] };
const $ = (id) => document.getElementById(id);

function show(el, text, ok) {
  el.textContent = text;
  el.className = "status " + (ok === undefined ? "muted" : ok ? "ok" : "err");
}

async function test() {
  show($("pairStatus"), "Checking…");
  const res = await api.runtime.sendMessage({ type: "BLOBTERM_TEST_PAIRING" });
  if (res && res.ok) show($("pairStatus"), "✓ Paired – BlobTerm verified", true);
  else show($("pairStatus"), "✗ " + ((res && res.error) || "Failed"), false);
}

async function refreshPerms() {
  const has = await api.permissions.contains(PERMS);
  show($("permStatus"), has ? "✓ Permissions granted" : "Not granted yet", has ? true : undefined);
}

$("save").addEventListener("click", async () => {
  const token = $("token").value.trim().toLowerCase();
  if (!/^[0-9a-f]{64}$/.test(token)) {
    show($("pairStatus"), "✗ That isn't a pairing code (expected 64 hex characters)", false);
    return;
  }
  await api.storage.local.set({ token });
  await test();
});

$("show").addEventListener("click", () => {
  const field = $("token");
  field.type = field.type === "password" ? "text" : "password";
  $("show").textContent = field.type === "password" ? "Show" : "Hide";
});

$("clear").addEventListener("click", async () => {
  await api.storage.local.remove("token");
  $("token").value = "";
  show($("pairStatus"), "Pairing code removed");
});

$("grant").addEventListener("click", async () => {
  try {
    await api.permissions.request(PERMS);
  } catch (_) { /* dismissed */ }
  refreshPerms();
});

(async () => {
  const { token } = await api.storage.local.get("token");
  if (token) {
    $("token").value = token;
    test();
  } else {
    show($("pairStatus"), "Not paired yet");
  }
  refreshPerms();
})();
