const CACHE = "hisyocode-shell-__HISYOCODE_VERSION__-9";
const ASSETS = [
  "/", "/webapp/startup.js", "/webapp/app.js", "/webapp/markdown.js", "/webapp/images.js", "/webapp/workspace.js", "/webapp/app.css", "/webapp/manifest.webmanifest",
  "/webapp/settings.js", "/webapp/icon-192.png", "/webapp/icon-512.png",
];

self.addEventListener("install", event => {
  event.waitUntil(caches.open(CACHE).then(cache => cache.addAll(ASSETS)).then(() => self.skipWaiting()));
});

self.addEventListener("activate", event => {
  event.waitUntil(caches.keys().then(keys => Promise.all(
    keys.filter(key => key.startsWith("hisyocode-shell-") && key !== CACHE)
      .map(key => caches.delete(key))
  )).then(() => self.clients.claim()));
});

self.addEventListener("fetch", event => {
  const url = new URL(event.request.url);
  if (event.request.method !== "GET" || url.origin !== location.origin ||
      url.search || !ASSETS.includes(url.pathname)) return;
  event.respondWith(fetch(event.request).catch(async () => {
    const cache = await caches.open(CACHE);
    return (await cache.match(url.pathname)) || Response.error();
  }));
});

self.addEventListener("push", event => {
  const notice = event.data?.json();
  if (!notice) return;
  event.waitUntil(self.registration.showNotification(notice.title, {
    body: notice.body,
    icon: "/webapp/icon-192.png",
    tag: notice.threadKey,
    data: { threadKey: notice.threadKey, threadId: notice.threadId },
  }));
});

self.addEventListener("notificationclick", event => {
  event.notification.close();
  const { threadKey, threadId } = event.notification.data;
  const route = new URLSearchParams({ thread: threadKey });
  if (threadId) route.set("id", threadId);
  const url = "/#" + route;
  event.waitUntil((async () => {
    const windows = await clients.matchAll({ type: "window", includeUncontrolled: true });
    const app = windows.find(client => new URL(client.url).pathname === "/");
    if (app) {
      app.postMessage({ route: url });
      await app.focus();
    } else {
      await clients.openWindow(url);
    }
  })());
});
