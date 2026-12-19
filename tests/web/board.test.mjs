// Run: node --experimental-vm-modules --test tests/web/board.test.mjs
// Load the actual unbundled modules using their browser import-map equivalents.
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
const board = load(`${root}/board.js`);
await board.link((name, parent) => load(name === 'preact' ? `${root}/vendor/preact.module.js` : name === 'preact/hooks' ? `${root}/vendor/hooks.module.js` : name === 'htm' ? `${root}/vendor/htm.module.js` : resolve(dirname(parent.identifier), name)));
await board.evaluate();
const { groupTickets, visibleOther, openBlockers, blockedText, clockSegments, BALL_TONE, canStart } = board.namespace;
const { startBody, providerDefaults, canStartAnyway, blockedReasons, modelShort, matchType, chipText, autoStartBody, retryBody, defaultType, laneCandidates, CUSTOM } = modules.get(`${root}/board-start.js`).namespace;
const { canStartWhenReady, boardSections } = board.namespace;
const { reviewFallback, reviewerText, switchKind, setPairedProvider, reviewerIncomplete, inheritedPolicy, inheritedText, tier } = modules.get(`${root}/reviews.js`).namespace;
const queueModel = load(`${root}/queue-model.js`);
await queueModel.link(() => { throw new Error('queue-model has no imports'); });
await queueModel.evaluate();
const { reviewJobText } = queueModel.namespace;
const agents = load(`${root}/agents.js`);
await agents.link((name, parent) => load(name === 'preact' ? `${root}/vendor/preact.module.js` : name === 'preact/hooks' ? `${root}/vendor/hooks.module.js` : name === 'htm' ? `${root}/vendor/htm.module.js` : resolve(dirname(parent.identifier), name)));
await agents.evaluate();
const { pairedText, reviewWaitText, jobsFact } = agents.namespace;
const { threadHref } = modules.get(`${root}/ui.js`).namespace;
const { tokens, tokensOf } = modules.get(`${root}/handoff.js`).namespace;
test('handoff thresholds read in tokens with three significant figures', () => {
  assert.deepEqual([350000, 1000000, 206720, 258400, 999999, 1250000, 512].map(tokens), ['350k', '1M', '207k', '258k', '1M', '1.25M', '512']);
  assert.equal(tokensOf(35, 1000000), '350k of 1M tokens');
  assert.equal(tokensOf('80', 258400), '207k of 258k tokens');
  assert.equal(tokensOf('', 258400), '');
  assert.equal(tokensOf(35, undefined), '');
});
test('rows preserve every actionable ticket and sort done by closure time', () => {
  const states = ['needs_you', 'close_ready', 'ready', 'in_progress', 'blocked', 'done'];
  const rows = states.map((state, number) => ({ state, number }));
  const g = groupTickets(rows);
  assert.deepEqual(g.active.map((t) => t.state), states.slice(0, 4));
  assert.deepEqual(g.blocked, [rows[4]]);
  assert.deepEqual(g.done, [rows[5]]);
  assert.deepEqual(groupTickets([{state:'done',closed_at:'2026-09-01'}, {state:'done',closed_at:'2026-09-20'}]).done.map(t => t.closed_at), ['2026-09-20','2026-09-01']);
});
test('other tickets always expose needs-you rows and blockers omit closed dependencies', () => {
  const tickets = Array.from({length:15}, (_,number) => ({state:'ready',number}));
  tickets[14].state = 'needs_you';
  assert.deepEqual(visibleOther(tickets).map(t => t.number), [14,0,1,2,3,4,5,6,7,8]);
  const blocked = {waits_on:[{number:2,state:'done'},{number:3,state:'in_progress'}]};
  assert.deepEqual(openBlockers(blocked).map(t => t.number), [3]);
  assert.equal(blockedText(blocked), '#3');
  assert.equal(threadHref({key:'agent:session-1',at:'message one'}), '/inbox?open=thread:session-1&at=message%20one');
});
test('other tickets sit under their repo top lane; lane-less repos go last', () => {
  const lane = (id, repo) => ({ id, goal: { repo } });
  const lanes = [lane(1, 'o/far'), lane(2, 'o/sm'), lane(3, 'o/far')];
  const others = [{ repo: 'o/sm' }, { repo: 'o/far' }, { repo: 'o/new' }];
  const order = boardSections(lanes, others).map((s) => s.lane ? `lane ${s.lane.id}` : `other ${s.other.repo}`);
  assert.deepEqual(order, ['lane 1', 'other o/far', 'lane 2', 'other o/sm', 'lane 3', 'other o/new']);
  assert.deepEqual(boardSections([], [{ repo: 'o/far' }]).map((s) => s.other.repo), ['o/far']);
});
test('Your move lists what waits on the owner across lanes once each, then startable tickets', () => {
  const { attentionItems, readyItems, shortGoal } = board.namespace;
  const t = (number, state, extra = {}) => ({ repo: 'o/r', number, title: `T${number}`, state, warnings: [], ...extra });
  const lane1 = { id: 1, rank: 1, tickets: [t(1, 'ready'), t(2, 'in_progress', { holder: {}, clock: { ball: 'stalled', text: 'Stalled 9m' } }), t(3, 'needs_you', { needs_you: { text: 'Review PR', url: 'u' } })] };
  const lane2 = { id: 2, rank: 2, tickets: [t(3, 'needs_you', { needs_you: { text: 'Review PR', url: 'u' } }), t(4, 'close_ready'), t(5, 'ready', { warnings: ['merged_not_closed'] }), t(6, 'done', { needs_you: { text: 'old' } })] };
  const other = [{ repo: 'o/r', tickets: [t(7, 'blocked', { auto_start: { state: 'failed', last_error: 'no seat' } }), t(8, 'ready', { holder: {} })] }];
  const items = attentionItems([lane1, lane2], other);
  assert.deepEqual(items.map((i) => [i.ticket.number, i.lane?.id ?? null]), [[3, 1], [4, 2], [5, 2], [7, null], [2, 1]]);
  assert.equal(items[0].url, 'u');
  assert.equal(items[1].close, true);
  assert.match(items[3].text, /no seat/);
  assert.deepEqual(readyItems([lane1, lane2], other).map((i) => i.ticket.number), [1]);
  const pm = { id: 9, rank: 3, autopm: true, tickets: [t(10, 'in_progress', { clock: { ball: 'no_agent', text: 'No agent' } }), t(11, 'ready'), t(12, 'close_ready'), t(13, 'needs_you', { needs_you: { text: 'Ask', url: 'v' } })] };
  assert.deepEqual(attentionItems([pm], []).map((i) => i.ticket.number), [13]);
  assert.deepEqual(readyItems([pm], []).map((i) => i.ticket.number), []);
  assert.equal(shortGoal('Iteration 12 build (goal): compact chains'), 'Iteration 12 build');
  assert.equal(shortGoal('Bugs'), 'Bugs');
});
test('clock clips at the chosen window and preserves gaps and quiet segments', () => {
  const end = '2026-09-30T03:00:00Z';
  const segments = [
    { kind: 'queue', from: '2026-09-29T23:00:00Z', to: '2026-09-30T01:00:00Z' },
    { kind: 'quiet', from: '2026-09-30T02:00:00Z', to: '2026-09-30T04:00:00Z' },
    { kind: 'working', from: '2026-09-29T22:00:00Z', to: '2026-09-29T23:00:00Z' },
  ];
  const result = clockSegments(segments, end, 3);
  assert.equal(result.length, 2);
  assert.equal(result[0].left, 0);
  assert.ok(Math.abs(result[0].width - 100 / 3) < 1e-8);
  assert.equal(result[1].kind, 'quiet');
  assert.ok(Math.abs(result[1].left - 200 / 3) < 1e-8);
  assert.equal(BALL_TONE.job_quiet, 'red');
  assert.equal(BALL_TONE.no_agent, 'red');
  assert.equal(BALL_TONE.awaiting, 'amber');
  assert.equal(clockSegments([], end, 24).length, 0);
});
test('Start uses rendered name and brief and omits provider-default model/effort', () => {
  const ticket = { repo: 'acme/widgets', number: 42 };
  const form = { provider: 'claude', name: 'sm-42-engineer', brief: 'Work ticket #42: widgets', model: null, reasoning_effort: null, working_dir: '/work/widgets' };
  assert.deepEqual(startBody(ticket, form), { ...ticket, provider: 'claude', name: form.name, brief: form.brief });
  assert.equal(startBody(ticket, { ...form, model: 'opus', reasoning_effort: 'high' }).model, 'opus');
  assert.equal(startBody({ ...ticket, state: 'blocked' }, form).start_blocked, true);
  const settings = { new_agent: { claude: { model: null, effort: null }, codex: { model: 'astra', effort: 'high' } } };
  const codex = providerDefaults(settings, 'codex-fork');
  assert.deepEqual(codex, { provider: 'codex-fork', model: 'astra', reasoning_effort: 'high' });
  assert.deepEqual(providerDefaults(settings, 'claude'), { provider: 'claude', model: null, reasoning_effort: null });
});

test('early start follows server warnings and blocked reasons never show an empty waits-on label', () => {
  const ticket = { repo: 'acme/widgets', number: 42, state: 'blocked', warnings: [], waits_on: [{ number: 41, state: 'ready' }] };
  const form = { provider: 'claude', name: 'sm-42-engineer', brief: 'Work #42' };
  assert.equal(canStartAnyway(ticket), true);
  assert.equal(startBody(ticket, form).start_blocked, true);
  assert.deepEqual(blockedReasons(ticket), ['#42 waits on #41, which is not done.']);
  for (const warning of ['stale', 'cycle', 'merged_not_closed']) {
    const blocked = { ...ticket, warnings: [warning], waits_on: [] };
    assert.equal(canStartAnyway(blocked), false);
    assert.equal(startBody(blocked, form).start_blocked, undefined);
    assert.equal(blockedReasons(blocked).length, 1);
    assert.doesNotMatch(blockedReasons(blocked)[0], /waits on/);
  }
  assert.match(blockedReasons({ ...ticket, warnings: ['stale', 'cycle'], waits_on: [] }).join(' '), /stale.*dependency cycle/);
});

test('merged-but-open ready tickets cannot offer Start', () => {
  assert.equal(canStart({ state: 'ready', warnings: ['merged_not_closed'] }), false);
  assert.equal(canStart({ state: 'ready', warnings: [] }), true);
  assert.equal(canStart({ state: 'in_progress' }), false);
});

test('the shown fallback matches the spec table (1768 C2)', () => {
  const text = (reviewer) => reviewFallback(reviewer).map(reviewerText).join(' > ');
  assert.equal(text({ kind: 'github_codex' }), 'Codex run · gpt-6-sol · medium > Claude run · opus · high');
  assert.equal(text({ kind: 'codex', model: 'gpt-6-astra', effort: 'medium' }), 'Claude run · fable · xhigh');
  for (const model of ['gpt-6-sol', 'gpt-5.6-sol', 'gpt-5.6-terra', 'gpt-5.5', 'unknown']) assert.equal(text({ kind: 'codex', model, effort: 'high' }), 'Claude run · opus · high');
  for (const model of ['gpt-6-luna', 'gpt-5.6-luna']) assert.equal(text({ kind: 'codex', model, effort: 'high' }), 'Claude run · sonnet · high');
  assert.equal(text({ kind: 'claude', model: 'fable', effort: 'max' }), 'Codex run · gpt-6-astra · high');
  for (const model of ['opus', 'opus[1m]']) assert.equal(text({ kind: 'claude', model, effort: 'low' }), 'Codex run · gpt-6-sol · medium');
  for (const model of ['sonnet', 'haiku']) assert.equal(text({ kind: 'claude', model, effort: 'low' }), 'Codex run · gpt-6-luna · high');
  assert.equal(text({ kind: 'paired', provider: 'codex', model: 'gpt-6-astra', effort: 'high' }), 'Codex run · gpt-6-astra · high > Claude run · fable · xhigh');
  assert.equal(tier('fable'), 'top'); assert.equal(tier('opus'), 'mid'); assert.equal(tier('haiku'), 'low');
  // A newer Codex version keeps the tier its name ends in (#2674).
  assert.equal(text({ kind: 'paired', provider: 'codex', model: 'gpt-6.3-astra', effort: 'medium' }), 'Codex run · gpt-6.3-astra · medium > Claude run · fable · xhigh');
  assert.equal(text({ kind: 'paired', provider: 'local', model: 'deepseek-v4.1-flash-e312' }), 'Codex run · gpt-6-sol · medium > Claude run · opus · high');
  assert.equal(reviewerText({ kind: 'paired', provider: 'local', model: 'deepseek-v4.1-flash-e312' }), 'Paired Local · deepseek-v4.1-flash-e312');
  assert.equal(text({ kind: 'codex', model: 'gpt-6.3-luna', effort: 'high' }), 'Claude run · sonnet · high');
  assert.equal(tier('gpt-6.3-astra'), 'top'); assert.equal(tier('gpt-6.1-terra'), 'mid');
});

test('switching reviewer kind keeps model and effort only on the same provider', () => {
  assert.deepEqual(switchKind({ kind: 'github_codex' }, 'codex'), { kind: 'codex', model: 'gpt-6-sol', effort: 'medium' });
  assert.deepEqual(switchKind({ kind: 'codex', model: 'gpt-6-astra', effort: 'high' }, 'paired'), { kind: 'paired', provider: 'codex', model: 'gpt-6-astra', effort: 'high' });
  assert.deepEqual(switchKind({ kind: 'paired', provider: 'claude', model: 'fable', effort: 'max' }, 'claude'), { kind: 'claude', model: 'fable', effort: 'max' });
  assert.deepEqual(switchKind({ kind: 'paired', provider: 'local', model: 'deepseek-v4.1-flash-e312' }, 'paired'), { kind: 'paired', provider: 'local', model: 'deepseek-v4.1-flash-e312' });
  assert.deepEqual(switchKind({ kind: 'paired', provider: 'local', model: 'deepseek-v4.1-flash-e312' }, 'codex'), { kind: 'codex', model: 'gpt-6-sol', effort: 'medium' });
  assert.deepEqual(setPairedProvider('local', ['deepseek-v4.1-flash-e312', 'qwen4-35b-a3b']), { kind: 'paired', provider: 'local', model: 'deepseek-v4.1-flash-e312' });
  assert.equal(reviewerIncomplete(setPairedProvider('local', [])), true);
  assert.equal(reviewerIncomplete(setPairedProvider('local', ['deepseek-v4.1-flash-e312'])), false);
  assert.deepEqual(switchKind({ kind: 'codex', model: 'gpt-6-astra', effort: 'high' }, 'claude'), { kind: 'claude', model: 'opus', effort: 'high' });
  assert.deepEqual(switchKind({ kind: 'claude', model: 'fable', effort: 'max' }, 'github_codex'), { kind: 'github_codex' });
});

test('a scope without its own policy names the next scope out', () => {
  const listing = { default: { reviewer: { kind: 'github_codex' } }, policies: [{ scope: 'repo', repo: 'o/a', reviewer: { kind: 'claude', model: 'opus', effort: 'high' } }] };
  assert.equal(inheritedPolicy(listing, { scope: 'lane', repo: 'o/a' }).source, 'repo a');
  assert.equal(inheritedPolicy(listing, { scope: 'lane', repo: 'o/b' }).source, 'the default');
  assert.equal(inheritedPolicy(listing, { scope: 'repo', repo: 'o/a' }).source, 'the default');
  assert.equal(inheritedPolicy(listing, { scope: 'ticket', repo: 'o/a', lanePolicy: { reviewer: { kind: 'github_codex' } } }).source, 'the lane');
  // #2672: an agent's own policy inherits from each PR, not from one scope.
  assert.match(inheritedText(listing, { scope: 'agent' }), /^Uses the PR's ticket, lane or repo policy, else the default: /);
  assert.equal(inheritedText(null, { scope: 'agent' }), 'Loading…');
});

test('Start sends the chosen reviewer and nothing when the ticket keeps its policy', () => {
  const ticket = { repo: 'o/a', number: 1848, state: 'ready' };
  const form = { provider: 'claude', name: 'far-1848', brief: 'b', model: null, reasoning_effort: null };
  assert.equal(startBody(ticket, form).reviewer, undefined);
  const reviewer = { kind: 'paired', provider: 'codex', model: 'gpt-6-astra', effort: 'high' };
  assert.deepEqual(startBody(ticket, { ...form, reviewer }).reviewer, reviewer);
});

test('a review job card names the PR, reviewer, round, author and fallback reason', () => {
  const job = { review: { repo: 'o/far', pr_number: 1851, round: 1, reviewer_label: 'Codex run (gpt-6-sol, medium)', author_name: 'far-1848',
    why: 'GitHub Codex: paused (out of quota since 11:06 pm), so its fallback' } };
  assert.deepEqual(reviewJobText(job), { title: 'review · far #1851', reviewer: 'Codex run', detail: 'gpt-6-sol · medium · round 1 · for far-1848',
    why: 'GitHub Codex: paused (out of quota since 11:06 pm), so its fallback' });
  assert.equal(reviewJobText({ review: { ...job.review, why: 'default' } }).why, null);
  assert.equal(reviewJobText({ review: { ...job.review, policy_source: 'ticket #1848' } }).detail, 'gpt-6-sol · medium · round 1 · for far-1848 · ticket #1848 policy');
  assert.equal(reviewJobText({ label: 'cargo' }), null);
});

test('authors and paired reviewers read their review state on the Agents page', () => {
  const now = Date.parse('2026-10-01T03:00:00Z');
  assert.equal(reviewWaitText({ reviewer_label: 'far-1848-reviewer', since: '2026-10-01T02:42:00Z' }, { pr_number: 1851 }, now), 'Waiting on review by far-1848-reviewer · 18m');
  assert.equal(reviewWaitText(null, { pr_number: 1851, since: '2026-10-01T02:42:00Z' }, now), 'Waiting on review of PR #1851 · 18m');
  const paired = { pr_number: 1851, author_name: 'far-1848', round: 1, ticket: 1848 };
  for (const request_state of ['waiting_reviewer', 'reviewing', 'nudged']) {
    assert.deepEqual(pairedText({ ...paired, request_state }), { active: true, text: 'Reviewing PR #1851 for far-1848 · round 1' });
  }
  assert.deepEqual(pairedText({ ...paired, request_state: null }), { active: false, text: 'Paired reviewer for #1848 · idle' });
  assert.deepEqual(pairedText({ ...paired, ticket: 0, author_session_id: 'a1', author_name: 'sm-art', request_state: null }),
    { active: false, text: 'Paired reviewer for sm-art · idle' });
  assert.equal(pairedText(null), null);
  assert.deepEqual(jobsFact({ paired_reviewer: { ...paired, request_state: 'reviewing' }, facts: { jobs: { text: 'No jobs' } } }), { text: 'Reviewing PR #1851 for far-1848 · round 1', tone: 'amber' });
  assert.deepEqual(jobsFact({ paired_reviewer: { ...paired, request_state: 'reviewing' }, facts: { jobs: { running: 1, text: 'Tests running 3m', tone: 'green' } } }),
    { text: 'Reviewing PR #1851 for far-1848 · round 1 · ▶ Tests running 3m', tone: 'green' });
});

const TYPES = [{ name: 'Top', provider: 'claude', model: 'fable', effort: 'xhigh' },
  { name: 'Mid', provider: 'claude', model: 'opus[1m]', effort: 'high' },
  { name: 'Low', provider: 'claude', model: 'sonnet', effort: 'high' }];
test('start when ready chip names the type, short model and effort', () => {
  assert.deepEqual(['opus[1m]', 'claude-sonnet-4-5', 'fable', null].map(modelShort), ['Opus', 'Sonnet', 'Fable', 'default']);
  const auto = { agent_type: 'Mid', provider: 'claude', model: 'opus[1m]', effort: 'high', state: 'waiting' };
  assert.equal(chipText(auto, false), '⏵ when ready · Mid · Opus high');
  assert.equal(chipText(auto, true), '⏵ paused · Mid · Opus high');
  assert.equal(chipText({ ...auto, state: 'failed' }, true), '⏵ failed · Mid · Opus high');
  assert.equal(chipText({ ...auto, agent_type: null, model: 'astra', effort: 'medium' }, false), '⏵ when ready · Astra medium');
});
test('auto-start bodies send a brief only when edited and keep the stored choice on retry', () => {
  const ticket = { repo: 'o/r', number: 7 };
  assert.deepEqual(autoStartBody(ticket, { provider: 'claude', model: 'sonnet', reasoning_effort: 'high' }, 'Low', null),
    { repo: 'o/r', number: 7, provider: 'claude', agent_type: 'Low', model: 'sonnet', reasoning_effort: 'high' });
  assert.deepEqual(autoStartBody(ticket, { provider: 'codex-fork', model: null, reasoning_effort: null }, null, 'Go'),
    { repo: 'o/r', number: 7, provider: 'codex-fork', brief: 'Go' });
  assert.deepEqual(retryBody({ ...ticket, auto_start: { agent_type: 'Mid', provider: 'claude', model: 'opus[1m]', effort: 'high', brief: null } }),
    { repo: 'o/r', number: 7, provider: 'claude', agent_type: 'Mid', model: 'opus[1m]', reasoning_effort: 'high' });
});
test('agent type defaults: stored choice by value, then Tier line, then last used', () => {
  assert.equal(matchType(TYPES, { provider: 'claude', model: 'sonnet', reasoning_effort: 'high' }), 'Low');
  assert.equal(matchType(TYPES, { provider: 'claude', model: 'sonnet', reasoning_effort: 'max' }), '');
  assert.equal(defaultType({ tier: 'mid' }, TYPES, 'Low'), 'Mid');
  assert.equal(defaultType({ tier: null }, TYPES, 'Low'), 'Low');
  assert.equal(defaultType({ tier: 'Huge' }, TYPES, 'Gone'), '');
  assert.equal(defaultType({ tier: 'Top', auto_start: { agent_type: 'Mid', provider: 'claude', model: 'opus[1m]', effort: 'high' } }, TYPES, ''), 'Mid');
  // Mid was edited in Settings after this ticket was authorized: show the stored values as Custom.
  assert.equal(defaultType({ auto_start: { agent_type: 'Mid', provider: 'claude', model: 'opus', effort: 'high' } }, TYPES, ''), CUSTOM);
});
test('lane form and row entry offer only open tickets nobody holds', () => {
  const tickets = [{ number: 1, state: 'blocked' }, { number: 2, state: 'ready' }, { number: 3, state: 'in_progress' },
    { number: 4, state: 'blocked', holder: { session_id: 'a' } }, { number: 5, state: 'done' }, { number: 6, state: 'ready', warnings: ['merged_not_closed'] },
    { number: 7, state: 'close_ready' }];
  assert.deepEqual(laneCandidates({ goal: { repo: 'o/r', number: 2 }, tickets: tickets.map((t) => ({ repo: 'o/r', ...t })) }).map((t) => t.number), [1]);
  assert.deepEqual(laneCandidates({ goal: { repo: 'o/r', number: 9 }, tickets }).map((t) => t.number), [1, 2]);
  assert.deepEqual(tickets.filter(canStartWhenReady).map((t) => t.number), [1]);
});

test('compact board keeps concurrent waits independent and labels unknown ages honestly', () => {
  const {currentReviews,operationalAge,hasOperations,matchesQuery}=board.namespace;
  const ticket={repo:'a/b',number:1,title:'Simultaneous work',state:'in_progress',holder:{state:'idle'},jobs:[{state:'running',quiet_since:'2026-10-02T00:00:00Z'},{state:'waiting'}],reviews:[{reviewer_label:'Your review'},{reviewer_label:'Codex review'}]};
  assert.equal(currentReviews(ticket).length,2);assert.equal(hasOperations(ticket),true);assert.equal(matchesQuery(ticket,'simultaneous'),true);
  assert.equal(operationalAge(null),'age unavailable');assert.equal(operationalAge('2099-01-01'),'age unavailable');
  assert.equal(matchesQuery(ticket,'#2'),false);assert.equal(matchesQuery(ticket,'goal x','Goal X'),true);
});

test('selection identity deduplicates lane appearances and bulk excludes goals and live work', () => {
  const {distinctTickets,bulkReasons,keepEdit}=modules.get(`${root}/launch-setup.js`).namespace;
  const t={repo:'a/b',number:1,state:'ready'};
  assert.equal(distinctTickets([t,{...t}]).length,1);
  assert.deepEqual(bulkReasons(t,new Set(['a/b#1'])),['lane goal']);
  assert.deepEqual(bulkReasons({...t,holder:{state:'idle'}}),['held']);
  assert.ok(bulkReasons({...t,state:'blocked',warnings:['cycle']}).includes('cycle'));
  assert.equal(keepEdit().behavior,'keep');
});

// sm#2700 B.3: history by day, each thread once, waiting threads above it.
test('inbox history days, waiting refs and agent types match exactly', async () => {
  const { dayLabel, byDay, itemRef, itemsFor, historyRows, backFrom } = modules.get(`${root}/inbox.js`).namespace;
  const now = new Date(2026, 10, 30, 19, 0).getTime();
  const at = (days, hour = 9) => new Date(2026, 10, 30 - days, hour).toISOString();
  assert.equal(dayLabel(at(0), now), 'Today');
  assert.equal(dayLabel(new Date(2026, 10, 29, 23, 59).toISOString(), now), 'Yesterday');
  assert.equal(dayLabel(at(3), now), new Date(2026, 10, 27).toLocaleDateString([], { weekday: 'long' }));
  assert.equal(dayLabel(at(10), now), new Date(2026, 10, 20).toLocaleDateString([], { month: 'short', day: 'numeric' }));
  assert.equal(dayLabel(new Date(2025, 9, 2).toISOString(), now), new Date(2025, 9, 2).toLocaleDateString([], { month: 'short', year: 'numeric' }));
  assert.deepEqual(byDay([{ newest_at: at(0) }, { newest_at: at(0, 8) }, { newest_at: at(1) }], now).map(d => [d.label, d.rows.length]),
    [['Today', 2], ['Yesterday', 1]]);
  const ask = { open: '/inbox?open=work:ticket:acme%2Fshop%23412', thread_key: 'ticket:acme/shop#412', session_id: 's1' };
  const blocked = { open: '/inbox?open=thread:s2', thread_key: null, session_id: 's2' };
  const board = { open: '/board#lane-3', thread_key: null, session_id: null };
  assert.equal(itemRef(ask), 'work:ticket:acme/shop#412');
  assert.equal(itemRef(board), null);
  assert.deepEqual(itemsFor([ask, blocked, board], 'work:ticket:acme/shop#412'), [ask]);
  assert.deepEqual(itemsFor([ask, blocked, board], 'thread:s2'), [blocked]);
  assert.deepEqual(itemsFor([ask, blocked, board], null), []);
  const r = thread_key => ({ thread_key });
  // A page may repeat a thread that moved; a waiting thread stays out of history unless searching.
  assert.deepEqual(historyRows([r('a'), r('b')], [r('b'), r('c'), r('ticket:acme/shop#412')], [ask], false).map(x => x.thread_key), ['a', 'b', 'c']);
  assert.deepEqual(historyRows([r('ticket:acme/shop#412')], [], [ask], true).map(x => x.thread_key), ['ticket:acme/shop#412']);
  assert.deepEqual(backFrom({ smFrom: { title: 'sm-2700', depth: 2 } }), { title: 'sm-2700', steps: 3 });
  assert.equal(backFrom({}), null);
  assert.equal(backFrom(null), null);
  const types = [{ name: 'Sol/Med', provider: 'codex-fork', model: 'gpt-6.1-sol', effort: 'medium' }];
  assert.equal(matchType(types, { provider: 'codex-fork', model: 'gpt-6.1-sol', reasoning_effort: 'medium' }), 'Sol/Med');
  assert.equal(matchType(types, { provider: 'codex-fork', model: 'gpt-6.1-sol', reasoning_effort: 'high' }), '');
});

test('earliest start date offers when-ready and forbids starting anyway', () => {
  const ticket = {state:'blocked', number:1954, waiting_until:'2026-10-13T00:00:00Z', warnings:[]};
  assert.equal(canStart(ticket), false);
  assert.equal(canStartAnyway(ticket), false);
  assert.equal(canStartWhenReady(ticket), true);
  assert.match(blockedReasons(ticket)[0], /Waits until/);
});
