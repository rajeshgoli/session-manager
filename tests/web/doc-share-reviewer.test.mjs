// The reviewer page on the share host (sm#2865 appendix F; ticket-2 row of appendix J):
// a passage comment becomes a draft through the share API, drafts come back on reload,
// and Send review stays off until a verdict is picked.
// Run with node --test; set PLAYWRIGHT_MODULE to playwright's entry point if it is not installed.
import {test} from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';

const src = 'crates/sm-server/src/http/';
const read = name => readFileSync(src + name, 'utf8');
const BOOT = "(JSON.parse(document.getElementById('sm-share-config').textContent));\n";

let chromium = null;
try {
  ({chromium} = await import(process.env.PLAYWRIGHT_MODULE || 'playwright'));
} catch (_) { /* skipped below */ }

const ORIGIN = 'https://review.example.test';
const SHA = 'a'.repeat(40);
const OLD = 'c'.repeat(40);

test('the served script is the reader client booted in share mode, then the reviewer parts', () => {
  const host = read('docs/share_host.rs');
  assert.ok(host.includes('include_str!("../doc_client.js"),'));
  assert.ok(host.includes(JSON.stringify(BOOT).slice(1, -1).replace(/\\'/g, "'")), 'boot line matches this test');
  assert.ok(host.includes('include_str!("../doc_share_client.js")'));
});

function server(page, initialDrafts) {
  const state = {drafts: initialDrafts.slice(), posts: [], reviews: [], sent: [], seq: 0};
  const config = () => ({
    mode: 'share', shareId: 'shr_x', apiBase: '/s/shr_x/~api', sha: SHA, canComment: true, rounds: 1,
    title: 'Board letter', owner_name: 'Rajesh', reviewer_name: 'Alice Chen', shared_at: '2026-12-20T10:00:00Z',
    note: 'Please focus on section 3', commit_sha: SHA, drafts: state.drafts, sent: state.sent, preview: false
  });
  const assets = {
    '/~share-assets/reviewer.js': ['text/javascript', read('doc_client.js') + BOOT + read('doc_share_client.js')],
    '/~share-assets/reviewer.css': ['text/css', read('doc_client.css') + '\n' + read('doc_share_client.css')]
  };
  return page.route(`${ORIGIN}/**`, route => {
    const request = route.request();
    const url = new URL(request.url());
    const json = (status, body) => route.fulfill({status, contentType: 'application/json', body: JSON.stringify(body)});
    if (assets[url.pathname]) return route.fulfill({contentType: assets[url.pathname][0], body: assets[url.pathname][1]});
    if (url.pathname === '/s/shr_x/docs/working/a.html') {
      const cfg = JSON.stringify(config()).replace(/</g, '\\u003c');
      return route.fulfill({contentType: 'text/html', body: `<!doctype html><html><head><title>Board letter</title></head><body>
<h1 data-sm-line="1">Board letter</h1>
<p data-sm-line="2">The first paragraph says something worth questioning.</p>
<p data-sm-line="3">The second paragraph is fine.</p>
<script type="application/json" id="sm-share-config">${cfg}</script>
<link rel="stylesheet" href="/~share-assets/reviewer.css"><script defer src="/~share-assets/reviewer.js"></script>
</body></html>`});
    }
    if (url.pathname === '/s/shr_x/~api/drafts' && request.method() === 'POST') {
      const body = request.postDataJSON();
      state.posts.push(body);
      const draft = {id: 'd' + (++state.seq), doc_id: 'doc', commit_sha: body.sha, line: body.line, quote: body.quote, body: body.body,
        created_at: '2026-12-20T10:00:00Z', updated_at: '2026-12-20T10:00:00Z'};
      state.drafts.push(draft);
      return json(200, draft);
    }
    const one = /^\/s\/shr_x\/~api\/drafts\/(\w+)$/.exec(url.pathname);
    if (one && request.method() === 'DELETE') {
      state.drafts = state.drafts.filter(d => d.id !== one[1]);
      return json(200, {deleted: true, id: one[1]});
    }
    if (url.pathname === '/s/shr_x/~api/review' && request.method() === 'POST') {
      const body = request.postDataJSON();
      state.reviews.push(body);
      state.sent.unshift({submitted_at: '2026-12-20T11:00:00Z', verdict: body.verdict, body: body.body, status: 'queued', comments: []});
      state.drafts = state.drafts.filter(d => d.commit_sha !== body.sha);
      return json(202, {submission_id: body.submission_id, status: 'queued'});
    }
    if (url.pathname === '/s/shr_x/~api/head') {
      const c = config();
      return json(200, {title: c.title, owner_name: c.owner_name, reviewer_name: c.reviewer_name, shared_at: c.shared_at,
        note: c.note, commit_sha: SHA, drafts: state.drafts, sent: state.sent, preview: false});
    }
    return route.fulfill({status: 404, body: ''});
  }).then(() => state);
}

test('a reviewer comments on a passage, finds the draft after a reload, and sends only with a verdict', {skip: !chromium && 'playwright is not installed'}, async () => {
  const browser = await chromium.launch();
  try {
    const page = await browser.newPage();
    const earlier = {id: 'old1', doc_id: 'doc', commit_sha: OLD, line: 2, quote: 'An old passage', body: 'Left from before',
      created_at: '2026-12-01T10:00:00Z', updated_at: '2026-12-01T10:00:00Z'};
    const state = await server(page, [earlier]);
    await page.goto(`${ORIGIN}/s/shr_x/docs/working/a.html`);

    // The header names the owner and the note; no owner bar is drawn.
    await page.getByText('Shared by Rajesh for your review').waitFor();
    await page.getByText('Please focus on section 3').waitFor();
    assert.equal(await page.locator('.bar:visible').count(), 0);

    // The earlier revision's draft is listed read-only, apart from this revision's.
    await page.getByText('Unsent comments on the earlier revision').waitFor();
    await page.getByText('Left from before').waitFor();

    // Select a passage, comment on it: the draft goes to the share's API.
    await page.locator('p[data-sm-line="2"]').click({clickCount: 3});
    await page.locator('button.chip').click();
    await page.locator('sm-doc-bubble[data-kind=composer] textarea').fill('Why this claim?');
    await page.getByRole('button', {name: 'Add draft'}).click();
    await page.getByText('Pending').waitFor();
    assert.equal(state.posts.length, 1);
    assert.equal(state.posts[0].sha, SHA);
    assert.equal(state.posts[0].line, 2);
    assert.match(state.posts[0].quote, /first paragraph/);

    // Drafts persist: a reload shows the pending comment again.
    await page.reload();
    await page.getByText('Why this claim?').waitFor();
    const send = page.getByRole('button', {name: /^Send review/});
    assert.equal(await send.textContent(), 'Send review (1 comment)');

    // Verdict gating: off until a verdict is picked, and off again when it is unpicked.
    assert.equal(await send.isDisabled(), true);
    await page.getByText('Pick a verdict to send your review.').waitFor();
    await page.getByRole('button', {name: 'Needs changes'}).click();
    assert.equal(await send.isEnabled(), true);
    await page.getByRole('button', {name: 'Needs changes'}).click();
    assert.equal(await send.isDisabled(), true);
    await page.getByRole('button', {name: 'Needs changes'}).click();
    await page.getByLabel('Overall comment').fill('Close, but section 3 needs work.');
    await send.click();
    await page.getByText('Sent to Rajesh.').waitFor();
    assert.deepEqual(state.reviews.map(r => [r.sha, r.verdict, r.body]), [[SHA, 'changes_requested', 'Close, but section 3 needs work.']]);
    assert.ok(state.reviews[0].submission_id);
    await page.getByText('What you sent').waitFor();
    assert.equal(await send.isDisabled(), true, 'the verdict resets after sending');

    // Deleting the earlier draft takes two taps.
    await page.getByRole('button', {name: 'Delete'}).click();
    await page.getByRole('button', {name: 'Tap again to delete'}).click();
    await page.getByText('Left from before').waitFor({state: 'detached'});
    assert.deepEqual(state.drafts, []);
  } finally {
    await browser.close();
  }
});
