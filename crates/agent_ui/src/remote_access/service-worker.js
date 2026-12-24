"use strict";

// Keeps a copy of the page, so that it opens without a connection. The threads themselves are
// kept by the page.
const CACHE = "zed-remote-access";
const FILES = ["/", "/app.js", "/markdown.js", "/files.js", "/voice.js", "/controls.js", "/threads.js", "/notifications.js", "/icon-192.png", "/recorder.js", "/manifest.json"];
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

// Every message has to show something: Safari ends the subscription otherwise.
addEventListener("push", (event) => {
  let alert = {};
  try {
    alert = event.data.json();
  } catch (error) {
    console.warn("Zed sent a notification that can’t be read.", error);
  }
  const { title = "Threads", body = "Something happened in Zed.", thread = null } = alert;
  const options = { body, tag: thread ?? "zed", renotify: true, icon: "/icon-192.png", data: { thread } };
  event.waitUntil(registration.showNotification(title, options));
});

async function openThread(thread) {
  const pages = await clients.matchAll({ type: "window", includeUncontrolled: true });
  const page = pages.find((page) => page.focused) ?? pages.find((page) => page.visibilityState === "visible") ?? pages[0];
  if (!page) return clients.openWindow(thread ? `/#${thread}` : "/");
  if (thread) page.postMessage({ open: thread });
  return page.focus();
}

addEventListener("notificationclick", (event) => {
  event.notification.close();
  event.waitUntil(openThread(event.notification.data?.thread));
});
