// Run: node --test tests/web/terminal-unicode.test.mjs
// sm#2791: web xterm.js loads Unicode 15 grapheme widths so emoji match tmux 3.6b.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { resolve } from 'node:path';
import { test } from 'node:test';

globalThis.self = globalThis;
const require = createRequire(import.meta.url);
const webRoot = resolve('crates/sm-server/src/web');
const { Terminal } = require(`${webRoot}/vendor/xterm.js`);
const { UnicodeGraphemesAddon } = require(`${webRoot}/vendor/addon-unicode-graphemes.js`);

test('web terminal.js wires UnicodeGraphemesAddon with 15-graphemes active', () => {
  const src = readFileSync(`${webRoot}/terminal.js`, 'utf8');
  assert.match(src, /import '\.\/vendor\/addon-unicode-graphemes\.js';/);
  assert.match(src, /allowProposedApi:\s*true/);
  assert.match(src, /new window\.UnicodeGraphemesAddon\.UnicodeGraphemesAddon\(\)/);
  assert.match(src, /terminal\.unicode\.activeVersion\s*=\s*'15-graphemes'/);
});

test('vendored web xterm.js + UnicodeGraphemesAddon keeps emoji and relative CSI B aligned (#2791)', async () => {
  const term = new Terminal({ cols: 94, rows: 12, scrollback: 0, allowProposedApi: true });
  try {
    term.loadAddon(new UnicodeGraphemesAddon());
    term.unicode.activeVersion = '15-graphemes';
    // Verify activeVersion survives terminal.reset(), which ws.onopen runs on every attach.
    term.reset();
    assert.equal(term.unicode.activeVersion, '15-graphemes');

    const attachment = '  \u25b8 \u{1f4ce} 1 media attached (file, 4.3 MB, image/png)  (ctrl+o to expand)';
    const stream =
      "\x1b[10;1H> Still kind of missing the face, the body is ok. What's the update p" +
      `\x1b[8;1H\x1b[K${attachment}\x1b[2Br` +
      `\x1b[8;1H\x1b[K${attachment}\x1b[2Bro` +
      `\x1b[8;1H\x1b[K${attachment}\x1b[2Brom` +
      `\x1b[8;1H\x1b[K${attachment}\x1b[10;73Hp` +
      `\x1b[8;1H\x1b[K${attachment}\x1b[10;73Hpt for it?` +
      '\x1b[2;1H\x1b[K\u26a0\ufe0f!';
    await new Promise(resolveWrite => term.write(stream, resolveWrite));

    assert.equal(
      term.buffer.active.getLine(9).translateToString(true),
      "> Still kind of missing the face, the body is ok. What's the update prompt for it?",
    );
    const attachRow = term.buffer.active.getLine(7);
    assert.equal(attachRow.getCell(4).getChars(), '\u{1f4ce}');
    assert.equal(attachRow.getCell(4).getWidth(), 2, 'paperclip emoji occupies 2 columns');
    const warnRow = term.buffer.active.getLine(1);
    assert.equal(warnRow.getCell(0).getWidth(), 2, 'variation-selector emoji occupies 2 columns');
    assert.equal(warnRow.getCell(2).getChars(), '!');
  } finally {
    term.dispose();
  }
});
