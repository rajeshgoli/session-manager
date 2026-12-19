// The New agent popover (spec 1710 D6.5, sm#1981): pick a configured agent
// type and press Start, or Other for provider, model and effort; "Change"
// opens the workspace, name and first message in the same panel.
import { useEffect, useRef, useState } from 'preact/hooks';
import { html, api, Popover, Seg, homeRelative, navigate, bus, toast } from './ui.js';
import { TypePicker, OTHER_TYPE, agentTypes, exactConfig, matchType } from './launch-fields.js';
import { createShell, shellError } from './shell.js';
const TERMINAL_TYPE = '__terminal__';

export const EFFORTS = {
  claude: ['low', 'medium', 'high', 'max'],
  'codex-fork': ['medium', 'high', 'xhigh'],
  agy: ['low', 'medium', 'high', 'xhigh', 'max'],
};
export function useLocalModel() {
  const [local, setLocal] = useState(null);
  useEffect(() => {
    let alive = true;
    // The loaded model comes from session-models; the last model sm knew, loaded
    // or not, from /client/model, so an unloaded model can still be picked (sm#2297).
    const refresh = () => Promise.all([
      api('/client/session-models?provider=opencode'),
      api('/client/model').catch(() => null),
    ])
      .then(([value, status]) => { if (alive) setLocal({ ...value, record: status?.model, catalog: status?.catalog || [], used: status?.seats_used || 0 }); })
      .catch(() => { if (alive) setLocal(null); });
    refresh();
    const timer = setInterval(refresh, 5000);
    const off = bus.on('local-start', refresh);
    return () => { alive = false; clearInterval(timer); off(); };
  }, []);
  return local;
}
/** False once the dialog closes, so a model load that finishes later starts nothing. */
export function useOpen() {
  const open = useRef(true);
  useEffect(() => () => { open.current = false; }, []);
  return open;
}
const currentModel = local => local?.models?.[0] || local?.record?.identifier;
const localNames = local => [...new Set([currentModel(local), ...(local?.catalog || [])].filter(Boolean))];
export const localModelName = local => localNames(local)[0] || null;
export const localKey = name => '__local__:' + name;
let launching = false;
export async function launchLocal(local, body, path, close, done) {
  if (launching) return;
  launching = true;
  const name = body.model || localModelName(local);
  const progress = step => bus.emit('local-start', step && step + ' ' + name + '…');
  try {
    close();
    if (!local.models?.includes(name)) progress('Loading');
    body.model = await ensureLocalLoaded(local, name);
    progress('Starting');
    const result = await api(path, { method: 'POST', body });
    done(result);
  } catch (e) {
    toast(`Could not start ${name}: ${e.message}`, null, { ms: 15000 });
  } finally {
    launching = false;
    progress('');
  }
}
export function localBlocked(local, provider, name) {
  if (provider !== 'opencode') return false;
  name ||= localModelName(local);
  if (launching || !localNames(local).includes(name) || ['loading', 'draining'].includes(local?.record?.state)) return true;
  if (name !== currentModel(local)) return local.used > 0;
  if (local.models?.includes(name)) return local.available === false;
  return local.record?.state === 'ready';
}
export async function ensureLocalLoaded(local, selected) {
  const name = selected || localModelName(local);
  if (local.models?.includes(name)) return name;
  if (local.catalog?.includes(name) && name !== local.record?.identifier) {
    const result = await api('/client/model/load', { method: 'POST', body: { select: name } });
    if (result.model?.identifier !== name || result.model?.state !== 'ready') throw new Error('Selected model did not become ready');
  } else {
    const { key, seats, context, identifier } = local.record;
    if (name !== identifier) throw new Error('Selected model is no longer installed');
    await api('/client/model/load', { method: 'POST', body: { key, seats, context } });
  }
  return name;
}
export const AGY_TYPE = '__agy__';
/** One-click Agy Quick Start card whenever agent_types has no custom agy entry. */
export function agyPreset(settings, onPick) {
  if (agentTypes(settings).some(t => t.provider === 'agy')) return null;
  const saved = settings?.new_agent?.agy || {};
  const model = saved.model || null;
  const effort = saved.effort || null;
  return {
    key: AGY_TYPE,
    title: 'Agy',
    detail: exactConfig({ provider: 'agy', model, effort }),
    onPick: () => onPick({ provider: 'agy', model, effort }),
  };
}
/** True when a form choice matches the built-in Agy Quick Start defaults. */
export function matchesAgyPreset(settings, choice) {
  if (!choice || choice.provider !== 'agy') return false;
  const saved = settings?.new_agent?.agy || {};
  return (choice.model || null) === (saved.model || null)
    && (choice.reasoning_effort ?? choice.effort ?? null) === (saved.effort || null);
}
const localLabels = new Map([
  ['qwen3.8-flash-next', 'QFN'], ['inkling-2-mini', 'Mini'],
  ['qwen4-35b-a3b', 'Qwen4'], ['deepseek-v4.1-flash-e312', 'DeepSeek'],
  ['muse-glimmer-1.5-30b', 'Muse'],
]);
export function localPresets(local, onPick) {
  return localNames(local).map(name => {
    const state = local.record?.state;
    const detail = state === 'loading' ? 'Local · loading…'
      : state === 'draining' ? 'Local · unloading…'
      : name !== currentModel(local) && local.used ? 'Retire current local agents to switch'
      : local.models?.includes(name) ? local.reason || 'Local · loaded'
      : local.models?.length ? 'Local · Start switches models'
      : 'Local · not loaded; Start loads it (minutes)';
    return { key: localKey(name), title: 'local/' + (localLabels.get(name) || name), detail: name + ' · ' + detail, disabled: localBlocked(local, 'opencode', name), onPick: () => onPick(name) };
  });
}
export function LocalModelField({ local, value, onChange }) {
  const name = localModelName(local);
  const names = [...new Set([value, ...localNames(local)].filter(Boolean))];
  return html`<div class="fld"><span class="l">Model</span>
    <select class="inp" aria-label="Model" value=${value || name || ''} onChange=${e => onChange(e.target.value)}>
      ${names.map(n => html`<option value=${n}>${n}</option>`)}</select></div>`;
}
const PROVIDERS = [{ value: 'claude', label: 'Claude' }, { value: 'codex-fork', label: 'Codex' }, { value: 'agy', label: 'Agy' }];
/** Claude, Codex, Agy, and Local while sm knows a local model. */
export const providerOptions = local => (localModelName(local) ? [...PROVIDERS, { value: 'opencode', label: 'Local' }] : PROVIDERS);
const OTHER = '__other__';
const MORE = '__more__';
const TOP_WORKSPACES = ['fractal-algo-rust', 'session-manager', 'codex-fork', 'deskbar', 'finviz', 'backup-manager'];

/** Settings key for a provider's saved defaults (D4). */
const defaultsKey = (provider) => (provider === 'claude' ? 'claude' : provider === 'agy' ? 'agy' : 'codex');
const normalizeProvider = (provider) => (provider === 'agy' ? 'agy' : provider && provider.startsWith('codex') ? 'codex-fork' : 'claude');
const providerDefaultModel = (provider) => (provider === 'claude' ? 'Claude Code default model' : provider === 'agy' ? 'Agy default model' : 'Codex default model');

/** Folders offered for a new agent: saved workspaces, project folders, then live agents' folders. */
function workspaceChoices(settings, watch) {
  const seen = new Set();
  const out = [];
  const add = (path) => {
    if (path && !seen.has(path)) {
      seen.add(path);
      out.push(path);
    }
  };
  (settings.new_agent.workspaces || []).forEach(add);
  (settings.workspace_folders || []).forEach(add);
  for (const agent of (watch && watch.sessions) || []) if (agent.state !== 'stopped') add(agent.repo);
  const preferred = TOP_WORKSPACES.flatMap(name => out.filter(path => path.replace(/\/$/, '').split('/').at(-1) === name));
  return [...preferred, ...out.filter(path => !preferred.includes(path))];
}

const validWorkspace = (path) => !!path && (path.startsWith('/') || path === '~' || path.startsWith('~/'));

/**
 * `prefill` may carry provider, model, effort and workspace (Clone), and a
 * name and first message (an artifact investigation).
 */
export function NewAgentPopover({ prefill = {}, onClose, align = 'right' }) {
  const [settings, setSettings] = useState(null);
  const local = useLocalModel();
  const [watch, setWatch] = useState(null);
  const [error, setError] = useState(null);
  const [expanded, setExpanded] = useState(!!prefill.message);
  const [form, setForm] = useState(null);
  const [models, setModels] = useState([]);
  const [busy, setBusy] = useState(false);
  const [other, setOther] = useState(false);
  const [allFolders, setAllFolders] = useState(false);
  const [terminal, setTerminal] = useState(false);

  useEffect(() => {
    let alive = true;
    Promise.all([api('/client/settings'), api('/watch/state').catch(() => null)])
      .then(([value, state]) => {
        if (!alive) return;
        const saved = value.new_agent;
        const provider = normalizeProvider(prefill.provider || saved.provider);
        const defaults = saved[defaultsKey(provider)] || {};
        const workspace = prefill.workspace || (saved.workspaces || [])[0] || '';
        setSettings(value);
        setWatch(state);
        setForm({
          provider,
          model: prefill.provider ? prefill.model || null : defaults.model || null,
          effort: prefill.provider ? prefill.effort || null : defaults.effort || null,
          workspace,
          otherWorkspace: '',
          name: prefill.name || '',
          message: prefill.message || '',
        });
      })
      .catch((e) => alive && setError(e.message));
    return () => { alive = false; };
  }, []);

  const folder = form && (form.workspace === OTHER ? form.otherWorkspace.trim() : form.workspace);
  useEffect(() => {
    if (!form || terminal) return undefined;
    // A slower answer for an earlier provider or folder must not replace this one.
    let current = true;
    const query = new URLSearchParams({ provider: form.provider });
    if (validWorkspace(folder)) query.set('working_dir', folder);
    api(`/client/session-models?${query}`)
      .then((value) => current && setModels(value.models || []))
      .catch(() => current && setModels([]));
    return () => { current = false; };
  }, [form && form.provider, folder, terminal]);

  const set = (patch) => setForm((prev) => ({ ...prev, ...patch }));
  const switchProvider = (provider) => {
    if (provider === 'opencode') { setOther(true); set({ provider, model: localModelName(local), effort: null }); return; }
    const defaults = settings.new_agent[defaultsKey(provider)] || {};
    set({ provider, model: defaults.model || null, effort: defaults.effort || null });
  };

  const start = async () => {
    if (!terminal && localBlocked(local, form.provider, form.model)) { setError(local?.reason || 'no local model loaded'); return; }
    if (!validWorkspace(folder)) {
      setError('Choose a workspace: an absolute path or ~/ path.');
      setExpanded(true);
      return;
    }
    setBusy(true);
    setError(null);
    if (terminal) {
      try { await createShell({ cwd: folder }); onClose(); }
      catch (e) { setError(shellError(e)); }
      finally { setBusy(false); }
      return;
    }
    const body = { provider: form.provider, working_dir: folder };
    if (form.model) body.model = form.model;
    if (form.effort) body.reasoning_effort = form.effort;
    if (form.name.trim()) body.name = form.name.trim();
    if (form.message.trim()) body.initial_message = form.message.trim();
    if (form.provider === 'opencode') {
      const origin = location.href;
      return launchLocal(local, body, '/client/sessions', onClose, started => {
        const show = () => navigate(`/terminal/${encodeURIComponent(started.id)}`);
        if (location.href === origin) show();
        else toast(`Started ${started.name || body.model}`, null, { action: { label: 'Open', run: show } });
      });
    }
    try {
      const started = await api('/client/sessions', { method: 'POST', body });
      onClose();
      // The owner opens the new agent's terminal after almost every start (sm#2529).
      navigate(`/terminal/${encodeURIComponent(started.id)}`);
    } catch (e) {
      setError(e.message);
    } finally {
      setBusy(false);
    }
  };

  let content;
  if (!form) {
    content = error ? html`<p class="err">${error}</p>` : html`<p class="muted">Loading…</p>`;
  } else {
    const choices = workspaceChoices(settings, watch);
    if (form.workspace && form.workspace !== OTHER && !choices.includes(form.workspace)) choices.unshift(form.workspace);
    const visibleChoices = allFolders ? choices : choices.slice(0, 10);
    // A cloned workspace stays selectable even when it is outside the first ten.
    if (!allFolders && form.workspace !== OTHER && form.workspace && !visibleChoices.includes(form.workspace)) {
      visibleChoices.splice(9, 1, form.workspace);
    }
    const summary = [form.model || providerDefaultModel(form.provider), ...(form.provider === 'opencode' ? [] : [form.effort || 'default effort']), homeRelative(folder) || 'no workspace'];
    const modelOptions = models.includes(form.model) || !form.model ? models : [form.model, ...models];
    const matched = matchType(agentTypes(settings), { ...form, reasoning_effort: form.effort });
    const agyCard = agyPreset(settings, choice => { setTerminal(false); setOther(false); set(choice); });
    const chosen = terminal ? TERMINAL_TYPE
      : other ? OTHER_TYPE
      : form.provider === 'opencode' ? localKey(form.model)
      : matched || (agyCard && matchesAgyPreset(settings, form) ? AGY_TYPE : OTHER_TYPE);
    const pick = (type) => {
      setTerminal(false);
      setOther(!type);
      if (type) set({ provider: type.provider, model: type.model, effort: type.effort });
    };
    content = html`
      <${TypePicker} settings=${settings} value=${chosen} onPick=${pick}
        extra=${[agyCard, ...localPresets(local, model => { setTerminal(false); setOther(false); set({ provider: 'opencode', model, effort: null }); }),
          { key: TERMINAL_TYPE, title: '▹ Terminal', detail: 'zsh in a folder', onPick: () => { setTerminal(true); setError(null); } }].filter(Boolean)} />
      ${chosen === OTHER_TYPE
        ? html`
          <${Seg} label="Provider" value=${form.provider} onChange=${switchProvider} options=${providerOptions(local)} />
          ${form.provider === 'opencode' ? html`<${LocalModelField} local=${local} value=${form.model} onChange=${model => set({ model })} />` : html`<div class="fld"><span class="l">Model</span>
            <select class="inp" value=${form.model || ''} onChange=${(e) => set({ model: e.target.value || null })}>
              <option value="">Provider default</option>
              ${modelOptions.map((model) => html`<option value=${model}>${model}</option>`)}
            </select></div>
          <div class="fld"><span class="l">Effort</span>
            <${Seg} label="Effort" value=${form.effort || ''} onChange=${(value) => set({ effort: value || null })}
              options=${[{ value: '', label: 'default' }, ...(EFFORTS[form.provider] || []).map((e) => ({ value: e, label: e }))]} /></div>`}`
        : null}
      ${expanded || terminal
        ? html`
          <div class="fld"><span class="l">Workspace</span>
            <select class="inp" value=${form.workspace} onChange=${(e) => {
                if (e.target.value === MORE) {
                  e.target.value = form.workspace;
                  setAllFolders(true);
                } else set({ workspace: e.target.value });
              }}>
              ${visibleChoices.map((path) => html`<option value=${path}>${homeRelative(path)}</option>`)}
              ${!allFolders && choices.length > visibleChoices.length ? html`<option value=${MORE}>More folders…</option>` : null}
              <option value=${OTHER}>Other…</option>
            </select></div>
          ${form.workspace === OTHER
            ? html`<div class="fld"><span class="l"></span><input class="inp mono" placeholder="~/projects/repo"
                value=${form.otherWorkspace} onInput=${(e) => set({ otherWorkspace: e.target.value })} /></div>`
            : null}
          ${settings.workspace_error ? html`<p class="muted">${settings.workspace_error}</p>` : null}
          ${terminal ? null : html`<div class="fld"><span class="l">Name</span>
            <input class="inp" placeholder="sm picks one" value=${form.name} onInput=${(e) => set({ name: e.target.value })} /></div>
          <div class="fld top"><span class="l">First message</span>
            <textarea class="inp" rows="4" placeholder="Optional" value=${form.message}
              onInput=${(e) => set({ message: e.target.value })}></textarea></div>`}`
        : html`
          <div class="line"><span>${summary.join(' · ')}</span>
            <button type="button" class="link-btn" onClick=${() => setExpanded(true)}>Change</button></div>
          <div class="line"><span>${form.name.trim() ? `Named ${form.name.trim()}` : 'sm picks the name'} · ${form.message.trim() ? 'with a first message' : 'no first message'}</span></div>`}
      ${error ? html`<p class="err">${error}</p>` : null}
      <div class="row">
        <button type="button" class="btn" onClick=${onClose}>Cancel</button>
        <button type="button" class="btn pri" disabled=${busy || (!terminal && localBlocked(local, form.provider, form.model))} onClick=${start}>${busy ? 'Starting…' : 'Start'}</button>
      </div>`;
  }
  return html`<${Popover} onClose=${onClose} align=${align}>
    <h2>New agent</h2>
    ${content}
  <//>`;
}
