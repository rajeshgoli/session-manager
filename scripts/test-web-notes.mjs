// Browser behavior and screenshot proof for the Notes page and terminal pane (#1834).
// PLAYWRIGHT_MODULE=/path/to/playwright/index.mjs SHOTS_DIR=... node --test scripts/test-web-notes.mjs
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdir, readFile } from 'node:fs/promises';

const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || 'playwright');
const assets = new URL('../crates/sm-server/src/web/', import.meta.url);
const origin = 'https://sm.example.com';
const shell = `<!doctype html><html data-theme="system"><head><meta name="viewport" content="width=device-width,initial-scale=1">
<link rel="stylesheet" href="/assets/app.css"><link rel="stylesheet" href="/assets/vendor/xterm.css">
<script type="importmap">{"imports":{"preact":"/assets/vendor/preact.module.js","preact/hooks":"/assets/vendor/hooks.module.js","htm":"/assets/vendor/htm.module.js"}}</script>
<script id="sm-config" type="application/json">{"inbox_token":"fixture","refresh_seconds":3}</script>
<script type="module" src="/assets/app.js"></script></head><body><div id="app"></div></body></html>`;

const stamp = () => new Date().toISOString();
const initial = [
  { id: 'one', title: 'Review loop brief', body: '# Review loop brief\nRequest a review with sm request-review once tests pass.', version: 1, updated_at: stamp() },
  { id: 'two', title: 'Merge checklist', body: '# Merge checklist\nConfirm the review is for your latest push, then squash merge.', version: 1, updated_at: stamp() },
];
function fakeSocket() {
  window.sockets = [];
  window.WebSocket = class {
    static OPEN = 1;
    constructor() {
      this.readyState = 0; this.sent = []; window.sockets.push(this);
      setTimeout(() => { this.readyState = 1; this.onopen(); }, 5);
    }
    send(data) {
      const frame = JSON.parse(data); this.sent.push(frame);
      if (frame.type === 'auth') setTimeout(() => this.onmessage({ data: JSON.stringify({ type: 'status', state: 'attached' }) }), 5);
      if (frame.type === 'ping') setTimeout(() => this.onmessage({ data: JSON.stringify({ type: 'pong', id: frame.id }) }), 5);
    }
    close() { this.readyState = 3; }
  };
}
function server() {
  const notes = initial.map(note => ({ ...note }));
  const calls = { starts: [], issues: [], activities: [] };
  const activities = [];
  const handler = async route => {
    const request = route.request();
    const url = new URL(request.url());
    if (url.origin !== origin) return route.abort();
    if (url.pathname.startsWith('/assets/')) {
      const file = url.pathname.slice('/assets/'.length);
      return route.fulfill({ body: await readFile(new URL(file, assets)), contentType: file.endsWith('.css') ? 'text/css' : 'text/javascript' });
    }
    if (request.isNavigationRequest()) return route.fulfill({ body: shell, contentType: 'text/html' });
    const method = request.method();
    const json = (body, status = 200) => route.fulfill({ status, json: body });
    if (url.pathname === '/notes/activity') {
      const grouped = new Map();
      for (const event of activities) {
        const previous = grouped.get(event.note_id);
        grouped.set(event.note_id, { ...event, count: (previous?.count || 0) + 1 });
      }
      return json([...grouped.values()].map(({ body, ...event }) => event));
    }
    const activityPath = url.pathname.match(/^\/notes\/([^/]+)\/activity(?:\/([^/]+))?$/);
    if (activityPath) {
      const [, noteId, eventId] = activityPath;
      if (method === 'POST') {
        const input = request.postDataJSON(); calls.activities.push(input);
        if (handler.failActivityOnce) { handler.failActivityOnce = false; return json({ detail: 'History temporarily unavailable' }, 503); }
        let event = activities.find(row => row.id === input.id);
        if (!event) { event = { ...input, note_id: noteId, at: stamp(), chars: [...input.body].length }; activities.push(event); }
        return json(event);
      }
      if (eventId) return json({ body: activities.find(row => row.id === eventId && row.note_id === noteId)?.body });
      return json(activities.filter(row => row.note_id === noteId).slice().reverse().map(({ body, ...event }) => event));
    }
    if (url.pathname === '/notes/search') {
      const hold = handler.holdNextSearch;
      handler.holdNextSearch = null;
      if (hold) { handler.searchStarted?.(); await hold; }
      const q = (url.searchParams.get('q') || '').toLowerCase();
      return json(notes.filter(note => note.body.toLowerCase().includes(q) || note.title.toLowerCase().includes(q))
        .map(note => ({ id: note.id, title: note.title, updated_at: note.updated_at, chars: note.body.length,
          snippet: note.body, matches: q && note.body.toLowerCase().includes(q)
            ? [{ start: note.body.toLowerCase().indexOf(q), end: note.body.toLowerCase().indexOf(q) + q.length }] : [] })));
    }
    if (url.pathname === '/notes/preview') return json({ html: `<h1>${request.postDataJSON().body.split('\n')[0].replace(/^# /, '')}</h1>` });
    if (url.pathname === '/notes/import') {
      const note = { id: `import-${notes.length}`, title: 'Imported prompt', body: '# Imported prompt\nBody', version: 1, updated_at: stamp() };
      notes.unshift(note); return json({ ids: [note.id] });
    }
    if (url.pathname === '/notes' && method === 'POST') {
      const note = { id: `new-${notes.length}`, title: 'Untitled', body: request.postDataJSON().body, version: 1, updated_at: stamp() };
      notes.unshift(note); return json(note);
    }
    const noteId = url.pathname.match(/^\/notes\/([^/]+)$/)?.[1];
    if (noteId) {
      const note = notes.find(row => row.id === noteId);
      if (!note) return json({ detail: 'Missing' }, 404);
      if (method === 'PUT') {
        const hold = handler.holdNextSave;
        handler.holdNextSave = null;
        if (hold) { handler.saveStarted?.(); await hold; }
        const input = request.postDataJSON();
        if (input.if_version !== note.version) return json(note, 409);
        note.body = input.body; note.title = input.body.split('\n')[0].replace(/^# /, '') || 'Untitled';
        note.version++; note.updated_at = stamp(); return json(note);
      }
      const snapshot = { ...note };
      if (handler.nextLoadVersion) {
        snapshot.version = handler.nextLoadVersion;
        handler.nextLoadVersion = null;
      }
      const hold = handler.holdNextLoad;
      handler.holdNextLoad = null;
      if (hold) { handler.holdStarted?.(); await hold; }
      return json(snapshot);
    }
    if (url.pathname.endsWith('/revisions')) return json([{ version: 1, at: stamp() }]);
    if (url.pathname === '/client/board') return json({ lanes: [{ tickets: [{ repo: 'rajeshgoli/session-manager' }] }], other: [] });
    if (url.pathname === '/client/settings') return json({ new_agent: { workspaces: ['/repo'], provider: 'claude', claude: {}, codex: {} } });
    if (url.pathname === '/client/session-models') return json({ models: ['sonnet', 'opus'] });
    if (url.pathname === '/client/sessions' && method === 'POST') { calls.starts.push(request.postDataJSON()); return json({ id: 'started', name: 'new-agent' }); }
    if (url.pathname === '/github/issues') { calls.issues.push(request.postDataJSON()); return json({ number: 42, url: 'https://github.com/rajeshgoli/session-manager/issues/42' }); }
    // A shell attaches in the browser only over a loopback socket.
    if (url.pathname.endsWith('/browser-attach-ticket')) return json({ ticket_id: 'ticket', ticket_secret: 'secret', ws_url: url.pathname.includes('/zsh/') ? 'ws://localhost:8420/client/terminal' : '/client/terminal' });
    if (url.pathname === '/watch/state') return json({ sessions: [{ id: 'agent', name: 'sm-agent', provider: 'claude', repo: '/repo', state: 'idle', attention: { section: 'idle' }, facts: { agent: { state: 'idle', since: stamp() } } }, { id: 'zsh', kind: 'shell', name: 'zsh-1', repo: '/repo', state: 'idle', attention: { section: 'idle' } }], counts: {} });
    return json({});
  };
  handler.calls = calls;
  handler.notes = notes;
  handler.activities = activities;
  return handler;
}

test('filing a bug immediately signals the mounted board to reload', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const context = await browser.newContext();
    await context.route('**/*', server());
    const posts = [];
    await context.route('**/client/bug-reports', route => { posts.push(route.request().postDataJSON()); return route.fulfill({ json: {
      issue: { repo: 'rajeshgoli/session-manager', number: 43, url: 'https://github.com/rajeshgoli/session-manager/issues/43' },
      on_board: true, started: null, start_error: null,
    } }); });
    const page = await context.newPage();
    await page.goto(`${origin}/notes`);
    await page.locator('.note-card').first().waitFor();
    await page.evaluate(async () => {
      const { h, render } = await import('/assets/vendor/preact.module.js');
      const { bus } = await import('/assets/ui.js');
      const { TicketStart } = await import('/assets/board-start.js');
      window.boardChanges = 0;
      bus.on('board-changed', () => { window.boardChanges++; });
      const host = document.createElement('div');
      host.className = 'board-start-overlay';
      document.body.append(host);
      render(h(TicketStart, { mode: 'bug', bug: { page: 'Board' }, onClose: () => render(null, host) }), host);
    });
    await page.getByRole('textbox', { name: "What's wrong" }).fill('A filed bug should appear immediately');
    await page.getByRole('button', { name: 'File bug', exact: true }).click();
    await page.waitForFunction(() => window.boardChanges === 1);
    assert.equal(await page.locator('.bug-report').count(), 0);
    assert.equal(posts[0].answer_early, undefined);
    await context.close();
  } finally { await browser.close(); }
});

test('early bug answer closes the dialog and watches progress in the background', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const context = await browser.newContext();
    await context.route('**/*', server());
    await context.route('**/client/settings', route => route.fulfill({ json: { switches: { 'autopm.bug-report-early-close': true }, new_agent: { workspaces: ['/repo'], provider: 'claude', claude: {}, codex: {} } } }));
    const posts = [], polls = [];
    await context.route('**/client/bug-reports', route => {
      posts.push(route.request().postDataJSON());
      return route.fulfill({ json: { bug_id: 'BR-test', pending: true, issue: { repo: 'rajeshgoli/session-manager', number: 43, url: 'https://github.com/rajeshgoli/session-manager/issues/43' } } });
    });
    await context.route('**/client/bug-reports/BR-test/progress', route => {
      polls.push(route.request().headers()['x-sm-bg']);
      return route.fulfill({ json: { state: 'done', on_board: true, board_note: null, started: null, start_error: null } });
    });
    const page = await context.newPage();
    await page.goto(`${origin}/notes`);
    await page.locator('.note-card').first().waitFor();
    await page.evaluate(async () => {
      const { h, render } = await import('/assets/vendor/preact.module.js');
      const { TicketStart } = await import('/assets/board-start.js');
      const { setShared } = await import('/assets/ui.js');
      setShared('switches', { 'autopm.bug-report-early-close': true });
      const host = document.createElement('div');
      document.body.append(host);
      render(h(TicketStart, { mode: 'bug', bug: { page: 'Board' }, onClose: () => render(null, host) }), host);
    });
    await page.getByRole('textbox', { name: "What's wrong" }).fill('Early report');
    await page.getByRole('button', { name: 'File bug', exact: true }).click();
    await page.waitForFunction(() => !document.querySelector('.bug-report'));
    await page.waitForFunction(() => document.querySelector('.toast')?.textContent?.includes('Filed #43'));
    await page.waitForTimeout(1200);
    assert.equal(posts[0].answer_early, true);
    assert.deepEqual(polls, ['1']);
    await context.close();
  } finally { await browser.close(); }
});

test('bug report states at desktop and phone widths', { skip: !process.env.SHOTS_DIR }, async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  await mkdir(process.env.SHOTS_DIR, { recursive: true });
  try {
    for (const width of [1440, 390]) {
      const context = await browser.newContext({ viewport: { width, height: width === 390 ? 844 : 900 } });
      await context.route('**/*', server());
      const page = await context.newPage();
      await page.goto(`${origin}/notes`);
      await page.locator('.note-card').first().waitFor();
      await page.evaluate(async () => {
        const { h, render } = await import('/assets/vendor/preact.module.js');
        const { TicketStart } = await import('/assets/board-start.js');
        const host = document.createElement('div');
        host.id = 'bug-shot-host';
        document.body.append(host);
        render(h(TicketStart, { mode: 'bug', bug: { page: 'Board' }, onClose: () => render(null, host) }), host);
      });
      await page.getByRole('textbox', { name: "What's wrong" }).fill('The Board does not show my new bug');
      await page.screenshot({ path: `${process.env.SHOTS_DIR}/bug-dialog-${width}.png` });
      await page.evaluate(async () => {
        const { render } = await import('/assets/vendor/preact.module.js');
        const { toast } = await import('/assets/ui.js');
        render(null, document.getElementById('bug-shot-host'));
        toast('Filed #2857 · starting an agent');
      });
      await page.waitForFunction(() => document.querySelector('.toast')?.textContent?.includes('starting an agent'));
      await page.screenshot({ path: `${process.env.SHOTS_DIR}/bug-filed-${width}.png` });
      await page.waitForFunction(() => document.querySelectorAll('.toast').length === 0);
      await page.evaluate(async () => { const { toast } = await import('/assets/ui.js'); toast('Started sm-2857'); });
      await page.waitForFunction(() => document.querySelector('.toast')?.textContent?.includes('Started sm-2857'));
      await page.screenshot({ path: `${process.env.SHOTS_DIR}/bug-started-${width}.png` });
      await page.waitForFunction(() => document.querySelectorAll('.toast').length === 0);
      await page.evaluate(async () => { const { toast } = await import('/assets/ui.js'); toast('Filed #2857, but no agent started: model unavailable', null, { ms: 30000, action: { label: 'Start', run: () => {} } }); });
      await page.waitForFunction(() => document.querySelector('.toast')?.textContent?.includes('model unavailable'));
      await page.screenshot({ path: `${process.env.SHOTS_DIR}/bug-failed-${width}.png` });
      await context.close();
    }
  } finally { await browser.close(); }
});

test('page, terminal pane, actions and a version conflict', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  const shots = process.env.SHOTS_DIR;
  if (shots) await mkdir(shots, { recursive: true });
  try {
    for (const width of [1440, 390]) for (const colorScheme of ['light', 'dark']) {
      const context = await browser.newContext({ viewport: { width, height: width === 390 ? 844 : 900 }, colorScheme });
      await context.addInitScript(fakeSocket);
      const handler = server();
      await context.route('**/*', handler);
      const page = await context.newPage();
      const errors = []; page.on('pageerror', err => errors.push(err.message));
      await page.goto(`${origin}/notes`);
      await page.locator('.note-card').first().waitFor();
      await page.locator('.note-card-main').first().click();
      await page.locator('.notes-editor textarea').waitFor();
      assert.ok((await page.locator('.notes-columns').boundingBox()).width <= width);
      if (shots) await page.screenshot({ path: `${shots}/notes-page-${width}-${colorScheme}.png` });
      await page.getByRole('searchbox', { name: 'Search notes' }).fill('merge');
      await page.waitForFunction(isNarrow => {
        const view = document.querySelector('.notes-page');
        return view?.querySelector('.notes-count')?.textContent === '1 of 2 notes'
          && view.querySelectorAll('.note-card').length === (isNarrow ? 2 : 1);
      }, width < 900);
      assert.equal(await page.locator('.note-card').count(), width < 900 ? 2 : 1);
      await page.getByRole('searchbox', { name: 'Search notes' }).fill('');
      await page.waitForFunction(() => document.querySelectorAll('.note-card').length === 2);
      await page.locator('.note-card').first().locator('.notes-actions').first().getByText('Start agent').click();
      await page.locator('.notes-popover').waitFor();
      if (shots) await page.screenshot({ path: `${shots}/notes-agent-${width}-${colorScheme}.png` });
      await page.locator('.note-card').first().locator('.notes-actions').first().getByText('Start agent').click();
      await page.locator('.note-card').first().locator('.notes-actions').first().getByText('File ticket').click();
      await page.locator('.notes-popover').waitFor();
      if (shots) await page.screenshot({ path: `${shots}/notes-ticket-${width}-${colorScheme}.png` });
      if (width === 1440 && colorScheme === 'light') {
        await page.evaluate(async () => {
          window.boardChanges = 0;
          const { bus } = await import('/assets/ui.js');
          bus.on('board-changed', () => { window.boardChanges++; });
        });
        await page.locator('.notes-popover input').fill('rajeshgoli/session-manager');
        await page.locator('.notes-popover').getByRole('button', { name: 'File ticket' }).click();
        await page.waitForFunction(() => window.boardChanges === 1);
        assert.equal(handler.calls.issues[0].title, 'Review loop brief');
        assert.match(handler.calls.issues[0].body, /Request a review/);
        await page.locator('.note-card').first().locator('.notes-actions').first().getByText('Start agent').click();
        const agentRequest = page.waitForResponse(response => new URL(response.url()).pathname === '/client/sessions' && response.request().method() === 'POST');
        await page.locator('.notes-popover').getByRole('button', { name: 'Start', exact: true }).click();
        await agentRequest;
        assert.equal(handler.calls.starts[0].working_dir, '/repo');
        assert.match(handler.calls.starts[0].initial_message, /Review loop brief/);
        await page.keyboard.press('Meta+j');
        await page.locator('.panel .note-card').first().waitFor();
        if (!await page.locator('.panel .notes-editor').count()) await page.locator('.panel .note-card-main').first().click();
        await page.locator('.panel .notes-editor textarea').fill('Saved before Escape');
        await page.keyboard.press('Escape');
        assert.equal(await page.locator('.panel').count(), 1, 'first Escape keeps the pane');
        await page.locator('.panel .notes-editor').waitFor({ state: 'hidden' });
        assert.equal(handler.notes.find(note => note.id === 'one').body, 'Saved before Escape');
        await page.locator('.panel .note-card-main').first().click();
        await page.locator('.panel .notes-editor textarea').fill('Saved before card collapse');
        await page.locator('.panel .note-card-main').first().click();
        await page.locator('.panel .notes-editor').waitFor({ state: 'hidden' });
        assert.equal(handler.notes.find(note => note.id === 'one').body, 'Saved before card collapse');
        await page.keyboard.press('Escape');
        assert.equal(await page.locator('.panel').count(), 0, 'second Escape closes the pane');
        await page.reload();
        await page.locator('.note-card-main').first().click();
        await page.locator('.notes-editor-slot textarea').fill('Edited just before import');
        await page.locator('.notes-tools input[type=file]').setInputFiles({ name: 'prompt.md', mimeType: 'text/markdown', buffer: Buffer.from('# Imported prompt\nBody') });
        await page.getByText('Imported prompt', { exact: true }).first().waitFor();
        assert.equal(handler.notes.find(note => note.id === 'one').body, 'Edited just before import');
      }
      assert.deepEqual(errors, []);
      await context.close();
    }

    for (const width of [1440, 390]) for (const colorScheme of ['light', 'dark']) {
      const terminalContext = await browser.newContext({ viewport: { width, height: width === 390 ? 844 : 900 }, colorScheme });
      await terminalContext.addInitScript(fakeSocket);
      await terminalContext.route('**/*', server());
      const terminal = await terminalContext.newPage();
      await terminal.goto(`${origin}/terminal/agent`);
      await terminal.locator('.term-page[data-connection="Live"]').waitFor();
      await terminal.keyboard.press('Meta+j');
      await terminal.locator('.term-panel .note-card').first().waitFor();
      await terminal.locator('.term-panel input[type=search]').fill('loop');
      await terminal.waitForFunction(() => document.querySelectorAll('.term-panel .note-card').length === 1);
      await terminal.locator('.term-panel .note-card-main').first().click();
      if (shots) await terminal.screenshot({ path: `${shots}/notes-terminal-${width}-${colorScheme}.png` });
      // Typed, not pasted (#2623): no bracketed-paste markers, line breaks as LF, small pieces.
      const typed = `Type without Enter\n${'é'.repeat(300)}\nlast line`;
      await terminal.locator('.term-panel .notes-editor textarea').fill(typed);
      await terminal.locator('.term-panel .notes-editor .notes-actions').getByText('Type into terminal').click();
      await terminal.waitForFunction((length) => window.sockets[0].sent.filter(frame => frame.type === 'input').map(frame => frame.data).join('').length === length, typed.length);
      const pieces = await terminal.evaluate(() => window.sockets[0].sent.filter(frame => frame.type === 'input').map(frame => frame.data));
      assert.equal(pieces.join(''), typed);
      assert.ok(pieces.length >= 3 && pieces.every(piece => Array.from(piece).length <= 128 && !piece.includes('\r')));
      // A shell would run each typed line, so a shell still gets one bracketed paste.
      if (width === 1440 && colorScheme === 'light') {
        await terminal.goto(`${origin}/terminal/zsh`);
        await terminal.locator('.term-page[data-connection="Live"]').waitFor();
        await terminal.keyboard.press('Meta+j');
        await terminal.locator('.term-panel .note-card-main').first().waitFor();
        if (!await terminal.locator('.term-panel .notes-editor').count()) await terminal.locator('.term-panel .note-card-main').first().click();
        await terminal.locator('.term-panel .notes-editor textarea').fill('echo one\necho two');
        await terminal.locator('.term-panel .notes-editor .notes-actions').getByText('Type into terminal').click();
        await terminal.waitForFunction(() => window.sockets.at(-1).sent.some(frame => frame.type === 'input'));
        assert.deepEqual(await terminal.evaluate(() => window.sockets.at(-1).sent.filter(frame => frame.type === 'input').map(frame => frame.data)), ['\x1b[200~echo one\necho two\x1b[201~']);
      }
      await terminalContext.close();
    }
    const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
    const handler = server();
    await context.route('**/*', handler);
    const first = await context.newPage();
    await first.goto(`${origin}/notes`);
    await first.locator('.note-card').first().waitFor();
    await first.keyboard.press('Meta+j');
    await first.locator('.panel .note-card-main').first().click();
    const secondContext = await browser.newContext({ viewport: { width: 1440, height: 900 } });
    await secondContext.route('**/*', handler);
    const second = await secondContext.newPage();
    await second.goto(`${origin}/notes`);
    await second.locator('.note-card-main').first().click();
    const secondSave = second.waitForResponse(response => response.url().endsWith('/notes/one') && response.request().method() === 'PUT');
    await second.locator('.notes-editor textarea').fill('Changed on second browser');
    assert.equal((await secondSave).status(), 200);
    const firstSave = first.waitForResponse(response => response.url().endsWith('/notes/one') && response.request().method() === 'PUT');
    await first.locator('.panel .notes-editor textarea').fill('Keep the first browser text');
    assert.equal((await firstSave).status(), 409);
    await first.getByRole('dialog', { name: 'Changed on another device' }).waitFor();
    await first.keyboard.press('Meta+j');
    assert.equal(await first.locator('.panel').count(), 1, 'pane remains while conflict is unresolved');
    assert.equal(await first.getByRole('dialog').count(), 1);
    await first.keyboard.press('Escape');
    await first.locator('.panel .note-card-main').first().evaluate(button => button.click());
    assert.equal(await first.locator('.panel .notes-editor textarea').inputValue(), 'Keep the first browser text');
    assert.equal(await first.getByRole('dialog').count(), 1, 'collapse keeps the conflict dialog');
    const historySettled = first.evaluate(() => new Promise(resolve => {
      let changes = 0;
      window.addEventListener('popstate', () => { if (++changes === 2) resolve(); });
    }));
    await first.goBack();
    await historySettled;
    assert.equal(new URL(first.url()).searchParams.get('open'), 'notes:view', 'browser history cannot dismiss the conflict');
    assert.equal(await first.getByRole('dialog').count(), 1);
    if (shots) await first.screenshot({ path: `${shots}/notes-conflict-1440-light.png` });
    const forcedSave = first.waitForResponse(response => response.url().endsWith('/notes/one') && response.request().method() === 'PUT');
    await first.getByRole('button', { name: 'Keep mine' }).click();
    assert.equal((await forcedSave).status(), 200);
    await first.getByRole('dialog').waitFor({ state: 'hidden' });
    const pageConflict = second.waitForResponse(response => response.url().endsWith('/notes/one') && response.request().method() === 'PUT');
    await second.locator('.notes-editor textarea').fill('Full-page unresolved version');
    assert.equal((await pageConflict).status(), 409);
    await second.getByRole('dialog', { name: 'Changed on another device' }).waitFor();
    await second.keyboard.press('g');
    await second.keyboard.press('b');
    assert.equal(new URL(second.url()).pathname, '/notes', 'keyboard navigation keeps the full-page conflict');
    assert.equal(await second.getByRole('dialog').count(), 1);
    await second.getByRole('button', { name: 'Load theirs' }).click();
    await second.getByRole('dialog').waitFor({ state: 'hidden' });
    await second.getByText('Board', { exact: true }).first().click();
    await second.waitForURL(`${origin}/board`);
    await secondContext.close();
    await context.close();
  } finally { await browser.close(); }
});

test('late note loads do not replace edits or a newly selected note', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    for (const scenario of ['edit', 'selection', 'conflict']) {
      const context = await browser.newContext();
      const handler = server();
      await context.route('**/*', handler);
      const page = await context.newPage();
      await page.goto(`${origin}/notes`);
      await page.locator('.note-card').first().waitFor();
      if (scenario !== 'selection') {
        await page.locator('.note-card-main').first().click();
        await page.locator('.notes-editor textarea').waitFor();
      }
      if (scenario === 'conflict') {
        await page.locator('.notes-editor textarea').fill('Dirty before a slow visibility check');
        handler.nextLoadVersion = 3;
      }
      let release;
      handler.holdNextLoad = new Promise(resolve => { release = resolve; });
      const loadHeld = new Promise(resolve => { handler.holdStarted = resolve; });
      const delayedRequest = page.waitForRequest(request => request.url().endsWith('/notes/one') && request.method() === 'GET');
      if (scenario !== 'selection') await page.evaluate(() => document.dispatchEvent(new Event('visibilitychange')));
      else await page.locator('.note-card-main').first().click();
      await delayedRequest;
      await loadHeld;
      if (scenario === 'edit') await page.locator('.notes-editor textarea').fill('Typed during a slow refresh');
      else {
        await page.locator('.note-card-main').nth(1).click();
        await page.waitForFunction(() => document.querySelector('.notes-editor textarea')?.value.includes('Merge checklist'));
        assert.match(await page.locator('.notes-editor textarea').inputValue(), /Merge checklist/);
      }
      const delayedResponse = page.waitForResponse(response => response.url().endsWith('/notes/one') && response.request().method() === 'GET');
      release();
      await delayedResponse;
      assert.equal(await page.locator('.notes-editor textarea').inputValue(),
        scenario === 'edit' ? 'Typed during a slow refresh' : initial[1].body);
      if (scenario === 'conflict') assert.equal(await page.getByRole('dialog').count(), 0);
      await context.close();
    }
  } finally { await browser.close(); }
});

test('navigation waits for a pending save conflict', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const handler = server();
    const firstContext = await browser.newContext();
    const secondContext = await browser.newContext();
    await firstContext.route('**/*', handler);
    await secondContext.route('**/*', handler);
    const first = await firstContext.newPage();
    const second = await secondContext.newPage();
    for (const page of [first, second]) {
      await page.goto(`${origin}/notes`);
      await page.locator('.note-card-main').first().click();
      await page.locator('.notes-editor textarea').waitFor();
    }
    const newerSave = second.waitForResponse(response => response.url().endsWith('/notes/one') && response.request().method() === 'PUT');
    await second.locator('.notes-editor textarea').fill('Saved on another device');
    assert.equal((await newerSave).status(), 200);
    let release;
    handler.holdNextSave = new Promise(resolve => { release = resolve; });
    const saveStarted = new Promise(resolve => { handler.saveStarted = resolve; });
    await first.locator('.notes-editor textarea').fill('Draft to preserve');
    await first.getByText('Board', { exact: true }).first().click();
    await saveStarted;
    assert.equal(new URL(first.url()).pathname, '/notes');
    release();
    await first.getByRole('dialog', { name: 'Changed on another device' }).waitFor();
    assert.equal(new URL(first.url()).pathname, '/notes');
    assert.equal(await first.locator('.notes-editor textarea').inputValue(), 'Draft to preserve');
    await firstContext.close();
    await secondContext.close();
  } finally { await browser.close(); }
});

test('navigation saves text typed while an earlier save is pending', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const context = await browser.newContext();
    const handler = server();
    await context.route('**/*', handler);
    const page = await context.newPage();
    await page.goto(`${origin}/notes`);
    await page.locator('.note-card-main').first().click();
    let release;
    handler.holdNextSave = new Promise(resolve => { release = resolve; });
    const saveStarted = new Promise(resolve => { handler.saveStarted = resolve; });
    await page.locator('.notes-editor textarea').fill('First edit');
    await page.getByText('Board', { exact: true }).first().click();
    await saveStarted;
    await page.locator('.notes-editor textarea').fill('Second edit during save');
    release();
    await page.waitForURL(`${origin}/board`);
    assert.equal(handler.notes.find(note => note.id === 'one').body, 'Second edit during save');
    await context.close();
  } finally { await browser.close(); }
});

test('an open editor stays visible when a save removes its search match', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    for (const pane of [false, true]) {
      const context = await browser.newContext({ viewport: { width: pane ? 1440 : 390, height: 900 } });
      const handler = server();
      await context.route('**/*', handler);
      const page = await context.newPage();
      await page.goto(`${origin}/notes`);
      await page.locator('.notes-page .note-card').first().waitFor();
      if (pane) await page.keyboard.press('Meta+j');
      const view = pane ? page.locator('.panel .notes-view') : page.locator('.notes-page');
      await view.locator('.note-card').first().waitFor();
      await view.getByRole('searchbox', { name: 'Search notes' }).fill('Review loop');
      await page.waitForFunction(isPane => document.querySelectorAll(isPane ? '.panel .note-card' : '.notes-page .note-card').length === 1, pane);
      await view.locator('.note-card-main').first().click();
      const editor = view.locator('.notes-editor textarea');
      await editor.waitFor();
      const saved = page.waitForResponse(response => response.url().endsWith('/notes/one') && response.request().method() === 'PUT');
      await editor.fill('Text without the original match');
      assert.equal((await saved).status(), 200);
      await page.waitForFunction(isPane => {
        const view = document.querySelector(isPane ? '.panel .notes-view' : '.notes-page');
        return view?.querySelector('.notes-count')?.textContent === '0 of 2 notes'
          && view.querySelectorAll('.note-card.selected').length === 1;
      }, pane);
      assert.equal(await view.getByRole('searchbox', { name: 'Search notes' }).inputValue(), 'Review loop');
      assert.match(await view.locator('.note-card.selected .note-title').textContent(), /Open note/);
      assert.equal(await editor.inputValue(), 'Text without the original match');
      assert.equal(handler.notes.find(note => note.id === 'one').body, 'Text without the original match');
      await context.close();
    }
  } finally { await browser.close(); }
});

test('an open editor stays visible when search and save responses overlap', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const context = await browser.newContext({ viewport: { width: 390, height: 900 } });
    const handler = server();
    await context.route('**/*', handler);
    const page = await context.newPage();
    await page.goto(`${origin}/notes`);
    await page.locator('.note-card-main').first().click();
    const editor = page.locator('.notes-editor textarea');
    let releaseSave;
    handler.holdNextSave = new Promise(resolve => { releaseSave = resolve; });
    const saveStarted = new Promise(resolve => { handler.saveStarted = resolve; });
    await editor.fill('No longer contains the original heading');
    await saveStarted;
    let releaseSearch;
    handler.holdNextSearch = new Promise(resolve => { releaseSearch = resolve; });
    const searchStarted = new Promise(resolve => { handler.searchStarted = resolve; });
    const search = page.getByRole('searchbox', { name: 'Search notes' });
    await search.fill('Review loop');
    await searchStarted;
    releaseSave();
    await page.waitForFunction(() => document.querySelector('.notes-page .notes-count')?.textContent === '0 of 2 notes');
    releaseSearch();
    assert.equal(await search.inputValue(), 'Review loop');
    assert.equal(await editor.inputValue(), 'No longer contains the original heading');
    assert.match(await page.locator('.note-card.selected .note-title').textContent(), /Open note/);
    await context.close();
  } finally { await browser.close(); }
});

test('an open narrow editor stays above a long list of search matches', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    for (const pane of [false, true]) {
      const context = await browser.newContext({ viewport: { width: pane ? 1440 : 390, height: 900 } });
      const handler = server();
      for (let n = 0; n < 30; n++) handler.notes.push({
        id: `extra-${n}`, title: `Merge checklist ${n}`, body: `Merge checklist ${n}`,
        version: 1, updated_at: stamp(),
      });
      await context.route('**/*', handler);
      const page = await context.newPage();
      await page.goto(`${origin}/notes`);
      await page.locator('.notes-page .note-card').first().waitFor();
      if (pane) await page.keyboard.press('Meta+j');
      const view = pane ? page.locator('.panel .notes-view') : page.locator('.notes-page');
      await view.locator('.note-card-main').first().click();
      await view.locator('.notes-editor textarea').waitFor();
      await view.getByRole('searchbox', { name: 'Search notes' }).fill('Merge checklist');
      await page.waitForFunction(isPane => document.querySelector(isPane ? '.panel .notes-count' : '.notes-page .notes-count')?.textContent === '31 of 32 notes', pane);
      const firstCard = view.locator('.note-card').first();
      assert.match(await firstCard.getAttribute('class'), /selected/);
      assert.match(await firstCard.locator('.note-title').textContent(), /Open note/);
      assert.ok((await view.locator('.notes-editor').boundingBox()).y < 900);
      await context.close();
    }
  } finally { await browser.close(); }
});

test('saving an open note preserves a search for a different note', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
    const handler = server();
    await context.route('**/*', handler);
    const page = await context.newPage();
    await page.goto(`${origin}/notes`);
    await page.locator('.note-card').first().waitFor();
    await page.locator('.note-card-main').first().click();
    const editor = page.locator('.notes-editor-slot textarea');
    await editor.waitFor();
    const search = page.getByRole('searchbox', { name: 'Search notes' });
    await search.fill('Merge checklist');
    await page.waitForFunction(() => document.querySelectorAll('.notes-page .note-card').length === 1);
    const saved = page.waitForResponse(response => response.url().endsWith('/notes/one') && response.request().method() === 'PUT');
    await editor.fill('Edited while looking for another note');
    assert.equal((await saved).status(), 200);
    assert.equal(await search.inputValue(), 'Merge checklist');
    assert.equal(await page.locator('.note-card .note-title').first().textContent(), 'Merge checklist');
    assert.equal(await editor.inputValue(), 'Edited while looking for another note');
    await context.close();
  } finally { await browser.close(); }
});

test('a search entered during a pending save is preserved', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
    const handler = server();
    await context.route('**/*', handler);
    const page = await context.newPage();
    await page.goto(`${origin}/notes`);
    await page.locator('.note-card').first().waitFor();
    const search = page.getByRole('searchbox', { name: 'Search notes' });
    await search.fill('Review loop');
    await page.waitForFunction(() => document.querySelectorAll('.notes-page .note-card').length === 1);
    await page.locator('.note-card-main').first().click();
    const editor = page.locator('.notes-editor-slot textarea');
    let release;
    handler.holdNextSave = new Promise(resolve => { release = resolve; });
    const saveStarted = new Promise(resolve => { handler.saveStarted = resolve; });
    await editor.fill('No longer matches the first search');
    await saveStarted;
    await search.fill('Merge checklist');
    release();
    await page.waitForFunction(() => document.querySelector('.notes-page .note-title')?.textContent === 'Merge checklist');
    assert.equal(await search.inputValue(), 'Merge checklist');
    assert.equal(await editor.inputValue(), 'No longer matches the first search');
    await context.close();
  } finally { await browser.close(); }
});

test('collapse saves edits typed while an earlier save is pending', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    for (const action of ['card', 'Escape']) {
      const context = await browser.newContext();
      const handler = server();
      await context.route('**/*', handler);
      const page = await context.newPage();
      await page.goto(`${origin}/notes`);
      await page.locator('.notes-page .note-card').first().waitFor();
      await page.keyboard.press('Meta+j');
      const pane = page.locator('.panel .notes-view');
      await pane.locator('.note-card-main').first().click();
      const editor = pane.locator('.notes-editor textarea');
      await editor.waitFor();
      let release;
      handler.holdNextSave = new Promise(resolve => { release = resolve; });
      const saveStarted = new Promise(resolve => { handler.saveStarted = resolve; });
      await editor.fill('First edit');
      await saveStarted;
      if (action === 'card') await pane.locator('.note-card-main').first().click();
      else await page.keyboard.press('Escape');
      await editor.fill('Second edit during collapse');
      release();
      await pane.locator('.notes-editor').waitFor({ state: 'hidden' });
      assert.equal(handler.notes.find(note => note.id === 'one').body, 'Second edit during collapse');
      await context.close();
    }
  } finally { await browser.close(); }
});

test('a save conflict during collapse keeps the editor and latest text', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const handler = server();
    const firstContext = await browser.newContext();
    const secondContext = await browser.newContext();
    await firstContext.route('**/*', handler);
    await secondContext.route('**/*', handler);
    const first = await firstContext.newPage();
    const second = await secondContext.newPage();
    await first.goto(`${origin}/notes`);
    await first.locator('.notes-page .note-card').first().waitFor();
    await first.keyboard.press('Meta+j');
    const pane = first.locator('.panel .notes-view');
    await pane.locator('.note-card-main').first().click();
    const editor = pane.locator('.notes-editor textarea');
    await second.goto(`${origin}/notes`);
    await second.locator('.note-card-main').first().click();
    const newerSave = second.waitForResponse(response => response.url().endsWith('/notes/one') && response.request().method() === 'PUT');
    await second.locator('.notes-editor textarea').fill('Changed elsewhere');
    assert.equal((await newerSave).status(), 200);
    let release;
    handler.holdNextSave = new Promise(resolve => { release = resolve; });
    const saveStarted = new Promise(resolve => { handler.saveStarted = resolve; });
    await editor.fill('First local edit');
    await saveStarted;
    await first.keyboard.press('Escape');
    await editor.fill('Latest local edit');
    release();
    await first.getByRole('dialog', { name: 'Changed on another device' }).waitFor();
    assert.equal(await editor.inputValue(), 'Latest local edit');
    assert.equal(await pane.locator('.notes-editor').count(), 1);
    await firstContext.close();
    await secondContext.close();
  } finally { await browser.close(); }
});

test('Back and Forward keep their entries, and New clears an active search', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const context = await browser.newContext({ viewport: { width: 390, height: 844 } });
    await context.route('**/*', server());
    const page = await context.newPage();
    await page.goto(`${origin}/notes`);
    await page.locator('.note-card').first().waitFor();
    await page.keyboard.press('Meta+j');
    await page.locator('.panel').waitFor();
    await page.goBack();
    await page.locator('.panel').waitFor({ state: 'hidden' });
    await page.goForward();
    await page.locator('.panel').waitFor();
    await page.keyboard.press('Meta+j');
    await page.locator('.panel').waitFor({ state: 'hidden' });
    await page.getByRole('searchbox', { name: 'Search notes' }).fill('no such note');
    await page.getByText('No matching notes.').waitFor();
    await page.getByRole('button', { name: 'New note' }).click();
    await page.locator('.notes-editor textarea').waitFor();
    assert.equal(await page.getByRole('searchbox', { name: 'Search notes' }).inputValue(), '');
    await context.close();
  } finally { await browser.close(); }
});

test('note activity remembers destinations, selections and earlier text in every layout', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  const shots = process.env.SHOTS_DIR;
  if (shots) await mkdir(shots, { recursive: true });
  try {
    for (const width of [1440, 390]) for (const colorScheme of ['light', 'dark']) {
      const context = await browser.newContext({ viewport: { width, height: width === 390 ? 844 : 1000 }, colorScheme });
      await context.addInitScript(fakeSocket);
      const handler = server();
      await context.route('**/*', handler);
      const page = await context.newPage();
      const errors = []; page.on('pageerror', err => errors.push(err.message));
      await page.goto(`${origin}/notes`);
      await page.locator('.note-card-main').first().click();
      const editor = page.locator('.notes-editor textarea');
      const selected = '# Entry signal\nUse the opening range to identify the first clean break.';
      await editor.fill(`${selected}\n\nKeep this private scratch paragraph in Notes.`);
      await editor.evaluate((node, end) => { node.focus(); node.setSelectionRange(0, end); }, selected.length);
      await page.locator('.notes-editor .notes-actions').getByText('File ticket').click();
      await page.locator('.notes-popover input').fill('rajeshgoli/session-manager');
      await page.locator('.notes-popover').getByRole('button', { name: 'File ticket', exact: true }).click();
      await page.locator('.note-activity-summary').waitFor();
      assert.equal(handler.activities[0].body, selected, 'only the selected text is remembered');
      await editor.fill('# Entry signal\nA revised note with a different entry condition.');
      await page.locator('.notes-editor-bar strong').click();
      await page.waitForFunction(() => document.querySelector('.notes-status')?.textContent?.startsWith('Saved'));
      await page.reload();
      await page.locator('.notes-editor textarea').waitFor();
      await page.locator('.note-activity-heading').click();
      await page.getByRole('button', { name: /View text used/ }).click();
      assert.equal(await page.locator('.note-activity-snapshot pre').textContent(), selected, 'editing and reload preserve the text actually used');
      await page.locator('.notes-editor .notes-actions').getByText('Start agent').click();
      await page.locator('.notes-popover').getByRole('button', { name: 'Start', exact: true }).click();
      await page.waitForFunction(() => document.querySelectorAll('.note-activity-row').length === 2);
      assert.equal(handler.activities[1].kind, 'agent_started');
      assert.equal(handler.activities[1].target, 'started');
      await page.goto(`${origin}/terminal/agent`);
      await page.locator('.term-page[data-connection="Live"]').waitFor();
      await page.keyboard.press('Meta+j');
      await page.locator('.term-panel .note-card-main').first().waitFor();
      if (!await page.locator('.term-panel .notes-editor').count()) await page.locator('.term-panel .note-card-main').first().click();
      await page.locator('.term-panel .notes-editor textarea').fill('Wait for confirmation before entering.');
      await page.locator('.term-panel .notes-editor .notes-actions').getByText('Type into terminal').click();
      await page.waitForFunction(() => document.querySelector('.note-activity-heading')?.textContent.includes('3'));
      assert.equal(handler.activities[2].kind, 'terminal_added');
      assert.equal(handler.activities[2].target, 'agent');
      assert.equal(handler.activities[2].body, 'Wait for confirmation before entering.');
      await page.goto(`${origin}/notes`);
      await page.locator('.notes-editor textarea').waitFor();
      await page.locator('.note-activity-heading').click();
      await page.waitForFunction(() => document.querySelectorAll('.note-activity-row').length === 3);
      await page.locator('.note-activity-heading').click();
      await page.locator('.note-activity-summary').click();
      await page.waitForFunction(() => document.querySelector('.note-activity-heading')?.getAttribute('aria-expanded') === 'true');
      await page.locator('.note-activity-heading').click();
      await page.locator('.note-activity-summary').click();
      await page.waitForFunction(() => document.querySelector('.note-activity-heading')?.getAttribute('aria-expanded') === 'true');
      assert.ok(await page.getByText('Added to terminal', { exact: true }).count());
      assert.equal(await page.evaluate(() => document.documentElement.scrollWidth > innerWidth), false, 'activity introduces no horizontal overflow');
      if (shots) {
        await page.locator('.notes-columns').evaluate(node => { node.scrollTop = 0; });
        await page.screenshot({ path: `${shots}/notes-activity-${width}-${colorScheme}.png`, fullPage: true });
        if (width < 900) {
          await page.locator('.note-activity').scrollIntoViewIfNeeded();
          await page.screenshot({ path: `${shots}/notes-activity-detail-${width}-${colorScheme}.png` });
        }
      }
      assert.deepEqual(errors, []);
      await context.close();
    }
  } finally { await browser.close(); }
});

test('history retries save only the activity without repeating the ticket action', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const context = await browser.newContext();
    const handler = server(); handler.failActivityOnce = true;
    await context.route('**/*', handler);
    const page = await context.newPage();
    await page.goto(`${origin}/notes`);
    await page.locator('.note-card-main').first().click();
    await page.locator('.notes-editor .notes-actions').getByText('File ticket').click();
    await page.locator('.notes-popover input').fill('rajeshgoli/session-manager');
    await page.locator('.notes-popover').getByRole('button', { name: 'File ticket', exact: true }).click();
    await page.getByRole('button', { name: 'Save activity', exact: true }).click();
    await page.locator('.note-activity-summary').waitFor();
    assert.equal(handler.calls.issues.length, 1);
    assert.equal(handler.calls.activities.length, 2);
    assert.equal(handler.calls.activities[0].id, handler.calls.activities[1].id);
    assert.equal(handler.activities.length, 1);
    await context.close();
  } finally { await browser.close(); }
});
