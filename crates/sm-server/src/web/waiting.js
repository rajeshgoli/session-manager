// The top-right badge (sm#2699): one count of everything waiting on the
// owner, on every page, with a menu that opens each item in the Inbox.
// An item is one live agent's ask (`facts.you` on /watch/state: blocked,
// a message to answer, a doc review, an Allow prompt) or one Inbox row
// the agents' asks do not cover: unseen Board events, a fired follow, a
// blocking ask from a sender that is not a live agent (sm-artifacts).
import { useEffect, useState } from 'preact/hooks';
import { html, bus, navigate, useShared, Popover, Icon } from './ui.js';
import { rowAge } from './inbox.js';

/** One readable line from a message's markdown. */
export function plainLine(text) {
  const line = String(text || '').split('\n').map((l) => l.trim()).find(Boolean) || '';
  return line.replace(/\[([^\]]*)\]\([^)]*\)/g, '$1').replace(/^#+\s*|[*_`]+/g, '').trim();
}

// Ticket and PR thread keys hold `#`; unencoded it would start the fragment.
const inboxPath = (ref) => `/inbox?open=${encodeURIComponent(ref).replace(/%3A/gi, ':')}`;

/**
 * The badge's items, newest first. `sessions` is /watch/state's list and
 * `inbox` the Open Inbox (/inbox?format=json). An ordinary message counts
 * until it is read; a blocking ask, a review or an Allow prompt until it is
 * answered.
 */
export function waitingItems(sessions, inbox) {
  const items = [];
  const asking = new Set();
  const rows = inbox?.rows || [];
  for (const s of sessions || []) {
    const you = s.facts?.you;
    if (s.kind === 'shell' || s.state === 'stopped' || !you) continue;
    if (you.kind === 'message' && you.read === true) continue;
    asking.add(s.id);
    const row = rows.find((r) => r.session_id === s.id && r.group !== 'folded');
    const more = you.more ? ` · +${you.more} more` : '';
    items.push({
      key: `agent:${s.id}`, who: s.name, what: `${plainLine(you.text)}${more}`, at: you.since,
      tone: you.kind === 'blocked' ? 'red' : 'magenta',
      // An Allow prompt is answered in the agent's terminal, not in a thread.
      path: you.kind === 'prompt' ? `/terminal/${encodeURIComponent(s.id)}`
        : inboxPath(row ? `work:${row.thread_key}` : `thread:${s.id}`),
    });
  }
  for (const row of rows) {
    if (row.done || row.group === 'folded' || asking.has(row.cause_session)) continue;
    const board = row.cause === 'board';
    const follow = row.cause === 'follow' && row.group === 'new';
    const ask = row.cause === 'message' && ['blocked', 'needs_you'].includes(row.group);
    if (!board && !follow && !ask) continue;
    items.push({
      key: `row:${row.thread_key}`, who: board ? 'Board' : row.agents?.[0] || row.title, what: plainLine(row.preview),
      at: row.newest_at, tone: row.group === 'blocked' ? 'red' : 'magenta',
      // Board rows open the Board at their lane, as the Inbox's Board row does.
      path: board ? row.url : inboxPath(`work:${row.thread_key}`),
    });
  }
  return items.sort((a, b) => (Date.parse(b.at) || 0) - (Date.parse(a.at) || 0));
}

const PREFIX = /^\(\d+\) /;

/** `(2) sm · Board`: a background tab shows the count too. */
export function countedTitle(title, count) {
  const bare = title.replace(PREFIX, '');
  return count ? `(${count}) ${bare}` : bare;
}

let tabCount = 0;
let titleWatch = null;
function retitle() {
  const next = countedTitle(document.title, tabCount);
  if (next !== document.title) document.title = next;
}

/** Keep the count on the tab title, whoever sets the title next. */
function useTabCount(count) {
  useEffect(() => {
    tabCount = count;
    retitle();
    if (!titleWatch && document.head) {
      titleWatch = new MutationObserver(retitle);
      titleWatch.observe(document.head, { childList: true, subtree: true, characterData: true });
    }
  }, [count]);
}

/** The badge and its menu. Mounted in each page's top-right corner. */
export function WaitingBadge({ sessions }) {
  const inbox = useShared('inbox');
  const [open, setOpen] = useState(false);
  const [now, setNow] = useState(Date.now());
  const items = waitingItems(sessions, inbox);
  const count = items.length;
  const tone = items.some((item) => item.tone === 'red') ? 'red' : 'magenta';
  useTabCount(count);
  const label = count ? `${count} waiting on you` : 'Nothing waiting on you';
  // Opening an item marks it read or seen; refresh soon after, not at the next 30 s poll.
  const go = (item) => { setOpen(false); navigate(item.path); setTimeout(() => bus.emit('inbox-changed'), 3000); };
  const toggle = () => { setNow(Date.now()); setOpen(!open); };
  return html`<span class="anchor waiting">
    <button type="button" class=${`icon-btn waiting-btn${count ? ` ${tone}` : ''}${open ? ' on' : ''}`} data-pop-anchor
      title=${label} aria-label=${label} aria-haspopup="menu" aria-expanded=${open} onClick=${toggle}>
      <${Icon} name="inbox" />${count ? html`<b class="waiting-count">${count}</b>` : null}</button>
    ${open ? html`<${Popover} align="right" onClose=${() => setOpen(false)} className="waiting-pop">
      <div class="waiting-head">Waiting on you</div>
      ${items.length ? items.map((item) => html`<button type="button" key=${item.key} class="waiting-item" onClick=${() => go(item)}>
          <i class=${`sw-dot ${item.tone}`}></i>
          <span class="waiting-who">${item.who}</span>
          <span class="waiting-what" title=${item.what}>${item.what}</span>
          <time datetime=${item.at}>${rowAge(item.at, now)}</time></button>`)
        : html`<p class="waiting-none">Nothing is waiting on you.</p>`}
      <button type="button" class="waiting-all" onClick=${() => { setOpen(false); navigate('/inbox'); }}>Open Inbox</button>
    <//>` : null}
  </span>`;
}
