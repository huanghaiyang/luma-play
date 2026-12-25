/* LumaPlay service worker: installable PWA shell with stale-while-revalidate.
   API, WebSocket and recordings are never cached so a stale stream/UI can never be served. */
const CACHE = 'lumaplay-shell-v4';
const SHELL = [
  '/',
  '/assets/app.js',
  '/assets/opus-decoder.min.js',
  '/assets/style.css',
  '/favicon.svg',
  '/manifest.webmanifest',
  '/icon-192.png',
  '/icon-512.png',
  '/apple-touch-icon.png',
];

self.addEventListener('install', (event) => {
  event.waitUntil(
    caches.open(CACHE)
      .then((cache) => cache.addAll(SHELL))
      .catch(() => {})
      .then(() => self.skipWaiting())
  );
});

self.addEventListener('activate', (event) => {
  event.waitUntil(
    caches.keys()
      .then((keys) => Promise.all(keys.filter((k) => k !== CACHE).map((k) => caches.delete(k))))
      .then(() => self.clients.claim())
  );
});

self.addEventListener('fetch', (event) => {
  const req = event.request;
  if (req.method !== 'GET') return;
  const url = new URL(req.url);
  if (url.origin !== self.location.origin) return;
  // Streams, APIs, input sockets and recording downloads always go straight to the host.
  if (url.pathname.startsWith('/api/')) return;

  const isDocument = req.mode === 'navigate' || url.pathname === '/';
  event.respondWith((async () => {
    const cache = await caches.open(CACHE);
    const cached = await cache.match(req, { ignoreSearch: isDocument });
    const network = fetch(req)
      .then((res) => {
        if (res && res.ok && res.type === 'basic') {
          cache.put(req, res.clone()).catch(() => {});
        }
        return res;
      })
      .catch(() => cached);
    return cached || network;
  })());
});