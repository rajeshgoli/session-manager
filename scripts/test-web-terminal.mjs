// Terminal page in a browser (spec 1782 G1-G4): switcher, keys only on phones, route and round trip.
// Run with node --test; install playwright or set PLAYWRIGHT_MODULE to its entry point.
// Set SHOTS_DIR to also save the 1440/390 px, light/dark, 15/19 px screenshots there.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFile, mkdir } from 'node:fs/promises';
const SHOTS = process.env.SHOTS_DIR;
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || 'playwright');
const assets = new URL('../crates/sm-server/src/web/', import.meta.url);
const ORIGIN = 'https://sm.example.com';
const shell = `<!doctype html><html data-theme="system"><head><meta name="viewport" content="width=device-width,initial-scale=1">
<script>document.documentElement.style.fontSize=(Number(localStorage.getItem("sm-text-size"))||15)+"px"</script>
<link rel="stylesheet" href="/assets/app.css"><link rel="stylesheet" href="/assets/vendor/xterm.css">
<script type="importmap">{"imports":{"preact":"/assets/vendor/preact.module.js","preact/hooks":"/assets/vendor/hooks.module.js","htm":"/assets/vendor/htm.module.js"}}</script>
<script id="sm-config" type="application/json">{"inbox_token":"fixture","refresh_seconds":3}</script>
<script type="module" src="/assets/app.js"></script></head><body><div id="app"></div></body></html>`;

const ago = (minutes) => new Date(Date.now() - minutes * 60000).toISOString();
const noJobs = { running: 0, waiting: 0, review: null, text: 'No jobs', tone: null };
const agent = (name, provider, section, key, facts, extra = {}) => ({
  id: name, name, provider, repo: '/Users/rajesh/projects/session-manager', state: facts.agent?.state === 'working' ? 'working' : 'idle',
  claims: [], context_percent: 30, jobs: [], waiting_on: [], docs: [],
  attention: { section, reason: null, order_key: key },
  facts: { agent: { state: 'idle', since: ago(5) }, jobs: noJobs, you: null, finished: null, ...facts },
  ...extra,
});
function fixture() {
  return [
    agent('sm-1726-engineer', 'codex-fork', 'you', ago(7), {
      you: { kind: 'message', since: ago(7), text: 'one manual Chrome check: please open any terminal in Chrome', more: 0, dismissible: true },
    }),
    agent('far-1855', 'claude', 'finished', '8240483139', {
      finished: { at: ago(286), text: '1855 done and closed: 68 views built', read: false },
    }),
    agent('iter8-run', 'claude', 'moving', '8240469479', {
      jobs: { running: 2, waiting: 0, review: null, text: '2 running · 2h 56m', tone: 'green' },
    }, { remote_control: { url: 'https://claude.ai/code/session_run' } }),
    agent('sm-1776', 'codex-fork', 'moving', '8240469100', { agent: { state: 'working', since: ago(1) } }),
    // A paired reviewer mid-round with no queue jobs: its row shows the round, not "Idle".
    agent('sm-reviewer', 'codex', 'waiting', ago(12), {}, {
      paired_reviewer: { request_state: 'reviewing', pr_number: 1862, author_name: 'sm-1797', round: 1 },
    }),
    ...['sm-1768', 'sm-1727', 'sm-scout'].map((name, i) => agent(name, 'claude', 'idle', `1824046${9600 + i}`, { agent: { state: 'idle', since: ago(11 + i * 30) } })),
  ];
}

// A stand-in for the bridge: attaches on auth, writes a prompt, answers pings.
// `window.failDirect` makes a direct socket close before it attaches.
function fakeSocket() {
  window.sockets = [];
  window.WebSocket = class {
    static OPEN = 1;
    constructor(url) {
      this.url = url; this.readyState = 0; this.sent = [];
      window.sockets.push(this);
      setTimeout(() => {
        if (window.failDirect && url.startsWith('ws://localhost:8420')) { this.readyState = 3; this.onclose({ code: 1006 }); return; }
        this.readyState = 1; this.onopen();
      }, 5);
    }
    send(text) {
      const frame = JSON.parse(text);
      this.sent.push(frame);
      const reply = (f, ms) => setTimeout(() => this.readyState === 1 && this.onmessage({ data: JSON.stringify(f) }), ms);
      if (frame.type === 'auth') {
        reply({ type: 'status', state: 'attached' }, 5);
        reply({ type: 'output', sequence: 1, data: btoa(window.termOutput || 'rajesh@studio ~ % ') }, 10);
        if (window.termOutput2) reply({ type: 'output', sequence: 2, data: btoa(window.termOutput2) }, 30);
      }
      if (frame.type === 'ping') reply({ type: 'pong', id: frame.id }, this.url.startsWith('ws://localhost') ? 2 : 40);
    }
    close() { this.readyState = 3; }
  };
}

async function open(browser, { viewport, colorScheme = 'light', size = 15, instance = 'inst-1', failDirect = false, touch = false }) {
  const context = await browser.newContext({ viewport, colorScheme, hasTouch: touch, isMobile: touch });
  const page = await context.newPage();
  await page.addInitScript((value) => localStorage.setItem('sm-text-size', String(value)), size);
  await page.addInitScript(fakeSocket);
  if (failDirect) await page.addInitScript(() => { window.failDirect = true; });
  const errors = [];
  page.on('pageerror', (error) => errors.push(error.message));
  const state = { sessions: fixture(), answered: [], retired: [], renamed: [], tickets: 0, images: [] };
  await page.route('**/*', async (route) => {
    const request = route.request();
    const url = new URL(request.url());
    if (url.origin === 'http://localhost:8420' && url.pathname === '/client/terminal/probe') {
      return route.fulfill({ json: { instance }, headers: { 'access-control-allow-origin': ORIGIN, vary: 'Origin' } });
    }
    if (url.origin !== ORIGIN) return route.abort();
    if (url.pathname.startsWith('/assets/')) {
      const file = url.pathname.slice('/assets/'.length);
      return route.fulfill({ body: await readFile(new URL(file, assets)), contentType: file.endsWith('.css') ? 'text/css' : 'text/javascript' });
    }
    if (request.isNavigationRequest()) return route.fulfill({ body: shell, contentType: 'text/html' });
    if (/\/terminal-images$/.test(url.pathname)) {
      state.images.push(request.postDataJSON());
      return route.fulfill({ json: { path: '/tmp/agent/pasted-images/paste-test.png' } });
    }
    if (/\/browser-attach-ticket$/.test(url.pathname)) {
      state.tickets += 1;
      return route.fulfill({ json: {
        ticket_id: `t${state.tickets}`, ticket_secret: 's', ws_url: '/client/terminal', server_instance: 'inst-1',
        direct: [{ url: 'ws://localhost:8420/client/terminal', probe: 'http://localhost:8420/client/terminal/probe' }],
      } });
    }
    const answer = /^\/sessions\/([^/]+)\/needs-you\/answered$/.exec(url.pathname);
    if (answer && request.method() === 'POST') {
      const id = decodeURIComponent(answer[1]);
      state.answered.push(id);
      state.sessions = state.sessions.map((s) => (s.id === id ? { ...s, facts: { ...s.facts, you: null }, attention: { section: 'idle', reason: null, order_key: '0' } } : s));
      return route.fulfill({ json: { facts: null } });
    }
    const retire = /^\/sessions\/([^/]+)\/retire$/.exec(url.pathname);
    if (retire && request.method() === 'POST') {
      const id = decodeURIComponent(retire[1]);
      state.retired.push({ id, body: request.postDataJSON() });
      state.sessions = state.sessions.filter((s) => s.id !== id);
      return route.fulfill({ json: {} });
    }
    const rename = /^\/sessions\/([^/]+)$/.exec(url.pathname);
    if (rename && request.method() === 'PATCH') {
      const id = decodeURIComponent(rename[1]);
      const name = request.postDataJSON().friendly_name;
      state.renamed.push({ id, name });
      state.sessions = state.sessions.map((s) => (s.id === id ? { ...s, name } : s));
      return route.fulfill({ json: {} });
    }
    if (url.pathname === '/client/board') return route.fulfill({ json: { lanes: [], other: [] } });
    if (url.pathname === '/watch/state') return route.fulfill({ json: { sessions: state.sessions, counts: {} } });
    return route.fulfill({ json: {} });
  });
  return { context, page, errors, state };
}

const rows = (page) => page.locator('.sw-row .sw-nm').allInnerTexts();
// The phone bar prints the route; the desktop bar keeps it in the name's tooltip (#2242).
const routeShown = (page) => page.evaluate(() => document.querySelector('.term-route')?.textContent
  ?? (document.querySelector('.term-who')?.title || '').split(' · ').slice(-2).join(' · '));
const routeTimed = (page) => page.waitForFunction(() => /ms$/.test(document.querySelector('.term-route')?.textContent
  ?? document.querySelector('.term-who')?.title ?? ''));

test('desktop and phone image paste uploads once and types only a bracketed absolute path', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    for (const viewport of [{ width: 1440, height: 900 }, { width: 390, height: 844 }]) {
      const { context, page, state, errors } = await open(browser, { viewport, touch: viewport.width < 900 });
      await page.goto(`${ORIGIN}/terminal/sm-1776`);
      await page.locator('.term-page[data-connection="Live"]').waitFor();
      await page.evaluate(() => {
        const data = new DataTransfer();
        data.items.add(new File([new Uint8Array([137,80,78,71,13,10,26,10])], 'clipboard.png', { type: 'image/png' }));
        data.setData('text/plain', 'unwanted accompanying clipboard text');
        document.querySelector('.xterm-helper-textarea').dispatchEvent(new ClipboardEvent('paste', { clipboardData: data, bubbles: true, cancelable: true }));
      });
      await page.waitForFunction(() => window.sockets.some(ws => ws.sent.some(frame => frame.type === 'input' && frame.data.includes('paste-test.png'))));
      assert.equal(state.images.length, 1);
      assert.equal(state.images[0].mime, 'image/png');
      assert.equal(state.images[0].data, 'iVBORw0KGgo=');
      const input = await page.evaluate(() => window.sockets.flatMap(ws => ws.sent).filter(frame => frame.type === 'input').map(frame => frame.data).join(''));
      assert.equal(input, '\x1b[200~/tmp/agent/pasted-images/paste-test.png\x1b[201~');
      await page.evaluate(() => {
        const data = new DataTransfer(); data.setData('text/plain', 'text paste still works');
        document.querySelector('.xterm-helper-textarea').dispatchEvent(new ClipboardEvent('paste', { clipboardData: data, bubbles: true, cancelable: true }));
      });
      assert.equal(state.images.length, 1);
      assert.equal(await page.evaluate(() => window.sockets.flatMap(ws => ws.sent).filter(frame => frame.type === 'input').at(-1).data), 'text paste still works');
      assert.deepEqual(errors, []);
      await context.close();
    }
  } finally { await browser.close(); }
});

test('macOS Control+V pastes browser images and text, and explains denied clipboard access', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const { context, page, state, errors } = await open(browser, { viewport: { width: 1440, height: 900 } });
    await page.addInitScript(() => {
      Object.defineProperty(navigator, 'platform', { value: 'MacIntel' });
      window.clipboardReads = 0;
      window.clipboardMode = 'image';
      Object.defineProperty(navigator.clipboard, 'read', { value: async () => {
        window.clipboardReads++;
        if (window.clipboardMode === 'denied') throw new DOMException('Denied', 'NotAllowedError');
        if (window.clipboardMode === 'text') return [{ types: ['text/plain'], getType: async () => new Blob(['browser clipboard text'], { type: 'text/plain' }) }];
        return [{ types: ['image/png'], getType: async () => new Blob([new Uint8Array([137,80,78,71,13,10,26,10])], { type: 'image/png' }) }];
      } });
    });
    await page.goto(`${ORIGIN}/terminal/sm-1776`);
    await page.locator('.term-page[data-connection="Live"]').waitFor();
    await page.locator('.xterm-helper-textarea').focus();
    await page.keyboard.press('Control+v');
    await page.waitForFunction(() => window.sockets.some(ws => ws.sent.some(frame => frame.type === 'input' && frame.data.includes('paste-test.png'))), null, { timeout: 3000 });
    assert.equal(state.images.length, 1);
    assert.equal(await page.evaluate(() => window.clipboardReads), 1);
    assert.equal(await page.evaluate(() => window.sockets.flatMap(ws => ws.sent).filter(frame => frame.type === 'input').map(frame => frame.data).join('')), '\x1b[200~/tmp/agent/pasted-images/paste-test.png\x1b[201~');
    await page.evaluate(() => { window.clipboardMode = 'text'; });
    await page.keyboard.press('Control+v');
    await page.waitForFunction(() => window.sockets.flatMap(ws => ws.sent).filter(frame => frame.type === 'input').at(-1)?.data === 'browser clipboard text');
    await page.evaluate(() => { window.clipboardMode = 'denied'; });
    await page.keyboard.press('Control+v');
    await page.getByText('Could not read the browser clipboard. Allow clipboard access, or paste with Cmd+V.', { exact: true }).waitFor();
    assert.equal(state.images.length, 1);
    assert.equal(await page.evaluate(() => window.clipboardReads), 3);
    assert.equal(await page.evaluate(() => window.sockets.flatMap(ws => ws.sent).filter(frame => frame.type === 'input').length), 2);
    assert.deepEqual(errors, []);
    await context.close();
  } finally { await browser.close(); }
});

test('switcher, keys and route at desktop and phone sizes', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  const shots = SHOTS;
  if (shots) await mkdir(shots, { recursive: true });
  try {
    for (const viewport of [{ width: 1440, height: 900 }, { width: 390, height: 844 }]) {
      for (const colorScheme of ['light', 'dark']) {
        for (const size of [15, 19]) {
          const phone = viewport.width < 900;
          const { context, page, errors } = await open(browser, { viewport, colorScheme, size, touch: phone });
          await page.goto(`${ORIGIN}/terminal/iter8-run`);
          await page.locator('.term-page[data-connection="Live"]').waitFor();
          await routeTimed(page);
          assert.match(await routeShown(page), /^Direct · \d+ ms$/);
          // G2: key buttons on phones only.
          assert.equal(await page.locator('.term-keys').count(), phone ? 1 : 0);
          if (!phone) {
            // The desktop bar (#2242, 2543 C): who and how full on the left, actions on the right, then Moon,
            // Bug and Retire last; no Back button, no "sm" link and no "Live" while live.
            assert.deepEqual(await page.locator('.term-bar button').evaluateAll((b) => b.map((x) => x.getAttribute('aria-label') || x.textContent.trim())),
              ['Notes ⌘J', 'Details', 'Hand off…', 'More', 'Open in Claude', 'Redraw', 'Nothing waiting on you', 'Overnight mode', 'Report a bug', 'Retire']);
            assert.equal(await page.locator('.term-bar .term-home').count(), 0);
            assert.equal(await page.locator('.term-bar .term-connection').count(), 0);
            assert.equal(await page.locator('.term-who .t').innerText(), 'iter8-run');
          }
          if (phone) {
            // G1, 2543 B.9: folded by default below 900 px; the strip opens it over the terminal.
            assert.equal(await page.locator('.term-switch').count(), 0);
            await page.getByRole('button', { name: 'Unfold sidebar' }).click();
          }
          await page.locator('.sw-row').first().waitFor();
          assert.deepEqual(await page.locator('.sw-sec').allInnerTexts(), ['NEEDS YOU', 'FINISHED', 'MOVING', 'WAITING', 'IDLE · 3 ›']);
          assert.deepEqual(await rows(page), ['sm-1726-engineer', 'far-1855', 'sm-1776', 'iter8-run', 'sm-reviewer']);
          assert.equal(await page.locator('.sw-row', { hasText: 'sm-reviewer' }).locator('.sw-fact').innerText(), 'Reviewing PR #1862 for sm-1797 · round 1');
          assert.equal(await page.locator('.sw-row.cur .sw-nm').innerText(), 'iter8-run');
          assert.equal(await page.locator('.sw-row.cur .sw-fact').innerText(), '▶ 2 running · 2h 56m');
          assert.match(await page.locator('.sw-row').first().locator('.sw-fact').innerText(), /^◆ 7m: one manual Chrome check/);
          // ✓ on the open question and on the finished agent (Mark read); none elsewhere.
          assert.deepEqual(await page.locator('.sw-row .ok').evaluateAll((b) => b.map((x) => x.getAttribute('aria-label'))),
            ['Mark sm-1726-engineer answered', 'Mark far-1855 read']);
          const pageWidth = await page.evaluate(() => document.documentElement.scrollWidth);
          assert.ok(pageWidth <= viewport.width, `no horizontal scroll at ${viewport.width} px (got ${pageWidth})`);
          if (shots) await page.screenshot({ path: `${shots}/terminal-${viewport.width}-${colorScheme}-${size}.png` });
          assert.deepEqual(errors, []);
          await context.close();
        }
      }
    }
  } finally { await browser.close(); }
});

test('switching agents, ✓, the idle fold and ⌘\\ at 1440 px', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const { page, errors, state } = await open(browser, { viewport: { width: 1440, height: 900 } });
    await page.goto(`${ORIGIN}/terminal/sm-reviewer`);
    await page.locator('.term-page[data-connection="Live"]').waitFor();
    // sm-reviewer is the last row: ⌘⌥↓ stays, ⌘⌥↑ goes to the row above and reattaches.
    await page.keyboard.press('Meta+Alt+ArrowDown');
    assert.equal(new URL(page.url()).pathname, '/terminal/sm-reviewer');
    await page.keyboard.press('Meta+Alt+ArrowUp');
    await page.waitForFunction(() => location.pathname === '/terminal/iter8-run');
    await page.waitForFunction(() => window.sockets.length === 2 && window.sockets[1].sent.some((f) => f.type === 'auth'));
    assert.ok(await page.evaluate(() => window.sockets[0].sent.some((f) => f.type === 'detach')), 'the old socket detaches');
    assert.equal(await page.evaluate(() => window.sockets[1].sent.find((f) => f.type === 'auth').ticket_id), 't2');
    assert.equal(await page.locator('.sw-row.cur .sw-nm').innerText(), 'iter8-run');
    await page.locator('.term-page[data-connection="Live"]').waitFor();
    await page.keyboard.press('Meta+Alt+ArrowUp');
    await page.waitForFunction(() => location.pathname === '/terminal/sm-1776');
    await page.keyboard.press('Meta+Alt+ArrowUp');
    await page.waitForFunction(() => location.pathname === '/terminal/far-1855');
    await page.keyboard.press('Meta+Alt+ArrowDown');
    await page.waitForFunction(() => location.pathname === '/terminal/sm-1776');
    // A click on a row switches too, and focus goes back to the terminal.
    await page.locator('.sw-row', { hasText: 'iter8-run' }).click();
    await page.waitForFunction(() => location.pathname === '/terminal/iter8-run');
    await page.locator('.term-page[data-connection="Live"]').waitFor();
    await page.waitForFunction(() => document.activeElement?.classList.contains('xterm-helper-textarea'));
    // The idle section opens and is remembered.
    await page.getByRole('button', { name: /Idle · 3/ }).click();
    assert.deepEqual((await rows(page)).slice(-3), ['sm-1768', 'sm-1727', 'sm-scout']);
    assert.equal(await page.evaluate(() => localStorage.getItem('sm-term-switcher-idle')), 'true');
    // ✓ clears the question without switching.
    await page.getByRole('button', { name: 'Mark sm-1726-engineer answered', exact: true }).click();
    await page.waitForFunction(() => document.querySelectorAll('.sw-row .ok').length === 1);
    assert.deepEqual(state.answered, ['sm-1726-engineer']);
    assert.equal(new URL(page.url()).pathname, '/terminal/iter8-run');
    // ⌘\ folds the sidebar and remembers it for terminals (2543 B.8).
    const folds = () => page.evaluate(() => JSON.parse(localStorage.getItem('sm-sidebar')));
    await page.keyboard.press('Meta+Backslash');
    await page.waitForFunction(() => !document.querySelector('.term-switch'));
    assert.equal((await folds()).terminal, 'folded');
    assert.equal((await folds()).pages, 'open');
    // The fold control is the sidebar's own edge strip, not a bar button by Back (#2242).
    assert.equal(await page.locator('.term-bar').getByRole('button', { name: /agent/i }).count(), 0);
    // Folded, only the strip stays, and the terminal starts right after it.
    const box = (q) => page.locator(q).boundingBox();
    const edge = await box('.sb-edge');
    assert.ok(edge.x === 0 && edge.width <= 16 && edge.height > 800, JSON.stringify(edge));
    assert.ok(Math.abs((await box('.term-body')).x - edge.width) <= 1);
    // Unfold and fold by the edge bar, twice: the terminal is always right of the list.
    for (let round = 0; round < 2; round += 1) {
      await page.getByRole('button', { name: 'Unfold sidebar' }).click();
      await page.locator('.term-switch').waitFor();
      assert.equal((await folds()).terminal, 'open');
      const list = await box('.sidebar'), open = await box('.sb-edge');
      assert.ok(Math.abs(open.x - list.width) <= 1, 'the strip sits at the sidebar\'s right edge');
      assert.ok(Math.abs(list.width - 15.5 * 15) <= 1, `the sidebar is 15.5 rem (got ${list.width})`);
      assert.ok(Math.abs((await box('.term-body')).x - (open.x + open.width)) <= 1, 'the terminal sits right of the sidebar');
      await page.getByRole('button', { name: 'Fold sidebar' }).click();
      await page.waitForFunction(() => !document.querySelector('.term-switch'));
      assert.ok(Math.abs((await box('.term-body')).x - edge.width) <= 1);
    }
    if (process.env.SHOTS_DIR) await page.screenshot({ path: `${process.env.SHOTS_DIR}/terminal-folded-1440.png` });
    // After all that switching, "sm" at the sidebar's top goes home, which reopens the last terminal (2543 D.5).
    await page.getByRole('button', { name: 'Unfold sidebar' }).click();
    await page.locator('.sidebar').getByRole('link', { name: 'sm', exact: true }).click();
    await page.waitForFunction(() => location.pathname === '/terminal/iter8-run');
    assert.deepEqual(errors, []);
  } finally { await browser.close(); }
});

test('⌘K on a terminal opens search and types nothing; Ctrl+K still reaches the agent (2543 G)', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const { page, errors } = await open(browser, { viewport: { width: 1440, height: 900 } });
    await page.goto(`${ORIGIN}/terminal/iter8-run`);
    await page.locator('.term-page[data-connection="Live"]').waitFor();
    const inputs = () => page.evaluate(() => window.sockets.flatMap((ws) => ws.sent).filter((f) => f.type === 'input').map((f) => f.data));
    await page.locator('.xterm-helper-textarea').focus();
    await page.keyboard.press('Meta+k');
    await page.locator('.palette').waitFor();
    assert.deepEqual(await inputs(), []);
    // Closing search gives the keyboard back to the terminal.
    await page.locator('.scrim').click({ position: { x: 5, y: 5 } });
    await page.waitForFunction(() => document.activeElement?.classList.contains('xterm-helper-textarea'));
    await page.keyboard.press('Control+k');
    await page.waitForFunction(() => window.sockets.flatMap((ws) => ws.sent).some((f) => f.type === 'input' && f.data === '\x0b'));
    assert.equal(await page.locator('.palette').count(), 0);
    // The palette opens an agent's terminal.
    await page.keyboard.press('Meta+k');
    await page.locator('.palette input').fill('sm-1776');
    await page.locator('.palette li', { hasText: 'sm-1776' }).first().click();
    await page.waitForFunction(() => location.pathname === '/terminal/sm-1776');
    assert.deepEqual(errors, []);
  } finally { await browser.close(); }
});

test('a burst of window sizes reaches the PTY once, then a one-column nudge repaints it; Redraw nudges too', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const { page, errors } = await open(browser, { viewport: { width: 1440, height: 900 } });
    await page.goto(`${ORIGIN}/terminal/iter8-run`);
    await page.locator('.term-page[data-connection="Live"]').waitFor();
    const sizes = () => page.evaluate(() => window.sockets[0].sent.filter((f) => f.type === 'resize').map((f) => `${f.cols}x${f.rows}`));
    const [first] = await sizes();
    assert.equal((await sizes()).length, 1, 'one size on attach');
    // Twenty sizes in quick succession, as dragging a window edge produces (#2242).
    for (let i = 0; i < 20; i += 1) {
      await page.setViewportSize({ width: 1400 - i * 20, height: 900 - i * 5 });
      await page.waitForTimeout(30);
    }
    await page.waitForFunction(() => window.sockets[0].sent.filter((f) => f.type === 'resize').length >= 4);
    await page.waitForTimeout(600);
    const after = (await sizes()).slice(1);
    assert.equal(after.length, 3, `only the settled size and the nudge pair: ${after}`);
    const [cols, rows] = after[0].split('x').map(Number);
    assert.notEqual(after[0], first);
    assert.deepEqual(after.slice(1), [`${cols - 1}x${rows}`, `${cols}x${rows}`]);
    await page.getByRole('button', { name: 'Redraw' }).click();
    await page.waitForFunction(() => window.sockets[0].sent.filter((f) => f.type === 'resize').length === 6);
    assert.deepEqual((await sizes()).slice(4), [`${cols - 1}x${rows}`, `${cols}x${rows}`]);
    assert.deepEqual(errors, []);
  } finally { await browser.close(); }
});

test('Retire in the bar: a finished agent retires at once and the page moves to the next row', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const { page, errors, state } = await open(browser, { viewport: { width: 1440, height: 900 } });
    // A working agent asks first; Cancel leaves it alone.
    await page.goto(`${ORIGIN}/terminal/sm-1776`);
    await page.locator('.term-page[data-connection="Live"]').waitFor();
    await page.locator('.term-bar').getByRole('button', { name: 'Retire', exact: true }).click();
    assert.equal((await page.locator('.term-bar .retire-confirm').innerText()).replace(/\s+/g, ' '), 'Retire sm-1776? Cancel');
    assert.equal(await page.locator('.term-bar').evaluate((bar) => bar.scrollHeight <= bar.clientHeight), true, 'the confirmation stays on one line');
    await page.locator('.term-bar .retire-confirm').getByRole('button', { name: 'Cancel' }).click();
    assert.deepEqual(state.retired, []);
    // The finished, idle agent retires on one click and the terminal moves to the row below it.
    await page.locator('.sw-row', { hasText: 'far-1855' }).click();
    await page.waitForFunction(() => location.pathname === '/terminal/far-1855');
    await page.locator('.term-page[data-connection="Live"]').waitFor();
    await page.locator('.term-bar').getByRole('button', { name: 'Retire', exact: true }).click();
    await page.waitForFunction(() => location.pathname === '/terminal/sm-1776');
    assert.deepEqual(state.retired, [{ id: 'far-1855', body: { if_finished_idle: true } }]);
    await page.waitForFunction(() => ![...document.querySelectorAll('.sw-row .sw-nm')].some((n) => n.textContent === 'far-1855'));
    assert.deepEqual(errors, []);
  } finally { await browser.close(); }
});

test('retiring the last session lands on the empty page, not back on its ended terminal', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const { page, state, errors } = await open(browser, { viewport: { width: 1440, height: 900 } });
    state.sessions = state.sessions.filter((s) => s.id === 'far-1855');
    await page.goto(`${ORIGIN}/terminal/far-1855`);
    await page.locator('.term-page[data-connection="Live"]').waitFor();
    await page.locator('.term-bar').getByRole('button', { name: 'Retire' }).click();
    await page.locator('.home-empty', { hasText: 'No live agents' }).waitFor();
    await page.waitForTimeout(3500);
    assert.equal(new URL(page.url()).pathname, '/');
    assert.deepEqual(errors, []);
  } finally { await browser.close(); }
});

test('Retire confirmation stays usable above details with a long name on a phone', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const { page, state } = await open(browser, { viewport: { width: 390, height: 844 } });
    state.sessions = state.sessions.map((agent) => agent.id === 'sm-1776'
      ? { ...agent, name: 'sm-1776-with-a-very-long-name-that-must-wrap-inside-the-confirmation' }
      : agent);
    await page.goto(`${ORIGIN}/terminal/sm-1776?open=agent:sm-1776`);
    await page.locator('.term-panel').waitFor();
    await page.locator('.term-bar .retire-action > button').click();
    const prompt = page.locator('.term-bar .retire-confirm');
    await prompt.waitFor();
    const cancel = prompt.getByRole('button', { name: 'Cancel' });
    const box = await prompt.boundingBox();
    const cancelBox = await cancel.boundingBox();
    assert.ok(box.x >= 0 && box.x + box.width <= 390, 'confirmation fits inside the phone viewport');
    assert.ok(cancelBox.x >= 0 && cancelBox.x + cancelBox.width <= 390, 'Cancel stays in view');
    assert.equal(await cancel.evaluate((button) => {
      const box = button.getBoundingClientRect();
      return document.elementFromPoint(box.x + box.width / 2, box.y + box.height / 2) === button;
    }), true, 'details panel does not cover Cancel');
    await cancel.click();
    assert.deepEqual(state.retired, []);
  } finally { await browser.close(); }
});

test('Details opens beside the terminal on desktop and below it on a phone; a ticket opens there too', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    for (const viewport of [{ width: 1440, height: 900 }, { width: 390, height: 844 }]) {
      const { page, state, errors } = await open(browser, { viewport });
      state.sessions = state.sessions.map((agent) => agent.id === 'sm-1776'
        ? { ...agent, claims: [{ kind: 'ticket', repo: 'owner/repo', number: 2200, title: 'Three issues' }] } : agent);
      await page.route(`${ORIGIN}/claims?**`, (route) => route.fulfill({ json: { claims: [] } }));
      await page.goto(`${ORIGIN}/terminal/sm-1776`);
      await page.locator('.term-page[data-connection="Live"]').waitFor();
      const before = await page.locator('.term-body').boundingBox();
      await page.locator('.term-bar').getByRole('button', { name: 'Details' }).click();
      const panel = page.locator('.term-panel');
      await panel.waitFor();
      assert.equal(new URL(page.url()).pathname, '/terminal/sm-1776', 'Details stays on the terminal page');
      assert.equal(new URL(page.url()).searchParams.get('open'), 'agent:sm-1776');
      const body = await page.locator('.term-body').boundingBox();
      const box = await panel.boundingBox();
      if (viewport.width > 900) {
        assert.ok(body.x + body.width <= box.x + 1, 'panel sits to the right of the terminal');
        assert.ok(body.width < before.width, 'terminal narrows to make room');
      } else {
        assert.ok(body.y + body.height <= box.y + 1, `panel sits below the terminal ${JSON.stringify({ body, box })}`);
        assert.ok(body.height < before.height, 'terminal shortens to make room');
      }
      // Beside its own terminal (#2277): details only. Every action is in the bar, so the panel
      // has no action row; one view, no tabs (#2280); no Note section until a note is pinned.
      await panel.locator('.agent-status .agent-ticket').waitFor();
      assert.equal(await panel.locator('.acts').count(), 0);
      assert.equal(await panel.locator('.tabs').count(), 0);
      assert.equal(await panel.locator('.pbody h3', { hasText: 'Note' }).count(), 0);
      // Rename from the bar's ⋯; on a phone, Hand off… folds into ⋯.
      const bar = page.locator('.term-bar');
      await bar.getByRole('button', { name: 'More' }).click();
      const menu = bar.locator('.pop.menu');
      assert.equal(await menu.getByRole('button', { name: 'Hand off…' }).count(), viewport.width > 900 ? 0 : 1);
      await menu.getByRole('button', { name: 'Rename…' }).click();
      const field = bar.getByRole('textbox', { name: 'Name' });
      await field.fill(viewport.width > 900 ? 'sm-1776-b' : 'sm-1776-c');
      await field.press('Enter');
      await panel.locator('.phd .t', { hasText: viewport.width > 900 ? 'sm-1776-b' : 'sm-1776-c' }).waitFor();
      assert.equal(state.renamed.at(-1).id, 'sm-1776');
      assert.equal(await bar.locator('.pop').count(), 0, 'the editor closes after a rename');
      if (SHOTS) await page.screenshot({ path: `${SHOTS}/terminal-details-${viewport.width}.png` });
      const ticket = panel.getByRole('button', { name: /#2200/ }).first();
      await ticket.waitFor();
      await ticket.click();
      await page.waitForFunction(() => new URLSearchParams(location.search).get('open') === 'ticket:owner/repo#2200');
      assert.equal(new URL(page.url()).pathname, '/terminal/sm-1776', 'a ticket opens beside the terminal too');
      await panel.locator('.ticket-reader').waitFor();
      assert.deepEqual(errors, []);
      await page.context().close();
    }
  } finally { await browser.close(); }
});

test('the bar keeps the last ticket after release and opens tickets and PRs on GitHub (#2579)', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const { page, state, errors } = await open(browser, { viewport: { width: 1440, height: 900 } });
    const released = { kind: 'ticket', repo: 'owner/repo', number: 2200, title: 'Three issues', url: 'https://github.com/owner/repo/issues/2200', ended_at: '2026-10-28T19:00:00Z' };
    state.sessions = state.sessions.map((agent) => agent.id === 'sm-1776' ? { ...agent, claims: [], last_ticket: released } : agent);
    await page.goto(`${ORIGIN}/terminal/sm-1776`);
    await page.locator('.term-page[data-connection="Live"]').waitFor();
    const link = page.locator('.term-bar a.term-ticket');
    await link.waitFor();
    assert.equal((await link.innerText()).replace(/\s+/g, ' ').trim(), '#2200 Three issues repo released');
    assert.equal(await link.getAttribute('href'), released.url);
    assert.equal(await link.getAttribute('target'), '_blank');
    // A held PR without a cached URL still links to GitHub, and is not marked released.
    state.sessions = state.sessions.map((agent) => agent.id === 'sm-1776'
      ? { ...agent, claims: [{ kind: 'pr', repo: 'owner/repo', number: 2201, title: 'Fix three issues' }] } : agent);
    await page.locator('.term-bar a.term-ticket', { hasText: '#2201' }).waitFor();
    assert.equal(await link.getAttribute('href'), 'https://github.com/owner/repo/pull/2201');
    assert.equal(await link.locator('.repo', { hasText: 'released' }).count(), 0);
    assert.deepEqual(errors, []);
    await page.context().close();
  } finally { await browser.close(); }
});

test('the needs-you pill and ⌘. open the thread or the doc, and ⌘. comes back to the terminal (#2591)', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    for (const viewport of [{ width: 1440, height: 900 }, { width: 390, height: 844 }]) {
      const { page, state, errors } = await open(browser, { viewport });
      const ticket = { kind: 'ticket', repo: 'owner/repo', number: 2200, title: 'Everyone just got promoted to exec' };
      state.sessions = state.sessions.map((agent) => agent.id === 'sm-1726-engineer' ? { ...agent, claims: [ticket] }
        : agent.id === 'sm-1776' ? { ...agent, claims: [ticket], attention: { ...agent.attention, section: 'you' },
          docs: [{ id: 'd1', title: 'Everyone just got promoted to exec', reader_path: '/docs/repo/essay.md?version=1f2be8f70691' }],
          facts: { ...agent.facts, you: { kind: 'doc_review', since: ago(4), text: 'Review: Everyone just got promoted to exec', more: 0, doc_id: 'd1', dismissible: true } } }
        : agent);
      // A message opens its thread beside the terminal; ⌘. closes it and the terminal has the keys again.
      await page.goto(`${ORIGIN}/terminal/sm-1726-engineer`);
      await page.locator('.term-page[data-connection="Live"]').waitFor();
      const pill = page.locator('.term-bar .term-you');
      await pill.waitFor();
      assert.match(await pill.innerText(), viewport.width > 900 ? /Read message\s*7m\s*⌘\./ : /^Read message$/);
      assert.match(await pill.getAttribute('title'), /one manual Chrome check/);
      if (SHOTS) await page.screenshot({ path: `${SHOTS}/terminal-needs-you-${viewport.width}.png` });
      await pill.click();
      await page.waitForFunction(() => new URLSearchParams(location.search).get('open') === 'thread:sm-1726-engineer');
      assert.equal(new URL(page.url()).pathname, '/terminal/sm-1726-engineer');
      assert.equal(await pill.getAttribute('aria-pressed'), 'true');
      if (SHOTS) await page.screenshot({ path: `${SHOTS}/terminal-needs-you-thread-${viewport.width}.png` });
      if (viewport.width > 900) {
        await page.keyboard.press('Meta+Period');
        await page.waitForFunction(() => !new URLSearchParams(location.search).get('open'));
        await page.waitForFunction(() => document.activeElement?.classList.contains('xterm-helper-textarea'));
        await page.keyboard.press('Meta+Period');
        await page.waitForFunction(() => new URLSearchParams(location.search).get('open') === 'thread:sm-1726-engineer');
      }
      // A doc out for review opens in the document view; ⌘. there returns to the terminal it came from.
      await page.goto(`${ORIGIN}/terminal/sm-1776`);
      await page.locator('.term-page[data-connection="Live"]').waitFor();
      await pill.waitFor();
      assert.match(await pill.innerText(), /^Review doc/);
      if (viewport.width > 900) {
        if (SHOTS) await page.screenshot({ path: `${SHOTS}/terminal-needs-you-doc-${viewport.width}.png` });
        await page.locator('.term-body').click();
        await page.keyboard.press('Meta+Period');
        await page.waitForFunction(() => location.pathname === '/read/docs/repo/essay.md');
        assert.equal(new URL(page.url()).searchParams.get('version'), '1f2be8f70691');
        await page.keyboard.press('Meta+Period');
        await page.waitForFunction(() => location.pathname === '/terminal/sm-1776');
      } else {
        await pill.click();
        await page.waitForFunction(() => location.pathname === '/read/docs/repo/essay.md');
      }
      // Answered: the pill goes away. A permission prompt is on screen already, so it gets none.
      state.sessions = state.sessions.map((agent) => agent.id === 'sm-1776'
        ? { ...agent, facts: { ...agent.facts, you: { kind: 'prompt', since: ago(1), text: 'Allow prompt in its terminal', more: 0 } } } : agent);
      await page.goto(`${ORIGIN}/terminal/sm-1776`);
      await page.locator('.term-page[data-connection="Live"]').waitFor();
      // Live means the watch poll has loaded this agent, so its bar is drawn.
      assert.equal(await pill.count(), 0);
      assert.deepEqual(errors, []);
      await page.context().close();
    }
  } finally { await browser.close(); }
});

test('Report a bug: typing goes to the dialog, not the terminal', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const { page } = await open(browser, { viewport: { width: 1440, height: 900 } });
    await page.goto(`${ORIGIN}/terminal/sm-1776`);
    await page.locator('.term-page[data-connection="Live"]').waitFor();
    await page.locator('.term-bar .bug-btn').click();
    const field = page.locator('.board-start-overlay').locator('textarea, input[type="text"], input:not([type])').first();
    await field.waitFor();
    await field.click();
    // The bar's click handler hands focus back to the terminal on a timer; let it run.
    await page.waitForTimeout(100);
    await page.keyboard.type('broken');
    assert.equal(await field.inputValue(), 'broken');
    const typed = await page.evaluate(() => window.sockets.flatMap((s) => s.sent).filter((f) => f.type === 'input').map((f) => f.data).join(''));
    assert.equal(typed, '', 'no keystrokes reach the terminal');
  } finally { await browser.close(); }
});

test('route: another server on localhost and a failed direct socket both use Cloudflare', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    // The probe answers with another instance (say the MacBook's own server): skipped.
    const other = await open(browser, { viewport: { width: 1440, height: 900 }, instance: 'macbook' });
    await other.page.goto(`${ORIGIN}/terminal/iter8-run`);
    await routeTimed(other.page);
    assert.match(await routeShown(other.page), /^Cloudflare · \d+ ms$/);
    assert.deepEqual(await other.page.evaluate(() => window.sockets.map((s) => s.url)), ['wss://sm.example.com/client/terminal']);
    assert.equal(other.state.tickets, 1);
    await other.context.close();
    // The probe matches but the direct socket closes before attaching: a new ticket, through Cloudflare.
    const failed = await open(browser, { viewport: { width: 1440, height: 900 }, failDirect: true });
    await failed.page.goto(`${ORIGIN}/terminal/iter8-run`);
    await failed.page.locator('.term-page[data-connection="Live"]').waitFor();
    assert.deepEqual(await failed.page.evaluate(() => window.sockets.map((s) => s.url)),
      ['ws://localhost:8420/client/terminal', 'wss://sm.example.com/client/terminal']);
    assert.equal(failed.state.tickets, 2);
    assert.equal(JSON.parse(await failed.page.evaluate(() => sessionStorage.getItem('sm-term-route'))).url, 'relay');
    assert.deepEqual(failed.errors, []);
  } finally { await browser.close(); }
});

test('links: URLs, OSC 8 and local file paths open in a new tab, sm documents in the document view, with tmux mouse mode on', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const { page, errors } = await open(browser, { viewport: { width: 1440, height: 900 } });
    // tmux with `mouse on` turns on SGR mouse tracking before drawing the pane.
    await page.addInitScript(() => {
      window.termOutput = '\x1b[?1000h\x1b[?1006h'
        + 'PR: https://github.com/rajeshgoli/session-manager/pull/2177\r\n'
        + '\x1b]8;;https://sm.example.com/docs/memo\x07the memo\x1b]8;;\x07\r\n'
        + '\x1b]8;;javascript:alert(1)\x07bad\x1b]8;;\x07\r\n'
        + '/Users/rajesh/memo.html\r\n'
        + 'src/main.rs:42\r\n'
        // Claude Code links a file path with OSC 8 file://, wrapped onto a second row (#2597).
        + '\x1b]8;id=f1;file://studio.local/private/tmp/shots/needs%20you.png\x07[image]/private/tmp/shots/\x1b]8;;\x07\r\n'
        + '\x1b]8;id=f1;file://studio.local/private/tmp/shots/needs%20you.png\x07   needs you.png\x1b]8;;\x07\r\n';
      window.opened = [];
      window.open = (url, target, features) => { window.opened.push([url, target, features]); return null; };
    });
    await page.goto(`${ORIGIN}/terminal/iter8-run`);
    await page.locator('.term-page[data-connection="Live"]').waitFor();
    await page.locator('.xterm-rows', { hasText: 'the memo' }).waitFor();
    const cell = await page.evaluate(() => {
      const rows = document.querySelector('.xterm-rows').getBoundingClientRect();
      const row = document.querySelector('.xterm-rows > div');
      return { x: rows.left, y: rows.top, h: row.getBoundingClientRect().height };
    });
    const cw = await page.evaluate(() => {
      const span = document.createElement('span'); span.textContent = 'M'.repeat(100);
      document.querySelector('.xterm-rows > div').appendChild(span);
      const w = span.getBoundingClientRect().width / 100; span.remove(); return w;
    });
    const at = (col, row) => [cell.x + (col + 0.5) * cw, cell.y + (row + 0.5) * cell.h];
    const mouseInputs = () => page.evaluate(() => window.sockets.flatMap(ws => ws.sent)
      .filter(frame => frame.type === 'input' && frame.data.startsWith('\x1b[<')).map(frame => frame.data));
    const click = async (col, row, handled = true) => {
      const before = await mouseInputs();
      const [x, y] = at(col, row);
      await page.mouse.move(x, y);
      await page.waitForTimeout(100);
      await page.mouse.click(x, y);
      if (handled) assert.deepEqual(await mouseInputs(), before,
        'a link click must not also reach Codex, which opens the URL again (#2732)');
    };
    await click(10, 0);
    // Clicking the same link again is a separate activation, not a duplicate to discard.
    await click(10, 0);
    // A link to one of sm's documents opens the document view (2543 F.4); Back returns to the live terminal.
    await click(2, 1);
    await page.waitForURL(`${ORIGIN}/read/docs/memo`);
    await page.locator('.doc-reader').waitFor();
    await page.goBack();
    await page.locator('.term-page[data-connection="Live"]').waitFor();
    await page.waitForTimeout(200);
    await click(1, 2, false);
    await click(3, 3);
    await click(3, 4);
    await click(5, 6);
    assert.deepEqual(await page.evaluate(() => window.opened), [
      ['https://github.com/rajeshgoli/session-manager/pull/2177', '_blank', 'noopener,noreferrer'],
      ['https://github.com/rajeshgoli/session-manager/pull/2177', '_blank', 'noopener,noreferrer'],
      ['/client/terminal/file?session=iter8-run&path=%2FUsers%2Frajesh%2Fmemo.html', '_blank', 'noopener,noreferrer'],
      ['/client/terminal/file?session=iter8-run&path=src%2Fmain.rs', '_blank', 'noopener,noreferrer'],
      ['/client/terminal/file?session=iter8-run&path=%2Fprivate%2Ftmp%2Fshots%2Fneeds%20you.png', '_blank', 'noopener,noreferrer'],
    ]);
    assert.deepEqual(errors, []);
  } finally { await browser.close(); }
});

test('tmux mouse mode on: a tap reaches the agent with no motion, a drag selects and Copy copies, the wheel still reaches tmux (#2540, #2589)', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const { context, page, errors } = await open(browser, { viewport: { width: 1440, height: 900 } });
    await context.grantPermissions(['clipboard-read', 'clipboard-write'], { origin: ORIGIN });
    await page.addInitScript(() => { window.termOutput = '\x1b[?1049h\x1b[?1000h\x1b[?1002h\x1b[?1006h' + 'copy this line please\r\n> '; });
    await page.goto(`${ORIGIN}/terminal/iter8-run`);
    await page.locator('.term-page[data-connection="Live"]').waitFor();
    await page.locator('.xterm-rows', { hasText: 'copy this line' }).waitFor();
    const inputs = () => page.evaluate(() => window.sockets.flatMap((s) => s.sent).filter((f) => f.type === 'input').map((f) => f.data));
    const box = await page.evaluate(() => {
      const r = document.querySelector('.xterm-screen').getBoundingClientRect();
      const row = document.querySelector('.xterm-rows > div').getBoundingClientRect();
      return { x: r.left, y: r.top, h: row.height, w: r.width };
    });
    const y = box.y + box.h / 2;
    // A tap goes as a press and release on its cell, never a drag, so tmux stays out of
    // copy mode and typing still goes to the agent.
    await page.mouse.click(box.x + 40, y);
    await page.keyboard.type('hi');
    const tapped = await inputs();
    assert.match(tapped[0], /^\x1b\[<0;(\d+);1M\x1b\[<0;\1;1m$/, JSON.stringify(tapped));
    assert.deepEqual(tapped.slice(1), ['h', 'i']);
    await page.mouse.move(box.x + 2, y);
    await page.mouse.down();
    await page.mouse.move(box.x + box.w / 2, y, { steps: 8 });
    await page.mouse.up();
    assert.deepEqual((await inputs()).slice(1), ['h', 'i'], 'a drag sends no mouse report to tmux');
    const copy = page.locator('.term-copy');
    await copy.waitFor({ state: 'visible' });
    await copy.click();
    assert.equal(await page.evaluate(() => navigator.clipboard.readText()), 'copy this line please');
    await copy.waitFor({ state: 'hidden' });
    await page.mouse.move(box.x + 40, y);
    await page.mouse.wheel(0, -200);
    await page.waitForFunction(() => window.sockets.flatMap((s) => s.sent).some((f) => f.type === 'input' && f.data.startsWith('\x1b[<64;')));
    assert.ok((await inputs()).every((d) => !/^\x1b\[A/.test(d)), 'the wheel is not turned into arrow keys');
    assert.deepEqual(errors, []);
  } finally { await browser.close(); }
});

test('tmux owns the history: a selection dragged above the terminal leaves no second scrollback to scroll into (#2618)', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const { page, errors } = await open(browser, { viewport: { width: 1440, height: 900 } });
    // sm's tmux draws on the normal screen (smcup@), so lines it scrolls reach the
    // browser terminal's buffer too.
    await page.addInitScript(() => {
      window.termOutput = '\x1b[?1000h\x1b[?1002h\x1b[?1006h' + Array.from({ length: 300 }, (_, i) => `old line ${i}`).join('\r\n') + '\r\n> ';
    });
    await page.goto(`${ORIGIN}/terminal/iter8-run`);
    await page.locator('.term-page[data-connection="Live"]').waitFor();
    await page.locator('.xterm-rows', { hasText: 'old line 299' }).waitFor();
    const box = await page.evaluate(() => {
      const r = document.querySelector('.xterm-screen').getBoundingClientRect();
      return { x: r.left, y: r.top, h: r.height };
    });
    await page.mouse.move(box.x + 40, box.y + box.h / 2);
    await page.mouse.down();
    await page.mouse.move(box.x + 40, box.y - 40, { steps: 10 });
    await page.waitForTimeout(400);
    await page.mouse.up();
    await page.mouse.wheel(0, 200);
    assert.ok(await page.locator('.xterm-rows', { hasText: 'old line 299' }).isVisible(), 'the screen stays on tmux\'s current frame');
    assert.equal(await page.evaluate(() => document.querySelector('.xterm-viewport').scrollHeight - document.querySelector('.xterm-viewport').clientHeight), 0, 'no browser-side scrollback');
    assert.deepEqual(errors, []);
  } finally { await browser.close(); }
});

test('a mouse request sharing a sequence with the alternate screen draws in the alternate screen, and a tap still reaches the agent', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const { page, errors } = await open(browser, { viewport: { width: 1440, height: 900 } });
    // The first frame ends partway through a colour sequence; the bridge sends the rest next.
    await page.addInitScript(() => { window.termOutput = 'normal screen text\x1b[?1049;1000;1006hALTERNATE SCREEN \x1b['; window.termOutput2 = '31mRED'; });
    await page.goto(`${ORIGIN}/terminal/iter8-run`);
    await page.locator('.term-page[data-connection="Live"]').waitFor();
    await page.locator('.xterm-rows', { hasText: 'ALTERNATE SCREEN' }).waitFor();
    assert.ok(!(await page.locator('.xterm-rows').innerText()).includes('normal screen text'));
    await page.locator('.xterm-rows', { hasText: 'RED' }).waitFor();
    assert.ok(!(await page.locator('.xterm-rows').innerText()).includes('31m'), 'the split colour sequence stays intact');
    const box = await page.evaluate(() => { const r = document.querySelector('.xterm-screen').getBoundingClientRect(); return { x: r.left, y: r.top }; });
    await page.mouse.click(box.x + 40, box.y + 30);
    await page.waitForTimeout(100);
    const sent = await page.evaluate(() => window.sockets.flatMap((s) => s.sent).filter((f) => f.type === 'input').map((f) => f.data));
    assert.equal(sent.length, 1, JSON.stringify(sent));
    assert.match(sent[0], /^\x1b\[<0;\d+;\d+M\x1b\[<0;\d+;\d+m$/);
    assert.deepEqual(errors, []);
  } finally { await browser.close(); }
});

test('terminal theme: picked in Settings, light or dark from Appearance, switching live (#2304)', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const { page, errors } = await open(browser, { viewport: { width: 1440, height: 900 } });
    await page.goto(`${ORIGIN}/settings#appearance`);
    const pick = page.getByRole('radio', { name: /Solarized/ });
    await pick.click();
    assert.equal(await pick.getAttribute('aria-checked'), 'true');
    assert.equal(await page.evaluate(() => localStorage.getItem('sm-term-theme')), '"solarized"');
    if (SHOTS) await page.locator('.term-themes').screenshot({ path: `${SHOTS}/settings-terminal-themes.png` });
    // The cards redraw when the OS turns dark under Theme: System.
    const card = () => page.evaluate(() => getComputedStyle(document.querySelector('.term-theme.on .term-theme-sample')).backgroundColor);
    assert.equal(await card(), 'rgb(253, 246, 227)');
    await page.emulateMedia({ colorScheme: 'dark' });
    await page.waitForFunction(() => getComputedStyle(document.querySelector('.term-theme.on .term-theme-sample')).backgroundColor === 'rgb(0, 43, 54)');
    await page.emulateMedia({ colorScheme: 'light' });

    await page.goto(`${ORIGIN}/terminal/iter8-run`);
    await page.locator('.term-body .xterm').waitFor();
    const background = () => page.evaluate(() => getComputedStyle(document.querySelector('.term-body')).backgroundColor);
    assert.equal(await background(), 'rgb(253, 246, 227)', 'Solarized light on a light page');
    // System follows the OS while the page is open.
    await page.emulateMedia({ colorScheme: 'dark' });
    await page.waitForFunction(() => getComputedStyle(document.querySelector('.term-body')).backgroundColor === 'rgb(0, 43, 54)');
    // An explicit Theme wins over the OS.
    await page.evaluate(() => { document.documentElement.dataset.theme = 'light'; });
    await page.waitForFunction(() => getComputedStyle(document.querySelector('.term-body')).backgroundColor === 'rgb(253, 246, 227)');
    if (SHOTS) await page.screenshot({ path: `${SHOTS}/terminal-solarized-light.png` });
    assert.deepEqual(errors, []);
  } finally { await browser.close(); }
});

test('kept terminal stays connected, cannot resize or type hidden, and returns without attaching', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const { page, state, errors } = await open(browser, { viewport: { width: 1440, height: 900 } });
    await page.goto(`${ORIGIN}/terminal/sm-1776`);
    await page.locator('.term-page[data-connection="Live"]').waitFor();
    await page.waitForTimeout(800);
    assert.equal(await page.title(), 'sm-1776 · sm');
    const tickets = state.tickets;
    await page.evaluate(() => { window.keptSocket = window.sockets.at(-1); window.keptNode = document.querySelector('.term-page'); });
    const go = (path) => page.evaluate(async path => (await import('/assets/ui.js')).navigate(path), path);
    await go('/board');
    await page.locator('.term-page').waitFor({ state: 'hidden' });
    const frames = () => page.evaluate(() => window.keptSocket.sent.filter(f => ['input', 'key', 'resize'].includes(f.type)));
    const before = await frames();
    await page.keyboard.type('never send this');
    await page.setViewportSize({ width: 1200, height: 800 });
    await page.evaluate(async () => {
      const { activeTerminal } = await import('/assets/terminal.js');
      if (await activeTerminal.type('also blocked')) throw new Error('typed into a hidden terminal'); activeTerminal.focus();
      window.keptSocket.onmessage({ data: JSON.stringify({ type: 'output', sequence: 2, data: btoa('\r\nhidden output arrived') }) });
    });
    await page.waitForTimeout(800);
    assert.deepEqual(await frames(), before);
    assert.equal(await page.evaluate(() => document.activeElement?.classList.contains('xterm-helper-textarea')), false);
    assert.equal(await page.evaluate(() => window.keptSocket.readyState), 1);
    await go('/terminal/sm-1776');
    await page.locator('.term-page').waitFor({ state: 'visible' });
    await page.waitForTimeout(800);
    assert.equal(state.tickets, tickets);
    assert.equal(await page.evaluate(() => document.querySelector('.term-page') === window.keptNode), true);
    assert.equal((await frames()).length, before.length + 1, 'one resize to the changed visible size');
    assert.ok((await page.locator('.xterm-rows').innerText()).includes('hidden output arrived'));
    assert.equal(await page.evaluate(() => document.activeElement?.classList.contains('xterm-helper-textarea')), true);
    await go('/board');
    await page.locator('.term-page').waitFor({ state: 'hidden' });
    await go('/terminal/iter8-run');
    await page.locator('.term-page[data-connection="Live"]').waitFor();
    assert.equal(await page.evaluate(() => window.keptSocket.readyState), 3);
    assert.equal(await page.locator('.term-page').count(), 1);
    assert.equal(state.tickets, tickets + 1);
    assert.deepEqual(errors, []);
  } finally { await browser.close(); }
});

test('kept terminal expires after 15 minutes, resets on return, and drops ended or stopped sessions', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    for (const reason of ['timeout', 'ended', 'stopped']) {
      const { page, state, errors, context } = await open(browser, { viewport: { width: 1440, height: 900 } });
      await page.clock.install();
      await page.goto(`${ORIGIN}/terminal/sm-1776`);
      await page.locator('.term-page[data-connection="Live"]').waitFor();
      const go = (path) => page.evaluate(async path => (await import('/assets/ui.js')).navigate(path), path);
      await go('/board');
      await page.locator('.term-page').waitFor({ state: 'hidden' });
      if (reason === 'timeout') {
        await page.clock.fastForward(14 * 60 * 1000);
        assert.equal(await page.locator('.term-page').count(), 1);
        await go('/terminal/sm-1776');
        await page.locator('.term-page').waitFor({ state: 'visible' });
        await page.clock.fastForward(2 * 60 * 1000);
        assert.equal(state.tickets, 1, 'return cancels the original expiry');
        await go('/board');
        await page.locator('.term-page').waitFor({ state: 'hidden' });
        await page.clock.fastForward(14 * 60 * 1000);
        assert.equal(await page.locator('.term-page').count(), 1);
        await page.clock.fastForward(61 * 1000);
      } else if (reason === 'ended') {
        await page.evaluate(() => window.sockets.at(-1).onmessage({ data: JSON.stringify({ type: 'exit' }) }));
      } else {
        state.sessions = state.sessions.filter(s => s.id !== 'sm-1776');
        await page.clock.fastForward(5000);
      }
      await page.waitForFunction(() => !document.querySelector('.term-page'));
      assert.equal(await page.evaluate(() => window.sockets.every(s => s.readyState === 3)), true, reason);
      assert.deepEqual(errors, []);
      await context.close();
    }
  } finally { await browser.close(); }
});


test('kept terminal applies appearance changes on return without reconnecting', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const { page, state, errors } = await open(browser, { viewport: { width: 1440, height: 900 } });
    await page.goto(`${ORIGIN}/terminal/sm-1776`);
    await page.locator('.term-page[data-connection="Live"]').waitFor();
    const go = (path) => page.evaluate(async path => (await import('/assets/ui.js')).navigate(path), path);
    await go('/settings#appearance');
    await page.getByRole('radio', { name: /Solarized/ }).click();
    await page.locator('#sm-text-size').fill('19');
    await go('/terminal/sm-1776');
    await page.locator('.term-page').waitFor({ state: 'visible' });
    await page.waitForFunction(() => getComputedStyle(document.querySelector('.term-body')).backgroundColor === 'rgb(253, 246, 227)');
    assert.equal(await page.locator('.xterm-rows').evaluate(el => getComputedStyle(el).fontSize), '18px');
    assert.equal(state.tickets, 1);
    assert.deepEqual(errors, []);
  } finally { await browser.close(); }
});

test('opening the messages panel narrows a full terminal without corrupting rows on CSI M redraw (#2758)', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const { context, page, errors } = await open(browser, { viewport: { width: 1440, height: 900 } });
    // Fill every row with long lines and park the cursor above the bottom row, as Claude Code does.
    await page.addInitScript(() => {
      const lines = Array.from({ length: 60 }, (_, i) => `Line ${String(i).padStart(2, '0')}: ` + 'abcdefghij '.repeat(9));
      window.termOutput = lines.join('\r\n') + '\x1b[30;1H';
    });
    await page.goto(`${ORIGIN}/terminal/sm-1726-engineer`);
    await page.locator('.term-page[data-connection="Live"]').waitFor();
    await page.locator('.xterm-rows', { hasText: 'Line 59:' }).waitFor();
    const initialResize = await page.evaluate(() => window.sockets[0].sent.find(f => f.type === 'resize'));
    // Opening the messages panel narrows the terminal; wait for the settled resize.
    await page.locator('.term-bar .term-you').click();
    await page.locator('.term-panel').waitFor();
    await page.waitForFunction((cols) => window.sockets[0].sent.some(f => f.type === 'resize' && f.cols < cols), initialResize.cols);
    const narrowed = await page.evaluate(() => window.sockets[0].sent.filter(f => f.type === 'resize').at(-1));
    // Simulate tmux redrawing after the narrow resize with CSI 14M (delete lines) and distinct rows.
    await page.evaluate(({ rows }) => {
      let screen = '\x1b[10;1H\x1b[14M\x1b[H';
      for (let r = 1; r <= rows; r++) screen += `\x1b[${r};1HRow-${String(r).padStart(2, '0')} clean\x1b[K`;
      window.sockets[0].onmessage({ data: JSON.stringify({ type: 'output', sequence: 2, data: btoa(screen) }) });
    }, narrowed);
    await page.locator('.xterm-rows', { hasText: `Row-${String(narrowed.rows).padStart(2, '0')} clean` }).waitFor();
    const rendered = await page.evaluate(() => [...document.querySelectorAll('.xterm-rows > div')].map(d => d.textContent.trim()));
    const expected = Array.from({ length: narrowed.rows }, (_, i) => `Row-${String(i + 1).padStart(2, '0')} clean`);
    assert.deepEqual(rendered, expected, 'every row renders distinctly without BufferLine aliasing');
    assert.equal(await page.evaluate(() => document.querySelector('.xterm-viewport').scrollHeight - document.querySelector('.xterm-viewport').clientHeight), 0, 'no browser-side scrollback');
    assert.deepEqual(errors, []);
    await context.close();
  } finally { await browser.close(); }
});

test('emoji redraws above the prompt keep relative CSI B cursor moves aligned (#2791)', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const { context, page, errors } = await open(browser, { viewport: { width: 1440, height: 900 } });
    await page.goto(`${ORIGIN}/terminal/sm-1726-engineer`);
    await page.locator('.term-page[data-connection="Live"]').waitFor();
    await page.evaluate(() => {
      const attachment = '  \u25b8 \u{1f4ce} 1 media attached (file, 4.3 MB, image/png)  (ctrl+o to expand)';
      const stream =
        "\x1b[10;1H> Still kind of missing the face, the body is ok. What's the update p" +
        `\x1b[8;1H\x1b[K${attachment}\x1b[2Br` +
        `\x1b[8;1H\x1b[K${attachment}\x1b[2Bro` +
        `\x1b[8;1H\x1b[K${attachment}\x1b[2Brom` +
        `\x1b[8;1H\x1b[K${attachment}\x1b[10;73Hp` +
        `\x1b[8;1H\x1b[K${attachment}\x1b[10;73Hpt for it?`;
      const bytes = new TextEncoder().encode(stream);
      let binary = '';
      for (const b of bytes) binary += String.fromCharCode(b);
      window.sockets[0].onmessage({ data: JSON.stringify({ type: 'output', sequence: 2, data: btoa(binary) }) });
    });
    await page.locator('.xterm-rows', { hasText: "What's the update prompt for it?" }).waitFor();
    assert.deepEqual(errors, []);
    await context.close();
  } finally { await browser.close(); }
});
