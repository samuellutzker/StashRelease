// Stash service worker — makes the web UI an installable, offline-capable app.
//
// 1. App shell: the page, manifest and icons are cached, so the app opens offline. Navigations
//    are network-first (the server embeds the page, so an updated server shows up at once).
// 2. Share target: the manifest declares POST /share. The worker intercepts it, stores the shared
//    text/links/files in the IndexedDB outbox (the same one the page uses for offline changes) and
//    redirects to /?share=queued; the page then sends them. So sharing works even offline.
// API calls (/api/*) are never cached here — the page keeps its own offline copy of the item list.

const SHELL_CACHE = 'stash-shell-v1';
const SHELL = ['/', '/manifest.webmanifest', '/icons/icon-192.png', '/icons/icon-512.png', '/icons/apple-touch-icon.png'];

self.addEventListener('install', (event) => {
  event.waitUntil(caches.open(SHELL_CACHE).then((c) => c.addAll(SHELL)).then(() => self.skipWaiting()));
});

self.addEventListener('activate', (event) => {
  event.waitUntil(
    caches.keys()
      .then((keys) => Promise.all(keys.filter((k) => k.startsWith('stash-shell-') && k !== SHELL_CACHE).map((k) => caches.delete(k))))
      .then(() => self.clients.claim())
  );
});

self.addEventListener('fetch', (event) => {
  const req = event.request;
  const url = new URL(req.url);
  if (url.origin !== self.location.origin) return;

  if (req.method === 'POST' && url.pathname === '/share') {
    event.respondWith(handleShare(req));
    return;
  }
  if (req.method !== 'GET' || url.pathname.startsWith('/api/')) return;

  if (req.mode === 'navigate') {
    event.respondWith(
      fetch(req)
        .then((resp) => {
          if (resp.ok && url.pathname === '/') {
            const copy = resp.clone();
            caches.open(SHELL_CACHE).then((c) => c.put('/', copy));
          }
          return resp;
        })
        .catch(() => caches.match('/', { ignoreSearch: true }))
    );
    return;
  }
  if (SHELL.includes(url.pathname)) {
    // Stale-while-revalidate for the small static assets.
    event.respondWith(
      caches.match(req).then((cached) => {
        const net = fetch(req)
          .then((resp) => {
            if (resp.ok) caches.open(SHELL_CACHE).then((c) => c.put(req, resp.clone()));
            return resp;
          })
          .catch(() => cached);
        return cached || net;
      })
    );
  }
});

// ── Share target ────────────────────────────────────────────────────────────────

async function handleShare(req) {
  try {
    const form = await req.formData();
    const title = (form.get('title') || '').toString();
    const text = (form.get('text') || '').toString();
    const url = (form.get('url') || '').toString();
    const files = form.getAll('files').filter((f) => f && typeof f !== 'string' && f.size > 0);
    const now = Date.now();
    const ops = [];
    for (const f of files) {
      ops.push({ kind: 'upload', id: newId(), file: f, name: f.name || 'shared', mime: f.type || '', title: '', created_at: now });
    }
    const textOp = shareTextOp(title, text, url, files.length > 0, now);
    if (textOp) ops.push(textOp);
    for (const op of ops) await addOp(op);
    return Response.redirect('/?share=queued', 303);
  } catch (e) {
    return Response.redirect('/?share=error', 303);
  }
}

// Same rules as the server's /share handler (webapp.rs ingest_share): a URL becomes a link (the
// rest of the text is its title), other text a note, a lone title a note if nothing else came.
function shareTextOp(title, text, url, hadFiles, now) {
  const isUrl = (s) => /^https?:\/\/\S+$/i.test((s || '').trim());
  const firstLine = (s) => ((s || '').split('\n').find((l) => l.trim()) || '').trim().slice(0, 60);
  let link = isUrl(url) ? url.trim() : null;
  if (!link) {
    const m = text.match(/https?:\/\/\S+/i);
    if (m) link = m[0].replace(/[.,;:!?)\]}>"']+$/, '');
  }
  if (link) {
    const rest = text.replace(link, '');
    return { kind: 'create', id: newId(), content: link, title: title.trim() || firstLine(rest), type: 'link', created_at: now };
  }
  if (text.trim()) return { kind: 'create', id: newId(), content: text.trim(), title: title.trim(), type: 'text', created_at: now };
  if (!hadFiles && title.trim()) return { kind: 'create', id: newId(), content: title.trim(), title: '', type: 'text', created_at: now };
  return null;
}

function newId() {
  if (self.crypto && crypto.randomUUID) return crypto.randomUUID();
  const b = crypto.getRandomValues(new Uint8Array(16));
  b[6] = (b[6] & 15) | 64; b[8] = (b[8] & 63) | 128;
  const h = [...b].map((x) => x.toString(16).padStart(2, '0')).join('');
  return `${h.slice(0, 8)}-${h.slice(8, 12)}-${h.slice(12, 16)}-${h.slice(16, 20)}-${h.slice(20)}`;
}

// Same database/schema as the page (index.html, "Local storage").
function openDb() {
  return new Promise((resolve, reject) => {
    const r = indexedDB.open('stash', 1);
    r.onupgradeneeded = () => {
      const d = r.result;
      if (!d.objectStoreNames.contains('outbox')) d.createObjectStore('outbox', { keyPath: 'key', autoIncrement: true });
      if (!d.objectStoreNames.contains('kv')) d.createObjectStore('kv');
    };
    r.onsuccess = () => resolve(r.result);
    r.onerror = () => reject(r.error);
  });
}

async function addOp(op) {
  const db = await openDb();
  await new Promise((resolve, reject) => {
    const t = db.transaction('outbox', 'readwrite');
    t.objectStore('outbox').add(op);
    t.oncomplete = resolve;
    t.onerror = () => reject(t.error);
    t.onabort = () => reject(t.error);
  });
  db.close();
}
