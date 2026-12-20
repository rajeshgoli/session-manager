// The owner Share panel on the Document page (sm#2865 appendix H; ticket-4 row of appendix J):
// add people, Share again preselects reviewers on an older revision, Revoke asks first and names
// the person, the Email button's mailto body, Retry on a failed reviewer review, and the
// "<Name> (shared)" label in the review history (G6).
// Run with node --test; set PLAYWRIGHT_MODULE to playwright's entry point if it is not installed.
import {test} from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import vm from 'node:vm';
import {
  MAIL_LINE, activeShareCount, lastReviewText, mailtoHref, newerAvailable, recipientsFrom, retryPath,
  shareAgainCandidates, shareBody, sharedNow, verdictLabel,
} from '../../crates/sm-server/src/web/doc-share-model.js';

const web = 'crates/sm-server/src/web/';
const read = name => readFileSync(web + name, 'utf8');

let chromium = null;
try {
  ({chromium} = await import(process.env.PLAYWRIGHT_MODULE || 'playwright'));
} catch (_) { /* browser journeys skipped below */ }

const NEW = 'b'.repeat(40), OLD = 'a'.repeat(40);
const REVISIONS = [
  {sha: NEW, path: '/docs/r/docs/working/a.html?version=b', publishedAt: '2026-12-22T09:00:00Z'},
  {sha: OLD, path: '/docs/r/docs/working/a.html?version=a', publishedAt: '2026-12-20T09:00:00Z'},
];
const share = (id, name, email, sha, extra = {}) => ({
  id, name, email, commit_sha: sha, shared_at: '2026-12-20T10:00:00Z', expires_at: '2027-01-19T10:00:00Z',
  active: true, revoked_at: null, link: `https://review.example.test/s/${id}/docs/working/a.html`, last_review: null, ...extra,
});

test('Share again offers reviewers on an older revision and expired shares, not current ones', () => {
  const alice = share('shr_a', 'Alice Chen', 'alice@example.com', OLD);
  const bob = share('shr_b', 'Bob Ode', 'bob@example.com', NEW);
  const cara = share('shr_c', 'Cara Li', 'cara@example.com', NEW, {active: false});
  assert.deepEqual(shareAgainCandidates([alice, bob, cara], REVISIONS, NEW).map(s => s.id), ['shr_a', 'shr_c']);
  // Viewing the older revision, nobody on the newer one is offered a step back.
  assert.deepEqual(shareAgainCandidates([alice, bob], REVISIONS, OLD).map(s => s.id), []);
  assert.equal(newerAvailable(alice, REVISIONS), true);
  assert.equal(newerAvailable(bob, REVISIONS), false);
  assert.equal(activeShareCount([alice, bob, cara]), 2);
});

test('recipients are checked before sharing and the note is left out when blank', () => {
  assert.deepEqual(recipientsFrom([{name: ' Alice ', email: ' Alice@Example.com '}, {name: '', email: ''}]),
    {recipients: [{name: 'Alice', email: 'Alice@Example.com'}]});
  assert.match(recipientsFrom([{name: '', email: ''}]).error, /Add a name and email/);
  assert.match(recipientsFrom([{name: 'A', email: 'nope'}]).error, /not an email/);
  assert.match(recipientsFrom([{name: '', email: 'a@b.co'}]).error, /Add a name for a@b.co/);
  assert.match(recipientsFrom([{name: 'A', email: 'a@b.co'}, {name: 'B', email: 'A@B.co'}]).error, /listed twice/);
  assert.deepEqual(shareBody(NEW, '  ', [{name: 'A', email: 'a@b.co'}]), {commit_sha: NEW, recipients: [{name: 'A', email: 'a@b.co'}]});
  assert.deepEqual(shareBody(NEW, ' Look at 3 ', [{name: 'A', email: 'a@b.co'}]).note, 'Look at 3');
  const shares = [share('shr_a', 'A', 'a@b.co', NEW), share('shr_x', 'X', 'x@b.co', NEW)];
  assert.deepEqual(sharedNow(shares, [{name: 'A', email: 'A@B.co'}]).map(s => s.id), ['shr_a']);
});

test('the Email button mails the person the subject, note, link and the one-time code line', () => {
  const href = mailtoHref({email: 'alice@example.com', title: 'Board letter', note: 'Please focus on section 3', link: 'https://review.example.test/s/shr_a/x.html'});
  const url = new URL(href);
  assert.equal(url.protocol, 'mailto:');
  assert.equal(url.pathname, 'alice@example.com');
  assert.equal(url.searchParams.get('subject'), 'Review request: Board letter');
  assert.equal(url.searchParams.get('body'), `Please focus on section 3\n\nhttps://review.example.test/s/shr_a/x.html\n\n${MAIL_LINE}`);
  assert.equal(MAIL_LINE, "When you open it, Cloudflare will email you a one-time code to confirm it's you. The link only works for this email address.");
  assert.equal(new URL(mailtoHref({email: 'a@b.co', title: 'T', note: '', link: 'L'})).searchParams.get('body'), `L\n\n${MAIL_LINE}`);
});

test('reviewer verdicts never read as approval, and a failed review offers Retry', () => {
  assert.equal(verdictLabel('approve'), 'Looks good');
  assert.equal(verdictLabel('changes_requested'), 'Needs changes');
  assert.equal(verdictLabel('comment'), 'Comments only');
  assert.match(lastReviewText({submitted_at: '2026-12-21T10:00:00Z', verdict: 'changes_requested', status: 'posted'}), /^Reviewed .* · Needs changes$/);
  const failed = share('shr_a', 'A', 'a@b.co', NEW, {last_review: {submission_id: 'sub-1', submitted_at: '2026-12-21T10:00:00Z', verdict: 'comment', status: 'failed', error: 'PR is locked'}});
  assert.match(lastReviewText(failed.last_review), /was not posted: PR is locked$/);
  assert.equal(retryPath('7d70c8aa', failed), '/docs/7d70c8aa/shares/shr_a/reviews/sub-1/retry');
  assert.equal(retryPath('7d70c8aa', share('shr_b', 'B', 'b@b.co', NEW, {last_review: {submission_id: 's', status: 'posted'}})), null);
});

test('the Share button sits right of the review controls and left of Review; assets are served', () => {
  const reader = read('reader.js');
  const bar = reader.slice(reader.indexOf('<header class="bar doc-bar">'), reader.indexOf('</header>'));
  const order = ['BugButton', 'commentsLabel(review.comments)', 'ShareButton', 'reviewLabel(review?.drafts)'];
  const at = order.map(item => bar.indexOf(item));
  assert.ok(at.every(i => i >= 0), JSON.stringify(at));
  assert.deepEqual([...at].sort((a, b) => a - b), at);
  const assets = readFileSync('crates/sm-server/src/http/web.rs', 'utf8');
  assert.match(assets, /asset!\("doc-share\.js", JS\)/);
  assert.match(assets, /asset!\("doc-share-model\.js", JS\)/);
  // Share calls go out with the browser login only: never the doc page token.
  assert.doesNotMatch(read('doc-share.js'), /doc[_-]?token|X-SM-Doc-Token/i);
});

test('the review history labels an outside reviewer\'s review "<Name> (shared)" with their verdict words (G6)', () => {
  const client = readFileSync('crates/sm-server/src/http/doc_client.js', 'utf8');
  const from = client.indexOf('function sharedName');
  const fn = client.slice(from, client.indexOf('\n', from));
  const context = {};
  vm.runInNewContext(`${fn}\nthis.sharedName = sharedName;`, context);
  assert.equal(context.sharedName({share_id: 'shr_a', reviewer_name: 'Alice Chen'}), 'Alice Chen');
  assert.equal(context.sharedName({share_id: 'shr_a'}), 'Shared reviewer');
  assert.equal(context.sharedName({reviewer_name: 'Alice Chen'}), '', 'no share_id is the owner\'s review');
  assert.equal(context.sharedName({}), '');
  assert.match(client, /\(by \? by \+ ' \(shared\) · ' : ''\) \+ 'Review of '/);
  assert.match(client, /SHARED_VERDICTS = \{ approve: 'Looks good', changes_requested: 'Needs changes', comment: 'Comments only' \}/);
});

// ---- browser journeys ----------------------------------------------------

const ORIGIN = 'https://sm.example.test';
const PAGE = `<!doctype html><html data-theme="light"><head><meta name="viewport" content="width=device-width,initial-scale=1">
<link rel="stylesheet" href="/assets/app.css">
<script type="importmap">{"imports":{"preact":"/assets/vendor/preact.module.js","preact/hooks":"/assets/vendor/hooks.module.js","htm":"/assets/vendor/htm.module.js"}}</script>
</head><body><section class="doc-reader"><header class="bar doc-bar"><strong class="doc-title">Board letter</strong><span class="sp"></span><span id="share" class="doc-menu"></span>
<button class="btn pri">Review</button></header></section>
<script type="module">
import { render, h } from 'preact';
import { ShareButton } from '/assets/doc-share.js';
render(h(ShareButton, ${JSON.stringify({docId: '7d70c8aa', title: 'Board letter', sha: NEW, revisions: REVISIONS})}), document.getElementById('share'));
</script></body></html>`;

async function open(browser, {sharing = true, shares = []} = {}) {
  const page = await browser.newPage({viewport: {width: 1512, height: 820}});
  const state = {shares: shares.map(s => ({...s})), posts: [], errors: []};
  page.on('pageerror', e => state.errors.push(e.message));
  await page.addInitScript(() => { navigator.clipboard.writeText = async text => { window.copied = text; }; });
  await page.route(`${ORIGIN}/**`, async route => {
    const request = route.request(), url = new URL(request.url()), path = url.pathname;
    const json = (status, body) => route.fulfill({status, contentType: 'application/json', body: JSON.stringify(body)});
    if (path === '/') return route.fulfill({contentType: 'text/html', body: PAGE});
    if (path.startsWith('/assets/')) {
      return route.fulfill({contentType: path.endsWith('.css') ? 'text/css' : 'text/javascript', body: readFileSync(web + path.slice(8))});
    }
    if (request.method() !== 'GET' && path.startsWith('/docs/')) state.posts.push({path, body: request.postDataJSON(), headers: request.headers()});
    if (!sharing) return json(404, {detail: 'Sharing is not set up'});
    const listing = () => ({enabled: true, shares: state.shares});
    if (path === '/docs/7d70c8aa/shares' && request.method() === 'GET') return json(200, listing());
    if (path === '/docs/7d70c8aa/shares' && request.method() === 'POST') {
      const body = request.postDataJSON();
      for (const r of body.recipients) {
        const email = r.email.toLowerCase();
        const existing = state.shares.find(s => s.email === email);
        if (existing) Object.assign(existing, {commit_sha: body.commit_sha, active: true});
        else state.shares.unshift(share(`shr_${state.shares.length + 1}`, r.name, email, body.commit_sha));
      }
      return json(200, listing());
    }
    const revoke = /^\/docs\/7d70c8aa\/shares\/(\w+)\/revoke$/.exec(path);
    if (revoke) {
      state.shares = state.shares.filter(s => s.id !== revoke[1]);
      return json(200, {...listing(), cloudflare_pending: false});
    }
    const retry = /^\/docs\/7d70c8aa\/shares\/(\w+)\/reviews\/([\w-]+)\/retry$/.exec(path);
    if (retry) {
      const target = state.shares.find(s => s.id === retry[1]);
      target.last_review = {...target.last_review, status: 'queued', error: null};
      return json(202, {submission_id: retry[2], status: 'queued'});
    }
    return route.fulfill({status: 404, body: ''});
  });
  await page.goto(`${ORIGIN}/`);
  return {page, state};
}

test('the Share button stays hidden when sharing is not set up', {skip: !chromium && 'playwright not installed'}, async () => {
  const browser = await chromium.launch();
  try {
    const {page, state} = await open(browser, {sharing: false});
    await page.waitForTimeout(300);
    assert.equal(await page.locator('.doc-share').count(), 0);
    assert.deepEqual(state.errors, []);
  } finally { await browser.close(); }
});

test('add people, then Copy and Email each new link', {skip: !chromium && 'playwright not installed'}, async () => {
  const browser = await chromium.launch();
  try {
    const {page, state} = await open(browser);
    await page.getByRole('button', {name: 'Share', exact: true}).click();
    await page.getByLabel('Name').fill('Alice Chen');
    await page.getByLabel('Email').fill('Alice@Example.com');
    await page.getByRole('button', {name: '+ Add another person'}).click();
    await page.getByLabel('Name').nth(1).fill('Bob Ode');
    await page.getByLabel('Email').nth(1).fill('bob@example.com');
    await page.getByPlaceholder('Note they see at the top (optional)').fill('Please focus on section 3');
    await page.getByRole('button', {name: 'Share this revision'}).click();
    await page.getByText('Send each person their link').waitFor();
    assert.deepEqual(state.posts[0].body, {commit_sha: NEW, note: 'Please focus on section 3',
      recipients: [{name: 'Alice Chen', email: 'Alice@Example.com'}, {name: 'Bob Ode', email: 'bob@example.com'}]});
    assert.equal(state.posts[0].headers['x-sm-doc-token'], undefined, 'never the doc token');
    const result = page.locator('.share-result');
    const mail = await result.getByRole('link', {name: 'Email'}).first().getAttribute('href');
    const url = new URL(mail);
    assert.equal(url.pathname, 'alice@example.com');
    assert.equal(url.searchParams.get('body'), `Please focus on section 3\n\n${state.shares.find(s => s.name === 'Alice Chen').link}\n\n${MAIL_LINE}`);
    await result.getByRole('button', {name: 'Copy link'}).first().click();
    assert.equal(await page.evaluate(() => window.copied), state.shares.find(s => s.name === 'Alice Chen').link);
    assert.equal(await page.locator('.share-count').textContent(), '2');
    assert.deepEqual(state.errors, []);
  } finally { await browser.close(); }
});

test('Share again preselects reviewers on an older revision; Revoke confirms with the name', {skip: !chromium && 'playwright not installed'}, async () => {
  const browser = await chromium.launch();
  try {
    const {page, state} = await open(browser, {shares: [
      share('shr_a', 'Alice Chen', 'alice@example.com', OLD), share('shr_b', 'Bob Ode', 'bob@example.com', NEW)]});
    await page.getByRole('button', {name: /^Share/}).click();
    const again = page.getByRole('region', {name: 'Share this revision again'});
    assert.equal(await again.getByRole('checkbox').count(), 1);
    assert.equal(await again.getByRole('checkbox').isChecked(), true);
    await expectText(page, 'newer revision available');
    await again.getByRole('button', {name: 'Share again'}).click();
    await page.getByText('Send each person their link').waitFor();
    assert.deepEqual(state.posts[0].body, {commit_sha: NEW, recipients: [{name: 'Alice Chen', email: 'alice@example.com'}]});
    assert.equal(await page.getByRole('region', {name: 'Share this revision again'}).count(), 0);

    const bob = page.locator('.share-person', {hasText: 'Bob Ode'});
    await bob.getByRole('button', {name: 'Revoke'}).click();
    await expectText(page, "Revoke Bob Ode's access? Their link stops working at once.");
    assert.equal(state.posts.length, 1, 'nothing revoked before the confirm');
    await bob.getByRole('button', {name: 'Revoke'}).click();
    await page.locator('.share-person', {hasText: 'Bob Ode'}).waitFor({state: 'detached'});
    assert.equal(state.posts[1].path, '/docs/7d70c8aa/shares/shr_b/revoke');
    assert.equal(await page.locator('.share-count').textContent(), '1');
    assert.deepEqual(state.errors, []);
  } finally { await browser.close(); }
});

test('a failed reviewer review shows its error and Retry re-queues it, then the list is read again', {skip: !chromium && 'playwright not installed'}, async () => {
  const browser = await chromium.launch();
  try {
    const failed = {submission_id: 'sub-1', submitted_at: '2026-12-21T10:00:00Z', verdict: 'changes_requested', status: 'failed', error: 'GitHub refused the review'};
    const {page, state} = await open(browser, {shares: [share('shr_a', 'Alice Chen', 'alice@example.com', NEW, {last_review: failed})]});
    await page.getByRole('button', {name: /^Share/}).click();
    await expectText(page, 'was not posted: GitHub refused the review');
    await page.getByRole('button', {name: 'Retry'}).click();
    await expectText(page, 'Sending review · Needs changes');
    assert.equal(state.posts[0].path, '/docs/7d70c8aa/shares/shr_a/reviews/sub-1/retry');
    assert.equal(await page.getByRole('button', {name: 'Retry'}).count(), 0);
    assert.deepEqual(state.errors, []);
  } finally { await browser.close(); }
});

async function expectText(page, text) {
  await page.getByText(text).first().waitFor({timeout: 3000});
}
