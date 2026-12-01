import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFile, mkdir } from 'node:fs/promises';

const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || 'playwright');
const assets = new URL('../crates/sm-server/src/web/', import.meta.url);
const screenshots = process.env.SM_SCREENSHOT_DIR || '/private/tmp/sm-1836-screenshots';
const shell = `<!doctype html><html data-theme="light"><head><meta name="viewport" content="width=device-width,initial-scale=1">
<link rel="stylesheet" href="/assets/app.css"><link rel="stylesheet" href="/assets/queue.css">
<script type="importmap">{"imports":{"preact":"/assets/vendor/preact.module.js","preact/hooks":"/assets/vendor/hooks.module.js","htm":"/assets/vendor/htm.module.js"}}</script>
<script id="sm-config" type="application/json">{"inbox_token":"fixture"}</script>
<script type="module" src="/assets/app.js"></script></head><body><div id="app"></div></body></html>`;

// sm#2700 B: Waiting on you, then history by day; search, Docs, ✓ Clear and arrival from the badge.
test('the Inbox: waiting first, history by day, search, Docs, ✓ Clear and arrival from the badge', async () => {
  await mkdir(screenshots, { recursive: true });
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    for (const width of [1512, 390]) for (const theme of ['light', 'dark']) {
      const phone = width === 390;
      const page = await browser.newPage({ viewport: { width, height: phone ? 844 : 820 } });
      const errors = [], sends = [], inboxQueries = [], screens = [];
      let answered = 0;
      page.on('pageerror', error => errors.push(error.message));
      const now = new Date(2026, 10, 30, 19, 0, 0);
      await page.clock.setFixedTime(now);
      const ago = minutes => new Date(now.getTime() - minutes * 60000).toISOString();
      const waiting = () => [
        { key:'agent:blocker', who:'sm-2711', kind:'blocked', what:'Which queue should perf jobs use while the Mac is busy?', at:ago(25), tone:'red',
          open:'/inbox?open=thread:blocker', thread_key:null, session_id:'blocker', clear:'answered' },
        ...(answered ? [] : [{ key:'agent:successor', who:'sm-1782-2', kind:'ask', what:'The revised memo is ready. Merge it?', at:ago(12), tone:'magenta',
          open:'/inbox?open=work:ticket:owner%2Frepo%231782', thread_key:'ticket:owner/repo#1782', session_id:'successor', clear:'answered' }]),
        { key:'board:n1', who:'Board', kind:'ready', what:'#2838 Pricing page rewrite can start', at:ago(40), tone:'magenta',
          open:'/board#lane-3', thread_key:null, session_id:null, clear:'none' },
      ];
      const row = (thread_key, title, minutes, extra = {}) => ({ thread_key, kind:'agent', title, repo:'owner/repo', status:'ended', group:'earlier', folded_by:null,
        preview:`${title} preview`, agents:['sm-agent'], doc_count:0, revision_count:0, session_id:null, newest_at:ago(minutes), unread:false, waiting_tone:null, ...extra });
      const fit = row('ticket:owner/repo#1782', '#1782 Fit and finish', 12, { session_id:'successor', agents:['sm-1782','sm-1782-2'], doc_count:2, revision_count:5,
        doc_url:'/docs/owner/repo/memo?sha=def1234567' });
      const review = row('ticket:owner/repo#1768', '#1768 One review command', 90, { unread:true, doc_count:1, revision_count:2, doc_url:'/docs/owner/repo/review?sha=1' });
      const reviewer = row('agent:reviewer', 'sm-reviewer', 26 * 60);
      const old = row('ticket:owner/repo#1700', '#1700 An old thread', 12 * 1440);
      await page.route('http://localhost/**', async route => {
        const request = route.request(), url = new URL(request.url());
        if (url.pathname.startsWith('/assets/')) {
          const file = url.pathname.slice('/assets/'.length);
          return route.fulfill({ body:await readFile(new URL(file, assets)), contentType:file.endsWith('.css') ? 'text/css' : 'text/javascript' });
        }
        if (url.pathname.startsWith('/docs/')) return route.fulfill({ contentType:'text/html', body:'<!doctype html><title>Memo</title><p>Memo body</p>' });
        if (request.isNavigationRequest()) return route.fulfill({ body:shell, contentType:'text/html' });
        if (url.pathname === '/sessions/successor/needs-you/answered') answered++;
        if (url.pathname.endsWith('/send')) sends.push(request.postDataJSON());
        if (url.pathname.startsWith('/inbox/thread/')) screens.push(request.headers()['x-sm-screen']);
        let data = {};
        if (url.pathname === '/inbox') {
          const q = url.searchParams.get('q'), docs = url.searchParams.get('kind') === 'doc', before = url.searchParams.get('before');
          inboxQueries.push(url.searchParams);
          const base = { needs_you_count:1, blocked_count:1, has_new:true };
          if (q || docs) {
            const all = [{ ...fit, waiting_tone:answered ? null : 'magenta' }, review, reviewer, old]
              .filter(r => (!docs || r.doc_count) && (!q || `${r.title} ${r.preview}`.includes(q)));
            data = { ...base, rows:all, next_before:null };
          } else if (before === 'page-2') data = { ...base, waiting:waiting(), rows:[old], next_before:null };
          else data = { ...base, waiting:waiting(), rows:[...(answered ? [{ ...fit, preview:'You: merge it', newest_at:ago(0) }] : []), review, reviewer], next_before:'page-2' };
        } else if (url.pathname === '/watch/state') data = { sessions:[{ id:'successor', name:'sm-1782-2', provider:'claude', state:'idle', claims:[], jobs:[],
          facts:{ agent:{ state:'idle', since:ago(3) }, you:answered ? null : { kind:'ask', dismissible:true } } }] };
        else if (url.pathname === '/guestbook') data = { entries:[] };
        else if (url.pathname.startsWith('/inbox/thread/')) data = {
          title:'#1782 Fit and finish', status:'live', can_send:true, thread_key:'ticket:owner/repo#1782', doc_url:'/docs/owner/repo/memo?sha=def1234567',
          waiting_item_id:answered ? null : 'msg-two',
          reply_to:{ id:'successor', name:'sm-1782-2', restores:false, retired_at:null },
          reply_options:[
            { id:'former', name:'sm-1782-former', status:'ended', can_send:true, recipient_id:'successor', recipient_name:'sm-1782-2', restores:false },
            { id:'successor', name:'sm-1782-2', status:'live', can_send:true, recipient_id:'successor', restores:false },
            { id:'original', name:'sm-1782', status:'ended', can_send:true, recipient_id:'original', restores:true, retired_at:'2026-09-30T12:00:00Z' },
          ],
          items:[
            { type:'message', at:ago(300), sender:{id:'original',name:'sm-1782',status:'ended'}, html:'<div class="b"><h3>First review</h3><div class="md" data-msg="one"><p data-sm-line="1">Please review the first memo.</p></div></div>' },
            { type:'doc_revision', id:'rev-1', at:ago(200), sender:{id:'original',name:'sm-1782',status:'ended'}, doc_id:'memo', pr:1785, sha:'abc1234567', review_state:'published', html:'<div class="ev">Published: <a href="/docs/owner/repo/memo?sha=abc1234567">Fit and finish memo</a></div>' },
            ...Array.from({ length:12 }, (_, i) => ({ type:'message', at:ago(100 - i), sender:{id:'successor',name:'sm-1782-2',status:'live'}, html:`<div class="b"><div class="md" data-msg="n${i}"><p data-sm-line="1">Progress note ${i + 1}, long enough to take a line.</p></div></div>` })),
            { type:'message', at:ago(12), sender:{id:'successor',name:'sm-1782-2',status:'live'}, html:'<div class="b ask" id="msg-two"><h3>Revision 3</h3><div class="md" data-msg="two"><p data-sm-line="1">The revised memo is ready. Merge it?</p></div></div>' },
            ...Array.from({ length:8 }, (_, i) => ({ type:'turn', finished:true, at:ago(11 - i), sender:{id:'successor',name:'sm-1782-2',status:'live'}, html:`<p>Later turn ${i + 1}</p>` })),
          ], review_asks:[] };
        await route.fulfill({ json:data });
      });
      const theme_ = () => page.evaluate(theme => { document.documentElement.dataset.theme = theme; }, theme);

      // From another page, the badge's item opens the Inbox at the waiting message.
      await page.goto('http://localhost/guestbook');
      await theme_();
      await page.locator('.waiting-btn .waiting-count').getByText('3').waitFor();
      await page.locator('.waiting-btn').click();
      await page.locator('.waiting-item').filter({ hasText:'sm-1782-2' }).click();
      await page.waitForURL(/\/inbox\?open=work:ticket/);
      await page.locator('.thread-waits').waitFor();
      assert.match(await page.locator('.thread-waits').textContent(), /Waiting on you.*The revised memo is ready/s);
      const waitsInView = await page.locator('.thread-waits').evaluate(el => {
        const box = el.getBoundingClientRect(), pane = el.closest('.thread-items').getBoundingClientRect();
        return box.top >= pane.top && box.bottom <= pane.bottom;
      });
      assert.ok(waitsInView, 'the waiting message is in view');
      const focused = await page.evaluate(() => document.activeElement?.getAttribute('aria-label'));
      assert.equal(focused, phone ? null : 'Reply', 'the reply box has focus on a desktop only');
      assert.equal(screens.at(-1), 'inbox/waiting');
      const bar = page.locator('.inbox-reader .reader-bar');
      await bar.getByRole('button', { name:'Open terminal' }).waitFor();
      await bar.getByRole('button', { name:'✓ Clear' }).waitFor();
      if (phone) {
        assert.ok(await bar.getByRole('button', { name:'← Inbox' }).isVisible());
      } else {
        assert.ok(await bar.getByRole('button', { name:'← Guestbook' }).isVisible());
        assert.equal(await page.locator('.inbox-row.selected').count(), 1);
        assert.match(await page.locator('.inbox-row.selected').textContent(), /sm-1782-2/);
      }
      await page.screenshot({ path:`${screenshots}/${width}-${theme}-arrival.png` });
      // A phone reading a thread hides the list; it must not page through history meanwhile.
      if (phone) assert.ok(!inboxQueries.some(params => params.get('before')), 'no paging while the list is hidden');

      // Reply targets still work.
      assert.equal(await page.getByRole('combobox', { name:'Reply to' }).inputValue(), 'successor');
      await page.getByRole('combobox', { name:'Reply to' }).selectOption('original');
      await page.getByText(/sm-1782 retired at .*replying brings it back/).waitFor();
      await page.getByRole('textbox', { name:'Reply' }).fill('One more question');
      await page.getByRole('button', { name:'Send', exact:true }).click();
      await page.waitForFunction(() => document.querySelector('textarea[aria-label="Reply"]')?.value === '');
      assert.equal(sends.at(-1).to, 'original');

      // ✓ Clear: answered elsewhere, so the item leaves Waiting on you and the thread joins Today.
      await bar.getByRole('button', { name:'✓ Clear' }).click();
      await page.getByText('Cleared').waitFor();
      await bar.getByRole('button', { name:'✓ Clear' }).waitFor({ state:'detached' });
      assert.equal(answered, 1);
      await page.locator('.waiting-btn .waiting-count').getByText('2').waitFor();
      if (!phone) {
        await page.getByRole('button', { name:'← Guestbook' }).click();
        await page.waitForURL(/\/guestbook$/);
        await page.goto('http://localhost/inbox');
        await theme_();
      } else {
        await bar.getByRole('button', { name:'← Inbox' }).click();
      }

      // The list: Waiting on you, then Today, Yesterday, then older pages by date.
      await page.locator('.inbox-list h2', { hasText:'Nov 18' }).waitFor();
      assert.deepEqual(await page.locator('.inbox-list h2').allTextContents(), ['Waiting on you 2', 'Today', 'Yesterday', 'Nov 18']);
      assert.deepEqual(await page.locator('.inbox-waiting-row strong').allTextContents(), ['sm-2711', 'Board']);
      assert.ok(inboxQueries.some(params => params.get('before') === 'page-2'), 'the next page loads near the end');
      assert.equal(await page.locator('.inbox-entry.unread .inbox-dot').count(), 1);
      assert.equal(await page.locator('.inbox-entry').filter({ hasText:'#1768' }).getByRole('button', { name:'Read ›' }).count(), 1);
      for (const gone of ['Done', 'Archive', 'Retire…', 'Open', 'Done e']) assert.equal(await page.getByRole('button', { name:gone, exact:true }).count(), 0, gone);
      if (!phone) await page.getByText('2 things wait on you').waitFor();
      await page.screenshot({ path:`${screenshots}/${width}-${theme}-inbox.png` });

      // Search covers waiting threads too, marked with their tone; the Docs chip narrows to docs.
      await page.getByRole('searchbox', { name:'Search threads and docs' }).fill('Fit');
      await page.locator('.inbox-list h2', { hasText:'Results' }).waitFor();
      await page.waitForFunction(() => document.querySelectorAll('.inbox-entry').length === 1);
      assert.equal(inboxQueries.at(-1).get('q'), 'Fit');
      assert.equal(await page.locator('.inbox-waiting-row').count(), 0);
      await page.getByRole('searchbox', { name:'Search threads and docs' }).fill('');
      await page.getByRole('button', { name:'Docs' }).click();
      await page.waitForFunction(() => document.querySelectorAll('.inbox-entry').length === 2);
      assert.equal(inboxQueries.at(-1).get('kind'), 'doc');
      await page.locator('.inbox-entry').filter({ hasText:'#1768' }).locator('.inbox-row').click();
      await page.waitForURL(/\/read\/docs\/owner\/repo\/review/);
      assert.deepEqual(errors, []);
      await page.close();
    }
  } finally { await browser.close(); }
});
