// ==UserScript==
// @name         M365 Coding Harness token bridge
// @namespace    m365-coding-harness
// @version      0.2.0
// @description  Sends the Copilot chathub session URL, and the chat request settings for learning models, to your local m365-coding-harness (127.0.0.1 only).
// @match        https://m365.cloud.microsoft/*
// @run-at       document-start
// @grant        GM_xmlhttpRequest
// @grant        GM_getValue
// @grant        GM_setValue
// @grant        GM_registerMenuCommand
// @grant        unsafeWindow
// @connect      127.0.0.1
// ==/UserScript==

// How it works: the Copilot web app opens a WebSocket to
// substrate.office.com/m365Copilot/Chathub/... with a short-lived access token
// in the URL. This script wraps the page's WebSocket constructor, and when such
// a socket opens it POSTs that URL to the harness on 127.0.0.1 with your
// pairing key. Nothing is sent anywhere else.
//
// For model switching it also copies each chat request the page sends on that
// socket to /capture, after deleting your message text and earlier messages.
// The harness only keeps it while you run `models learn <name>` (or
// `/models learn <name>` in the app), and then drops ids and timestamps too.
//
// Setup: run `m365-coding-harness login --listen`, then use the Tampermonkey
// menu entry "Set pairing key" and paste the key it prints.

(function () {
  "use strict";

  const DEFAULT_PORT = 51828;
  let lastSent = "";
  let lastSentAt = 0;

  GM_registerMenuCommand("Set pairing key", () => {
    const key = prompt("Pairing key from `m365-coding-harness login --listen`:", GM_getValue("pairingKey", ""));
    if (key !== null) GM_setValue("pairingKey", key.trim());
  });
  GM_registerMenuCommand("Set harness port", () => {
    const port = prompt("Harness listener port:", String(GM_getValue("port", DEFAULT_PORT)));
    if (port !== null && /^\d+$/.test(port.trim())) GM_setValue("port", Number(port.trim()));
  });

  function send(url) {
    const key = GM_getValue("pairingKey", "");
    if (!key) {
      console.info("[m365-harness] no pairing key set; use the Tampermonkey menu");
      return;
    }
    const now = Date.now();
    if (url === lastSent || now - lastSentAt < 30_000) return;
    lastSent = url;
    lastSentAt = now;
    GM_xmlhttpRequest({
      method: "POST",
      url: `http://127.0.0.1:${GM_getValue("port", DEFAULT_PORT)}/token`,
      headers: { "Content-Type": "application/json", "x-harness-key": key },
      data: JSON.stringify({ url }),
      onload: (r) => console.info("[m365-harness] token sent:", r.status),
      onerror: () => console.info("[m365-harness] harness not running on 127.0.0.1"),
    });
  }

  function capture(frame) {
    const key = GM_getValue("pairingKey", "");
    if (!key || typeof frame !== "string") return;
    for (const record of frame.split("\x1e")) {
      if (!record.trim()) continue;
      let msg;
      try {
        msg = JSON.parse(record);
      } catch (_) {
        continue;
      }
      if (msg.type !== 4 || !Array.isArray(msg.arguments) || !msg.arguments[0]) continue;
      const args = msg.arguments[0];
      if (args.message && typeof args.message === "object") {
        delete args.message.text;
        delete args.message.adaptiveCards;
      }
      delete args.previousMessages;
      GM_xmlhttpRequest({
        method: "POST",
        url: `http://127.0.0.1:${GM_getValue("port", DEFAULT_PORT)}/capture`,
        headers: { "Content-Type": "application/json", "x-harness-key": key },
        data: JSON.stringify({ invocation: msg }),
        onerror: () => {},
      });
    }
  }

  const page = typeof unsafeWindow !== "undefined" ? unsafeWindow : window;
  const Original = page.WebSocket;
  if (!Original || Original.__m365HarnessWrapped) return;

  function Wrapped(url, protocols) {
    const ws = protocols === undefined ? new Original(url) : new Original(url, protocols);
    try {
      const u = String(url);
      if (/\/m365Copilot\/Chathub\//i.test(u)) {
        if (/[?&]access_token=/.test(u)) send(u);
        const originalSend = ws.send;
        ws.send = function (data) {
          try {
            capture(data);
          } catch (_) {
            /* never break the page */
          }
          return originalSend.call(this, data);
        };
      }
    } catch (_) {
      /* never break the page */
    }
    return ws;
  }
  Wrapped.prototype = Original.prototype;
  Object.setPrototypeOf(Wrapped, Original);
  Wrapped.__m365HarnessWrapped = true;
  page.WebSocket = Wrapped;
})();
