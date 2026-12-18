// The Account Portal's service worker: shows browser notifications (Web Push, DESIGN §2.10).
// A message is a notification as the page has it, encrypted for this browser by the portal; it
// comes through the push service of the browser's maker, so it arrives wherever the browser
// is, inside the network or out. A click opens the portal at the address the message names.
/* global noticeTextFor */
importScripts('/assets/notice.js');

self.addEventListener('install', () => self.skipWaiting());
self.addEventListener('activate', (e) => e.waitUntil(self.clients.claim()));

self.addEventListener('push', (e) => {
  let n = {};
  try { n = e.data ? e.data.json() : {}; } catch { n = {}; }
  const lang = n.lang === 'en' ? 'en' : 'zh';
  let body = '';
  try { body = n.kind ? noticeTextFor(lang, n) : ''; } catch { body = ''; }
  if (!body || body === n.kind) body = lang === 'en' ? 'You have a new notification.' : '你有新的通知。';
  e.waitUntil(self.registration.showNotification('Account Portal', {
    body,
    tag: n.id ? `portal-${n.id}` : undefined,
    data: { url: n.url || '/' },
  }));
});

self.addEventListener('notificationclick', (e) => {
  e.notification.close();
  const url = new URL((e.notification.data && e.notification.data.url) || '/', self.location.origin).href;
  e.waitUntil((async () => {
    const open = await self.clients.matchAll({ type: 'window', includeUncontrolled: true });
    const same = open.find((w) => w.url.split('#')[0] === url.split('#')[0]);
    if (same) {
      await same.focus();
      if (same.navigate) await same.navigate(url).catch(() => null);
      return;
    }
    await self.clients.openWindow(url);
  })());
});
