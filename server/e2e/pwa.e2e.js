// End-to-end test of the Stash web app (PWA) against a running server.
// Usage: node pwa.e2e.js <base-url> <password> <screenshot-dir>   (or ./run.sh, which starts a server)
// Needs Playwright with Chromium. Runs a phone-sized (Pixel 7) Chromium against http://localhost,
// which browsers treat as a secure context, so the service worker and install checks work.
const { chromium, devices } = require('playwright');
const assert = require('assert');
const zlib = require('zlib');

// A w×h PNG with a red left half and a blue right half (enough to check a real thumbnail).
function png(w, h) {
  const crcTable = Array.from({ length: 256 }, (_, n) => { let c = n; for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1; return c >>> 0; });
  const crc = (buf) => { let c = 0xffffffff; for (const b of buf) c = crcTable[(c ^ b) & 0xff] ^ (c >>> 8); return (c ^ 0xffffffff) >>> 0; };
  const chunk = (type, data) => { const t = Buffer.from(type); const len = Buffer.alloc(4); len.writeUInt32BE(data.length); const c = Buffer.alloc(4); c.writeUInt32BE(crc(Buffer.concat([t, data]))); return Buffer.concat([len, t, data, c]); };
  const ihdr = Buffer.alloc(13); ihdr.writeUInt32BE(w, 0); ihdr.writeUInt32BE(h, 4); ihdr[8] = 8; ihdr[9] = 2;
  const raw = Buffer.alloc((w * 3 + 1) * h);
  for (let y = 0; y < h; y++) for (let x = 0; x < w; x++) { const o = y * (w * 3 + 1) + 1 + x * 3; if (x < w / 2) raw[o] = 220; else raw[o + 2] = 220; }
  return Buffer.concat([Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]), chunk('IHDR', ihdr), chunk('IDAT', zlib.deflateSync(raw)), chunk('IEND', Buffer.alloc(0))]);
}
// 2 s of a 440 Hz tone as 8 kHz mono 16-bit WAV.
function wav() {
  const rate = 8000, n = rate * 2, data = Buffer.alloc(n * 2);
  for (let i = 0; i < n; i++) data.writeInt16LE(Math.round(8000 * Math.sin((2 * Math.PI * 440 * i) / rate)), i * 2);
  const h = Buffer.alloc(44);
  h.write('RIFF', 0); h.writeUInt32LE(36 + data.length, 4); h.write('WAVE', 8); h.write('fmt ', 12); h.writeUInt32LE(16, 16);
  h.writeUInt16LE(1, 20); h.writeUInt16LE(1, 22); h.writeUInt32LE(rate, 24); h.writeUInt32LE(rate * 2, 28); h.writeUInt16LE(2, 32); h.writeUInt16LE(16, 34);
  h.write('data', 36); h.writeUInt32LE(data.length, 40);
  return Buffer.concat([h, data]);
}

const [BASE, PW, SHOTS] = process.argv.slice(2);
const log = (...a) => console.log('•', ...a);

let page;
async function noOverflow(where) {
  const [sw, vw] = await page.evaluate(() => [document.documentElement.scrollWidth, window.innerWidth]);
  assert.ok(sw <= vw, `horizontal overflow at ${where}: page ${sw}px > viewport ${vw}px`);
}

async function api(ctx, path) {
  const r = await ctx.request.get(BASE + path);
  assert.strictEqual(r.status(), 200, path + ' → ' + r.status());
  return r.json();
}

(async () => {
  const browser = await chromium.launch({ args: ['--no-proxy-server'] });
  const ctx = await browser.newContext({ ...devices['Pixel 7'] });
  page = await ctx.newPage();
  const errors = [];
  page.on('pageerror', (e) => errors.push(String(e)));
  page.on('console', (m) => { if (process.env.E2E_VERBOSE) console.log('console', m.type(), m.text()); if (m.type() === 'error' && !/Failed to load resource|ERR_INTERNET_DISCONNECTED/.test(m.text())) errors.push(m.text()); });

  // ── Installability (Chrome's own check) ──
  await page.goto(BASE + '/');
  const cdp = await ctx.newCDPSession(page);
  const man = await cdp.send('Page.getAppManifest');
  assert.deepStrictEqual(man.errors, [], 'manifest parse errors: ' + JSON.stringify(man.errors));
  log('manifest parsed by Chrome without errors');

  // ── Login ──
  await page.fill('#pw', PW);
  await page.click('#login-btn');
  await page.waitForSelector('#app.on');
  await page.evaluate(() => navigator.serviceWorker.ready);
  await page.reload(); // now controlled by the service worker
  await page.waitForSelector('#app.on');
  assert.ok(await page.evaluate(() => !!navigator.serviceWorker.controller), 'page must be controlled by the SW');
  const inst = await cdp.send('Page.getInstallabilityErrors').catch(() => ({ installabilityErrors: [] }));
  const instErrs = (inst.installabilityErrors || []).map((e) => e.errorId);
  assert.deepStrictEqual(instErrs, [], 'installability errors: ' + instErrs.join(','));
  log('service worker active and controlling; Chrome reports the app installable');

  // ── Composer: a link and a note ──
  async function compose(content, title) {
    await page.click('#new-btn');
    await page.fill('#c-content', content);
    if (title) await page.fill('#c-title', title);
    await page.click('#c-save');
  }
  await compose('https://example.com/article', 'An article');
  await compose('Shopping list\neggs\nmilk');
  await page.waitForFunction(() => document.querySelectorAll('.card').length === 2 && !document.querySelector('.badge.pend'));
  let server = await api(ctx, '/api/items');
  assert.strictEqual(server.length, 2);
  assert.ok(server.some((i) => i.type === 'link' && i.title === 'An article'));
  log('composer created a link and a note on the server');

  // ── Pin + edit through the detail view ──
  await page.click('.card:has-text("Shopping list")');
  await page.click('#m-actions >> text=Pin');
  await page.waitForFunction(() => !document.querySelector('.badge.pend'));
  await page.click('.card:has-text("Shopping list")');
  await page.click('#m-actions >> text=Edit');
  await page.fill('#m-content input', 'Groceries');
  await page.click('#m-actions >> text=Save');
  await page.waitForFunction(() => !document.querySelector('.badge.pend') && document.body.innerText.includes('Groceries'));
  server = await api(ctx, '/api/items');
  const note = server.find((i) => i.type === 'text');
  assert.strictEqual(note.title, 'Groceries');
  assert.strictEqual(note.is_pinned, true);
  log('pin and edit reached the server');
  await noOverflow('list');
  await page.screenshot({ path: SHOTS + '/1-list.png' });

  // ── Offline: create + delete are queued, survive a reload, sync when back ──
  await ctx.setOffline(true);
  await page.evaluate(() => window.dispatchEvent(new Event('offline')));
  await compose('written on the train');
  await page.click('.card:has-text("An article")');
  await noOverflow('offline detail view');
  page.once('dialog', (d) => d.accept());
  await page.click('#m-actions >> text=Delete');
  await page.waitForFunction(() => document.querySelector('#connstat').innerText.includes('offline') && document.querySelector('.badge.pend'));
  await page.waitForSelector('.card:has-text("An article")', { state: 'detached', timeout: 5000 });
  await noOverflow('offline list');
  await page.screenshot({ path: SHOTS + '/2-offline-pending.png' });
  await page.reload(); // served by the service worker from cache
  await page.waitForSelector('.card:has-text("written on the train") .badge.pend');
  assert.ok(!(await page.isVisible('.card:has-text("An article")')));
  server = null;
  log('offline: changes queued, shown as pending, and kept across a reload (app shell from cache)');

  await ctx.setOffline(false);
  await page.evaluate(() => window.dispatchEvent(new Event('online')));
  await page.waitForFunction(() => !document.querySelector('.badge.pend'), null, { timeout: 15000 });
  server = await api(ctx, '/api/items');
  assert.ok(server.some((i) => i.content === 'written on the train'), 'offline note synced');
  assert.ok(!server.some((i) => i.title === 'An article'), 'offline delete synced');
  log('back online: outbox flushed to the server');

  // ── Share target (what Android's share sheet does), online and offline ──
  async function share(fields, fileName) {
    await page.evaluate(({ fields, fileName }) => {
      const f = document.createElement('form');
      f.method = 'POST'; f.action = '/share'; f.enctype = 'multipart/form-data';
      for (const [k, v] of Object.entries(fields)) { const i = document.createElement('input'); i.name = k; i.value = v; f.appendChild(i); }
      if (fileName) {
        const i = document.createElement('input'); i.type = 'file'; i.name = 'files';
        const dt = new DataTransfer();
        dt.items.add(new File(['hello from a shared file'], fileName, { type: 'text/plain' }));
        i.files = dt.files; f.appendChild(i);
      }
      document.body.appendChild(f); f.submit();
    }, { fields, fileName });
    await page.waitForURL(BASE + '/');
  }
  await share({ title: '', text: 'Must watch https://www.youtube.com/watch?v=abc123', url: '' }, 'notes.txt');
  await page.waitForFunction(() => document.body.innerText.includes('Must watch') && !document.querySelector('.badge.pend'), null, { timeout: 15000 });
  server = await api(ctx, '/api/items');
  const shared = server.find((i) => i.type === 'link' && i.content === 'https://www.youtube.com/watch?v=abc123');
  assert.ok(shared && shared.title === 'Must watch', 'shared link with title: ' + JSON.stringify(shared));
  assert.ok(server.some((i) => i.content === 'hello from a shared file'), 'shared .txt became a note');
  log('share target: link (URL extracted from text) + file saved');

  await ctx.setOffline(true);
  await share({ title: 'Offline share', text: 'saved without a connection', url: '' });
  await page.waitForSelector('.card:has-text("Offline share") .badge.pend', { timeout: 8000 });
  await page.screenshot({ path: SHOTS + '/3-shared-offline.png' });
  await ctx.setOffline(false);
  await page.evaluate(() => window.dispatchEvent(new Event('online')));
  await page.waitForFunction(() => !document.querySelector('.badge.pend'), null, { timeout: 15000 });
  server = await api(ctx, '/api/items');
  assert.ok(server.some((i) => i.content === 'saved without a connection' && i.title === 'Offline share'));
  log('share target works offline (service worker → outbox) and syncs later');

  // ── Thumbnails, image preview, audio player ──
  async function serverItem(pred, what) {
    for (let i = 0; i < 60; i++) {
      const it = (await api(ctx, '/api/items')).find(pred);
      if (it) return it;
      await page.waitForTimeout(250);
    }
    throw new Error('not on the server: ' + what);
  }
  await page.setInputFiles('#upload-input', { name: 'holiday.png', mimeType: 'image/png', buffer: png(640, 360) });
  const photo = await serverItem((i) => i.content === 'holiday.png' && i.has_file, 'uploaded photo');
  assert.ok(photo.thumbnail_b64.length > 200, 'uploaded image got a thumbnail from the browser');
  await page.waitForSelector('.card:has-text("holiday.png") .card-tile img');

  // Shared through the share sheet (service worker → outbox → upload).
  const pngB64 = png(300, 500).toString('base64');
  await page.evaluate((b64) => {
    const f = document.createElement('form');
    f.method = 'POST'; f.action = '/share'; f.enctype = 'multipart/form-data';
    const i = document.createElement('input'); i.type = 'file'; i.name = 'files';
    const bytes = Uint8Array.from(atob(b64), (c) => c.charCodeAt(0));
    const dt = new DataTransfer(); dt.items.add(new File([bytes], 'shared-photo.png', { type: 'image/png' }));
    i.files = dt.files; f.appendChild(i); document.body.appendChild(f); f.submit();
  }, pngB64);
  await page.waitForURL(BASE + '/');
  const sharedPhoto = await serverItem((i) => i.content === 'shared-photo.png' && i.has_file, 'shared photo');
  assert.ok(sharedPhoto.thumbnail_b64.length > 200, 'shared image got a thumbnail');
  log('thumbnails made for an uploaded and a shared image');

  await page.click('.card:has-text("shared-photo.png")');
  await page.waitForFunction(() => { const i = document.querySelector('#m-media img'); return i && i.complete && i.naturalWidth === 300; });
  await noOverflow('image preview');
  await page.screenshot({ path: SHOTS + '/6-image-preview.png' });
  await page.click('#m-media img');
  await page.waitForSelector('#lightbox.on img');
  await page.click('#lightbox');
  await page.click('.mclose');
  log('image preview in the detail view, full screen on tap');

  const ranges = [];
  page.on('request', (r) => { if (r.url().includes('/api/file/') && r.headers()['range']) ranges.push(r.headers()['range']); });
  await page.setInputFiles('#upload-input', { name: 'voice-memo.wav', mimeType: 'audio/wav', buffer: wav() });
  await serverItem((i) => i.content === 'voice-memo.wav' && i.has_file, 'audio');
  await page.waitForSelector('.card:has-text("voice-memo.wav")');
  await page.click('.card:has-text("voice-memo.wav")');
  await page.waitForFunction(() => { const a = document.querySelector('#m-media audio'); return a && a.readyState >= 1 && Math.abs(a.duration - 2) < 0.1; }, null, { timeout: 10000 });
  await page.evaluate(() => { const a = document.querySelector('#m-media audio'); a.currentTime = 1.5; });
  await page.waitForFunction(() => { const a = document.querySelector('#m-media audio'); return a.currentTime >= 1.4 && !a.seeking; });
  await page.screenshot({ path: SHOTS + '/7-audio-player.png' });
  await page.click('.mclose');
  assert.strictEqual(await page.$('#m-media audio'), null, 'closing the sheet stops the player');
  assert.ok(ranges.length > 0, 'the player used byte-range requests');
  log('audio player loads, seeks (range requests) and stops on close');

  // ── Settings: share token ──
  await page.click('#settings-btn');
  await page.click('#s-token-new');
  await page.waitForSelector('#s-token-out', { state: 'visible' });
  const token = (await page.textContent('#s-token')).trim();
  assert.ok(token.startsWith('stash_'));
  await page.screenshot({ path: SHOTS + '/4-settings-token.png', fullPage: false });
  const r = await ctx.request.post(BASE + '/api/share', {
    headers: { Authorization: 'Bearer ' + token },
    multipart: { text: 'from an iOS Shortcut' },
  });
  assert.strictEqual(r.status(), 200);
  log('share token created in Settings works for POST /api/share (the iOS Shortcut path)');

  // Composer screenshot for the docs.
  await page.click('#back-btn');
  await page.click('#new-btn');
  await page.fill('#c-content', 'https://example.org/recipe');
  await page.screenshot({ path: SHOTS + '/5-composer.png' });


  // ── Security: headers, cross-site refusal, sign out all browsers, sign out ──
  const head = await ctx.request.get(BASE + '/');
  assert.strictEqual(head.headers()['x-frame-options'], 'DENY');
  assert.ok(head.headers()['content-security-policy'].includes("frame-ancestors 'none'"));
  const xsite = await ctx.request.post(BASE + '/api/restart', { headers: { Origin: 'https://evil.example' } });
  assert.strictEqual(xsite.status(), 403, 'cross-site POST must be refused');

  const other = await browser.newContext({ ...devices['Pixel 7'] });
  const otherPage = await other.newPage();
  await otherPage.goto(BASE + '/');
  await otherPage.fill('#pw', PW);
  await otherPage.click('#login-btn');
  await otherPage.waitForSelector('#app.on');

  await page.reload();
  await page.waitForSelector('#app.on');
  await page.click('#settings-btn');
  page.once('dialog', (d) => d.accept());
  await page.click('#logout-all');
  await page.waitForFunction(() => document.getElementById('sess-status').innerText.includes('signed out'));
  assert.strictEqual((await ctx.request.get(BASE + '/api/items')).status(), 200, 'this browser stays signed in');
  assert.strictEqual((await other.request.get(BASE + '/api/items')).status(), 401, 'the other browser is signed out');
  await other.close();

  await page.click('#logout');
  await page.waitForSelector('#login', { state: 'visible' });
  assert.strictEqual((await ctx.request.get(BASE + '/api/items')).status(), 401, 'signed out');
  log('security headers set, cross-site POST refused, sign out (all) works');

  assert.deepStrictEqual(errors, [], 'page errors: ' + errors.join(' | '));
  log('no JavaScript errors (incl. no CSP violations)');
  await browser.close();
  console.log('E2E OK');
})().catch((e) => { console.error('E2E FAILED:', e); process.exit(1); });
