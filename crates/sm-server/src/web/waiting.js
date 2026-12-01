// The top-right badge (sm#2699): one count of everything waiting on the
// owner, on every page, with a menu that opens each item in the Inbox.
// The server computes the list (sm#2700 C.1): `waiting` on
// /inbox?format=json&layout=2, blocked first, then newest. The badge, its
// menu and the Inbox all read that one list.
import { useEffect, useState } from 'preact/hooks';
import { html, bus, navigate, useShared, Popover, Icon, clientNav } from './ui.js';
import { rowAge } from './inbox.js';

/** The badge's items, in the server's order; none until the first poll. */
export function waitingItems(inbox) {
  return inbox?.waiting || [];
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
export function WaitingBadge() {
  const inbox = useShared('inbox');
  const [open, setOpen] = useState(false);
  const [now, setNow] = useState(Date.now());
  const items = waitingItems(inbox);
  const count = items.length;
  const tone = items.some((item) => item.tone === 'red') ? 'red' : 'magenta';
  useTabCount(count);
  const label = count ? `${count} waiting on you` : 'Nothing waiting on you';
  // Opening an item marks it read or seen; refresh soon after, not at the next 30 s poll.
  // The page's first request after the click says it came from the badge (B.9).
  const go = (item) => {
    setOpen(false);
    clientNav.state.pending = 'badge';
    navigate(item.open);
    setTimeout(() => bus.emit('inbox-changed'), 3000);
  };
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
