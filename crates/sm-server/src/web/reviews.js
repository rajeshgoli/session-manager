// Review policies on the web (1768 I3): you pick one reviewer with its model
// and effort; sm shows, never asks for, the fallback.
import { useEffect, useState } from 'preact/hooks';
import { html, api, Seg, Popover } from './ui.js';

export const REVIEWER_KINDS = [
  { value: 'github_codex', label: 'GitHub Codex' },
  { value: 'codex', label: 'Codex run' },
  { value: 'claude', label: 'Claude run' },
  { value: 'agy', label: 'Agy run' },
];
export const REVIEW_EFFORTS = {
  codex: ['medium', 'high', 'xhigh'],
  claude: ['low', 'medium', 'high', 'xhigh', 'max'],
  agy: ['low', 'medium', 'high', 'xhigh', 'max'],
};
const FIRST = {
  codex: { model: 'gpt-6-sol', effort: 'medium' },
  claude: { model: 'opus', effort: 'high' },
  agy: { model: 'gemini-4-neon-high', effort: 'high' },
};
const PROVIDER_LABEL = { codex: 'Codex', claude: 'Claude', agy: 'Agy', local: 'Local' };
/** A model's tier; Codex models name it last (`gpt-6.3-astra`). Mirrors `review::tier`. */
export function tier(model) {
  if (model === 'fable' || /-astra$/.test(model || '')) return 'top';
  if (model === 'sonnet' || model === 'haiku' || /-luna$/.test(model || '')) return 'low';
  return 'mid';
}
const run = (kind, model, effort) => ({ kind, model, effort });
const OTHER = {
  codex: { top: run('claude', 'fable', 'xhigh'), mid: run('claude', 'opus', 'high'), low: run('claude', 'sonnet', 'high') },
  claude: { top: run('codex', 'gpt-6-astra', 'high'), mid: run('codex', 'gpt-6-sol', 'medium'), low: run('codex', 'gpt-6-luna', 'high') },
};

/** The fallback sm computes for `reviewer`; mirrors `review::chain` (spec 1768 C2). */
export function reviewFallback(reviewer) {
  if (!reviewer) return [];
  const { kind, model } = reviewer;
  if (kind === 'github_codex') return [run('codex', 'gpt-6-sol', 'medium'), run('claude', 'opus', 'high')];
  if (kind === 'codex' || kind === 'claude') return [OTHER[kind][tier(model)]];
  if (kind === 'agy') return [run('claude', 'opus', 'high')];
  if (kind === 'paired') {
    if (reviewer.provider === 'local') return [run('codex', 'gpt-6-sol', 'medium'), run('claude', 'opus', 'high')];
    const provider = reviewer.provider === 'claude' || reviewer.provider === 'agy' ? reviewer.provider : 'codex';
    const same = run(provider, reviewer.model, reviewer.effort);
    return [same, ...reviewFallback(same)];
  }
  return [];
}

export function reviewerText(reviewer) {
  if (!reviewer) return 'the default';
  if (reviewer.kind === 'github_codex') return 'GitHub Codex';
  if (reviewer.kind === 'paired') {
    const parts = [`Paired ${PROVIDER_LABEL[reviewer.provider] || 'Codex'}`, reviewer.model];
    if (reviewer.effort) parts.push(reviewer.effort);
    return parts.join(' · ');
  }
  return `${PROVIDER_LABEL[reviewer.kind] || 'Claude'} run · ${reviewer.model} · ${reviewer.effort}`;
}
export const fallbackText = (list) => (list || []).map(reviewerText).join(', then ');
export const setByText = (policy) => (policy ? `Set by ${policy.set_by_name}${policy.set_at ? ` · ${new Date(policy.set_at).toLocaleString()}` : ''}` : '');
export const reviewerIncomplete = (reviewer) => reviewer?.kind === 'paired' && reviewer.provider === 'local' && !reviewer.model;

/** Changing the reviewer kind keeps model and effort while the provider stays the same. */
export function switchKind(current, kind) {
  if (kind === 'github_codex') return { kind };
  const was = current?.kind === 'paired' ? current.provider : current?.kind;
  const provider = kind === 'paired' ? (['claude', 'agy', 'local'].includes(was) ? was : 'codex') : kind;
  if (provider === 'local') return { kind: 'paired', provider: 'local', model: current?.model || '' };
  const base = was === provider && current.model ? { model: current.model, effort: current.effort } : FIRST[provider];
  return kind === 'paired' ? { kind, provider, ...base } : { kind, ...base };
}
export const setPairedProvider = (provider, localModels = []) => (
  provider === 'local'
    ? { kind: 'paired', provider: 'local', model: localModels[0] || '' }
    : { kind: 'paired', provider, ...FIRST[provider] }
);

/** The policy a scope would use without its own: the next scope out, as the server resolves it (C3). */
export function inheritedPolicy(listing, { scope, repo, lanePolicy }) {
  if (!listing) return null;
  if (scope === 'ticket' && lanePolicy) return { reviewer: lanePolicy.reviewer, source: 'the lane' };
  const repoPolicy = scope !== 'repo' && (listing.policies || []).find((p) => p.scope === 'repo' && p.repo === repo);
  if (repoPolicy) return { reviewer: repoPolicy.reviewer, source: `repo ${repo.split('/').pop()}` };
  return { reviewer: listing.default?.reviewer, source: 'the default' };
}

let modelLists = null;
/** Model suggestions per provider, fetched once per page load (local refreshes on mount). */
export function useReviewModels() {
  const [models, setModels] = useState(modelLists || { codex: [], claude: [], agy: [], local: [] });
  useEffect(() => {
    let alive = true;
    const localFetch = api('/client/session-models?provider=opencode')
      .then((d) => [...new Set([...(d.models || []), ...(d.catalog || [])])])
      .catch(() => []);
    if (modelLists) {
      localFetch.then((local) => {
        modelLists = { ...modelLists, local };
        if (alive) setModels(modelLists);
      });
      return () => { alive = false; };
    }
    Promise.all([
      ...['codex-fork', 'claude', 'agy'].map((p) => api(`/client/session-models?provider=${p}`).then((d) => d.models || []).catch(() => [])),
      localFetch,
    ]).then(([codex, claude, agy, local]) => {
      modelLists = { codex, claude, agy, local };
      if (alive) setModels(modelLists);
    });
    return () => { alive = false; };
  }, []);
  return models;
}

/**
 * One reviewer: kind, then provider (paired), model and effort. `kinds` lists the
 * kinds offered; pass `kinds={null}` when the caller draws its own kind switch.
 */
export function ReviewerEditor({ value, onChange, paired = false, kinds, note }) {
  const models = useReviewModels();
  const options = kinds === null ? null : kinds || [...REVIEWER_KINDS, ...(paired ? [{ value: 'paired', label: 'Paired' }] : [])];
  const provider = value.kind === 'paired' ? value.provider : value.kind;
  const isLocal = value.kind === 'paired' && provider === 'local';
  const list = models[provider] || [];
  const choices = value.model && !list.includes(value.model) ? [value.model, ...list] : list;
  useEffect(() => {
    if (isLocal && !value.model && list.length) onChange({ kind: 'paired', provider: 'local', model: list[0] });
  }, [isLocal, value.model, list[0]]);
  const fallback = reviewFallback(value);
  return html`<div class="review-editor">
    ${options ? html`<${Seg} label="Reviewer" value=${value.kind} options=${options} onChange=${(kind) => onChange(switchKind(value, kind))} />` : null}
    ${value.kind === 'paired' ? html`<${Seg} label="Paired reviewer provider" value=${value.provider}
      options=${[{ value: 'codex', label: 'Codex' }, { value: 'claude', label: 'Claude' }, { value: 'agy', label: 'Agy' }, { value: 'local', label: 'Local' }]} onChange=${(p) => onChange(setPairedProvider(p, models.local))} />` : null}
    ${value.kind === 'github_codex' ? html`<p class="sub">GitHub Codex chooses its own model · about 0.05% of a Codex week per review</p>`
      : html`<div class="review-pickers">
        <label><span class="sub">Model</span><select class="inp" value=${value.model} disabled=${isLocal && !choices.length} onChange=${(e) => onChange({ ...value, model: e.target.value })}>
          ${choices.length ? choices.map((model) => html`<option value=${model}>${model}</option>`) : isLocal ? html`<option value="">No local models available</option>` : null}</select></label>
        ${isLocal ? null : html`<label><span class="sub">Effort</span><select class="inp" value=${value.effort} onChange=${(e) => onChange({ ...value, effort: e.target.value })}>
          ${(REVIEW_EFFORTS[provider] || []).map((effort) => html`<option value=${effort}>${effort}</option>`)}</select></label>`}
        <span class="sub">${isLocal ? 'local' : tier(value.model)} tier</span></div>`}
    ${note ? html`<p class="sub">${note}</p>` : null}
    <p class="sub">If it can't review: ${fallbackText(fallback)}. Set by sm.</p>
  </div>`;
}

const SCOPE_NAME = { repo: 'this repo', lane: 'this lane', ticket: 'this ticket', agent: 'this agent' };
const INHERIT = { ticket: 'Use the lane or default', agent: "Use the PR's policy" };

/** What a review request uses without this scope's own policy. */
export function inheritedText(listing, { scope, repo, lanePolicy }) {
  if (!listing) return 'Loading…';
  // An agent's own policy sits above every PR's ticket, lane and repo (#2672).
  if (scope === 'agent') return `Uses the PR's ticket, lane or repo policy, else the default: ${reviewerText(listing.default?.reviewer)}.`;
  const inherited = inheritedPolicy(listing, { scope, repo, lanePolicy });
  return `Uses ${inherited.source}: ${reviewerText(inherited.reviewer)}.`;
}

/** The policy editor for one repo, lane, ticket (Board, Settings) or agent (its ⋯ menu). */
export function PolicyPopover({ scope, repo, number, agent, title, policy, lanePolicy, onClose, onSaved, align }) {
  const [listing, setListing] = useState(null);
  const [own, setOwn] = useState(!!policy);
  const [draft, setDraft] = useState(policy?.reviewer || { kind: 'github_codex' });
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState(null);
  useEffect(() => { api('/review-policies').then(setListing).catch((e) => setError(e.message)); }, []);
  const save = async () => {
    setBusy(true); setError(null);
    try {
      const reviewer = own ? draft : null;
      await api('/review-policies', { method: 'PUT', body: scope === 'agent' ? { scope, agent, reviewer }
        : { scope, repo, number: scope === 'repo' ? 0 : number, reviewer } });
      onSaved?.(); onClose();
    } catch (e) { setError(e.message); } finally { setBusy(false); }
  };
  return html`<${Popover} onClose=${onClose} align=${align} className="review-policy-pop">
    <h2>${title}</h2>
    <${Seg} label="Policy source" value=${own} onChange=${setOwn}
      options=${[{ value: false, label: INHERIT[scope] || 'Use the default' }, { value: true, label: `Set for ${SCOPE_NAME[scope]}` }]} />
    ${own ? html`<${ReviewerEditor} value=${draft} onChange=${setDraft} paired=${scope === 'ticket' || scope === 'agent'}
        note=${scope === 'agent' && draft.kind === 'paired' ? "A paired reviewer works in this agent's checkout, so it can read local files a cloud review cannot." : null} />`
      : html`<p class="sub">${inheritedText(listing, { scope, repo, lanePolicy })}</p>`}
    ${policy ? html`<p class="sub">${setByText(policy)}</p>` : null}
    <p class="sub">Changes apply to the next review request.</p>
    ${error ? html`<p class="err" role="alert">${error}</p>` : null}
    <div class="row"><button class="btn" disabled=${busy} onClick=${onClose}>Cancel</button>
      <button class="btn pri" disabled=${busy || (own && reviewerIncomplete(draft))} onClick=${save}>${busy ? 'Saving…' : 'Save'}</button></div>
  <//>`;
}
