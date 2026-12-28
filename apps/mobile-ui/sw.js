// Service worker for the Nixy Mobile Gateway PWA.
//
// Precaches the app shell (files that exist verbatim in the built dist/) so
// the app opens offline, and never touches /api/* — live telemetry and config
// are always fetched straight from the local mobile gateway. Trunk's hashed
// JS/CSS/WASM bundles are cached on first load by the same-origin fetch
// handler below.
const SHELL_CACHE = "nixy-mobile-shell-v2";
const SHELL_URLS = [
  "/",
  "/index.html",
  "/manifest.webmanifest",
  "/icons/icon-192.png",
  "/icons/icon-512.png",
];

self.addEventListener("install", (event) => {
  event.waitUntil(
    caches.open(SHELL_CACHE).then((cache) => cache.addAll(SHELL_URLS))
  );
});

self.addEventListener("activate", (event) => {
  event.waitUntil(
    caches.keys().then((keys) =>
      Promise.all(
        keys
          .filter((key) => key !== SHELL_CACHE)
          .map((key) => caches.delete(key))
      )
    )
  );
});

self.addEventListener("fetch", (event) => {
  const url = new URL(event.request.url);

  // Never cache or intercept the local API; let the browser reach it directly.
  if (url.pathname.startsWith("/api/")) {
    return;
  }

  // Same-origin GETs only.
  if (event.request.method !== "GET" || url.origin !== self.location.origin) {
    return;
  }

  event.respondWith(
    caches.match(event.request).then((cached) => {
      if (cached) {
        return cached;
      }
      return fetch(event.request).then((response) => {
        if (response.ok && response.type === "basic") {
          const copy = response.clone();
          caches.open(SHELL_CACHE).then((cache) => {
            cache.put(event.request, copy);
          });
        }
        return response;
      });
    })
  );
});
