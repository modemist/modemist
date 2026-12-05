// Modemist PWA Service Worker: caches the self-contained page shell so opening
// the home-screen icon works immediately while a module is unplugged or still
// starting HTTPS (~55 s after power-on), while leaving all API / SSE / cert
// traffic untouched.
"use strict";

const CACHE = "modemist-shell-__VERSION__";
const SHELL = [
  "/",
  "/manifest.webmanifest",
  "/icons/icon-192.png",
  "/icons/apple-touch-icon.png",
];

self.addEventListener("install", (event) => {
  event.waitUntil(
    caches.open(CACHE).then((cache) => cache.addAll(SHELL)).then(() => self.skipWaiting())
  );
});

self.addEventListener("activate", (event) => {
  event.waitUntil(
    caches.keys()
      .then((keys) => Promise.all(keys.filter((k) => k.startsWith("modemist-shell-") && k !== CACHE).map((k) => caches.delete(k))))
      .then(() => self.clients.claim())
  );
});

// How long to wait for the module before showing the cached page. With the
// box unplugged, a request to its address goes out over Wi-Fi and nobody
// answers: without this limit the page would hang until the TCP timeout.
const NET_WAIT = 3000;

function offlinePage() {
  return new Response(
    '<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">' +
    '<title>Modemist</title><style>body{font:16px/1.6 -apple-system,system-ui,sans-serif;margin:0;min-height:100vh;display:grid;place-items:center;' +
    'text-align:center;padding:24px;box-sizing:border-box;color:#1b1b1d;background:#f6f3f5}@media(prefers-color-scheme:dark){body{color:#f3f0f2;background:#1c1b1d}}' +
    'button{font:inherit;padding:8px 20px;border-radius:8px;border:0;background:#a23a00;color:#fff;margin-top:12px}p{margin:4px 0}</style></head>' +
    '<body><div><p><b>连不上模块</b></p><p>Can\'t reach the module</p><p>插好盒子后再试 · Plug in the box and try again</p>' +
    '<button onclick="location.reload()">重试 · Retry</button></div></body></html>',
    { status: 503, headers: { "Content-Type": "text/html; charset=utf-8", "Cache-Control": "no-store" } }
  );
}

// The network first (and its answer cached); the cached copy when the network
// fails or is slower than NET_WAIT and a copy exists; a short notice when neither.
function networkFirst(event, key) {
  const net = fetch(event.request).then((res) => {
    if (res && res.ok && res.type === "basic") {
      const copy = res.clone();
      return caches.open(CACHE).then((cache) => cache.put(key, copy)).catch(() => {}).then(() => res);
    }
    return res;
  });
  event.waitUntil(net.catch(() => {}));
  const cached = caches.match(key);
  const late = new Promise((r) => setTimeout(r, NET_WAIT)).then(() => cached).then((hit) => hit || net);
  return Promise.race([net, late])
    .catch(() => cached.then((hit) => hit || (key === "/" ? offlinePage() : Response.error())));
}

self.addEventListener("fetch", (event) => {
  const req = event.request;
  if (req.method !== "GET") return;
  const url = new URL(req.url);
  if (url.origin !== self.location.origin) return;
  const p = url.pathname;
  // Never intercept API calls, SSE (/api/v1/events), WebRTC signaling, cert pages, or Tauri commands.
  if (p.startsWith("/api/") || p === "/cert" || p.startsWith("/cert/") || p.startsWith("/__app/")) return;

  if (req.mode === "navigate" || p === "/" || p === "/index.html" || p === "/manifest.webmanifest") {
    const key = (req.mode === "navigate" || p === "/index.html") ? "/" : p;
    event.respondWith(networkFirst(event, key));
    return;
  }

  if (p.startsWith("/icons/")) {
    event.respondWith(
      caches.match(req).then((hit) => hit || fetch(req).then((res) => {
        if (res && res.ok && res.type === "basic") {
          const copy = res.clone();
          caches.open(CACHE).then((cache) => cache.put(req, copy)).catch(() => {});
        }
        return res;
      }))
    );
  }
});
