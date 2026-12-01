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
const { waitingItems, countedTitle, plainLine } = waiting.namespace;

const agent = (id, you, extra = {}) => ({ id, name: `far-${id}`, kind: 'agent', state: 'idle', facts: { you }, ...extra });
const row = (key, extra) => ({ thread_key: key, group: 'new', cause: '', cause_session: null, agents: ['far-x'], title: key,
  preview: 'p', newest_at: '2026-11-30T10:00:00Z', url: `/inbox/thread/${key}`, done: false, ...extra });

test('each live ask is one item; a blocked agent is red', () => {
  const items = waitingItems([
    agent('a', { kind: 'blocked', text: '**Which** venue?', since: '2026-11-30T09:00:00Z', more: 1 }),
    agent('b', { kind: 'doc_review', text: 'Review: Memo', since: '2026-11-30T11:00:00Z', more: 0 }),
    agent('c', { kind: 'prompt', text: 'Allow prompt in its terminal', since: '2026-11-30T10:30:00Z', more: 0 }),
  ], { rows: [] });
  assert.deepEqual(items.map((i) => i.who), ['far-b', 'far-c', 'far-a']);
  assert.equal(items[2].tone, 'red');
  assert.equal(items[2].what, 'Which venue? · +1 more');
  assert.equal(items[1].path, '/terminal/c');
  assert.equal(items[0].path, '/inbox?open=thread:b');
});

test('an ordinary message counts until read; its Inbox row is selected when there is one', () => {
  const unread = agent('a', { kind: 'message', text: 'Done', since: '2026-11-30T09:00:00Z', read: false });
  const rows = [row('ticket:r#1', { session_id: 'a', cause: 'message', cause_session: 'a' })];
  const path = waitingItems([unread], { rows })[0].path;
  assert.equal(path, '/inbox?open=work:ticket:r%231');
  assert.equal(new URL(path, 'http://x').searchParams.get('open'), 'work:ticket:r#1');
  const read = agent('a', { kind: 'message', text: 'Done', since: '2026-11-30T09:00:00Z', read: true });
  assert.equal(waitingItems([read], { rows }).length, 0);
});

test('stopped agents and shells do not count', () => {
  const you = { kind: 'message', text: 'x', since: '2026-11-30T09:00:00Z' };
  assert.equal(waitingItems([agent('a', you, { state: 'stopped' }), agent('b', you, { kind: 'shell' })], null).length, 0);
});

test('Inbox rows add Board events, fired follows and asks no live agent covers', () => {
  const rows = [
    row('board', { cause: 'board', title: 'Board', url: '/board#lane-3', preview: 'Ready in lane 3 · #2838 can start' }),
    row('agent:f', { cause: 'follow', cause_session: 'gone', preview: 'Queue job tests · passed' }),
    row('agent:art', { group: 'needs_you', cause: 'message', cause_session: 'sm-artifacts', agents: ['sm-artifacts'] }),
    // Covered by agent a's own ask, so not counted twice.
    row('ticket:r#2', { group: 'blocked', cause: 'message', cause_session: 'a' }),
    // For information only: a published doc, a finished turn, an agent's reply.
    row('doc:1', { cause: 'doc' }), row('agent:t', { group: 'finished', cause: 'turn' }), row('agent:r', { cause: 'reply' }),
    row('agent:old', { group: 'folded', cause: '' }),
  ];
  const items = waitingItems([agent('a', { kind: 'blocked', text: 'x', since: '2026-11-30T08:00:00Z' })], { rows });
  assert.deepEqual(items.map((i) => i.key).sort(), ['agent:a', 'row:agent:art', 'row:agent:f', 'row:board']);
  const board = items.find((i) => i.key === 'row:board');
  assert.equal(board.who, 'Board');
  assert.equal(board.path, '/board#lane-3');
});

test('the tab title carries the count and drops it at zero', () => {
  assert.equal(countedTitle('sm · Board', 2), '(2) sm · Board');
  assert.equal(countedTitle('(2) sm · Board', 3), '(3) sm · Board');
  assert.equal(countedTitle('(3) sm · Board', 0), 'sm · Board');
});

test('plainLine keeps the first readable line', () => {
  assert.equal(plainLine('\n## Ready\nmore'), 'Ready');
  assert.equal(plainLine('See [#2838](https://x/2838) **now**'), 'See #2838 now');
});
