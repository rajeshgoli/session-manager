// The sidebar's usage meters (spec 2543 B.6, #2820): compact rows per provider,
// Claude's Week and scoped week (Fable) paired on one line, Agy Claude (3P) and
// pace/run-out warnings collapsed behind a per-provider toggle, and Mac readings
// only when high. Analytics keeps the full detail.
import { useState } from 'preact/hooks';
import { html, api, usePoll, navigate, gigabytes, meterBand, stored, store } from './ui.js';

const WEEK_MS = 7 * 86400000;
const OPEN_KEY = 'sm-dash-open';
const WINDOW = { five_hour: ['5-hour', '5 hours'], week: ['Week', 'Week'] };
const TONE_RANK = { red: 3, amber: 2, cyan: 1 };

/** Today: the time; within a week: weekday and time; else the date. "3:00 pm" reads "3 pm". */
export function when(iso, now = Date.now()) {
  const at = Date.parse(iso || '');
  if (!Number.isFinite(at)) return '';
  const date = new Date(at);
  const time = date.toLocaleTimeString([], { hour: 'numeric', minute: '2-digit' }).toLowerCase().replace(':00', '');
  if (new Date(now).toDateString() === date.toDateString()) return time;
  if (at - now < 6 * 86400000) return `${date.toLocaleDateString([], { weekday: 'short' })} ${time}`;
  return `${date.toLocaleDateString([], { day: 'numeric', month: 'short' })} ${time}`;
}

/** Today: "today"; within a week: the weekday; else the date. */
function day(iso, now) {
  const at = Date.parse(iso || '');
  if (!Number.isFinite(at)) return '';
  const date = new Date(at);
  if (new Date(now).toDateString() === date.toDateString()) return 'today';
  if (at - now < 6 * 86400000) return date.toLocaleDateString([], { weekday: 'short' });
  return date.toLocaleDateString([], { day: 'numeric', month: 'short' });
}

/** A five-hour window shows only when it runs out before reset or is at 60% or more; weekly Agy 3P (Claude/Opus) stays available in the collapsed section. */
const shown = (m) => (m.window !== 'five_hour' || m.pace?.kind === 'runs_out' || m.percent >= 60);

/** Highest-severity note tone for a provider's collapsed warning indicator. */
export function highestTone(notes) {
  let best = null;
  for (const n of notes || []) {
    if ((TONE_RANK[n.tone] || 0) > (TONE_RANK[best] || 0)) best = n.tone;
  }
  return best;
}

/** Pair a single-account provider's unscoped Week with its scoped Week (e.g. Fable) onto one line. */
function buildLines(provider, windows, several) {
  if (provider === 'claude' && !several) {
    const weekIdx = windows.findIndex((w) => w.window === 'week' && !w.scope);
    const scopedIdx = windows.findIndex((w) => w.window === 'week' && w.scope);
    if (weekIdx >= 0 && scopedIdx >= 0) {
      const lines = [];
      for (let i = 0; i < windows.length; i++) {
        if (i === weekIdx) {
          lines.push({
            kind: 'pair',
            key: `${windows[weekIdx].key}+${windows[scopedIdx].key}`,
            items: [windows[weekIdx], windows[scopedIdx]],
          });
        } else if (i !== scopedIdx) {
          lines.push({ kind: 'single', ...windows[i] });
        }
      }
      return lines;
    }
  }
  return windows.map((w) => ({ kind: 'single', ...w }));
}

/** Tooltip text for a provider's expand/collapse toggle. */
export function disclosureTitle(row, open) {
  if (open) return `Hide ${row.label} details`;
  const parts = [
    ...(row.collapsedWindows || []).map((w) => `${w.short}: ${w.text}`),
    ...(row.notes || []).map((n) => n.text),
  ];
  return parts.join('\n') || `Show ${row.label} details`;
}

/** Accessible label for a provider's expand/collapse toggle. */
export function disclosureLabel(row, open) {
  return `${open ? 'Hide' : 'Show'} ${row.label} details`;
}

/**
 * Each provider's compact row:
 * - `windows`: always-visible windows ({ key, short, percent, text, band, title, window, scope })
 * - `collapsedWindows`: extra windows folded behind the provider toggle (Agy 3P / Claude)
 * - `lines`: display lines for `windows` (`{ kind: 'single', ... }` or `{ kind: 'pair', items: [w1, w2] }`)
 * - `notes`: pace/run-out warnings ({ text, tone }), folded behind the provider toggle
 * - `noteTone`: highest severity tone across `notes` ('red' | 'amber' | 'cyan' | null)
 * - `collapsible`: true when the provider has any collapsed windows or notes
 */
export function usageRows(usage, now = Date.now()) {
  if (!usage) return [];
  const providers = ['claude', 'codex'];
  if ((usage.meters || []).some((m) => m.provider === 'agy')) {
    providers.push('agy');
  }
  return providers.map((provider) => {
    const mine = (usage.meters || []).filter((m) => m.provider === provider);
    // Several accounts with current windows each name theirs.
    const several = new Set(mine.map((m) => m.account_key)).size > 1;
    const order = (m) => (m.scope ? 2 : 0) + (m.window === 'five_hour' ? 0 : 1);
    const meters = [...mine].sort((a, b) => order(a) - order(b));
    const named = (m) => {
      const [long, short] = WINDOW[m.window] || [m.window, m.window];
      const account = several ? (m.label || m.account_key).split('@')[0] : '';
      const scopeLabel = m.provider === 'agy' && m.scope === '3P' ? 'Claude' : m.scope;
      const base = scopeLabel
        ? {
          long: `${scopeLabel} ${m.window === 'five_hour' ? '5-hour' : 'week'}`,
          short: m.window === 'five_hour' ? (m.provider === 'agy' && m.scope === '3P' ? 'Claude 5h' : `${scopeLabel} 5 hours`) : scopeLabel,
        }
        : { long, short };
      return account ? { long: `${base.long} · ${account}`, short: `${base.short} · ${account}` } : base;
    };
    const allWindows = meters.filter(shown).map((m) => {
      const name = named(m);
      const pct = Math.round(m.percent);
      const pace = m.pace?.kind === 'runs_out' ? ` · runs out ${when(m.pace.at, now)}`
        : m.pace?.kind === 'on_pace' ? ` · on pace for ${Math.round(m.pace.percent)}% at reset` : '';
      const resetText = m.provider === 'agy' && m.scope === '3P' && m.window === 'week' && !(m.percent > 0)
        ? 'resets 7d after first use'
        : `resets ${when(m.resets_at, now)}`;
      return {
        key: `${m.account_key}:${m.window}:${m.scope || ''}`, short: name.short, percent: m.percent, text: `${pct}%`,
        band: meterBand(m.percent / 100),
        title: `${name.long}${m.label ? ` (${m.label})` : ''}: ${pct}% used · ${resetText}${pace} · read ${when(m.observed_at, now)}`,
        window: m.window,
        scope: m.scope || null,
      };
    });
    if (!meters.some((m) => m.window === 'week' && !m.scope)) {
      allWindows.splice(meters.filter((m) => m.window === 'five_hour' && shown(m)).length, 0,
        { key: 'week:none', short: 'Week', percent: 0, text: '–', band: 'green', title: 'Week: no reading', window: 'week', scope: null });
    }
    const collapsedWindows = provider === 'agy' ? allWindows.filter((w) => w.scope === '3P') : [];
    const windows = provider === 'agy' ? allWindows.filter((w) => w.scope !== '3P') : allWindows;
    const lines = buildLines(provider, windows, several);
    const out = meters.filter((m) => m.pace?.kind === 'runs_out');
    const notes = out.length
      ? out.map((m) => ({ text: `${named(m).long} runs out ${when(m.pace.at, now)}`, tone: Math.round(m.percent) >= 85 ? 'red' : 'amber' }))
      : meters.filter((m) => {
        const resets = Date.parse(m.resets_at || '');
        return m.window === 'week' && m.pace?.kind === 'on_pace' && m.pace.percent < 50
          && Number.isFinite(resets) && resets - now < WEEK_MS / 2;
      }).map((m, _, all) => {
        const p = Math.round(m.pace.percent);
        const lead = all.length > 1 || m.scope || several ? `${named(m).long}: on pace` : 'On pace';
        return { text: `${lead} for ${p}% · about ${100 - p}% unused at reset ${day(m.resets_at, now)}`, tone: 'cyan' };
      });
    const noteTone = highestTone(notes);
    const collapsible = collapsedWindows.length > 0 || notes.length > 0;
    const label = provider === 'claude' ? 'Claude' : provider === 'codex' ? 'Codex' : 'Agy';
    return { provider, label, windows, collapsedWindows, lines, notes, noteTone, collapsible };
  });
}

/**
 * The Mac's readings that are amber or red (60% or more), plus `title` with all three.
 * Null when there is no host reading.
 */
export function macReadings(host) {
  if (!host || host.available === false) return null;
  const total = host.memory_total_bytes;
  const memPct = total ? (100 * (host.memory_used_bytes || 0)) / total : 0;
  const gpu = typeof host.gpu_percent === 'number' ? host.gpu_percent : null;
  const memText = `${gigabytes(host.memory_used_bytes)}/${gigabytes(total)}G`;
  const all = [
    { key: 'cpu', short: 'CPU', percent: host.cpu_percent || 0, text: `${Math.round(host.cpu_percent || 0)}%` },
    { key: 'memory', short: 'Memory', percent: memPct, text: `${Math.round(memPct)}%` },
    { key: 'gpu', short: 'GPU', percent: gpu || 0, text: gpu === null ? '–' : `${Math.round(gpu)}%` },
  ].map((r) => ({ ...r, band: meterBand(r.percent / 100, r.key) }));
  return {
    readings: all.filter((r) => r.band === 'amber' || r.band === 'red'),
    title: `CPU ${all[0].text} · Memory ${memText} · GPU ${all[2].text}`,
  };
}

function readOpen() {
  const saved = stored(OPEN_KEY, {});
  return saved && typeof saved === 'object' && !Array.isArray(saved) ? saved : {};
}

/** One aligned row: provider (first row of its group only), window, bar, value, optional toggle. */
function Row({ head, tail, short, percent, text, band, title, first }) {
  return html`<div class=${first ? 'dr first' : 'dr'} title=${title}>${head}<span class="dw">${short}</span>
    <u><s class=${band} style=${`width:${Math.max(0, Math.min(100, percent || 0))}%`}></s></u>
    <b class=${band === 'green' || band === 'cyan' ? '' : band}>${text}</b>${tail || null}</div>`;
}

/** Two compact side-by-side meters on one row (e.g. Claude Week + Fable). */
function PairRow({ head, tail, items, first }) {
  return html`<div class=${first ? 'dr pair first' : 'dr pair'}>${head}<div class="dp">${items.map((w) => html`<div class="dm" key=${w.key} title=${w.title}>
    <span class="dm-h"><span class="dw">${w.short}</span><b class=${w.band === 'green' || w.band === 'cyan' ? '' : w.band}>${w.text}</b></span>
    <u><s class=${w.band} style=${`width:${Math.max(0, Math.min(100, w.percent || 0))}%`}></s></u></div>`)}</div>${tail || null}</div>`;
}

export function Dash() {
  // The rail's meters are the shell's own reads, never the owner's (spec 2170 A.5).
  const [host] = usePoll(() => api('/client/host-status'), 10000, [], { background: true });
  const [usage] = usePoll(() => api('/client/usage/meters'), 30000, [], { background: true });
  const [openGroups, setOpenGroups] = useState(readOpen);
  const toggleGroup = (provider) => setOpenGroups((cur) => {
    const next = { ...cur, [provider]: !cur[provider] };
    if (!next[provider]) delete next[provider];
    store(OPEN_KEY, next);
    return next;
  });
  const mac = macReadings(host);
  const open = (e) => { e.preventDefault(); navigate('/analytics/spend'); };
  const blank = html`<span></span>`;
  return html`<div class="dash" aria-label="Usage">
    ${usageRows(usage).map((row) => {
      const { provider, label, lines, collapsedWindows, notes, noteTone, collapsible } = row;
      const isOpen = !!openGroups[provider];
      const head = html`<a class="dk" href="/analytics/spend" title=${`${label} usage · open Analytics`} onClick=${open}>${label}</a>`;
      const toggle = collapsible ? html`<button type="button" class=${`dt${isOpen ? ' open' : ''}`}
        aria-expanded=${isOpen} aria-label=${disclosureLabel(row, isOpen)} title=${disclosureTitle(row, isOpen)}
        onClick=${() => toggleGroup(provider)}>
        ${!isOpen && noteTone ? html`<i class=${noteTone} aria-hidden="true"></i>` : null}
        <span class="ch" aria-hidden="true">${isOpen ? '⌄' : '›'}</span>
      </button>` : blank;
      return html`
        ${lines.map((line, i) => (line.kind === 'pair'
          ? html`<${PairRow} key=${`${provider}:${line.key}`} items=${line.items} first=${i === 0} head=${i ? blank : head} tail=${i ? blank : toggle} />`
          : html`<${Row} key=${`${provider}:${line.key}`} ...${line} first=${i === 0} head=${i ? blank : head} tail=${i ? blank : toggle} />`))}
        ${isOpen ? collapsedWindows.map((w) => html`<${Row} key=${`${provider}:collapsed:${w.key}`} ...${w} first=${false} head=${blank} tail=${blank} />`) : null}
        ${isOpen ? notes.map((n) => html`<div class=${`dn ${n.tone}`}>${n.text}</div>`) : null}`;
    })}
    ${mac ? (mac.readings.length
      ? mac.readings.map((r, i) => html`<${Row} key=${r.key} ...${r} title=${mac.title} first=${i === 0} head=${i ? blank : html`<span class="dk">Mac</span>`} tail=${blank} />`)
      : html`<div class="dr first" title=${mac.title}><span class="dk">Mac</span><span class="quiet">Quiet</span></div>`) : null}
  </div>`;
}
