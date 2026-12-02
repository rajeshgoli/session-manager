// Run: node --experimental-vm-modules --test tests/web/waiting.test.mjs
// sm#2699: the top-right badge of everything waiting on the owner.
import { SourceTextModule } from 'node:vm';
import { readFileSync } from 'node:fs';
import { resolve, dirname } from 'node:path';
import assert from 'node:assert/strict';
import { test } from 'node:test';
const root = resolve('crates/sm-server/src/web');
const modules = new Map();
function load(path) {
  if (modules.has(path)) return modules.get(path);
  const m = new SourceTextModule(readFileSync(path, 'utf8'), { identifier: path });
  modules.set(path, m);
  return m;
}
const waiting = load(`${root}/waiting.js`);
await waiting.link((name, parent) => load(name === 'preact' ? `${root}/vendor/preact.module.js` : name === 'preact/hooks' ? `${root}/vendor/hooks.module.js` : name === 'htm' ? `${root}/vendor/htm.module.js` : resolve(dirname(parent.identifier), name)));
await waiting.evaluate();
const { waitingItems, countedTitle, markBadgeSeen, openBadgeItem, readingReview } = waiting.namespace;

test('the badge shows the server\'s waiting list in the server\'s order', () => {
  // The server computes the rule and the order (sm#2700 C.1); the web adds nothing.
  const waitingList = [
    { key: 'agent:a', who: 'sm-2711', tone: 'red', open: '/inbox?open=thread:a' },
    { key: 'agent:b', who: 'shop-412', tone: 'magenta', open: '/inbox?open=work:ticket:r%231' },
    { key: 'board:n1', who: 'Board', tone: 'magenta', open: '/board#lane-3' },
  ];
  assert.deepEqual(waitingItems({ waiting: waitingList, rows: [] }), waitingList);
  assert.deepEqual(waitingItems(null), []);
  // A response without `waiting` (an old server) shows nothing rather than failing.
  assert.deepEqual(waitingItems({ rows: [] }), []);
});

test('the tab title carries the count and drops it at zero', () => {
  assert.equal(countedTitle('sm · Board', 2), '(2) sm · Board');
  assert.equal(countedTitle('(2) sm · Board', 3), '(3) sm · Board');
  assert.equal(countedTitle('(3) sm · Board', 0), 'sm · Board');
});

test('opening a notification hides only that occurrence across later polls', () => {
  const item = { key: 'agent:abc', kind: 'ask', what: 'Proceed?', badge_open: '/terminal/abc?open=thread:abc&at=first' };
  const other = { ...item, key: 'agent:def' };
  markBadgeSeen(item);
  assert.deepEqual(waitingItems({ waiting: [{ ...item }, other] }), [other]);
  const next = { ...item, badge_open: item.badge_open.replace('first', 'second') };
  assert.deepEqual(waitingItems({ waiting: [next] }), [next]);
});

test('a badge click waits for the real navigation handler and preserves unread on cancellation', async () => {
  const { bus } = load(`${root}/ui.js`).namespace;
  const item = { key: 'agent:click', badge_open: '/terminal/click?open=thread:click&at=id' };
  const previous = globalThis.location;
  globalThis.location = new URL('https://sm.example.com/inbox');
  let allow = false;
  const off = bus.on('navigate', async path => {
    await Promise.resolve();
    if (allow) globalThis.location = new URL(path, location.origin);
  });
  try {
    await openBadgeItem(item);
    assert.deepEqual(waitingItems({ waiting: [item] }), [item]);
    allow = true;
    await openBadgeItem(item);
    assert.deepEqual(waitingItems({ waiting: [item] }), []);
  } finally {
    off();
    if (previous === undefined) delete globalThis.location;
    else globalThis.location = previous;
  }
});

test('the loaded document revision acknowledges the review through any reader link', () => {
  const revisions = ['old', 'new'].map(sha => ({ sha, path: '/docs/repo/memo?version=' + sha }));
  const doc = { docId: 'memo', sha: 'new', latestSha: 'new', revisions };
  const item = { kind: 'review', badge_open: '/read' + revisions[1].path };
  assert.equal(readingReview(item, doc), true);
  assert.equal(readingReview(item, { ...doc, sha: 'old' }), false);
  assert.equal(readingReview({ ...item, badge_open: '/read/docs/repo/other?version=new' }, doc), false);
  const byId = { ...item, badge_open: '/read/docs/memo' };
  assert.equal(readingReview(byId, doc), true);
  assert.equal(readingReview(byId, { ...doc, sha: 'old' }), false);
});
