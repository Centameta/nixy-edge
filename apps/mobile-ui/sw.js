// Service worker for the Nixy Mobile Gateway PWA.
//
// Precaches the app shell (files that exist verbatim in the built dist/) so
// the app opens offline, and never touches /api/* — live telemetry and config
// are always fetched straight from the local mobile gateway.
//
// The page itself comes from the gateway whenever it answers, so an update of
// the gateway shows at once; the saved copy is only for when it does not.
// Trunk puts a hash in the names of its JS, CSS and WASM bundles, so a saved
// bundle can never be out of date and is served without asking.
const SHELL_CACHE = "nixy-mobile-shell-v3";
const SHELL_URLS = [
  "/",
  "/index.html",
  "/manifest.webmanifest",
  "/icons/icon-192.png",
  "/icons/icon-512.png",
];

self.addEventListener("install", (event) => {
  event.waitUntil(
    caches
      .open(SHELL_CACHE)
      .then((cache) => cache.addAll(SHELL_URLS))
      // Replace a worker that still serves an old page.
      .then(() => self.skipWaiting())
  );
});

self.addEventListener("activate", (event) => {
  event.waitUntil(
    caches
      .keys()
      .then((keys) =>
        Promise.all(
          keys
            .filter((key) => key !== SHELL_CACHE)
            .map((key) => caches.delete(key))
        )
      )
      .then(() => self.clients.claim())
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

  const isShell =
    event.request.mode === "navigate" || SHELL_URLS.includes(url.pathname);
  event.respondWith(
    isShell
      ? fetchAndSave(event.request).catch(() => fromCache(event.request))
      : caches
          .match(event.request)
          .then((cached) => cached || fetchAndSave(event.request))
  );
});

async function fetchAndSave(request) {
  // "no-cache" makes the browser ask the gateway whether its copy is current.
  const response = await fetch(request, { cache: "no-cache" });
  if (response.ok && response.type === "basic") {
    const cache = await caches.open(SHELL_CACHE);
    await cache.put(request, response.clone());
  }
  return response;
}

async function fromCache(request) {
  const cached = await caches.match(request);
  return cached || Response.error();
}
