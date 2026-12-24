"use strict";

// Keeps a copy of the page, so that it opens without a connection. The threads themselves are
// kept by the page.
const CACHE = "zed-remote-access";
const FILES = ["/", "/app.js", "/markdown.js", "/files.js", "/voice.js", "/controls.js", "/threads.js", "/recorder.js", "/manifest.json"];
const PATIENCE = 3000;

addEventListener("install", (event) => {
  event.waitUntil(caches.open(CACHE).then((cache) => cache.addAll(FILES)));
  skipWaiting();
});

addEventListener("activate", (event) => event.waitUntil(clients.claim()));

async function load(request, path) {
  const cache = await caches.open(CACHE);
  const update = fetch(request).then(async (response) => {
    if (!response.ok) throw new Error(`Status ${response.status}`);
    await cache.put(path, response.clone());
    return response;
  });
  const saved = await cache.match(path);
  if (!saved) return update;
  const slow = new Promise((resolve) => setTimeout(resolve, PATIENCE, saved));
  return Promise.race([update.catch(() => saved), slow]);
}

addEventListener("fetch", (event) => {
  const { origin, pathname } = new URL(event.request.url);
  if (event.request.method === "GET" && origin === location.origin && FILES.includes(pathname)) {
    event.respondWith(load(event.request, pathname));
  }
});
