// Run: node --experimental-vm-modules --test tests/web/terminal-bar.test.mjs
// sm#2756: desktop terminal bar folds secondary controls into ⋯ as it narrows.
import { SourceTextModule } from 'node:vm';
import { readFileSync } from 'node:fs';
import { resolve, dirname } from 'node:path';
import assert from 'node:assert/strict';
import { test } from 'node:test';

const root = resolve('crates/sm-server/src/web');
const modules = new Map();
function load(path) {
  if (modules.has(path)) return modules.get(path);
  const src = path.endsWith('/vendor/xterm.js') || path.endsWith('/vendor/addon-fit.js') || path.endsWith('/vendor/addon-unicode-graphemes.js')
    ? 'export {};'
    : readFileSync(path, 'utf8');
  const m = new SourceTextModule(src, { identifier: path });
  modules.set(path, m);
  return m;
}
const terminal = load(`${root}/terminal.js`);
await terminal.link((name, parent) => load(
  name === 'preact' ? `${root}/vendor/preact.module.js`
    : name === 'preact/hooks' ? `${root}/vendor/hooks.module.js`
      : name === 'htm' ? `${root}/vendor/htm.module.js`
        : resolve(dirname(parent.identifier), name),
));
await terminal.evaluate();
const { desktopBarLayout, needsYou, usesBracketedNoteInsert } = terminal.namespace;

const fullAgent = {
  shell: false,
  hasPill: true,
  hasPillName: false,
  hasTicket: true,
  hasDocs: true,
  hasHide: false,
  hasRetire: true,
  linked: true,
  hasHiddenShells: false,
  disconnected: false,
  panelOpen: false,
};

test('wide desktop terminal bar shows every control, ticket, and pill extras', () => {
  const layout = desktopBarLayout(1300, fullAgent);
  assert.equal(layout.tight, false);
  assert.equal(layout.shortPill, false);
  assert.equal(layout.pillExtras, true);
  assert.equal(layout.showTicket, true);
  assert.equal(layout.showTicketRepo, true);
  assert.equal(layout.showDocs, true);
  assert.equal(layout.showDetails, true);
  assert.equal(layout.showNotes, true);
  assert.equal(layout.notesShortcut, true);
  assert.equal(layout.showHandoff, true);
  assert.equal(layout.showRedraw, true);
  assert.equal(layout.showLinked, true);
});

test('panel-open laptop width folds secondary actions into ⋯ and drops chopped ticket text', () => {
  const layout = desktopBarLayout(580, { ...fullAgent, panelOpen: true });
  assert.equal(layout.tight, true);
  assert.equal(layout.shortPill, false);
  assert.equal(layout.pillExtras, false);
  assert.equal(layout.showDocs, true);
  assert.equal(layout.showDetails, false);
  assert.equal(layout.showNotes, false);
  assert.equal(layout.showHandoff, false);
  assert.equal(layout.showRedraw, false);
  assert.equal(layout.showLinked, false);
  assert.equal(layout.showTicket, false);
});

test('clearing the blocked pill frees bar space for Notes and Details at the same width', () => {
  const layout = desktopBarLayout(580, { ...fullAgent, hasPill: false, panelOpen: true });
  assert.equal(layout.showDocs, true);
  assert.equal(layout.showDetails, true);
  assert.equal(layout.showNotes, true);
  assert.equal(layout.notesShortcut, false);
  assert.equal(layout.showHandoff, false);
});

test('very narrow bar shortens the ask pill label and folds Docs into ⋯ too', () => {
  const layout = desktopBarLayout(440, { ...fullAgent, panelOpen: true });
  assert.equal(layout.tight, true);
  assert.equal(layout.shortPill, true);
  assert.equal(layout.showDocs, false);
  assert.equal(layout.showDetails, false);
  assert.equal(layout.showNotes, false);
  assert.equal(layout.showTicket, false);
});

test('needsYou provides concise short labels for narrow desktop bars', () => {
  const now = Date.parse('2026-12-07T17:30:00Z');
  const blocked = needsYou({
    facts: { you: { kind: 'blocked', since: '2026-12-07T10:30:00Z', text: 'Waiting' } },
  }, now);
  assert.equal(blocked.label, 'Blocked on you');
  assert.equal(blocked.shortLabel, 'Blocked');

  const docReview = needsYou({
    docs: [{ id: 'd1', title: 'Readout', reader_path: '/docs/r/p.html' }],
    facts: { you: { kind: 'doc_review', doc_id: 'd1', since: '2026-12-07T10:30:00Z', text: 'Review' } },
  }, now);
  assert.equal(docReview.label, 'Review doc');
  assert.equal(docReview.shortLabel, 'Review');
});

test('shell terminal folds Hide and secondary buttons when narrow without ever showing Hand off', () => {
  const wideShell = desktopBarLayout(900, { shell: true, hasHide: true, hasRetire: true });
  assert.equal(wideShell.showHandoff, false);
  assert.equal(wideShell.showHide, true);
  assert.equal(wideShell.showDetails, true);
  assert.equal(wideShell.showNotes, true);

  const narrowShell = desktopBarLayout(400, { shell: true, hasHide: true, hasRetire: true, panelOpen: true });
  assert.equal(narrowShell.showHandoff, false);
  assert.equal(narrowShell.showHide, false);
  assert.equal(narrowShell.showDetails, false);
  assert.equal(narrowShell.showNotes, false);
});

test('note insert uses bracketed paste for shells and agy, and typed chunks for Claude/Codex (#2765)', () => {
  assert.equal(usesBracketedNoteInsert('shell', 'shell'), true);
  assert.equal(usesBracketedNoteInsert('agent', 'agy'), true);
  assert.equal(usesBracketedNoteInsert('agent', 'AGY'), true);
  assert.equal(usesBracketedNoteInsert('agent', 'claude'), false);
  assert.equal(usesBracketedNoteInsert('agent', 'codex-fork'), false);
  assert.equal(usesBracketedNoteInsert('agent', undefined), false);
});
