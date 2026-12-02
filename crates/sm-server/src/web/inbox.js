import { useEffect, useLayoutEffect, useRef, useState } from 'preact/hooks';
import { html, api, inboxWrite, bus, usePoll, useShared, openPanel, closePanel, registerPanel, navigate, toast, Links, age, readerPath, openReader } from './ui.js';
export function safeThreadHtml(source) {
  const doc = new DOMParser().parseFromString(source, 'text/html');
  const tags = new Set('DIV SPAN P H1 H2 H3 H4 H5 H6 BLOCKQUOTE PRE CODE STRONG EM DEL UL OL LI TABLE THEAD TBODY TR TH TD A BR HR IMG SUP SUB INPUT'.split(' '));
  for (const node of [...doc.body.querySelectorAll('*')]) {
    if (!tags.has(node.tagName)) { node.remove(); continue; }
    for (const attr of [...node.attributes]) {
      if (!['class','id','data-msg','data-sm-line','href','src','alt','title','type','checked','disabled','start'].includes(attr.name)) node.removeAttribute(attr.name);
    }
    for (const attr of ['href','src']) {
      if (node.hasAttribute(attr)) {
        try { if (!['http:','https:'].includes(new URL(node.getAttribute(attr),location.origin).protocol)) node.removeAttribute(attr); }
        catch (_) { node.removeAttribute(attr); }
      }
    }
    if (node.tagName === 'INPUT') { node.type = 'checkbox'; node.disabled = true; }
  }
  return doc.body.innerHTML;
}
// The thread's agent as `/watch/state` shows it: claims, jobs and facts.
function useWatchedAgent(id) {
  const [doc, , reload] = usePoll(() => id ? api(`/watch/state?session=${encodeURIComponent(id)}`) : Promise.resolve(null), 30000, [id]);
  return [doc?.sessions?.find(session => session.id === id) || null, reload];
}
const factText = facts => !facts ? '' : facts.agent?.state === 'stopped' ? 'Stopped'
  : `${facts.agent?.state === 'working' ? '● Working' : '○ Idle'}${facts.agent?.since ? ` ${age(facts.agent.since)}` : ''}`;
const docRevision = item => {
  const link = new DOMParser().parseFromString(item.html, 'text/html').querySelector('a[href]');
  return link ? { path: readerPath(link.getAttribute('href')), title: link.textContent.trim() } : null;
};
/** "8m", "16h", "2d", then a date: how mail lists date a row. */
export function rowAge(iso, now = Date.now()) {
  const at = Date.parse(iso);
  if (!Number.isFinite(at)) return '';
  const minutes = Math.max(0, Math.floor((now - at) / 60000));
  if (minutes < 60) return minutes < 1 ? 'now' : `${minutes}m`;
  if (minutes < 1440) return `${Math.floor(minutes / 60)}h`;
  if (minutes < 7 * 1440) return `${Math.floor(minutes / 1440)}d`;
  return new Date(at).toLocaleDateString([], { month: 'short', day: 'numeric' });
}
const replyTime = value => value ? new Date(value).toLocaleString([], { dateStyle: 'medium', timeStyle: 'short' }) : 'its last turn';

/**
 * The history heading a row sits under, in local time (sm#2700 B.3): Today,
 * Yesterday, a weekday for the last seven days, "Nov 20", then "Nov 2025"
 * past a year.
 */
export function dayLabel(iso, now = Date.now()) {
  const at = new Date(iso);
  if (!Number.isFinite(at.getTime())) return 'Earlier';
  const midnight = d => new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime();
  const today = new Date(now);
  const days = Math.round((midnight(today) - midnight(at)) / 86400000);
  if (days <= 0) return 'Today';
  if (days === 1) return 'Yesterday';
  if (days < 7) return at.toLocaleDateString([], { weekday: 'long' });
  const yearAgo = new Date(today.getFullYear() - 1, today.getMonth(), today.getDate()).getTime();
  return at.getTime() >= yearAgo
    ? at.toLocaleDateString([], { month: 'short', day: 'numeric' })
    : at.toLocaleDateString([], { month: 'short', year: 'numeric' });
}
/** Consecutive rows under their day heading: `[{label, rows}]`. */
export function byDay(rows, now = Date.now()) {
  const out = [];
  for (const row of rows) {
    const label = dayLabel(row.newest_at, now);
    if (out.at(-1)?.label === label) out.at(-1).rows.push(row);
    else out.push({ label, rows: [row] });
  }
  return out;
}
/** The `open=` ref a waiting item opens in the Inbox, or null when it opens elsewhere. */
export function itemRef(item) {
  try {
    const url = new URL(item.open, 'http://sm.invalid');
    return url.pathname === '/inbox' ? url.searchParams.get('open') : null;
  } catch (_) { return null; }
}
/** The waiting items a thread shows: its own ref, its work thread, or its agent. */
export function itemsFor(waiting, openRef) {
  if (!openRef) return [];
  const workKey = openRef.startsWith('work:') ? openRef.slice(5) : null;
  const agentId = openRef.startsWith('thread:') ? openRef.slice(7) : null;
  return waiting.filter(item => itemRef(item) === openRef
    || (workKey && item.thread_key === workKey)
    || (agentId && !item.thread_key && item.session_id === agentId));
}
/**
 * History as the list draws it: the first page, then older pages, each
 * thread once, without the threads that wait (unless searching, C.3).
 */
export function historyRows(first, older, waiting, searching) {
  const seen = new Set(searching ? [] : waiting.map(item => item.thread_key).filter(Boolean));
  const out = [];
  for (const row of [...(first || []), ...(older || [])]) {
    if (seen.has(row.thread_key)) continue;
    seen.add(row.thread_key);
    out.push(row);
  }
  return out;
}
/** A preview line without markdown's emphasis and code marks. */
export const plainPreview = text => (text || '').replace(/\*\*|__|`/g, '');
const KIND_LABELS = { blocked: 'blocked', ask: 'asks you', message: 'message', review: 'review', prompt: 'Allow prompt',
  ready: 'ready', lane_done: 'lane done', auto_start_failed: 'auto-start failed', started: 'started', follow: 'follow' };
/** The previous page's name for "← back", from the history entry `navigate` pushed (B.2). */
export function backFrom(state) {
  const from = state?.smFrom;
  return from?.title ? { title: from.title, steps: 1 + (from.depth || 0) } : null;
}
const PAGE = 50;
const query = (params) => {
  const search = new URLSearchParams({ format: 'json', layout: '2' });
  for (const [key, value] of Object.entries(params)) if (value) search.set(key, value);
  return `/inbox?${search}`;
};
// The list is a phone list below this width (app.css), with the reader full width.
const phone = () => typeof matchMedia === 'function' && matchMedia('(max-width: 600px)').matches;

export function InboxPage({ openRef }) {
  const shared = useShared('inbox');
  const [text, setText] = useState('');
  const [q, setQ] = useState('');
  const [docs, setDocs] = useState(false);
  useEffect(() => { const t = setTimeout(() => setQ(text.trim()), 250); return () => clearTimeout(t); }, [text]);
  const searching = !!q || docs;
  // The rail polls the first page for everyone (B.7); a search fetches its own.
  const [found, searchError] = usePoll(() => searching
    ? api(query({ q, kind: docs ? 'doc' : '', limit: PAGE }), { headers: { 'x-sm-screen': 'inbox/search' } })
    : Promise.resolve(null), 30000, [q, docs]);
  const data = searching ? found : shared;
  const waiting = (!searching && shared?.waiting) || [];
  const [older, setOlder] = useState({ rows: [], next: undefined, loading: false, error: null });
  const generation = useRef(0);
  useEffect(() => { generation.current++; setOlder({ rows: [], next: undefined, loading: false, error: null }); }, [q, docs]);
  const next = older.next !== undefined ? older.next : data?.next_before;
  // When the first page's end moves (a new thread pushed one out), reload the
  // older range from the new end, so no thread falls between the pages.
  const boundary = useRef(null);
  useEffect(() => {
    const edge = data?.next_before;
    const was = boundary.current;
    boundary.current = edge;
    if (!was || !edge || was === edge || !older.rows.length) return;
    const mine = ++generation.current;
    api(query({ q, kind: docs ? 'doc' : '', limit: Math.min(200, older.rows.length), before: edge }))
      .then(page => { if (mine === generation.current) setOlder({ rows: page.rows, next: page.next_before, loading: false, error: null }); })
      .catch(() => {});
  }, [data?.next_before]);
  const list = useRef(null);
  const more = async () => {
    if (!next || older.loading || !data) return;
    const mine = generation.current;
    setOlder(prev => ({ ...prev, loading: true }));
    try {
      const page = await api(query({ q, kind: docs ? 'doc' : '', limit: PAGE, before: next }));
      if (mine === generation.current) setOlder(prev => ({ rows: [...prev.rows, ...page.rows], next: page.next_before, loading: false, error: null }));
    } catch (error) {
      if (mine === generation.current) setOlder(prev => ({ ...prev, loading: false, error }));
    }
  };
  // Within 600 px of the end, the next page loads (B.3 step 4), also when the list is short.
  // A hidden list (a phone reading a thread) measures zero and must not page.
  const nearEnd = () => { const el = list.current; if (el && el.clientHeight > 0 && el.scrollHeight - el.scrollTop - el.clientHeight < 600) more(); };
  useEffect(() => { if (!older.error) nearEnd(); }, [data, older.rows.length, older.loading, older.error]);
  const rows = historyRows(data?.rows, older.rows, waiting, searching);
  // Arriving with a row open: select it and bring it into view once (B.2).
  const scrolled = useRef(false);
  useEffect(() => {
    if (scrolled.current || !data || !openRef) return;
    scrolled.current = true;
    list.current?.querySelector('.inbox-row.selected')?.scrollIntoView({ block: 'nearest' });
  }, [!!data]);
  // Only threads read inline; an agent or ticket chip opens the shell's details panel.
  const reading = /^(thread|work):/.test(openRef || '') ? openRef : null;
  const workKey = reading?.startsWith('work:') ? reading.slice(5) : null;
  const mine = itemsFor(shared?.waiting || [], reading);
  const selectedRow = rows.find(row => `work:${row.thread_key}` === openRef);
  const threadId = reading?.startsWith('thread:') ? reading.slice(7) : mine.find(item => item.session_id)?.session_id || selectedRow?.session_id;
  const [agent, reloadAgent] = useWatchedAgent(threadId);
  const [busy, setBusy] = useState(false);
  const back = backFrom(typeof history !== 'undefined' ? history.state : null);
  const clears = mine.filter(item => item.clear !== 'none');
  const clear = async () => {
    if (busy || !clears.length) return;
    setBusy(true);
    try {
      for (const item of clears) {
        if (item.clear === 'answered') await api(`/sessions/${encodeURIComponent(item.session_id)}/needs-you/answered`, { method: 'POST', body: {} });
        else await inboxWrite('/inbox/done', { thread_key: item.thread_key });
      }
      toast('Cleared');
      reloadAgent();
      bus.emit('inbox-changed');
    } catch (e) { toast(e.message); }
    finally { setBusy(false); }
  };
  const open = item => { const ref = itemRef(item); if (ref) openPanel(ref); else navigate(item.open); };
  const row = item => {
    const latest = item.doc_url && readerPath(item.doc_url);
    const selected = `work:${item.thread_key}` === openRef;
    return html`<div class=${`inbox-entry${item.unread ? ' unread' : ''}`} key=${item.thread_key}>
      <button class=${`inbox-row${selected ? ' selected' : ''}`} aria-current=${selected ? 'true' : null}
        onClick=${() => docs && latest ? openReader(latest) : openPanel(`work:${item.thread_key}`)}>
        <span class="inbox-row-head">${item.unread ? html`<i class="inbox-dot" aria-label="Unread"></i>` : null}
          ${item.waiting_tone ? html`<i class=${`sw-dot ${item.waiting_tone}`} title="Waiting on you"></i>` : null}
          <strong>${item.title}</strong><time datetime=${item.newest_at} title=${new Date(item.newest_at).toLocaleString()}>${rowAge(item.newest_at)}</time></span>
        <span class="inbox-row-preview">${plainPreview(item.preview)}</span>
        <small>${[item.agents.join(', '), item.repo].filter(Boolean).join(' · ')}</small>
      </button>
      ${latest ? html`<span class="inbox-entry-actions">${docs
        ? html`<button class="inbox-link" onClick=${() => openPanel(`work:${item.thread_key}`)}>Thread ›</button>`
        : html`<button class="inbox-link" onClick=${() => openReader(latest)}>Read ›</button>`}</span>` : null}
    </div>`;
  };
  const waitingRow = item => {
    const selected = itemRef(item) === openRef && !!openRef;
    return html`<button key=${item.key} class=${`inbox-row inbox-waiting-row${selected ? ' selected' : ''}`} aria-current=${selected ? 'true' : null} onClick=${() => open(item)}>
      <span class="inbox-row-head"><i class=${`sw-dot ${item.tone}`}></i><strong>${item.who}</strong>
        <em class="inbox-kind">· ${KIND_LABELS[item.kind] || item.kind}</em><time datetime=${item.at} title=${new Date(item.at).toLocaleString()}>${rowAge(item.at)}</time></span>
      <span class="inbox-waiting-what">${item.what}</span>
    </button>`;
  };
  const count = shared?.waiting?.length || 0;
  const empty = html`<div class="inbox-empty">
    <strong>${count ? `${count} ${count === 1 ? 'thing waits' : 'things wait'} on you` : 'Nothing waits on you'}</strong>
    <p>${count ? 'Select one to read and reply. Older threads are below them, by day.' : 'Older threads are in the list, by day.'}</p></div>`;
  const error = searching ? searchError : null;
  // The thread's onward step, top right (B.5).
  const bar = thread => {
    // The agent the thread is about when the watch knows it, else the thread's live reply target.
    const liveId = agent ? (agent.state !== 'stopped' && agent.facts?.agent?.state !== 'stopped' ? agent.id : null)
      : thread?.reply_options?.find(option => option.status === 'live')?.id;
    const doc = thread?.doc_url && readerPath(thread.doc_url);
    const main = liveId ? html`<button class="btn sm pri" onClick=${() => navigate(`/terminal/${encodeURIComponent(liveId)}`)}>Open terminal</button>`
      : doc && thread.status === 'review_requested' ? html`<button class="btn sm pri" onClick=${() => openReader(`${doc}#sm-review`)}>Review</button>`
      : doc ? html`<button class="btn sm pri" onClick=${() => openReader(doc)}>Read latest</button>` : null;
    return html`${back ? html`<button class="btn sm desk-only" title="Back" onClick=${() => history.go(-back.steps)}>← ${back.title}</button>` : null}
      <button class="btn sm phone-only" onClick=${closePanel}>← Inbox</button>
      <strong class="reader-title">${thread?.title || 'Thread'}</strong>
      ${clears.length ? html`<button class="btn sm" disabled=${busy} title="You dealt with it elsewhere; stop waiting on it" onClick=${clear}>✓ Clear</button>` : null}
      ${main}`;
  };
  const focusReply = !phone() && mine.some(item => ['blocked', 'ask', 'message'].includes(item.kind));
  const section = mine.length ? 'inbox/waiting' : 'inbox/history';
  return html`<div class=${`inbox-layout${reading ? ' reading' : ''}`}>
    <section class="inbox-list" aria-label="Inbox threads" ref=${list} onScroll=${nearEnd}>
      <div class="inbox-search">
        <input type="search" aria-label="Search threads and docs" placeholder="Search threads and docs" value=${text} onInput=${e => setText(e.target.value)} />
        <button class=${`chip${docs ? ' on' : ''}`} aria-pressed=${docs} onClick=${() => setDocs(!docs)}>Docs</button>
      </div>
      ${error ? html`<p role="alert">${error.message}</p>` : null}
      ${!data ? html`<p class="empty">Loading…</p>` : searching
        ? html`<h2>Results</h2>${rows.length ? null : html`<p class="empty">Nothing matches.</p>`}`
        : count ? html`<h2 class="magenta">Waiting on you <span class="count">${count}</span></h2>${waiting.map(waitingRow)}`
        : html`<h2 class="green">Nothing waits on you</h2>`}
      ${searching ? rows.map(row) : byDay(rows).map(day => html`<div key=${day.label}><h2>${day.label}</h2>${day.rows.map(row)}</div>`)}
      ${older.loading ? html`<p class="empty">Loading older threads…</p>` : null}
      ${older.error ? html`<p class="empty">Could not load older threads. <button class="inbox-link" onClick=${() => { setOlder(prev => ({ ...prev, error: null })); }}>Try again</button></p>` : null}
    </section>
    <section class="inbox-reader">
      ${reading ? html`<${Thread} key=${reading} id=${threadId} workKey=${workKey} agent=${agent} controls=${bar} focusReply=${focusReply} screen=${section} />` : empty}
    </section>
  </div>`;
}

export function Thread({ id, workKey, controls, agent, embedded = false, empty = null, focusReply = false, screen = null }) {
  const endpoint = workKey ? `/inbox/thread/${encodeURIComponent(workKey)}` : `/inbox/agent/${encodeURIComponent(id)}`;
  const [data, error, reload] = usePoll(() => api(`${endpoint}?format=json`, screen ? { headers: { 'x-sm-screen': screen } } : {}), 30000, [endpoint]);
  const [body, setBody] = useState('');
  const [quotes, setQuotes] = useState([]);
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState('');
  const [targetId, setTargetId] = useState(null);
  const attempt = useRef(null);
  const items = useRef(null);
  const reply = useRef(null);
  const firstLoad = useRef(true);
  const scrollOnLoad = useRef(true);
  const pinned = useRef(false);
  // Loading a thread marks its messages and follows read (sm#2699's badge).
  useEffect(() => { if (data) bus.emit('inbox-changed'); }, [!!data]);
  const options = data?.reply_options || [];
  const revisionItems = (data?.items || []).filter(item => item.type === 'doc_revision');
  // Pin the document the thread's status describes (the server's choice in
  // a multi-doc thread), so the review label and Review button target it.
  const docOf = item => docRevision(item)?.path?.split('?')[0];
  const statusPath = data?.doc_url ? readerPath(data.doc_url)?.split('?')[0] : null;
  const newestItem = (statusPath && revisionItems.filter(item => docOf(item) === statusPath).at(-1))
    || revisionItems[revisionItems.length - 1];
  const newestDoc = newestItem && docRevision(newestItem);
  const revisions = newestDoc ? revisionItems.filter(item => docOf(item) === newestDoc.path?.split('?')[0]).length : 0;
  const newest = newestDoc?.path ? { item: newestItem, doc: newestDoc } : null;
  // A card keeps the flag it was published with; the thread's status says
  // whether the request is still open (dismissed or reviewed clears it).
  const reviewOpen = data?.status === 'review_requested' && (!statusPath || docOf(newestItem) === statusPath);
  const defaultTarget = options.find(option => option.status === 'live' && option.can_send)
    || options.find(option => option.can_send);
  const target = options.find(option => option.id === targetId && option.can_send) || defaultTarget;
  const replyTo = target ? { name: target.recipient_name || target.name, restores: target.restores, retired_at: target.retired_at } : data?.reply_to;
  const at = new URLSearchParams(location.search).get('at');
  const lastAnchor = useRef(null);
  useLayoutEffect(() => {
    if (data && items.current && (scrollOnLoad.current || (at && at !== lastAnchor.current))) {
      const target = at && [...items.current.querySelectorAll('[id]')].find(node => node.id === at);
      // An explicit `at=` wins; else the message that waits on you (B.2); else the bottom.
      const waits = !target && firstLoad.current && data.waiting_item_id && items.current.querySelector('.thread-waits');
      if (target) {
        lastAnchor.current = at;
        target.scrollIntoView({block:'center'});
        target.classList.add('thread-highlight');
        setTimeout(() => target.classList.remove('thread-highlight'), 2000);
      } else if (waits) waits.scrollIntoView({block:'center'});
      else { items.current.scrollTop = items.current.scrollHeight; pinned.current = true; }
      if (focusReply && firstLoad.current) reply.current?.focus({preventScroll:true});
      firstLoad.current = false;
      scrollOnLoad.current = false;
    }
  }, [data, at]);
  // Keep the newest message in view when the links row arrives above the
  // thread while the reader is at the bottom.
  useEffect(() => {
    const el = items.current;
    const watch = () => { pinned.current = Math.abs(el.scrollHeight - el.clientHeight - el.scrollTop) < 2; };
    el?.addEventListener('scroll', watch);
    return () => el?.removeEventListener('scroll', watch);
  }, []);
  useLayoutEffect(() => {
    if (pinned.current && items.current) items.current.scrollTop = items.current.scrollHeight;
  }, [!!agent]);
  // The newest item that makes the thread wait carries the magenta rule (C.5);
  // the agent panel's embedded thread stays as it was.
  const wid = embedded ? null : data?.waiting_item_id;
  const waits = item => !!wid && (item.id === wid || (item.html || '').includes(`id="${wid}"`));
  const waitsLabel = html`<span class="thread-waits-label">Waiting on you</span>`;
  const quote = e => {
    const link = e.target.closest('a');
    if (link) {
      const url = new URL(link.href);
      if (url.origin === location.origin && url.pathname.startsWith('/docs/')) { e.preventDefault(); openReader(`${url.pathname}${url.search}${url.hash}`); }
      const match = url.href.match(/^https:\/\/github.com\/([^/]+\/[^/]+)\/(?:issues|pull)\/(\d+)/);
      if (match) { e.preventDefault(); openPanel(`ticket:${match[1]}#${match[2]}`); }
      return;
    }
    if (!data?.can_send || busy) return;
    const paragraph = e.target.closest('[data-sm-line]');
    const message = paragraph?.closest('[data-msg]');
    if (message) {
      const q = { message_id: message.dataset.msg, quote: paragraph.textContent.trim() };
      setQuotes(previous => previous.some(x => x.message_id === q.message_id && x.quote === q.quote) ? previous : [...previous, q]);
    }
  };
  const send = async () => {
    if (busy || (!body.trim() && !quotes.length)) return;
    const payload = { body, quotes, ...(target ? { to: target.id } : {}) };
    const signature = JSON.stringify(payload);
    if (attempt.current?.signature !== signature) attempt.current = {signature, id: crypto.randomUUID()};
    setBusy(true); setFailure('');
    try {
      // An agent's thread may be a ticket's work thread; only its send honours the chosen recipient.
      const sendPath = data?.thread_key ? `/inbox/thread/${encodeURIComponent(data.thread_key)}/send` : `${endpoint}/send`;
      await inboxWrite(sendPath, {...payload, submission_id: attempt.current.id});
      scrollOnLoad.current = true;
      attempt.current = null; setBody(''); setQuotes([]); reload();
    } catch (e) { setFailure(e.message); }
    finally { setBusy(false); }
  };
  // An agent that has sent nothing yet has no thread; the host shows what it offers instead.
  if (empty && error?.status === 404 && !data) return empty;
  return html`<section class=${`thread-reader${embedded ? ' embedded' : ''}`}>
    ${embedded ? null : typeof controls === 'function' ? html`<div class="reader-bar">${controls(data)}</div>`
      : html`<div class="reader-bar"><strong class="reader-title">${data?.title || 'Thread'}</strong><span>${data?.status}</span>${controls}</div>`}
    ${agent ? html`<div class="thread-links"><${Links} ticket=${(agent.claims || []).find(item => item.kind === 'ticket')}
      prs=${(agent.claims || []).filter(item => item.kind === 'pr')}
      agent=${{ id: agent.id, name: agent.name, provider: agent.provider, fact: factText(agent.facts) }}
      jobs=${agent.jobs || []} /></div>` : null}
    ${newest ? html`<div class="thread-latest"><span><strong>${newest.doc.title}</strong>
        <small>Revision ${revisions} · ${reviewOpen ? 'review requested' : 'published'} ${rowAge(newest.item.at)} ago</small></span>
        <button class="btn pri" onClick=${() => openReader(newest.doc.path)}>Read latest</button>
        ${reviewOpen ? html`<button class="btn" onClick=${() => openReader(`${newest.doc.path}#sm-review`)}>Review</button>` : null}</div>` : null}
    ${error ? html`<p role="alert">${error.message}</p>` : null}
    <div class="thread-items" ref=${items} onClick=${quote}>${(data?.items || []).map((item,i) => {
      if (item.type === 'doc_revision') {
        const doc = docRevision(item);
        return html`<div key=${i} id=${item.id || null} class=${`thread-doc-card${waits(item) ? ' thread-waits' : ''}`}>
          ${waits(item) ? waitsLabel : null}
          <span class="thread-sender">${item.sender?.name || 'Document'} · ${new Date(item.at).toLocaleString()}</span>
          <strong>${doc?.title || 'Document revision'}</strong>
          <small>${item.pr ? `PR #${item.pr} · ` : ''}${item.sha?.slice(0, 7) || ''} · ${item.review_state === 'requested' ? 'Review requested' : 'Published'}</small>
          ${doc?.path ? html`<span class="thread-doc-actions"><button class="btn sm" onClick=${() => openReader(doc.path)}>Open</button><button class="btn sm" onClick=${() => openReader(`${doc.path}#sm-review`)}>Review</button></span>` : null}
        </div>`;
      }
      const sender = item.sender?.name && !/class="[^"]*\bme\b/.test(item.html);
      return html`<div key=${i} class=${`thread-entry${waits(item) ? ' thread-waits' : ''}`}>
        ${waits(item) ? waitsLabel : null}
        ${sender ? html`<span class="thread-sender">${item.sender.name}</span>` : null}
        ${item.type === 'turn'
          ? html`<div class="b turn"><div class="lbl">${item.finished === false ? 'Reply' : 'Last turn'} · ${new Date(item.at).toLocaleTimeString([], {hour:'numeric', minute:'2-digit'})}</div><div class="md" dangerouslySetInnerHTML=${{__html:safeThreadHtml(item.html)}} /></div>`
          : html`<div dangerouslySetInnerHTML=${{__html:safeThreadHtml(item.html)}} />`}
      </div>`;
    })}${!data ? 'Loading…' : null}</div>
    ${(data?.review_asks || []).map(ask => html`<${ReviewAsk} key=${ask.request_id} ask=${ask} onDone=${reload} />`)}
    <div class="thread-compose">
      ${quotes.map((q,i) => html`<blockquote>${q.quote}<button class="icon-btn" disabled=${busy} title="Remove quote" onClick=${() => setQuotes(quotes.filter((_,n) => n !== i))}>×</button></blockquote>`)}
      ${data?.can_send ? html`${options.length > 1 ? html`<label class="thread-target">Reply to <select aria-label="Reply to" value=${target?.id} disabled=${busy} onChange=${e => setTargetId(e.target.value)}>
          ${options.map(option => html`<option value=${option.id} disabled=${!option.can_send}>${option.name}${option.restores ? ' · restores' : option.status === 'ended' ? ' · ended' : ''}</option>`)}</select></label>` : null}
        ${replyTo?.restores ? html`<p class="thread-reply-hint">${target?.name || replyTo.name} retired at ${replyTime(replyTo.retired_at)}; replying brings it back.</p>` : null}
        <textarea ref=${reply} aria-label="Reply" placeholder=${`Write to ${replyTo?.name || 'agent'}… Click a paragraph to quote it.`} value=${body} disabled=${busy} onInput=${e => setBody(e.target.value)} />
        <button class="btn pri" disabled=${busy || (!body.trim() && !quotes.length)} onClick=${send}>${busy ? 'Sending…' : 'Send'}</button>` : html`<p>No agent is left to reply to.</p>`}
      ${failure ? html`<p role="alert">${failure}</p>` : null}
    </div>
  </section>`;
}
/** "PR #n has no reviewer" (1768 G6): run the policy again, change it, review it yourself, or dismiss it. */
function ReviewAsk({ ask, onDone }) {
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState('');
  const act = async (path, text) => {
    setBusy(true); setFailure('');
    try {
      const result = await api(`/client/review-requests/${encodeURIComponent(ask.request_id)}/${path}`, { method: 'POST', body: {} });
      toast(path !== 'dismiss' && result.state === 'no_reviewer' ? `Still no reviewer for PR #${ask.pr_number}` : text);
      onDone();
    } catch (e) { setFailure(e.message); } finally { setBusy(false); }
  };
  return html`<div class="review-ask"><strong class="magenta">PR #${ask.pr_number} has no reviewer</strong>
    <div class="row"><button class="btn sm pri" disabled=${busy} onClick=${() => act('retry', `Review requested again for PR #${ask.pr_number}`)}>Retry now</button>
      <button class="btn sm" disabled=${busy} onClick=${() => navigate('/settings#reviews')}>Change policy</button>
      <button class="btn sm" disabled=${busy} onClick=${() => act('owner', `You review PR #${ask.pr_number}; sm wakes the author when your review lands`)}>Review it myself</button>
      <button class="btn sm" disabled=${busy} onClick=${() => act('dismiss', `Dismissed PR #${ask.pr_number}`)}>Dismiss</button></div>
    ${failure ? html`<p role="alert" class="err">${failure}</p>` : null}</div>`;
}
// In another page's reading pane the thread fetches its own agent.
function ThreadPanel({ id, controls }) {
  const [agent] = useWatchedAgent(id);
  return html`<${Thread} id=${id} controls=${controls} agent=${agent} />`;
}
registerPanel('thread', ThreadPanel);
