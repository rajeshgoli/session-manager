// New agent workspace regression: run with node --test and PLAYWRIGHT_MODULE if needed.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || 'playwright');
const assets = new URL('../crates/sm-server/src/web/', import.meta.url);
const shell = `<!doctype html><meta name="viewport" content="width=device-width,initial-scale=1">
<link rel="stylesheet" href="/assets/app.css">
<script type="importmap">{"imports":{"preact":"/assets/vendor/preact.module.js","preact/hooks":"/assets/vendor/hooks.module.js","htm":"/assets/vendor/htm.module.js"}}</script>
<script id="sm-config" type="application/json">{"inbox_token":"fixture"}</script>
<div id="app"></div><script type="module">
import {render} from 'preact'; import {html, bus} from '/assets/ui.js';
import {NewAgentPopover} from '/assets/start.js';
window.steps = [];
bus.on('local-start', step => window.steps.push(step));
bus.on('toast', item => { window.notice = item.text; });
bus.on('navigate', path => { window.navigatedTo = path; });
render(html\`<\${NewAgentPopover} onClose=\${()=>{window.closedPopover=true; render(null,document.getElementById('app'))}}/>\`,document.getElementById('app'));
</script>`;
for (const width of [390, 1440]) test(`New agent offers project folders and submits home paths at ${width}px`, async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const page = await browser.newPage({ viewport: { width, height: 900 } });
    const requests = [];
    await page.route('https://start.test/**', async route => {
      const url = new URL(route.request().url());
      const json = body => route.fulfill({ json: body });
      if (url.pathname === '/') return route.fulfill({ contentType: 'text/html', body: shell });
      if (url.pathname === '/client/settings') return json({
        new_agent: { provider: 'claude', claude: {}, codex: {}, workspaces: ['/Users/r/projects/saved'], agent_types: [] },
        workspace_folders: ['another', 'saved', 'backup-manager', 'finviz', 'deskbar', 'codex-fork', 'session-manager', 'fractal-algo-rust', ...Array.from({length: 12}, (_, i) => `extra-${i}`)].map(name => `/Users/r/projects/${name}`),
      });
      if (url.pathname === '/watch/state') return json({ sessions: [
        { state: 'idle', repo: '/Users/r/worktrees/live' },
        { state: 'stopped', repo: '/Users/r/worktrees/stopped' },
      ] });
      if (url.pathname === '/client/session-models') { requests.push(url); return json({ models: [] }); }
      if (url.pathname === '/client/sessions') { requests.push(route.request().postDataJSON()); return json({ id: 'new', name: 'test' }); }
      if (url.pathname.startsWith('/assets/')) return route.fulfill({
        contentType: url.pathname.endsWith('.css') ? 'text/css' : 'text/javascript',
        body: await readFile(new URL(url.pathname.slice('/assets/'.length), assets), 'utf8'),
      });
      return route.abort();
    });
    await page.goto('https://start.test/');
    await page.getByRole('button', { name: 'Change', exact: true }).click();
    const workspace = page.locator('select').filter({ has: page.locator('option[value="__other__"]') });
    assert.deepEqual(await workspace.locator('option').evaluateAll(options => options.map(o => o.value)), [
      ...['fractal-algo-rust', 'session-manager', 'codex-fork', 'deskbar', 'finviz', 'backup-manager', 'saved', 'another', 'extra-0', 'extra-1'].map(name => `/Users/r/projects/${name}`),
      '__more__', '__other__',
    ]);
    await workspace.selectOption('__more__');
    assert.equal(await workspace.inputValue(), '/Users/r/projects/saved');
    const all = await workspace.locator('option').evaluateAll(options => options.map(o => o.value));
    assert.equal(all.length, 22);
    assert.equal(new Set(all).size, all.length);
    assert.ok(all.includes('/Users/r/projects/extra-11'));
    assert.ok(all.includes('/Users/r/worktrees/live'));
    assert.ok(!all.includes('/Users/r/worktrees/stopped'));
    assert.ok(!all.includes('__more__'));
    const moreResponse = page.waitForResponse(r => new URL(r.url()).searchParams.get('working_dir') === '/Users/r/projects/extra-11');
    await workspace.selectOption('/Users/r/projects/extra-11');
    await moreResponse;
    assert.equal(await workspace.inputValue(), '/Users/r/projects/extra-11');
    await workspace.selectOption('/Users/r/projects/another');
    await page.waitForFunction(() => document.body.textContent.includes('Workspace'));
    await workspace.selectOption('__other__');
    const input = page.getByPlaceholder('~/projects/repo');
    await input.fill('relative/path');
    await page.getByRole('button', { name: 'Start', exact: true }).click();
    await page.getByText('Choose a workspace: an absolute path or ~/ path.', { exact: true }).waitFor();
    assert.equal(requests.filter(r => !(r instanceof URL)).length, 0);
    const modelsResponse = page.waitForResponse(r => new URL(r.url()).searchParams.get('working_dir') === '~/projects/another');
    await input.fill(' ~/projects/another ');
    await modelsResponse;
    await page.getByRole('button', { name: 'Start', exact: true }).click();
    await page.waitForFunction(() => window.closedPopover);
    assert.equal(requests.at(-1).working_dir, '~/projects/another');
    assert.equal(await page.evaluate(() => window.navigatedTo), '/terminal/new');
  } finally { await browser.close(); }
});

for (const surface of ['new', 'board']) for (const state of ['absent', 'occupied', 'free', 'unloaded', 'switch', 'failure']) {
  test(`Local ${surface} choice: ${state}`, async () => {
    const browser = await chromium.launch({ channel: 'chrome', headless: true });
    try {
      const page = await browser.newPage({ viewport: { width: 390, height: 1000 } });
      const posted = [];
      const delayed = state === 'switch' || state === 'failure';
      let release;
      const loading = new Promise(resolve => { release = resolve; });
      const boardShell = shell.replace("import {NewAgentPopover} from '/assets/start.js';", "import {TicketStart} from '/assets/board-start.js';")
        .replace('<${NewAgentPopover} onClose=', '<${TicketStart} ticket=${{repo:"acme/repo",number:12,state:"ready",title:"Fix"}} onClose=');
      await page.route('https://start.test/**', async route => {
        const url = new URL(route.request().url());
        const json = body => route.fulfill({ json: body });
        if (url.pathname === '/') return route.fulfill({ contentType: 'text/html', body: surface === 'board' ? boardShell : shell });
        if (url.pathname === '/client/settings') return json({ new_agent: { provider: 'claude', claude: {}, codex: {}, agent_types: [], workspaces: ['/tmp/repo'] } });
        if (url.pathname === '/watch/state') return json({ sessions: [] });
        if (url.pathname === '/client/board/start-options') return json({ provider: 'claude', model: null, working_dir: '/tmp/repo', name: 'fix', brief: 'Fix it' });
        if (url.pathname === '/client/session-models') return json(url.searchParams.get('provider') === 'opencode'
          ? { models: ['absent', 'unloaded'].includes(state) ? [] : ['loaded-model'], available: state === 'free', reason: state === 'occupied' ? 'no local seat free (1/1 used by worker)' : undefined }
          : { models: [] });
        if (url.pathname === '/client/model' && delayed) return json({ catalog: ['loaded-model','inkling-2-mini','qwen3.8-flash-next','qwen4-35b-a3b','deepseek-v4.1-flash-e312','muse-glimmer-1.5-30b'], seats_used: 0, model: {identifier: 'loaded-model', state:'ready'} });
        if (url.pathname === '/client/model/load' && delayed) {
          await loading;
          if (state === 'failure') return route.fulfill({ status: 503, json: { detail: 'Model unavailable' } });
          posted.push(route.request().postDataJSON()); return json({model:{identifier:'inkling-2-mini',state:'ready'}}); }
        if (url.pathname === '/client/model' && state === 'unloaded') return json({ model: { key: 'org/loaded-model', identifier: 'loaded-model', seats: 1, context: 200000, state: 'unloaded' } });
        if (url.pathname === '/client/model/load') { posted.push(route.request().postDataJSON()); return json({}); }
        if (['/client/sessions', '/client/board/start'].includes(url.pathname)) { posted.push(route.request().postDataJSON()); return json({ id: 'new', session_id: 'new', name: 'local' }); }
        if (url.pathname.startsWith('/assets/')) return route.fulfill({ contentType: url.pathname.endsWith('.css') ? 'text/css' : 'text/javascript', body: await readFile(new URL(url.pathname.slice(8), assets), 'utf8') });
        return route.abort();
      });
      await page.goto('https://start.test/');
      await page.getByRole('radio', { name: 'Claude', exact: true }).waitFor();
      // The local model is a preset card beside the agent types, and Local a provider under Other (sm#2307).
      const local = page.locator('.launch-presets .preset', { hasText: 'local/loaded-model' });
      const localRadio = page.getByRole('radio', { name: 'Local', exact: true });
      if (state === 'absent') { assert.equal(await local.count(), 0); assert.equal(await localRadio.count(), 0); return; }
      await local.waitFor();
      if (state === 'unloaded') assert.ok((await local.getAttribute('title')).includes('Local · not loaded; Start loads it (minutes)'));
      if (state === 'occupied') {
        assert.equal(await local.isDisabled(), true);
        assert.ok((await local.getAttribute('title')).includes('no local seat free (1/1 used by worker)'));
        return;
      }
      if (delayed) {
        const tiles = page.locator('.launch-presets .preset');
        for (const label of ['Mini', 'QFN', 'Qwen4', 'DeepSeek', 'Muse']) {
          const tile = tiles.filter({ hasText: 'local/' + label });
          await tile.waitFor();
          assert.equal(await tile.innerText(), 'local/' + label);
          assert.ok(await tile.evaluate(el => el.scrollWidth <= el.clientWidth && el.offsetHeight <= 44));
        }
        await page.getByText('local/Mini', {exact:true}).click();
      } else if (state === 'free') {
        await localRadio.click();
        const model = page.getByRole('combobox', { name: 'Model', exact: true });
        assert.deepEqual(await model.locator('option').allTextContents(), ['loaded-model']);
      } else {
        await local.click();
        assert.equal(await local.getAttribute('aria-pressed'), 'true');
        assert.equal(await localRadio.count(), 0);
      }
      assert.equal(await page.getByRole('radiogroup', { name: 'Effort', exact: true }).count(), 0);
      await page.getByRole('button', { name: 'Start', exact: true }).click();
      await page.waitForFunction(() => window.closedPopover);
      if (delayed) {
        await page.waitForFunction(() => window.steps[0] === 'Loading inkling-2-mini…');
        assert.equal(posted.length, 0);
        await page.evaluate(() => history.pushState({}, '', '/queue'));
        release();
      }
      await page.waitForFunction(() => window.steps.at(-1) === '');
      if (state === 'failure') {
        assert.match(await page.evaluate(() => window.notice), /Could not start inkling-2-mini/);
        assert.equal(posted.length, 0);
        return;
      }
      if (surface === 'new') assert.equal(await page.evaluate(() => window.navigatedTo), delayed ? undefined : '/terminal/new');
      if (state === 'unloaded') assert.deepEqual(posted.shift(), { key: 'org/loaded-model', seats: 1, context: 200000 });
      if (state === 'switch') assert.deepEqual(posted.shift(), {select:'inkling-2-mini'});
      assert.equal(posted.length, 1);
      assert.equal(posted[0].provider, 'opencode');
      assert.equal(posted[0].model, state === 'switch' ? 'inkling-2-mini' : 'loaded-model');
      assert.equal(posted[0].reasoning_effort, undefined);
    } finally { await browser.close(); }
  });
}

for (const surface of ['new', 'board']) for (const hasCustomAgy of [false, true]) {
  test(`Agy Quick Start card on ${surface} (custom=${hasCustomAgy})`, async () => {
    const browser = await chromium.launch({ channel: 'chrome', headless: true });
    try {
      const page = await browser.newPage({ viewport: { width: 390, height: 1000 } });
      const posted = [];
      const boardShell = shell.replace("import {NewAgentPopover} from '/assets/start.js';", "import {TicketStart} from '/assets/board-start.js';")
        .replace('<${NewAgentPopover} onClose=', '<${TicketStart} ticket=${{repo:"acme/repo",number:12,state:"ready",title:"Fix"}} onClose=');
      const agentTypes = [
        { name: 'Mid', provider: 'claude', model: 'opus[1m]', effort: 'high' },
        ...(hasCustomAgy ? [{ name: 'Agy Custom', provider: 'agy', model: 'gemini-4-neon-xhigh', effort: 'xhigh' }] : []),
      ];
      await page.route('https://start.test/**', async route => {
        const url = new URL(route.request().url());
        const json = body => route.fulfill({ json: body });
        if (url.pathname === '/') return route.fulfill({ contentType: 'text/html', body: surface === 'board' ? boardShell : shell });
        if (url.pathname === '/client/settings') return json({
          new_agent: { provider: 'claude', claude: {}, codex: {}, agy: { model: 'gemini-4-neon-high', effort: 'high' }, agent_types: agentTypes, workspaces: ['/tmp/repo'] },
        });
        if (url.pathname === '/watch/state') return json({ sessions: [] });
        if (url.pathname === '/client/board/start-options') return json({ provider: 'claude', model: null, working_dir: '/tmp/repo', name: 'fix', brief: 'Fix it' });
        if (url.pathname === '/client/session-models') return json({ models: ['gemini-4-neon-high', 'gemini-4-neon-xhigh'] });
        if (url.pathname === '/client/model') return json({ model: null });
        if (['/client/sessions', '/client/board/start'].includes(url.pathname)) { posted.push(route.request().postDataJSON()); return json({ id: 'new', session_id: 'new', name: 'everest' }); }
        if (url.pathname.startsWith('/assets/')) return route.fulfill({ contentType: url.pathname.endsWith('.css') ? 'text/css' : 'text/javascript', body: await readFile(new URL(url.pathname.slice(8), assets), 'utf8') });
        return route.abort();
      });
      await page.goto('https://start.test/');
      const agyCards = page.locator('.launch-presets .preset', { hasText: 'Agy' });
      await agyCards.first().waitFor();
      assert.equal(await agyCards.count(), 1, 'should render exactly one Agy Quick Start card without duplicates');
      await agyCards.first().click();
      assert.equal(await agyCards.first().getAttribute('aria-pressed'), 'true');
      assert.equal(await page.getByRole('radio', { name: 'Agy', exact: true }).count(), 0);
      await page.getByRole('button', { name: 'Start', exact: true }).click();
      await page.waitForFunction(() => window.closedPopover);
      assert.equal(posted.length, 1);
      assert.equal(posted[0].provider, 'agy');
      assert.equal(posted[0].model, hasCustomAgy ? 'gemini-4-neon-xhigh' : 'gemini-4-neon-high');
      assert.equal(posted[0].reasoning_effort, hasCustomAgy ? 'xhigh' : 'high');
    } finally { await browser.close(); }
  });
}

test('ConfigFields offers Agy provider and efforts for board lane defaults', async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const page = await browser.newPage({ viewport: { width: 640, height: 600 } });
    const fieldsShell = `<!doctype html><meta name="viewport" content="width=device-width,initial-scale=1">
<script type="importmap">{"imports":{"preact":"/assets/vendor/preact.module.js","preact/hooks":"/assets/vendor/hooks.module.js","htm":"/assets/vendor/htm.module.js"}}</script>
<div id="app"></div><script type="module">
import {render} from 'preact'; import {useState} from 'preact/hooks'; import {html} from '/assets/ui.js';
import {ConfigFields} from '/assets/launch-fields.js';
function Harness() { const [v, setV] = useState({ provider: 'claude', model: null, reasoning_effort: null }); window.lastConfig = v; return html\`<\${ConfigFields} value=\${v} onChange=\${setV} />\`; }
render(html\`<\${Harness} />\`, document.getElementById('app'));
</script>`;
    await page.route('https://start.test/**', async route => {
      const url = new URL(route.request().url());
      if (url.pathname === '/') return route.fulfill({ contentType: 'text/html', body: fieldsShell });
      if (url.pathname.startsWith('/assets/')) return route.fulfill({ contentType: 'text/javascript', body: await readFile(new URL(url.pathname.slice(8), assets), 'utf8') });
      return route.abort();
    });
    await page.goto('https://start.test/');
    const providerSelect = page.locator('label', { has: page.locator('span.l', { hasText: 'Provider' }) }).locator('select');
    assert.deepEqual(await providerSelect.locator('option').evaluateAll(o => o.map(el => el.value)), ['claude', 'codex-fork', 'agy']);
    await providerSelect.selectOption('agy');
    const effortSelect = page.locator('label', { has: page.locator('span.l', { hasText: 'Reasoning effort' }) }).locator('select');
    assert.deepEqual(await effortSelect.locator('option').evaluateAll(o => o.map(el => el.value)), ['', 'low', 'medium', 'high', 'xhigh', 'max']);
    await effortSelect.selectOption('xhigh');
    assert.deepEqual(await page.evaluate(() => window.lastConfig), { provider: 'agy', model: null, reasoning_effort: 'xhigh' });
  } finally { await browser.close(); }
});
