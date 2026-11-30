const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');
const source = fs.readFileSync('crates/sm-server/src/web/queue.js', 'utf8');
const component = source.slice(source.indexOf('export function modelActions'), source.indexOf('export function MacChart')).replaceAll('export ', '');
const context = vm.createContext({ html: (parts, ...values) => parts.reduce((out, part, i) => out + part + (values[i] ?? ''), ''), useState: (value) => [value, () => {}] });
vm.runInContext(component, context);
const cards = JSON.parse(fs.readFileSync('android-app/app/src/test/resources/local-model-card.json', 'utf8'));
for (const card of cards) {
  test(`web Queue renders ${card.state} / ${card.seats_text} with shared server wording`, () => {
    const rendered = context.LocalModelCard({ card });
    for (const text of ['Local model', 'Model', 'Seats', 'Memory headroom', card.model_text, card.seats_text, card.memory_text]) assert.ok(rendered.includes(text), text);
    if (card.reload_text) assert.ok(rendered.includes(card.reload_text));
    else assert.ok(!rendered.includes('<dt>Reload</dt>'));
  });
}
test('web Queue places the Local model card beside Mac memory and handles old responses', () => {
  assert.ok(source.includes('<${LocalModelCard} card=${queue.local_model} />'));
  assert.equal(context.LocalModelCard({}), null);
});

test('web Queue offers Load and Unload for each model state (sm#2692)', () => {
  const labels = (card) => JSON.parse(JSON.stringify(context.modelActions(card).map((b) => b.label)));
  assert.deepEqual(labels({ state: 'ready' }), ['Unload']);
  assert.deepEqual(labels({ state: 'yielded' }), ['Load now', 'Keep unloaded']);
  assert.deepEqual(labels({ state: 'loading' }), ['Loading…']);
  assert.deepEqual(labels({ state: 'draining' }), ['Unloading…']);
  assert.deepEqual(labels({ state: 'unloaded', load_request: { key: 'k', seats: 1, context: 200000 } }), ['Load']);
  assert.deepEqual(labels({ state: 'unloaded', load_request: null }), []);
  assert.ok(context.LocalModelCard({ card: { state: 'ready', seats_used: 0, model_text: 'loaded (x)' } }).includes('>Unload</button>'));
  assert.ok(source.includes("api('/client/model/load', { method: 'POST', body: card.load_request })"));
  assert.ok(source.includes("api('/client/model/unload', { method: 'POST', body: {} })"));
});
