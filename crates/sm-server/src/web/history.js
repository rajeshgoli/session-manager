import { useEffect, useState, useRef, useLayoutEffect } from 'preact/hooks';
import { html, api, usePoll, openPanel, openDoc, openReader, registerPanel, Seg, navigate, toast, Links, LinkedText, linkifyHtml, providerLabel, age, basename } from './ui.js';
import { safeThreadHtml } from './inbox.js';

export function WorkLinks({ work = {} }) {
  return html`<div class="work-links">
    ${[...(work.tickets || []), ...(work.prs || [])].map(item => html`<button class="btn sm" onClick=${() => openPanel(`ticket:${item.repo || work.repo}#${item.number}`)}>#${item.number} ${item.title}</button>`)}
    ${(work.docs || []).map(doc => html`<button class="btn sm" onClick=${() => openDoc(doc.reader_path)}>${doc.title || doc.name}</button>`)}
  </div>`;
}
export function HistoryPage({ path }) {
  const agents = path !== '/history/tickets';
  return html`<div class="content history-page">
    <div class="history-top"><h2>${agents ? 'Bring back an agent' : 'Tickets agents worked on'}</h2>
      <${Seg} label="History" value=${agents ? 'agents' : 'tickets'} onChange=${value => navigate(value === 'agents' ? '/history' : '/history/tickets')}
        options=${[{value:'agents',label:'Agents'},{value:'tickets',label:'Tickets'}]} /></div>
    <${HistoryList} key=${agents} agents=${agents} />
  </div>`;
}
// The whole last turn as markdown, clamped to a few lines until Show more (sm#2292).
function LastTurn({ html: turnHtml }) {
  const body = useRef(null);
  const [open, setOpen] = useState(false);
  const [clipped, setClipped] = useState(false);
  useLayoutEffect(() => {
    const el = body.current;
    if (!el || open) return;
    const measure = () => setClipped(el.scrollHeight > el.clientHeight + 1);
    measure();
    // Images loading and width changes (rotation, resize) move the overflow.
    const observer = new ResizeObserver(measure);
    for (const node of [el, ...el.children]) observer.observe(node);
    return () => observer.disconnect();
  }, [turnHtml, open]);
  return html`<div class="history-last-turn-block">
    <div class="lbl">Last turn</div>
    <div ref=${body} class=${`md history-turn${open ? ' open' : clipped ? ' clipped' : ''}`} dangerouslySetInnerHTML=${{ __html: linkifyHtml(safeThreadHtml(turnHtml)) }} />
    ${clipped || open ? html`<button class="text-button history-more" onClick=${() => setOpen(!open)}>${open ? 'Show less' : 'Show more'}</button>` : null}
  </div>`;
}
function AgentRow({ row, busy, restore }) {
  const work = row.work || {};
  const [ticket, ...tickets] = work.tickets || [];
  return html`<article class="history-card history-agent" data-open-ref=${`agent:${row.id}`}>
    <div class="history-heading">
      <button class="text-button history-name" onClick=${() => openPanel(`agent:${row.id}`)}>${row.name}</button>
      <span class=${`prov ${row.provider === 'opencode' ? 'local' : row.provider === 'agy' ? 'agy' : row.provider.startsWith('codex') ? 'codex' : 'claude'}`}>${providerLabel(row.provider).toUpperCase()}</span>
      ${ticket ? html`<span class="mono">#${ticket.number}</span>` : null}
      <span>· ${row.retired_automatically ? 'retired automatically' : row.state === 'retired' ? 'retired' : 'stopped'} ${age(row.ended_at)} ago</span>
      <span class="mono">${basename(row.working_dir)}</span>
      <button class="btn pri sm history-restore" disabled=${!row.restorable || !!busy} title=${row.unrestorable_reason || 'Restore agent'}
        onClick=${() => restore(row)}>${busy === row.id ? 'Restoring…' : 'Restore'}</button>
    </div>
    ${row.last_turn?.html ? html`<${LastTurn} html=${row.last_turn.html} />`
      : row.last_turn?.text ? html`<p class="history-last-turn">Last turn: “<${LinkedText} text=${row.last_turn.text} />”</p>`
      : row.last_status ? html`<p class="history-last-turn">Last words: “<${LinkedText} text=${row.last_status} />”</p>` : null}
    ${row.transcript_match && html`<p class="history-last-turn"><strong>Transcript match</strong> · ${row.transcript_match}</p>`}
    <${Links} ticket=${ticket} tickets=${tickets} prs=${work.prs || []} docs=${work.docs || []} />
  </article>`;
}
function HistoryList({ agents }) {
  const [filters] = useState(() => new URLSearchParams(location.search));
  const [query, setQuery] = useState(() => filters.get(agents ? 'q' : 'repo') || '');
  const [before, setBefore] = useState(() => filters.get('before') || '');
  const [busy, setBusy] = useState(null);
  const [transcript, setTranscript] = useState('');
  const [results, setResults] = useState(null);
  useEffect(() => {
    if (!transcript) return;
    let active = true;
    async function search() {
      let cursor = '';
      let scanned = 0;
      try {
        do {
          const params = new URLSearchParams({format:'json', q:transcript, transcript:'true', before:cursor});
          const page = await api(`/history/agents?${params}`);
          if (!active) return;
          scanned += page.scanned;
          cursor = page.next_before;
          const progress = {scanned, done:!cursor};
          setResults(previous => ({...progress, agents:[...(previous?.agents || []), ...page.agents]}));
        } while (cursor);
      } catch (error) {
        if (active) setResults(previous => ({...previous, scanned, done:true, error}));
      }
    }
    search();
    return () => { active = false; };
  }, [transcript]);
  const [data, error, reload] = usePoll(() => {
    const params = new URLSearchParams({format:'json', [agents ? 'q' : 'repo']:query, before});
    for (const key of agents ? ['limit'] : ['agent','open','limit']) {
      const value = filters.get(key);
      // `open` also carries legacy shell panel links, which are not filters.
      if (value !== null && (key !== 'open' || !value.includes(':'))) params.set(key, value);
    }
    return api(`${agents ? '/history/agents' : '/history'}?${params}`);
  }, 30000, [query,before]);
  const restore = async agent => {
    if (busy) return;
    setBusy(agent.id);
    try {
      await api(`/sessions/${encodeURIComponent(agent.id)}/restore`, {method:'POST',body:{}});
      setResults(previous => previous?.agents
        ? {...previous, agents:previous.agents.filter(row => row.id !== agent.id)} : previous);
      toast(`Restored ${agent.name}`, () => openPanel(`agent:${agent.id}`));
      reload();
    }
    catch (e) { toast(e.message); }
    finally { setBusy(null); }
  };
  const rows = transcript ? results?.agents || [] : data?.[agents ? 'agents' : 'rows'] || [];
  return html`<label class="list-filter">${agents ? 'Find' : 'Repository'} <input value=${query} placeholder=${agents ? 'Name, ticket, folder or last turn' : 'All repositories'} onInput=${e => {setTranscript('');setQuery(e.target.value);setBefore('');}} /></label>
    ${agents && query.trim() ? html`<button class="btn sm" onClick=${() => {
      if (transcript) setTranscript('');
      else { setResults(null); setTranscript(query.trim()); }
    }}>${transcript ? 'Back to Find' : 'Search saved transcripts'}</button>` : null}
    ${transcript ? html`<p role="status">${results?.done ? 'Searched' : 'Searching'} saved local transcripts · ${results?.scanned || 0} agents checked.</p>` : null}
    ${results?.error && transcript ? html`<p role="alert">${results.error.message}</p>` : null}
    ${error && !transcript ? html`<p role="alert">${error.message}</p>` : null}
    ${!data && !transcript ? html`<p>Loading…</p>` : !rows.length && (!transcript || (results?.done && !results.error)) ? html`<p class="empty">No history matches.</p>` : null}
    ${rows.map(row => agents ? html`<${AgentRow} key=${row.id} row=${row} busy=${busy} restore=${restore} />`
      : html`<article class="history-card">
        <button class="text-button" onClick=${() => openPanel(`ticket:${row.repo}#${row.number}`)}>#${row.number} ${row.title}</button>
        <p class="history-meta">${row.repo} · ${row.state}${(row.flags || []).length ? ` · ${row.flags.join(' · ')}` : ''}</p>
        <${Links} prs=${(row.prs || []).map(pr => ({...pr, repo: row.repo}))} docs=${row.docs || []} />
      </article>`)}
    <div class="list-pagination">${!transcript && before ? html`<button class="btn" onClick=${() => setBefore('')}>Newest</button>` : null}
    ${!transcript && data?.next_before ? html`<button class="btn" onClick=${() => setBefore(data.next_before)}>Older →</button>` : null}</div>`;
}
function Ticket({ id, controls }) {
  const split = id.lastIndexOf('#');
  const slug = id.slice(0,split);
  const repo = slug.split('/').pop();
  const number = id.slice(split+1);
  const [tab, setTab] = useState('github');
  const [github, githubError] = usePoll(() => slug.includes('/')
    ? api(`/client/github/${slug.split('/').map(encodeURIComponent).join('/')}/${encodeURIComponent(number)}`)
    : Promise.resolve(null), 60000, [id]);
  const [history, historyError] = usePoll(() => tab === 'history'
    ? api(`/t/${encodeURIComponent(repo)}/${encodeURIComponent(number)}?format=json`)
    : Promise.resolve(null), 30000, [id, tab]);
  const followLink = (link, event) => {
    if (!link) return;
    const url = new URL(link, location.origin);
    if (url.origin === location.origin && url.pathname.startsWith('/docs/')) {
      event?.preventDefault(); openReader(`${url.pathname}${url.search}${url.hash}`);
    } else {
      const match = url.href.match(/^https:\/\/github.com\/([^/]+\/[^/]+)\/(?:issues|pull)\/(\d+)/);
      if (match) { event?.preventDefault(); openPanel(`ticket:${match[1]}#${match[2]}`); }
    }
  };
  const githubUrl = github?.url || (slug.includes('/') ? `https://github.com/${slug}/issues/${number}` : null);
  return html`<div class="ticket-reader">
    <div class="reader-bar"><strong class="reader-title">#${number} ${github?.title || history?.item.title || repo}</strong>
      ${githubUrl ? html`<a href=${githubUrl} target="_blank" rel="noopener" title="Open on GitHub">↗</a>` : null}${controls}</div>
    <${Seg} label="Ticket view" value=${tab} onChange=${setTab} options=${[{ value: 'github', label: 'GitHub' }, { value: 'history', label: 'sm history' }]} />
    <div class="ticket-reader-content" onClick=${(event) => { const link = event.target.closest('a[href]'); if (link && !event.metaKey && !event.ctrlKey && !event.shiftKey) followLink(link.href, event); }}>
      ${tab === 'github' ? html`${githubError ? html`<p role="alert">${githubError.message}</p>` : null}
        ${github ? html`<p class="sub">${github.kind === 'pr' ? 'Pull request' : 'Issue'} · ${github.state}${github.state_reason ? ` · ${github.state_reason}` : ''} · ${github.author}</p>
          ${(github.labels || []).length ? html`<p class="ticket-labels">${github.labels.map(label => html`<span class="link-chip">${label}</span>`)}</p>` : null}
          ${github.pr ? html`<p class="sub">${github.pr.head} → ${github.pr.base}${github.pr.draft ? ' · draft' : ''}${github.pr.merged ? ' · merged' : ''}${github.pr.review_decision ? ` · ${github.pr.review_decision}` : ''}</p>
            ${(github.pr.checks || []).length ? html`<section><h3>Checks</h3>${github.pr.checks.map(check => html`<p>${check.name} · ${check.conclusion || 'running'}</p>`)}</section>` : null}` : null}
          <div class="ticket-markdown" dangerouslySetInnerHTML=${{ __html: safeThreadHtml(github.body_html || '') }} />
          <h3>Comments</h3>${(github.comments || []).map(comment => html`<article class="ticket-comment"><small>${comment.author} · ${comment.created_at}</small>
            <div class="ticket-markdown" dangerouslySetInnerHTML=${{ __html: safeThreadHtml(comment.body_html || '') }} /></article>`)}` : !githubError ? 'Loading…' : null}`
        : html`${historyError?.status === 404 ? html`<p>No agent has worked on this ticket yet, so sm has no history for it.</p>`
          : historyError ? html`<p role="alert">${historyError.message}</p>` : null}
          ${history ? html`<p>${history.item.state}</p><${WorkLinks} work=${history.item} />
            ${(history.events || []).map(event => html`<article class="history-card"><small>${event.at} · ${event.name || ''}</small><p><${LinkedText} text=${event.text} /></p>
              ${event.link ? html`<button class="btn sm" onClick=${() => followLink(event.link)}>Open item</button>` : null}</article>`)}` : !historyError ? 'Loading…' : null}`}
    </div>
  </div>`;
}
registerPanel('ticket', Ticket);
