"use strict";
// Chrome/Chromium: same extension as the Firefox one, on the chrome.* API.
const api = globalThis.browser ?? globalThis.chrome;

// Adds "Load / Run in BlobTerm" buttons above every <pre> code block.
// UI lives in a closed shadow root on a plain <div> (a page-defined custom
// element could otherwise grab the root), so page scripts can't reach the
// buttons; synthetic (script-generated) clicks are ignored.  The page still
// controls the code text itself, which is why BlobTerm asks before running.
(() => {
  if (window.__blobtermInjected) return;
  window.__blobtermInjected = true;

  const bars = new WeakMap(); // <pre> -> host element

  const CSS = `
    :host { all: initial !important; display: block !important; position: static !important;
            opacity: 1 !important; transform: none !important; z-index: auto !important; }
    .bar {
      display: flex; gap: 6px; align-items: center; justify-content: flex-end;
      margin: 6px 0 4px; font: 600 12px/1 system-ui, -apple-system, "Segoe UI", sans-serif;
    }
    button {
      all: unset; cursor: pointer; padding: 5px 10px; border-radius: 6px;
      background: #171933; color: #e2e8f0; border: 1px solid #30345f;
      transition: background .12s, border-color .12s, transform .05s;
    }
    button:hover { background: #23264a; }
    button:active { transform: translateY(1px); }
    button.load:hover { border-color: #f5a524; }
    button.run { border-color: #f5a524; }
    button.run:hover { background: #2a2010; }
    button.ok { border-color: #67e8f9; color: #67e8f9; }
    button.err { border-color: #f5a524; color: #fb7185; }
    button[disabled] { opacity: .6; cursor: progress; }
    .toast {
      position: fixed; right: 18px; bottom: 18px; z-index: 2147483647;
      padding: 10px 14px; border-radius: 8px; background: #0e0f1f; color: #e2e8f0;
      border: 2px solid #67e8f9; font: 600 13px/1.2 system-ui, sans-serif;
      box-shadow: 0 6px 24px rgba(0,0,0,.4);
    }
    .toast.err { border-color: #f5a524; }
  `;

  function codeOf(pre) {
    const code = pre.querySelector("code");
    return ((code || pre).innerText || "").replace(/\u00a0/g, " ");
  }

  function flash(btn, text, cls, label) {
    btn.textContent = text;
    btn.classList.add(cls);
    setTimeout(() => {
      btn.textContent = label;
      btn.classList.remove(cls);
    }, 1600);
  }

  async function send(event, btn, pre, action, label) {
    event.preventDefault();
    event.stopPropagation();
    if (!event.isTrusted || btn.disabled) return;
    const code = codeOf(pre);
    if (!code.trim()) {
      flash(btn, "✗ Empty block", "err", label);
      return;
    }
    btn.disabled = true;
    let result;
    try {
      result = await api.runtime.sendMessage({ type: "SEND_TO_BLOBTERM", code, action });
    } catch (_) {
      result = { ok: false, error: "Extension error" };
    }
    btn.disabled = false;
    if (result && result.ok) {
      flash(btn, "✓ Sent!", "ok", label);
    } else {
      btn.title = (result && result.error) || "";
      flash(btn, "✗ BlobTerm closed", "err", label);
    }
  }

  function makeButton(root, cls, label, pre, action) {
    const btn = document.createElement("button");
    btn.className = cls;
    btn.type = "button";
    btn.textContent = label;
    btn.addEventListener("click", (e) => send(e, btn, pre, action, label));
    root.appendChild(btn);
  }

  function attach(pre) {
    const existing = bars.get(pre);
    if (existing && existing.isConnected) return;
    if (!pre.parentNode || pre.isContentEditable || pre.closest("[contenteditable='true']")) return;
    const host = document.createElement("div");
    const shadow = host.attachShadow({ mode: "closed" });
    const style = document.createElement("style");
    style.textContent = CSS;
    const bar = document.createElement("div");
    bar.className = "bar";
    makeButton(bar, "load", "📥 Load in BlobTerm", pre, "load");
    makeButton(bar, "run", "▶ Run in BlobTerm", pre, "run");
    bar.lastChild.title = "BlobTerm shows the exact text and asks before running it";
    shadow.append(style, bar);
    pre.parentNode.insertBefore(host, pre);
    bars.set(pre, host);
  }

  function scan() {
    document.querySelectorAll("pre").forEach(attach);
  }

  let pending = false;
  function scheduleScan() {
    if (pending) return;
    pending = true;
    setTimeout(() => {
      pending = false;
      scan();
    }, 250);
  }

  // -- toast for context-menu results ------------------------------------
  let toastHost = null;
  let toastShadow = null;
  function toast(text, ok) {
    if (!toastHost || !toastHost.isConnected) {
      toastHost = document.createElement("div");
      toastShadow = toastHost.attachShadow({ mode: "closed" });
      (document.body || document.documentElement).appendChild(toastHost);
    }
    const shadow = toastShadow;
    shadow.replaceChildren();
    const style = document.createElement("style");
    style.textContent = CSS;
    const box = document.createElement("div");
    box.className = ok ? "toast" : "toast err";
    box.textContent = text;
    shadow.append(style, box);
    clearTimeout(toast.timer);
    toast.timer = setTimeout(() => shadow.replaceChildren(), 2500);
  }

  api.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
    if (!msg) return false;
    if (msg.type === "BLOBTERM_GET_SELECTION") {
      sendResponse(String(window.getSelection() || ""));
    } else if (msg.type === "BLOBTERM_TOAST") {
      toast(String(msg.text || ""), !!msg.ok);
    }
    return false;
  });

  scan();
  new MutationObserver(scheduleScan).observe(document.documentElement, { childList: true, subtree: true });
})();
