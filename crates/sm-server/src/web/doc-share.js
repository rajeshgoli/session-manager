// The owner's Share button and panel on the Document page (sm#2865 appendix H): who the doc is
// shared with, Share again, add people, and each new link with Copy and Email. The calls carry the
// browser's own login only, never the doc page token, which the share routes refuse.
import { useEffect, useState } from 'preact/hooks';
import { html, api, Popover, toast } from './ui.js';
import {
  activeShareCount, lastReviewText, mailtoHref, newerAvailable, recipientsFrom, retryPath, seesDate,
  shareAgainCandidates, shareBody, sharedNow, shortDate,
} from './doc-share-model.js';

const sharesPath = (docId) => `/docs/${encodeURIComponent(docId)}/shares`;

function copyLink(link) {
  navigator.clipboard?.writeText(link).then(() => toast('Link copied'), () => toast('Copy failed: select the link instead'));
}

/** One person's link, as the result and each reviewer row offer it. */
function LinkActions({ share, title, note, preview = false }) {
  return html`<span class="share-acts">
    ${preview ? html`<a class="btn sm" href=${share.link} target="_blank" rel="noopener" title=${`What ${share.name} sees`}>Preview</a>` : null}
    <button type="button" class="btn sm" onClick=${() => copyLink(share.link)}>Copy link</button>
    ${note !== undefined ? html`<a class="btn sm" href=${mailtoHref({ email: share.email, title, note, link: share.link })}>Email</a>` : null}
  </span>`;
}

function ReviewerRow({ docId, share, revisions, title, confirming, onConfirm, onRevoke, onRetry, busy }) {
  const retry = retryPath(docId, share);
  return html`<li class=${`share-person${share.active ? '' : ' expired'}`}>
    <div class="share-who"><strong>${share.name}</strong><span class="sub">${share.email}</span></div>
    <div class="share-facts">
      ${share.active
        ? html`<span>Sees revision of ${seesDate(share, revisions)}${newerAvailable(share, revisions) ? html` · <span class="amber">newer revision available</span>` : null}</span>
          <span>Expires ${shortDate(share.expires_at)}</span>`
        : html`<span>Expired — share again to renew</span>`}
      <span class=${retry ? 'red' : ''}>${lastReviewText(share.last_review)}</span>
    </div>
    ${confirming
      ? html`<div class="share-confirm" role="alert">
          <span>Revoke ${share.name}'s access? Their link stops working at once.</span>
          <span class="share-acts">
            <button type="button" class="btn sm" onClick=${() => onConfirm(null)}>Cancel</button>
            <button type="button" class="btn sm danger" disabled=${busy} onClick=${() => onRevoke(share)}>Revoke</button>
          </span></div>`
      : html`<div class="share-row-acts">
          <span class="share-acts">${retry ? html`<button type="button" class="btn sm pri" disabled=${busy} onClick=${() => onRetry(share, retry)}>Retry</button>` : null}
          <${LinkActions} share=${share} title=${title} preview=${share.active} /></span>
          <button type="button" class="btn sm danger" onClick=${() => onConfirm(share.id)}>Revoke</button></div>`}
  </li>`;
}

export function SharePanel({ docId, title, sha, revisions, listing, onListing }) {
  const shares = listing?.shares || [];
  const candidates = shareAgainCandidates(shares, revisions, sha);
  const candidateKey = candidates.map((share) => share.id).join(',');
  const [again, setAgain] = useState(() => new Set(candidates.map((share) => share.id)));
  useEffect(() => setAgain(new Set(candidates.map((share) => share.id))), [candidateKey]);
  const [againNote, setAgainNote] = useState('');
  const [rows, setRows] = useState([{ name: '', email: '' }]);
  const [note, setNote] = useState('');
  const [busy, setBusy] = useState('');
  const [error, setError] = useState({ where: '', text: '' });
  const [result, setResult] = useState(null);
  const [confirming, setConfirming] = useState(null);
  const published = (revisions || []).find((r) => r.sha === sha);

  async function share(where, recipients, text) {
    setBusy(where); setError({ where: '', text: '' });
    try {
      const next = await api(sharesPath(docId), { method: 'POST', body: shareBody(sha, text, recipients) });
      onListing(next);
      setResult({ shares: sharedNow(next.shares, recipients), note: (text || '').trim() });
      return true;
    } catch (err) {
      setError({ where, text: err.message || 'Sharing failed; nothing was shared.' });
      return false;
    } finally { setBusy(''); }
  }
  async function addPeople() {
    const checked = recipientsFrom(rows);
    if (checked.error) { setError({ where: 'add', text: checked.error }); return; }
    if (await share('add', checked.recipients, note)) { setRows([{ name: '', email: '' }]); setNote(''); }
  }
  async function shareAgain() {
    const recipients = candidates.filter((s) => again.has(s.id)).map(({ name, email }) => ({ name, email }));
    if (!recipients.length) { setError({ where: 'again', text: 'Pick at least one reviewer.' }); return; }
    if (await share('again', recipients, againNote)) setAgainNote('');
  }
  async function revoke(target) {
    setBusy('revoke'); setError({ where: '', text: '' });
    try {
      onListing(await api(`${sharesPath(docId)}/${encodeURIComponent(target.id)}/revoke`, { method: 'POST', body: {} }));
      setConfirming(null);
      toast(`${target.name} can no longer open this doc`);
    } catch (err) {
      setError({ where: 'list', text: err.message || 'Revoke failed.' });
    } finally { setBusy(''); }
  }
  async function retryReview(target, path) {
    setBusy('retry'); setError({ where: '', text: '' });
    try {
      await api(path, { method: 'POST', body: {} });
      onListing(await api(sharesPath(docId)));
      toast(`Sending ${target.name}'s review again`);
    } catch (err) {
      setError({ where: 'list', text: err.message || 'Retry failed.' });
    } finally { setBusy(''); }
  }
  const setRow = (index, key, value) => setRows(rows.map((row, i) => (i === index ? { ...row, [key]: value } : row)));
  const problem = (where) => (error.where === where ? html`<p class="err" role="alert">${error.text}</p>` : null);

  return html`<div class="share-panel">
    <h2>Share for review</h2>
    <p class="sub share-lede">Reviewers read the revision on screen${published ? `, published ${shortDate(published.publishedAt)}` : ''}, and
      see newer ones only when you share again. Their reviews go to the doc's agent; replies come to you.</p>
    ${result?.shares.length ? html`<section class="share-result" aria-label="New links">
      <h3>Send each person their link</h3>
      <ul>${result.shares.map((s) => html`<li key=${s.id}>
        <div class="share-who"><strong>${s.name}</strong><span class="sub">${s.email}</span></div>
        <code class="share-link" title=${s.link}>${s.link}</code>
        <${LinkActions} share=${s} title=${title} note=${result.note} /></li>`)}</ul>
      <div class="row"><button type="button" class="btn sm" onClick=${() => setResult(null)}>Done</button></div>
    </section>` : null}
    ${shares.length ? html`<section aria-label="Shared with">
      <h3>Shared with ${shares.length}</h3>
      ${problem('list')}
      <ul class="share-people">${shares.map((s) => html`<${ReviewerRow} key=${s.id} docId=${docId} share=${s} revisions=${revisions} title=${title}
        confirming=${confirming === s.id} onConfirm=${setConfirming} onRevoke=${revoke} onRetry=${retryReview} busy=${busy === 'revoke' || busy === 'retry'} />`)}</ul>
    </section>` : null}
    ${candidates.length ? html`<section class="share-again" aria-label="Share this revision again">
      <h3>Share this revision again</h3>
      ${candidates.map((s) => html`<label key=${s.id} class="share-check">
        <input type="checkbox" checked=${again.has(s.id)} onChange=${(e) => {
          const next = new Set(again); if (e.currentTarget.checked) next.add(s.id); else next.delete(s.id); setAgain(next);
        }} />
        <span>${s.name} <span class="sub">${s.active ? `sees ${seesDate(s, revisions)}` : 'expired'}</span></span></label>`)}
      <textarea class="inp" rows="2" placeholder="Note for them (optional)" value=${againNote} onInput=${(e) => setAgainNote(e.currentTarget.value)}></textarea>
      ${problem('again')}
      <div class="row"><button type="button" class="btn" disabled=${!!busy} onClick=${shareAgain}>${busy === 'again' ? 'Sharing…' : 'Share again'}</button></div>
    </section>` : null}
    <section class="share-add" aria-label="Add people">
      <h3>Add people</h3>
      ${rows.map((row, i) => html`<div class="share-fields" key=${i}>
        <input class="inp" aria-label="Name" placeholder="Name" maxlength="80" autocomplete="off" value=${row.name} onInput=${(e) => setRow(i, 'name', e.currentTarget.value)} />
        <input class="inp" aria-label="Email" type="email" placeholder="Email" autocomplete="off" value=${row.email} onInput=${(e) => setRow(i, 'email', e.currentTarget.value)} />
        ${rows.length > 1 ? html`<button type="button" class="icon-btn" aria-label="Remove row" onClick=${() => setRows(rows.filter((_, j) => j !== i))}>×</button>` : null}
      </div>`)}
      <button type="button" class="link-btn share-more" onClick=${() => setRows([...rows, { name: '', email: '' }])}>+ Add another person</button>
      <textarea class="inp" rows="2" maxlength="2000" placeholder="Note they see at the top (optional)" value=${note} onInput=${(e) => setNote(e.currentTarget.value)}></textarea>
      ${problem('add')}
      <div class="row"><button type="button" class="btn pri" disabled=${!!busy} onClick=${addPeople}>${busy === 'add' ? 'Sharing…' : 'Share this revision'}</button></div>
    </section>
  </div>`;
}

/**
 * The bar's Share button: hidden until the doc's shares load, and for good when sharing is not
 * set up (404) or this browser may not manage shares (403). The badge counts active shares.
 */
export function ShareButton({ docId, title, sha, revisions }) {
  const [listing, setListing] = useState(null);
  const [open, setOpen] = useState(false);
  useEffect(() => {
    let live = true;
    setListing(null);
    if (docId) api(sharesPath(docId)).then((value) => { if (live && value?.enabled) setListing(value); }, () => {});
    return () => { live = false; };
  }, [docId]);
  if (!docId || !listing) return null;
  const count = activeShareCount(listing.shares);
  return html`<span class="anchor doc-menu doc-share">
    <button type="button" class=${`btn sm${open ? ' on' : ''}`} data-pop-anchor aria-expanded=${open} aria-haspopup="dialog"
      title=${count ? `Shared with ${count}` : 'Share for review'} onClick=${() => setOpen(!open)}>
      Share${count ? html`<span class="share-count" aria-label=${`${count} active`}>${count}</span>` : null}</button>
    ${open ? html`<${Popover} align="right" className="share-pop" onClose=${() => setOpen(false)}>
      <${SharePanel} docId=${docId} title=${title} sha=${sha} revisions=${revisions} listing=${listing} onListing=${setListing} /><//>` : null}
  </span>`;
}
