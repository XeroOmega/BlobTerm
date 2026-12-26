"use strict";

const PERMS = { origins: ["<all_urls>", "http://127.0.0.1:47321/*"] };
const $ = (id) => document.getElementById(id);

function show(el, text, ok) {
  el.textContent = text;
  el.className = "status " + (ok === undefined ? "muted" : ok ? "ok" : "err");
}

async function test() {
  show($("pairStatus"), "Checking…");
  const res = await browser.runtime.sendMessage({ type: "BLOBTERM_TEST_PAIRING" });
  if (res && res.ok) show($("pairStatus"), "✓ Paired – BlobTerm verified", true);
  else show($("pairStatus"), "✗ " + ((res && res.error) || "Failed"), false);
}

async function refreshPerms() {
  const has = await browser.permissions.contains(PERMS);
  show($("permStatus"), has ? "✓ Permissions granted" : "Not granted yet", has ? true : undefined);
}

$("save").addEventListener("click", async () => {
  const token = $("token").value.trim().toLowerCase();
  if (!/^[0-9a-f]{64}$/.test(token)) {
    show($("pairStatus"), "✗ That isn't a pairing code (expected 64 hex characters)", false);
    return;
  }
  await browser.storage.local.set({ token });
  await test();
});

$("show").addEventListener("click", () => {
  const field = $("token");
  field.type = field.type === "password" ? "text" : "password";
  $("show").textContent = field.type === "password" ? "Show" : "Hide";
});

$("clear").addEventListener("click", async () => {
  await browser.storage.local.remove("token");
  $("token").value = "";
  show($("pairStatus"), "Pairing code removed");
});

$("grant").addEventListener("click", async () => {
  try {
    await browser.permissions.request(PERMS);
  } catch (_) { /* dismissed */ }
  refreshPerms();
});

(async () => {
  const { token } = await browser.storage.local.get("token");
  if (token) {
    $("token").value = token;
    test();
  } else {
    show($("pairStatus"), "Not paired yet");
  }
  refreshPerms();
})();
