(function (CONFIG) {
  'use strict';
  // sm owner-doc review client (sm#1451). Everything lives under
  // window.__smDoc and a shadow root so the doc's own scripts and styles
  // are untouched.
  if (window.__smDoc) return;
  // Mode "review" (docs, the default), "reply" (a message with an agent to
  // answer), "read" (a message nobody is left to answer) (sm#1580), or
  // "share" (an outside reviewer on the share host, sm#2865: no bar, no
  // revisions, PR or replies; doc_share_client.js draws that page's parts).
  var MODE = CONFIG.mode || 'review';
  var framed = window.top !== window;
  var MSG = MODE === 'reply' || MODE === 'read';
  var SHARE = MODE === 'share';
  var S = window.__smDoc = {
    config: CONFIG,
    drafts: (CONFIG.drafts || []).slice(),
    replies: (CONFIG.replies || []).slice(),
    head: null,
    agent: CONFIG.agent || null,
    mergeHold: CONFIG.mergeHold || null,
    canComment: MSG ? MODE === 'reply' : !!CONFIG.canComment,
    // Share mode: the reviewer page's own parts (doc_share_client.js).
    onChange: null,
    bottomInset: null,
    prState: CONFIG.prState,
    // A reloaded page resumes the server's unfinished submission.
    attempt: CONFIG.unfinishedReview || null,
    docState: CONFIG.docState,
    // A posted review no agent received (sm#1580): offer Assign.
    undelivered: CONFIG.undeliveredReview || null,
    assigned: '',
    // The newest review submission sm is still posting, or one that
    // failed (sm#2554): head's review_submission.
    sub: null,
    sentUntil: 0,
    // The web app's document bar reads the unseen count and calls Read
    // (showChangedThreads) here (2543 F.9).
    repliesUnseen: 0
  };
  // The Comments sheet: every posted review's comments and replies (sm#2652).
  S.showHistory = showHistory;
  S.showChangedThreads = showHistory;
  var coarse = !!(window.matchMedia && window.matchMedia('(pointer: coarse)').matches);
  var BLOCK = '[data-sm-line]';
  var INTERACTIVE = 'a,button,input,select,textarea,label,summary,video,audio,[contenteditable],[onclick],[role=button]';

  function sha7(s) { return (s || '').slice(0, 7); }
  function el(tag, attrs, kids) {
    var e = document.createElement(tag);
    for (var k in attrs || {}) {
      if (k === 'text') e.textContent = attrs[k];
      else if (k.slice(0, 2) === 'on') e.addEventListener(k.slice(2), attrs[k]);
      else e.setAttribute(k, attrs[k]);
    }
    (kids || []).forEach(function (c) { if (c) e.appendChild(typeof c === 'string' ? document.createTextNode(c) : c); });
    return e;
  }
  function clear(e) { while (e.firstChild) e.removeChild(e.firstChild); return e; }
  function collapse(text) { return (text || '').replace(/\s+/g, ' ').trim(); }
  function store(key, value) {
    try { if (value === undefined) return localStorage.getItem(key); localStorage.setItem(key, value); } catch (e) { return null; }
  }
  function newId() {
    if (window.crypto && crypto.randomUUID) { try { return crypto.randomUUID(); } catch (e) { /* insecure context */ } }
    var bytes = new Uint8Array(16);
    (window.crypto || { getRandomValues: function (b) { for (var i = 0; i < b.length; i++) b[i] = Math.random() * 256; return b; } }).getRandomValues(bytes);
    return Array.prototype.map.call(bytes, function (b) { return ('0' + b.toString(16)).slice(-2); }).join('');
  }
  // The Android reader's bridge (sm#2796): the app sends the call with the device certificate,
  // which WebView's own connections can lack, so Cloudflare refused them before sm saw them.
  var BRIDGE = window.SmDocApi && typeof window.SmDocApi.request === 'function' ? window.SmDocApi : null;
  var bridgeCalls = {};
  var bridgeSeq = 0;
  // The bridge outlives the page, so a reply to the previous page must not settle this one's call.
  var bridgePage = Math.random().toString(36).slice(2) + Date.now().toString(36);
  window.__smDocApiDone = function (id, status, text) {
    var done = bridgeCalls[id];
    if (!done) return;
    delete bridgeCalls[id];
    done(status, text);
  };
  function send(method, url, body, background) {
    var payload = body === undefined ? undefined : JSON.stringify(body);
    if (BRIDGE && url.indexOf('/docs/') === 0) {
      return new Promise(function (resolve, reject) {
        var id = bridgePage + '.' + (++bridgeSeq);
        bridgeCalls[id] = function (status, text) {
          if (!status) reject(new Error('The request did not reach the sm server'));
          else resolve({ status: status, text: text || '' });
        };
        BRIDGE.request(id, method, url, CONFIG.token || null, !!background, payload === undefined ? null : payload);
      });
    }
    var headers = { Accept: 'application/json' };
    if (payload !== undefined) headers['Content-Type'] = 'application/json';
    if (CONFIG.token) headers['X-SM-Doc-Token'] = CONFIG.token;
    if (background) headers['x-sm-bg'] = '1';
    return fetch(url, { method: method, headers: headers, credentials: 'same-origin', body: payload })
      .then(function (r) { return r.text().then(function (t) { return { status: r.status, text: t }; }); });
  }
  // A refusal that is not sm's JSON: name Cloudflare and its certificate status when its page says so.
  function refusal(status, text) {
    var msg = 'HTTP ' + status;
    if (/Ray ID/i.test(text || '')) {
      var mtls = /MTLS Status:\s*([A-Z_]+)/i.exec(text);
      msg += ' from Cloudflare' + (mtls ? ' (device certificate: ' + mtls[1] + ')' : '');
    }
    return msg;
  }
  function api(method, suffix, body, background) {
    return send(method, (CONFIG.apiBase || '/docs/' + CONFIG.docId) + suffix, body, background).then(function (r) {
      var j = null;
      try { j = r.text ? JSON.parse(r.text) : null; } catch (e) { j = null; }
      if (r.status < 200 || r.status >= 300) {
        var err = new Error((j && j.detail) || refusal(r.status, r.text));
        err.status = r.status; err.body = j; throw err;
      }
      return j;
    });
  }
  function revision(sha) {
    return (CONFIG.revisions || []).filter(function (r) { return r.sha === sha; })[0];
  }
  function pathFor(sha) {
    var r = revision(sha);
    if (r) return r.path;
    if (S.head && S.head.pr_head_sha === sha) return S.head.pr_head_reader_path;
    return null;
  }
  // Index in CONFIG.revisions, newest first; -1 when it is not a published revision.
  function revisionIndex(sha) {
    var list = CONFIG.revisions || [];
    for (var i = 0; i < list.length; i++) if (list[i].sha === sha) return i;
    return -1;
  }
  function revisionName(sha) {
    var i = revisionIndex(sha);
    return i < 0 ? sha7(sha) : 'Revision ' + (CONFIG.revisions.length - i);
  }
  function currentDrafts() { return MSG ? S.drafts : S.drafts.filter(function (d) { return d.commit_sha === CONFIG.sha; }); }

  // ---- shadow UI -------------------------------------------------------
  var host = el('div', { id: 'sm-doc-ui' });
  host.style.cssText = 'all:initial;position:fixed;top:0;left:0;width:0;height:0;z-index:2147483647';
  var root = host.attachShadow ? host.attachShadow({ mode: 'open' }) : host;
  root.appendChild(el('style', { text: [
    ':host{all:initial}',
    '[hidden]{display:none!important}',
    '.bar,.pill,.ban,.chip,.sheet,.reply{pointer-events:auto}',
    '.reply{position:fixed;left:0;right:0;bottom:0;background:#fff;color:#111827;box-shadow:0 -2px 12px rgba(0,0,0,.3);padding:8px 10px;display:flex;flex-direction:column;gap:6px}',
    '.reply textarea{min-height:0;resize:none;overflow-y:auto}',
    '*{box-sizing:border-box;font:14px/1.4 -apple-system,BlinkMacSystemFont,"Segoe UI",sans-serif}',
    '.bar{position:fixed;top:0;left:0;right:0;display:flex;flex-wrap:nowrap;align-items:center;gap:6px 10px;padding:6px 10px;background:#111827;color:#f9fafb;box-shadow:0 1px 4px rgba(0,0,0,.3)}',
    '.bar .t{min-width:0;flex:0 1 auto;font-weight:600;max-width:40vw;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}',
    '.bar a{color:#93c5fd;text-decoration:none}',
    '.bar select{background:#1f2937;color:#f9fafb;border:1px solid #374151;border-radius:4px;padding:2px 4px;max-width:46vw}',
    '.bar .ok{color:#86efac}.bar .bad{color:#fca5a5}.bar .note{min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}',
    '.muted{color:#9ca3af}.ro{color:#fbbf24}.sp{flex:1}',
    'button{cursor:pointer;border:0;border-radius:6px;padding:6px 12px;background:#e5e7eb;color:#111827}',
    'button.p{background:#2563eb;color:#fff}button.d{background:#fee2e2;color:#991b1b}button:disabled{opacity:.5;cursor:default}',
    '.bar button{padding:3px 10px}',
    '.bar>button,.bar>a{flex-shrink:0;white-space:nowrap}.bar .agent{display:flex;gap:4px;align-items:center;min-width:28px;flex:0 1 auto;max-width:180px}.agent .name{overflow:hidden;text-overflow:ellipsis;min-width:1ch;white-space:nowrap}.agent.done{outline:1px solid #16a34a}.agent .mark{flex-shrink:0}.agent-panel{position:fixed;width:min(310px,calc(100vw - 16px));padding:12px;background:#fff;color:#111827;border:1px solid #d1d5db;border-radius:8px;box-shadow:0 3px 15px #0004;display:flex;flex-direction:column;gap:8px;pointer-events:auto;max-height:80vh;overflow:auto}.agent-panel .row{justify-content:space-between}',
    '@media(max-width:480px){.bar{gap:4px;padding:6px 4px}.bar *{font-size:12px}.bar .t{max-width:0}.bar select{max-width:64px;min-width:0}.bar .state{max-width:50px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}.bar .agent{max-width:75px}.bar button{padding:4px}.bar .sp{min-width:0}}',

    '.pill{position:fixed;top:6px;right:8px;padding:4px 10px;border-radius:14px;background:#111827;color:#f9fafb;box-shadow:0 1px 4px rgba(0,0,0,.3)}',
    '.ban{position:fixed;left:0;right:0;padding:6px 10px;background:#fef3c7;color:#78350f;display:flex;flex-wrap:wrap;gap:6px 12px;align-items:center}',
    '.ban a,.ban .lk{color:#1d4ed8;text-decoration:underline;cursor:pointer;background:none;padding:0}',
    '.chip{position:fixed;background:#2563eb;color:#fff;border-radius:16px;padding:6px 14px;box-shadow:0 2px 8px rgba(0,0,0,.35)}',
    '.sheet{position:fixed;bottom:0;right:0;width:min(440px,100%);max-height:85%;overflow:auto;background:#fff;color:#111827;border-radius:10px 10px 0 0;box-shadow:0 -2px 16px rgba(0,0,0,.35);padding:12px;display:flex;flex-direction:column;gap:8px}',
    '.q{border-left:3px solid #d1d5db;padding-left:8px;color:#4b5563;max-height:6em;overflow:auto;white-space:pre-wrap}',
    'textarea{width:100%;min-height:6em;padding:8px;border:1px solid #d1d5db;border-radius:6px;resize:vertical}',
    '.row{display:flex;gap:8px;justify-content:flex-end;flex-wrap:wrap;align-items:center}',
    '.item{border:1px solid #e5e7eb;border-radius:6px;padding:8px;display:flex;flex-direction:column;gap:4px}',
    '.err{color:#b91c1c}.ok{color:#15803d}h3{margin:0;font-weight:600;font-size:15px}',
    '.tag{font-size:12px;font-weight:600;color:#9a6700;background:#fff8c5;border-radius:10px;padding:1px 8px;align-self:flex-start}.tag.r{color:#0550ae;background:#ddf4ff}',
    '.b{white-space:pre-wrap;word-break:break-word}.item a{color:#1d4ed8}',
    '.md strong,.md b,.md th{font-weight:600}.md em{font-style:italic}.md{word-break:break-word}.md p,.md ul,.md ol{margin:6px 0}.md ul,.md ol{padding-left:20px}.md table{border-collapse:collapse;display:block;overflow-x:auto}.md th,.md td{border:1px solid #e5e7eb;padding:3px 6px}',
    'label{display:flex;gap:6px;align-items:center}',
    // Touch: 16px text (no zoom on focus) and finger-sized controls.
    '.touch .sheet,.touch .sheet *{font-size:16px}',
    '.touch .sheet{width:100%;border-radius:12px 12px 0 0;padding:14px}',
    '.touch .sheet button{padding:10px 16px}',
    '.touch textarea{min-height:9em}',
    '.touch .chip{font-size:16px;padding:10px 18px}',
    '.touch .reply,.touch .reply *{font-size:16px}',
    '.touch .reply textarea{min-height:0}',
    '.touch .reply button{padding:10px 16px}'
  ].join('\n') }));
  var ui = el('div', { class: coarse ? 'touch' : '' });
  root.appendChild(ui);
  // The reviewer page puts its footer here, in the visible area (sm#2865).
  S.ui = ui;
  S.api = api;
  S.newId = newId;
  S.refresh = function () { markers(); renderBar(); };
  (document.body || document.documentElement).appendChild(host);

  var collapsed = store('sm-doc-bar-collapsed') === '1';
  var bar = el('div', { class: 'bar' });
  var pill = el('button', { class: 'pill', text: 'sm ▾', onclick: function () { setCollapsed(false); } });
  var banner = el('div', { class: 'ban' });
  var chip = el('button', { class: 'chip' });
  var sheet = el('div', { class: 'sheet' });
  [bar, pill, banner, chip, sheet].forEach(function (e) { ui.appendChild(e); });
  banner.hidden = chip.hidden = sheet.hidden = true;

  function setCollapsed(value) {
    collapsed = value;
    store('sm-doc-bar-collapsed', value ? '1' : '0');
    layout();
  }
  function layout() {
    // Inside the web app its document bar carries all of this (sm#2568);
    // the reviewer page has its own header and footer.
    if (framed || SHARE) {
      bar.hidden = pill.hidden = true;
      document.documentElement.classList.remove('sm-doc-bar-open');
      banner.style.top = '0px';
      return;
    }
    bar.hidden = collapsed;
    pill.hidden = !collapsed;
    // offsetHeight: the bar's size before the zoom compensation below.
    var h = collapsed ? 0 : bar.offsetHeight;
    document.documentElement.style.setProperty('--sm-doc-bar', h + 'px');
    document.documentElement.classList.toggle('sm-doc-bar-open', !collapsed);
    banner.style.top = (collapsed ? 40 : h) + 'px';
  }

  // Fixed elements are placed against the layout viewport. On a phone that
  // is often not what is on screen: a page wider than the screen widens it
  // (so "bottom" and "centre" land off-screen until you zoom out), pinch
  // zoom shows only part of it, and the keyboard covers its bottom. So every
  // floating control lives in `ui`, which tracks the visual viewport: it sits
  // at the visible area's offset, spans it, and undoes the zoom so controls
  // keep their size. Its fixed children are then placed within it.
  var vv = window.visualViewport;
  var uiWidth = null;
  function syncViewport() {
    var width;
    if (!vv) {
      ui.style.cssText = 'position:fixed;left:0;top:0;right:0;bottom:0;pointer-events:none';
      width = window.innerWidth;
    } else {
      var scale = vv.scale || 1;
      width = vv.width * scale;
      ui.style.cssText = 'position:fixed;left:' + vv.offsetLeft + 'px;top:' + vv.offsetTop + 'px;' +
        'width:' + width + 'px;height:' + vv.height * scale + 'px;' +
        'transform:scale(' + 1 / scale + ');transform-origin:0 0;pointer-events:none';
    }
    // A new width can wrap or unwrap the bar: measure it again once `ui`
    // has that width, so the page offset and banner match its height.
    if (width !== uiWidth) { uiWidth = width; layout(); }
  }
  var syncQueued = false;
  function queueSync() {
    if (syncQueued) return;
    syncQueued = true;
    requestAnimationFrame(function () { syncQueued = false; syncViewport(); });
  }
  function placeSheet() { syncViewport(); }
  if (vv) { vv.addEventListener('resize', queueSync); vv.addEventListener('scroll', queueSync); }
  window.addEventListener('scroll', queueSync, { passive: true });
  window.addEventListener('resize', queueSync);
  syncViewport();

  var STATE_LABELS = { new: 'New', read: 'Read', needs_you: 'Needs you', replied: 'Replied', handled: 'Handled' };
  function stateText() {
    if (MSG) return MODE === 'read' ? ['No agent is left to reply to', 'ro'] : [STATE_LABELS[S.state] || '', S.state === 'needs_you' ? 'ro' : 'muted'];
    if (!CONFIG.prNumber) return ['No PR — commenting sends your review to one', 'muted'];
    if (S.prState === 'open') return [S.canComment ? 'PR open' : 'Read-only', S.canComment ? 'muted' : 'ro'];
    if (S.prState === 'unknown' || !S.prState) return ['Read-only: PR state unknown', 'ro'];
    return [S.prState === 'merged' ? 'PR merged — commenting opens a new PR' : 'PR closed — commenting reopens it', 'muted'];
  }

  S.openReview = openReview;
  // What the web app's document bar shows in place of this bar (sm#2568).
  S.barState = barState;
  S.dismissReview = dismissReview;
  S.toggleHold = toggleHold;
  S.resubmit = function () { if (S.sub) resubmit(S.sub); };
  S.discardSubmission = function () { if (S.sub) discardSubmission(S.sub); };
  function barState() {
    var sub = S.sub, note = null;
    if (sub && sub.status === 'failed') note = { kind: 'failed', text: 'Review not posted: ' + (sub.error || 'GitHub refused it') };
    else if (Date.now() < S.sentUntil) note = { kind: 'sent', text: 'Review sent' };
    else if (posting(sub) && Date.now() - Date.parse(sub.queued_at) > 60000) note = { kind: 'posting', text: 'Posting review…' };
    return {
      drafts: currentDrafts().length,
      comments: historyCount(),
      canReview: !MSG && (S.canComment || currentDrafts().length > 0),
      reviewRequested: !MSG && S.docState === 'review_requested',
      mergeHold: S.mergeHold ? { placed_by: S.mergeHold.placed_by, reason: S.mergeHold.reason || '' } : null,
      prNumber: CONFIG.prNumber || null, prUrl: CONFIG.prUrl || null, prState: S.prState || null,
      revisions: CONFIG.revisions || [],
      note: note
    };
  }
  function postBar() {
    try { window.parent.postMessage({ type: 'sm-doc-bar', state: barState() }, location.origin); } catch (_) { /* parent gone */ }
  }
  function dismissReview() {
    return api('POST', '/dismiss-review').then(function () { S.docState = 'read'; renderBar(); },
      function (err) { alertBar(err.message); renderBar(); });
  }
  function toggleHold() {
    return api(S.mergeHold ? 'DELETE' : 'POST', '/merge-hold', {}).then(function (res) {
      if (res && res.error) throw new Error(res.error);
      pollHead();
    }).catch(function (err) { alertBar(err.message); if (err.status === 409) pollHead(); });
  }
  function renderBar() {
    clear(bar);
    if (framed) { layout(); postBar(); return; }
    if (SHARE) { layout(); if (S.onChange) S.onChange(); return; }
    if (MSG) {
      var ms = stateText();
      [el('span', { class: 't', title: CONFIG.title, text: CONFIG.title }),
        el('span', { class: ms[1], text: ms[0] }),
        el('span', { class: 'sp' }),
        el('button', { title: 'Hide', text: '▴', onclick: function () { setCollapsed(true); } })
      ].forEach(function (c) { bar.appendChild(c); });
      layout();
      return;
    }
    var picker = el('select', { 'aria-label': 'Revision', onchange: function () { if (picker.value && picker.value !== CONFIG.sha) { var p = pathFor(picker.value); if (p) location.href = p; } } });
    var shas = {};
    (CONFIG.revisions || []).forEach(function (r, i) {
      shas[r.sha] = 1;
      picker.appendChild(el('option', { value: r.sha, text: (r.prNumber && CONFIG.revisions.some(function (other) {return other.prNumber !== r.prNumber;}) ? '#' + r.prNumber + ' · ' : '') + sha7(r.sha) + ' · ' + (r.publishedAt || '').slice(0, 16).replace('T', ' ') + (i === 0 ? ' (latest)' : '') }));
    });
    var head = S.head;
    if (head && head.pr_head_sha && !shas[head.pr_head_sha] && head.pr_head_blob_sha &&
        !(CONFIG.revisions || []).some(function (r) { return r.blobSha === head.pr_head_blob_sha; })) {
      shas[head.pr_head_sha] = 1;
      picker.appendChild(el('option', { value: head.pr_head_sha, text: 'PR head ' + sha7(head.pr_head_sha) + ' (unpublished)' }));
    }
    if (!shas[CONFIG.sha]) picker.appendChild(el('option', { value: CONFIG.sha, text: sha7(CONFIG.sha) }));
    picker.value = CONFIG.sha;
    var st = stateText();
    var n = currentDrafts().length;
    [
      framed ? null : el('span', { class: 't', title: CONFIG.title, text: CONFIG.title }),
      framed ? null : picker,
      CONFIG.prUrl ? el('a', { href: CONFIG.prUrl, target: '_blank', rel: 'noopener', text: 'PR #' + CONFIG.prNumber }) : null,
      el('span', { class: st[1] + ' state', text: st[0] + (S.mergeHold ? ' · ⏸' : ''), title: S.mergeHold ? 'merge hold by ' + S.mergeHold.placed_by : '' }),
      MSG ? null : agentChip(),
      submissionNote(),
      el('span', { class: 'sp' }),
      S.docState === 'review_requested' ? el('button', { text: 'No review needed', onclick: function (e) {
        e.currentTarget.disabled = true; dismissReview();
      } }) : null,
      historyCount() ? el('button', { text: 'Comments (' + historyCount() + ')', onclick: showHistory }) : null,
      (S.canComment || n) ? el('button', { class: 'p', text: 'Review (' + n + ')', onclick: openReview }) : null,
      el('button', { title: 'Hide', text: '▴', onclick: function () { setCollapsed(true); } })
    ].forEach(function (c) { if (c) bar.appendChild(c); });
    layout();
  }

  // The panel targets the same session as review delivery.
  var agentPanel = el('div', { class: 'agent-panel' });
  agentPanel.hidden = true; ui.appendChild(agentPanel);
  var retireUntil = 0;
  function agentChip() {
    var a = S.agent;
    var mark = a && a.task_completed_at ? '✓' : '●';
    var button = el('button', { class: 'agent' + (a && a.task_completed_at ? ' done' : ''),
      title: a ? a.name + ' · ' + a.state + ' · ' + (a.turns == null ? '—' : a.turns) + ' turns · ctx ' + (a.context_percent == null ? '—' : a.context_percent + '%') : 'No agent',
      onclick: function () { agentPanel.hidden = !agentPanel.hidden; retireUntil = 0; if (!agentPanel.hidden) renderAgentPanel(); }
    }, [a ? el('span', { class: 'mark ' + (a.task_completed_at || a.state === 'working' ? 'ok' : 'muted'), text: mark }) : null,
      el('span', { class: 'name', text: a ? a.name : 'No agent' })]);
    return button;
  }
  function renderAgentPanel(error) {
    clear(agentPanel);
    var a = S.agent;
    function row(k, v) { agentPanel.appendChild(el('div', { class: 'row' }, [el('span', {text:k}), el('span', {text:v})])); }
    row(a ? a.name : 'No agent', a ? a.state : '');
    if (a) {
      row('Turns', a.turns == null ? '—' : String(a.turns));
      if (a.context_percent != null) row('Context', Math.round(a.context_percent) + '%');
      if (a.task_completed_at) row('Task', '✓ complete ' + Math.max(0, Math.floor((Date.now() - Date.parse(a.task_completed_at)) / 60000)) + 'm ago');
    }
    row('Merge', S.mergeHold ? '⏸ held by ' + S.mergeHold.placed_by : 'not held');
    if (S.mergeHold && S.mergeHold.reason) agentPanel.appendChild(el('div', {text:S.mergeHold.reason}));
    function action(method, path, body) {
      api(method,path,body).then(function (res) { if (res && res.error) throw new Error(res.error); agentPanel.hidden = true; pollHead(); })
        .catch(function (err) { renderAgentPanel(err.message); if (err.status === 409) pollHead(); });
    }
    var actions = [];
    if (a) actions.push(el('button', {class:a.task_completed_at ? 'p' : '',text:Date.now() < retireUntil ? 'Tap again to retire' : 'Retire',onclick:function () {
      if (Date.now() < retireUntil) { retireUntil = 0; action('POST','/agent/retire',{session_id:a.session_id}); }
      else { retireUntil = Date.now() + 4000; renderAgentPanel(); setTimeout(function () { retireUntil = 0; if (!agentPanel.hidden) renderAgentPanel(); },4000); }
    }}));
    if (S.prState === 'open') actions.push(el('button', {text:S.mergeHold ? 'Release hold' : 'Hold merge',onclick:function () {action(S.mergeHold ? 'DELETE' : 'POST','/merge-hold',{});} }));
    agentPanel.appendChild(el('div', {class:'row'},actions));
    if (error) agentPanel.appendChild(el('div',{class:'err',text:error}));
    var top=bar.offsetHeight + 8;
    agentPanel.style.top=top+'px'; agentPanel.style.right='8px';
  }
  document.addEventListener('pointerdown',function (event) {
    var path=event.composedPath ? event.composedPath() : [];
    if (path.indexOf(agentPanel)<0 && !path.some(function (e) {return e.classList && e.classList.contains('agent');})) agentPanel.hidden=true;
  });
  document.addEventListener('keydown',function (event) {if (event.key==='Escape') agentPanel.hidden=true;});

  // ---- review submission (sm#2554) ------------------------------------
  // sm answers a submit as soon as it has saved the review, then posts it
  // to GitHub in the background. The bar says "Review sent", and speaks
  // again only if posting runs past a minute or fails.
  function posting(sub) { return !!sub && (sub.status === 'queued' || sub.status === 'submitting'); }
  function submissionNote() {
    var sub = S.sub;
    if (sub && sub.status === 'failed') {
      var reason = 'Review not posted: ' + (sub.error || 'GitHub refused it');
      return el('span', { class: 'note' }, [
        el('span', { class: 'bad', title: reason, text: reason + ' · ' }),
        el('a', { href: '#', text: 'Submit again', onclick: function (e) { e.preventDefault(); resubmit(sub); } }),
        ' · ',
        el('a', { href: '#', text: 'Discard', onclick: function (e) { e.preventDefault(); discardSubmission(sub); } })
      ]);
    }
    if (Date.now() < S.sentUntil) return el('span', { class: 'ok note', text: 'Review sent' });
    if (posting(sub) && Date.now() - Date.parse(sub.queued_at) > 60000) return el('span', { class: 'muted note', text: 'Posting review…' });
    return null;
  }
  function reviewSent(res) {
    S.docState = 'reviewed';
    S.sub = res.status === 'posted' ? null : { submission_id: res.submission_id, status: res.status, queued_at: new Date().toISOString() };
    if (res.status === 'posted' && res.delivered_to_session_id == null) { S.undelivered = { id: res.submission_id, url: res.github_review_url }; S.assigned = ''; renderBanner(); }
    if (res.status === 'posted') loadThreads();
    S.sentUntil = Date.now() + 4000;
    setTimeout(renderBar, 4100);
    renderBar();
    pollHead();
  }
  var subTimer = null;
  // Per submission id: posted already handled, failure already refreshed.
  var subPosted = {};
  var subFailed = {};
  function trackSubmission(sub) {
    var was = S.sub;
    S.sub = sub || null;
    if (sub && sub.status === 'posted') {
      if (S.attempt && S.attempt.id === sub.submission_id) S.attempt = null;
      if (!subPosted[sub.submission_id] && was && was.submission_id === sub.submission_id && sub.delivered_to_session_id == null) {
        S.undelivered = { id: sub.submission_id, url: sub.github_review_url }; S.assigned = '';
      }
      // Its comments join the Comments sheet without a reload.
      if (!subPosted[sub.submission_id] && was && was.submission_id === sub.submission_id) loadThreads();
      subPosted[sub.submission_id] = 1;
    }
    // A failed review keeps its drafts on the server: show them again,
    // once per failure (Submit again can fail anew).
    if (sub && sub.status === 'failed' && !subFailed[sub.submission_id]) {
      subFailed[sub.submission_id] = 1;
      refreshDrafts().catch(function () {});
    }
    if (sub && sub.status !== 'failed') delete subFailed[sub.submission_id];
    clearTimeout(subTimer);
    if (posting(sub)) subTimer = setTimeout(pollHead, 3000);
  }
  function resubmit(sub) {
    api('POST', '/review', { submission_id: sub.submission_id, sha: sub.commit_sha, verdict: sub.verdict, body: sub.body })
      .then(reviewSent, function (err) { alertBar(err.message); });
  }
  function discardSubmission(sub) {
    api('DELETE', '/review/' + sub.submission_id).then(function () {
      S.sub = null;
      renderBar();
      return refreshDrafts();
    }, function (err) { alertBar(err.message); });
  }

  // ---- banners ---------------------------------------------------------
  var discardArmed = {};
  var discardError = {};
  function renderBanner() {
    clear(banner);
    var head = S.head;
    var lines = [];
    if (head) {
      var isPublished = !!revision(CONFIG.sha);
      if (head.latest_published_sha && (head.latest_published_sha !== CONFIG.latestSha ||
          (isPublished && head.latest_published_sha !== CONFIG.sha))) {
        lines.push([el('span', { text: 'A newer revision was published.' }), el('a', { href: head.latest_reader_path, text: 'Load it.' })]);
      } else if (head.pr_head_blob_differs && head.pr_head_sha && head.pr_head_sha !== CONFIG.sha && head.pr_head_reader_path) {
        lines.push([el('span', { text: 'The PR has newer unpublished changes to this doc.' }), el('a', { href: head.pr_head_reader_path, text: 'View the PR head' })]);
      }
    }
    if (!MSG && S.undelivered) {
      // The review may have gone to a new PR (a merged or deleted doc).
      var posted = /\/pull\/(\d+)/.exec(S.undelivered.url || '');
      var parts = [el('span', { text: 'Review posted to PR #' + (posted ? posted[1] : CONFIG.prNumber) + ', but no agent is left to wake.' })];
      if (S.assigned) parts.push(el('span', { text: S.assigned }));
      else parts.push(el('button', { class: 'lk', text: 'Assign to a new agent', onclick: function (e) {
        var b = e.currentTarget; b.disabled = true;
        api('POST', '/assign', { review_id: S.undelivered.id }).then(function (res) {
          S.assigned = 'Assigned to ' + (res.name || res.session_id);
          if (res.agent) { S.agent = res.agent; renderBar(); }
          pollHead();
          renderBanner();
        }, function (err) { S.assigned = err.message; renderBanner(); });
      } }));
      lines.push(parts);
    }
    if (S.carried) {
      lines.push([el('span', { text: 'Moved ' + S.carried.count + ' draft comment' + (S.carried.count === 1 ? '' : 's') + ' from ' + S.carried.from + ' to this revision: ' + (S.carried.count === 1 ? 'its passage is' : 'their passages are') + ' unchanged.' }),
        el('button', { class: 'lk', text: 'OK', onclick: function () { S.carried = null; renderBanner(); } })]);
    }
    var other = {};
    if (!MSG && !SHARE) S.drafts.forEach(function (d) { if (d.commit_sha !== CONFIG.sha) (other[d.commit_sha] = other[d.commit_sha] || []).push(d); });
    Object.keys(other).forEach(function (sha) {
      var list = other[sha];
      var path = pathFor(sha);
      var older = revisionIndex(sha) > revisionIndex(CONFIG.sha) && revisionIndex(CONFIG.sha) >= 0;
      var parts = [el('span', { text: list.length + ' draft comment' + (list.length === 1 ? '' : 's') + ' on ' + revisionName(sha) +
        (older ? (list.length === 1 ? ', whose passage changed' : ', whose passages changed') : '') + (discardError[sha] ? ' (' + discardError[sha] + ')' : '') })];
      if (path) parts.push(el('a', { href: path, text: 'Submit them against ' + sha7(sha) }));
      parts.push(el('button', { class: 'lk', text: discardArmed[sha] ? 'Tap again to discard' : 'Discard', onclick: function () {
        if (!discardArmed[sha]) { discardArmed[sha] = 1; renderBanner(); return; }
        // Only drafts the server deleted leave the list; a failed delete
        // keeps its draft (and would still be submitted), so say so.
        var gone = {};
        var failures = 0;
        Promise.all(list.map(function (d) {
          return api('DELETE', '/drafts/' + d.id).then(function () { gone[d.id] = 1; }, function () { failures++; });
        })).then(function () {
          S.drafts = S.drafts.filter(function (d) { return !gone[d.id]; });
          delete discardArmed[sha];
          discardError[sha] = failures ? failures + ' could not be discarded; try again.' : '';
          markers(); renderBar(); renderBanner();
        });
      } }));
      lines.push(parts);
    });
    var changed = MSG ? [] : S.changedThreads;
    var unseen = changed.length && store(repliesSeenKey()) !== '1' ? changed.length : 0;
    noteReplies(unseen);
    // Inside the web app the document bar carries this note (2543 F.9).
    if (unseen && !framed) {
      lines.push([el('span', { text: 'The agent replied to ' + changed.length + ' comment' + (changed.length === 1 ? '' : 's') + ' on passages it has since changed.' }),
        el('button', { class: 'lk', text: 'Read', onclick: showHistory })]);
    }
    lines.forEach(function (parts) { var row = el('div', {}, parts); row.style.cssText = 'display:flex;gap:6px 12px;flex-wrap:wrap;width:100%'; banner.appendChild(row); });
    banner.hidden = !lines.length;
    layout();
  }

  function pollHead() {
    if (MSG || SHARE || document.visibilityState === 'hidden') return;
    api('GET', '/head?sha=' + CONFIG.sha, undefined, true).then(function (head) {
      S.head = head;
      if (head.pr_number) {CONFIG.prNumber = head.pr_number; CONFIG.prUrl = head.pr_url;}
      if (head.revisions) CONFIG.revisions = head.revisions;
      if (head.pr_state === 'open') S.reopenTarget = null;
      S.agent = head.agent || null; S.mergeHold = head.merge_hold || null;
      trackSubmission(head.review_submission);
      // Assign is offered whenever the latest review waits for an agent (sm#2643).
      var waiting = head.undelivered_review;
      if (waiting && !(S.undelivered && S.undelivered.id === waiting.submission_id)) { S.undelivered = { id: waiting.submission_id, url: waiting.github_review_url }; S.assigned = ''; }
      else if (!waiting && S.undelivered && !S.assigned) S.undelivered = null;
      if (!agentPanel.hidden) renderAgentPanel();
      if (head.pr_state) {
        S.prState = head.pr_state;
        if (head.pr_state !== 'unknown') S.canComment = ['open','merged','closed'].indexOf(head.pr_state) >= 0;
      }
      renderBar();
      renderBanner();
    }).catch(function () { /* offline or signed out: keep what we have */ });
  }

  // ---- inline bubbles ---------------------------------------------------
  // Like a GitHub review: the composer and each pending draft sit in the
  // page, right under the paragraph they are about. Being in the flow, the
  // composer scrolls into view above the on-screen keyboard. Each bubble is
  // a host element with its own shadow root, so the doc's styles and text
  // (textContent, selections) are untouched.
  var BUBBLE = 'sm-doc-bubble';
  var BUBBLE_CSS = [
    ':host{all:initial;display:block;margin:10px 0}',
    '[hidden]{display:none!important}',
    '*{box-sizing:border-box;font:' + (coarse ? '16px' : '14px') + '/1.45 -apple-system,BlinkMacSystemFont,"Segoe UI",sans-serif}',
    '.card{border:1px solid #d0d7de;border-left:4px solid #2563eb;border-radius:8px;background:#fff;color:#1f2328;padding:10px 12px;display:flex;flex-direction:column;gap:8px;box-shadow:0 1px 3px rgba(0,0,0,.12)}',
    '.tag{font-size:12px;font-weight:600;color:#9a6700;background:#fff8c5;border-radius:10px;padding:1px 8px;align-self:flex-start}',
    '.q{border-left:3px solid #d0d7de;padding-left:8px;color:#59636e;max-height:4.5em;overflow:hidden}',
    '.b{white-space:pre-wrap;word-break:break-word}',
    'textarea{width:100%;min-height:' + (coarse ? '7em' : '5em') + ';padding:8px;border:1px solid #d0d7de;border-radius:6px;resize:vertical;background:#fff;color:#1f2328}',
    '.row{display:flex;gap:8px;justify-content:flex-end;flex-wrap:wrap;align-items:center}',
    'button{cursor:pointer;border:1px solid #d0d7de;border-radius:6px;padding:' + (coarse ? '9px 16px' : '5px 12px') + ';background:#f6f8fa;color:#1f2328}',
    'button.p{background:#1f883d;border-color:#1f883d;color:#fff}button.d{color:#cf222e}button:disabled{opacity:.5}',
    '.err{color:#cf222e}.m{color:#59636e;font-size:13px}',
    '.tag.r{color:#0550ae;background:#ddf4ff}.card.r{border-left-color:#8250df}a{color:#0969da}',
    '.md strong,.md b,.md th{font-weight:600}.md em{font-style:italic}.md{word-break:break-word}.md>:first-child{margin-top:0}.md>:last-child{margin-bottom:0}.md p,.md ul,.md ol{margin:6px 0}.md ul,.md ol{padding-left:20px}',
    '.md table{border-collapse:collapse;display:block;overflow-x:auto}.md th,.md td{border:1px solid #d0d7de;padding:3px 6px;font-size:13px}.md code{font-family:ui-monospace,Menlo,monospace;font-size:12px;background:#f6f8fa;padding:0 3px;border-radius:4px}'
  ].join('\n');
  function blocksFor(line) { return document.querySelectorAll('[data-sm-line="' + line + '"]'); }
  function blockForDraft(d) {
    if (d.line == null) return null;
    var blocks = blocksFor(d.line);
    var probe = collapse(d.quote).slice(0, 40);
    for (var i = blocks.length - 1; i >= 0; i--) if (probe && collapse(blocks[i].textContent).indexOf(probe) >= 0) return blocks[i];
    return blocks[0] || null;
  }
  function inBubble(node) {
    var e = node && (node.nodeType === 1 ? node : node.parentElement);
    return !!(e && e.closest && e.closest(BUBBLE));
  }
  function bubble(block, kind) {
    var h = document.createElement(BUBBLE);
    h.setAttribute('data-kind', kind);
    h.style.cssText = 'all:initial;display:block;margin:10px 0';
    // A bubble can't sit between table rows, and one cell is too narrow for
    // it: anything in a table row puts its bubble in the row's last cell.
    var row = block.closest('tr');
    var into = row ? (row.lastElementChild || row) : block;
    into.appendChild(h);
    var r = h.attachShadow ? h.attachShadow({ mode: 'open' }) : h;
    r.appendChild(el('style', { text: BUBBLE_CSS }));
    return { host: h, root: r };
  }
  function removeBubbles(kind) {
    Array.prototype.forEach.call(document.querySelectorAll(BUBBLE + '[data-kind="' + kind + '"]'), function (h) { h.remove(); });
  }
  // Keeps a bubble inside what is visible, below the bar and above the keyboard.
  function ensureVisible(h) {
    if (!h || !h.isConnected) return;
    var r = h.getBoundingClientRect();
    // Page coordinates of the visible area, below the bar.
    var top = (collapsed ? (vv ? vv.offsetTop : 0) : bar.getBoundingClientRect().bottom) + 8;
    var bottom = (vv ? vv.height + vv.offsetTop : window.innerHeight) - 8 - bottomInset();
    // The buttons are at the bottom: if the bubble is taller than the
    // visible space, keep its bottom in view and let the quote go under the bar.
    if (r.bottom > bottom) window.scrollBy(0, r.bottom - bottom);
    else if (r.top < top) window.scrollBy(0, Math.max(r.top - top, r.bottom - bottom));
  }
  // What covers the bottom of the visible area: the reply box, or the
  // reviewer page's footer.
  function bottomInset() {
    return (MSG && replyPanel.isConnected ? replyPanel.offsetHeight : 0) + (S.bottomInset ? S.bottomInset() : 0);
  }
  var composer = null; // {host, draftId, block}
  function keepComposerVisible() { if (composer) ensureVisible(composer.host); }
  window.addEventListener('resize', keepComposerVisible);
  if (vv) vv.addEventListener('resize', keepComposerVisible);

  var deleteArmed = null;
  function markers() {
    removeBubbles('draft');
    var byBlock = new Map();
    currentDrafts().forEach(function (d) {
      if (composer && composer.draftId === d.id) return;
      var b = blockForDraft(d);
      if (!b) return;
      if (!byBlock.has(b)) byBlock.set(b, []);
      byBlock.get(b).push(d);
    });
    byBlock.forEach(function (list, block) {
      var r = bubble(block, 'draft').root;
      list.forEach(function (d) {
        r.appendChild(el('div', { class: 'card' }, [
          el('span', { class: 'tag', text: 'Pending' }),
          el('div', { class: 'b', text: d.body }),
          el('div', { class: 'row' }, [
            el('button', { class: 'd', text: deleteArmed === d.id ? 'Tap again to delete' : 'Delete', onclick: function () {
              if (deleteArmed !== d.id) { deleteArmed = d.id; markers(); return; }
              deleteArmed = null;
              api('DELETE', '/drafts/' + d.id).then(function () {
                S.drafts = S.drafts.filter(function (x) { return x.id !== d.id; });
                markers(); renderBar(); if (MSG) renderReply();
              }, function (err) { alertBar(err.message); });
            } }),
            el('button', { text: 'Edit', onclick: function () { compose({ line: d.line, quote: d.quote, block: block }, d); } })
          ])
        ]));
      });
    });
  }

  // ---- agent replies to the last review (sm#2305) -----------------------
  // A reply sits open under the passage it answers while that passage is
  // still in the doc word for word: the agent answered in words, not in the
  // doc. Replies on passages that changed are counted in the banner instead.
  S.threads = [];
  S.changedThreads = [];
  S.threadsReview = null;
  function repliesSeenKey() {
    // Every reply's id, so a later reply brings the banner back.
    var ids = [];
    S.changedThreads.forEach(function (t) { t.replies.forEach(function (r) { ids.push((r.url || '').replace(/^.*\D/, '')); }); });
    return 'sm-doc-replies-seen:' + CONFIG.docId + ':' + sha7(S.threadsReview && S.threadsReview.commit_sha) + ':' + ids.join(',');
  }
  // The innermost block holding the whole quote; a quote spanning blocks
  // falls back to the block where its start is.
  function blockForQuote(quote) {
    var blocks = document.querySelectorAll(BLOCK);
    var i;
    for (i = blocks.length - 1; i >= 0; i--) if (collapse(blocks[i].textContent).indexOf(quote) >= 0) return blocks[i];
    var probe = quote.slice(0, 40);
    for (i = blocks.length - 1; i >= 0; i--) if (collapse(blocks[i].textContent).indexOf(probe) >= 0) return blocks[i];
    return null;
  }
  // A review by an outside reviewer (sm#2865 G6) carries share_id and reviewer_name; one
  // without them is the owner's.
  function sharedName(r) { return r && r.share_id ? (r.reviewer_name || 'Shared reviewer') : ''; }
  function threadParts(t, by) {
    var parts = [el('span', { class: 'tag', text: by ? by + ' commented' : 'You commented' }), el('div', { class: 'b', text: t.comment })];
    t.replies.forEach(function (r) {
      // `html` is the server's sanitized Markdown rendering of the reply.
      var body = el('div', { class: 'md' });
      if (r.html) body.innerHTML = r.html; else body.textContent = r.body;
      parts.push(el('span', { class: 'tag r', text: 'Agent replied' }), body);
    });
    var last = t.replies[t.replies.length - 1];
    parts.push(el('div', { class: 'row' }, [el('a', { href: (last && last.url) || t.url, target: '_blank', rel: 'noopener', text: 'Open on GitHub' })]));
    return parts;
  }
  function renderThreads() {
    removeBubbles('thread');
    var text = collapse(document.body ? document.body.textContent : '');
    S.changedThreads = S.threads.filter(function (t) {
      var quote = collapse(t.quote);
      var block = quote && text.indexOf(quote) >= 0 ? blockForQuote(quote) : null;
      if (block) bubble(block, 'thread').root.appendChild(el('div', { class: 'card r' }, threadParts(t, sharedName(t))));
      return !block;
    });
    renderBanner();
  }
  function noteReplies(count) {
    if (S.repliesUnseen === count) return;
    S.repliesUnseen = count;
    if (framed) {
      try { window.parent.postMessage({ type: 'sm-doc-replies', count: count }, location.origin); } catch (_) { /* parent gone */ }
    }
  }
  S.history = [];
  function historyCount() {
    return S.history.reduce(function (n, r) { return n + r.comments.length + (r.body ? 1 : 0); }, 0);
  }
  var VERDICTS = { approve: 'Approved', changes_requested: 'Requested changes', comment: 'Commented' };
  var SHARED_VERDICTS = { approve: 'Looks good', changes_requested: 'Needs changes', comment: 'Comments only' };
  // Newest review first; each comment with the agent's replies and, while its
  // passage is still in this revision, Show.
  function showHistory() {
    closeComposer();
    clear(sheet);
    var anyShared = S.history.some(function (r) { return !!sharedName(r); });
    sheet.appendChild(el('div', { class: 'row' }, [el('h3', { text: anyShared ? 'Comments' : 'Your comments' }), el('span', { class: 'sp' }), el('button', { text: 'Close', onclick: closeSheet })]));
    if (!S.history.length) sheet.appendChild(el('div', { class: 'muted', text: 'No posted reviews of this doc yet.' }));
    var text = collapse(document.body ? document.body.textContent : '');
    S.history.slice().reverse().forEach(function (r) {
      var by = sharedName(r);
      var title = (by ? by + ' (shared) · ' : '') + 'Review of ' + revisionName(r.commit_sha) + ' · ' + (r.posted_at || '').slice(0, 16).replace('T', ' ') + ' · ' +
        ((by ? SHARED_VERDICTS : VERDICTS)[r.verdict] || r.verdict);
      sheet.appendChild(el('div', { class: 'row' }, [el('strong', { text: title }), el('span', { class: 'sp' }),
        r.url ? el('a', { href: r.url, target: '_blank', rel: 'noopener', text: 'GitHub' }) : null]));
      if (r.body) sheet.appendChild(el('div', { class: 'item' }, [el('span', { class: 'tag', text: 'Overall' }), el('div', { class: 'b', text: r.body })]));
      r.comments.forEach(function (t) {
        var quote = collapse(t.quote);
        var block = quote && text.indexOf(quote) >= 0 ? blockForQuote(quote) : null;
        var parts = threadParts(t, by);
        if (block) parts[parts.length - 1].insertBefore(el('button', { text: 'Show', onclick: function () { closeSheet(); block.scrollIntoView({ block: 'center' }); } }), parts[parts.length - 1].firstChild);
        sheet.appendChild(el('div', { class: 'item' }, [t.quote ? el('div', { class: 'q', text: t.quote }) : null].concat(parts)));
      });
    });
    sheet.hidden = false;
    placeSheet();
    store(repliesSeenKey(), '1');
    renderBanner();
  }
  function loadThreads() {
    if (MSG || SHARE) return;
    api('GET', '/review-replies').then(function (res) {
      S.threads = (res && res.threads) || [];
      S.threadsReview = (res && res.review) || null;
      S.history = (res && res.history) || [];
      renderThreads();
      renderBar();
    }).catch(function () { /* offline or GitHub down: show none */ });
  }

  // ---- selecting what to comment on -------------------------------------
  var anchor = null; // {line, quote, rect()}
  var selected = null;
  function unselect() { if (selected) selected.removeAttribute('data-sm-selected'); selected = null; }
  function hideChip() { chip.hidden = true; anchor = null; unselect(); }
  function lineOf(node) {
    var e = node && (node.nodeType === 1 ? node : node.parentElement);
    var b = e && e.closest && e.closest(BLOCK);
    return b ? parseInt(b.getAttribute('data-sm-line'), 10) : null;
  }
  function placeChip() {
    if (!anchor) return;
    var r = anchor.rect();
    if (coarse) { chip.style.left = '50%'; chip.style.transform = 'translateX(-50%)'; chip.style.top = ''; chip.style.bottom = (bottomInset() + 16) + 'px'; }
    else {
      // Page coordinates to `ui` coordinates (visible area, unzoomed).
      var scale = vv ? vv.scale || 1 : 1;
      var ox = vv ? vv.offsetLeft : 0, oy = vv ? vv.offsetTop : 0;
      var width = vv ? vv.width * scale : window.innerWidth, height = vv ? vv.height * scale : window.innerHeight;
      chip.style.transform = ''; chip.style.bottom = '';
      chip.style.top = Math.max(8, Math.min(height - 44, (r.bottom - oy) * scale + 6)) + 'px';
      chip.style.left = Math.max(8, Math.min(width - 120, (r.right - ox) * scale - 60)) + 'px';
    }
    chip.hidden = false;
  }
  function offer(a, label) {
    if (!S.canComment) return;
    anchor = a;
    chip.textContent = label;
    chip.onclick = function (e) {
      e.stopPropagation();
      var a2 = anchor;
      var keep = selected;
      chip.hidden = true; anchor = null; selected = null;
      compose(a2, null, keep);
    };
    placeChip();
  }
  function fromSelection() {
    var sel = window.getSelection && window.getSelection();
    if (!sel || sel.isCollapsed || !sel.rangeCount) return false;
    var range = sel.getRangeAt(0);
    var text = sel.toString().trim();
    if (!text || host.contains(range.commonAncestorContainer) || inBubble(range.commonAncestorContainer)) return false;
    unselect();
    var start = range.startContainer.nodeType === 1 ? range.startContainer : range.startContainer.parentElement;
    offer({ line: lineOf(range.startContainer), quote: text, block: start && start.closest ? start.closest(BLOCK) : null,
      rect: function () { return range.getBoundingClientRect(); } }, 'Comment');
    return true;
  }
  document.addEventListener('mouseup', function (e) {
    if (e.target === host || inBubble(e.target)) return;
    setTimeout(function () { if (!fromSelection() && !coarse) hideChip(); }, 0);
  });
  var selTimer = null;
  document.addEventListener('selectionchange', function () {
    if (!coarse) return;
    clearTimeout(selTimer);
    selTimer = setTimeout(fromSelection, 350);
  });
  document.addEventListener('click', function (e) {
    if (!coarse || e.target === host || inBubble(e.target)) return;
    var sel = window.getSelection && window.getSelection();
    if (sel && !sel.isCollapsed) return;
    var t = e.target;
    if (!t.closest || t.closest(INTERACTIVE)) return;
    var block = t.closest(BLOCK);
    if (!block || block === selected || (composer && composer.block === block)) { hideChip(); return; }
    unselect();
    selected = block;
    block.setAttribute('data-sm-selected', '');
    offer({
      line: parseInt(block.getAttribute('data-sm-line'), 10),
      quote: collapse(block.textContent).slice(0, 300),
      block: block,
      rect: function () { return block.getBoundingClientRect(); }
    }, 'Comment on this');
  });
  window.addEventListener('scroll', function () { if (!coarse && anchor) placeChip(); }, { passive: true });

  // ---- composer ----------------------------------------------------------
  function closeSheet() { sheet.hidden = true; clear(sheet); }
  function closeComposer() {
    if (!composer) return;
    composer.host.remove();
    if (composer.highlight) composer.highlight.removeAttribute('data-sm-selected');
    composer = null;
    markers();
  }
  function saveDraft(a, draft, body) {
    return draft
      ? api(SHARE ? 'PUT' : 'PATCH', '/drafts/' + draft.id, { body: body }).then(function (d) { S.drafts = S.drafts.map(function (x) { return x.id === d.id ? d : x; }); })
      : api('POST', '/drafts', MSG ? { line: a.line, quote: a.quote, body: body } : { sha: CONFIG.sha, line: a.line, quote: a.quote, body: body })
        .then(function (d) { S.drafts.push(d); if (MSG) renderReply(); });
  }
  // New comment (a = {line, quote, block}) or edit (draft). Inline under the
  // block when there is one; a comment with no line uses the sheet.
  function compose(a, draft, highlight) {
    closeComposer();
    closeSheet();
    var block = (a && a.block) || (draft && blockForDraft(draft));
    if (!block) return composeSheet(a, draft);
    var quote = draft ? draft.quote : a.quote;
    composer = { draftId: draft ? draft.id : null, block: block, highlight: highlight || null };
    markers();
    var b = bubble(block, 'composer');
    composer.host = b.host;
    var box = el('textarea', { placeholder: draft ? '' : 'Leave a comment' });
    if (draft) box.value = draft.body;
    var msg = el('div', { class: 'err' });
    var save = el('button', { class: 'p', text: draft ? 'Update comment' : 'Add draft', onclick: function () {
      var body = box.value.trim();
      if (!body) { msg.textContent = 'Write a comment first.'; return; }
      save.disabled = true;
      saveDraft(a, draft, body).then(function () { closeComposer(); renderBar(); })
        .catch(function (err) { save.disabled = false; msg.textContent = err.message; });
    } });
    b.root.appendChild(el('div', { class: 'card' }, [
      quote ? el('div', { class: 'q', text: quote.length > 160 ? quote.slice(0, 160) + '…' : quote }) : null,
      box,
      msg,
      el('div', { class: 'row' }, [el('button', { text: 'Cancel', onclick: closeComposer }), save])
    ]));
    box.focus({ preventScroll: true });
    ensureVisible(b.host);
    // Again once the keyboard has finished opening.
    setTimeout(keepComposerVisible, 350);
  }
  function composeSheet(a, draft) {
    clear(sheet);
    var box = el('textarea', { placeholder: 'Comment' });
    if (draft) box.value = draft.body;
    var msg = el('div', { class: 'err' });
    var save = el('button', { class: 'p', text: draft ? 'Save' : 'Add draft', onclick: function () {
      var body = box.value.trim();
      if (!body) { msg.textContent = 'Write a comment first.'; return; }
      save.disabled = true;
      saveDraft(a, draft, body).then(function () { closeSheet(); markers(); renderBar(); })
        .catch(function (err) { save.disabled = false; msg.textContent = err.message; });
    } });
    var quote = draft ? draft.quote : a.quote;
    // Buttons first: on a phone the keyboard takes the bottom of the screen.
    [
      el('h3', { text: draft ? 'Edit comment' : 'New comment' }),
      el('div', { class: 'row' }, [
        draft ? el('button', { class: 'd', text: 'Delete', onclick: function () {
          api('DELETE', '/drafts/' + draft.id).then(function () {
            S.drafts = S.drafts.filter(function (x) { return x.id !== draft.id; });
            closeSheet(); markers(); renderBar(); if (MSG) renderReply();
          }).catch(function (err) { msg.textContent = err.message; });
        } }) : null,
        el('button', { text: 'Cancel', onclick: closeSheet }),
        save
      ]),
      msg,
      quote ? el('div', { class: 'q', text: quote }) : null,
      el('div', { class: 'muted', text: MSG ? 'Not tied to a line.' : 'Not tied to a line: posts as a comment on the file.' }),
      box
    ].forEach(function (c) { if (c) sheet.appendChild(c); });
    sheet.hidden = false;
    placeSheet();
    box.focus();
  }
  function alertBar(text) {
    banner.hidden = false;
    banner.appendChild(el('div', { class: 'err', text: text }));
  }

  // ---- review panel ------------------------------------------------------
  // The server posts every stored draft for this revision, so the panel
  // always shows the stored list: it reloads drafts when it opens and
  // checks them again right before submitting.
  function draftKey(list) {
    return list.map(function (d) { return d.id + '\u0000' + d.body; }).sort().join('\u0001');
  }
  function refreshDrafts() {
    return api('GET', '/drafts').then(function (res) {
      S.drafts = (res && res.drafts) || [];
      markers(); renderBar(); renderBanner();
      // Settled before the caller compares drafts: a submit must see moves.
      return carryDrafts();
    });
  }
  // ---- carrying drafts to a newer revision (sm#2652) ---------------------
  // A draft on an older revision whose quoted passage is still in this one,
  // word for word, moves here; the rest stay, and the banner offers them.
  var carryTried = {};
  var carrying = null;
  // The draft's line in this revision: null for a comment on the file,
  // undefined when its passage changed.
  function carriedLine(d) {
    var quote = collapse(d.quote);
    if (d.line == null) return quote && collapse(document.body.textContent).indexOf(quote) < 0 ? undefined : null;
    if (!quote || collapse(document.body.textContent).indexOf(quote) < 0) return undefined;
    var block = blockForQuote(quote);
    return block ? parseInt(block.getAttribute('data-sm-line'), 10) : undefined;
  }
  function carryDrafts() {
    var here = revisionIndex(CONFIG.sha);
    if (carrying) return carrying;
    if (MSG || SHARE || here < 0) return Promise.resolve();
    var moves = [];
    S.drafts.forEach(function (d) {
      if (carryTried[d.id] || revisionIndex(d.commit_sha) <= here) return;
      var line = carriedLine(d);
      if (line !== undefined) moves.push({ draft: d, line: line });
    });
    if (!moves.length) return Promise.resolve();
    var from = {};
    var count = 0;
    carrying = Promise.all(moves.map(function (m) {
      carryTried[m.draft.id] = 1;
      return api('PATCH', '/drafts/' + m.draft.id, { sha: CONFIG.sha, line: m.line }).then(function (d) {
        from[revisionName(m.draft.commit_sha)] = 1;
        count++;
        S.drafts = S.drafts.map(function (x) { return x.id === d.id ? d : x; });
      }, function () { /* frozen by an unfinished submission, or full: it stays */ });
    })).then(function () {
      carrying = null;
      if (count) S.carried = { count: (S.carried ? S.carried.count : 0) + count, from: Object.keys(from).join(', ') };
      markers(); renderBar(); renderBanner();
    });
    return carrying;
  }
  function openReview() {
    hideChip();
    Promise.all([refreshDrafts(), (!MSG && S.prState !== 'open') ? api('GET','/reopen-target').then(function(t){S.reopenTarget=t;}) : Promise.resolve()]).then(function () { renderReview(''); }, function (err) {
      renderReview('Could not reload drafts: ' + err.message);
    });
  }
  function renderReview(notice) {
    clear(sheet);
    var drafts = currentDrafts();
    var shownKey = draftKey(drafts);
    sheet.appendChild(el('h3', { text: 'Review ' + sha7(CONFIG.sha) + ' (' + drafts.length + ' comment' + (drafts.length === 1 ? '' : 's') + ')' }));
    drafts.forEach(function (d) {
      sheet.appendChild(el('div', { class: 'item' }, [
        d.quote ? el('div', { class: 'q', text: d.quote.length > 160 ? d.quote.slice(0, 160) + '…' : d.quote }) : null,
        el('div', { text: d.body }),
        el('div', { class: 'row' }, [
          d.line != null ? el('button', { text: 'Show', onclick: function () { var b = blockForDraft(d); if (b) { closeSheet(); b.scrollIntoView({ block: 'center' }); } } }) : null,
          el('button', { text: 'Edit', onclick: function () { closeSheet(); compose(null, d); } })
        ])
      ]));
    });
    var msg = el('div', { class: notice ? 'err' : '', text: notice });
    if (!S.canComment) {
      sheet.appendChild(el('div', { class: 'ro', text: S.reopenTarget && S.reopenTarget.reason || stateText()[0] + '. These drafts cannot be submitted.' }));
      sheet.appendChild(el('div', { class: 'row' }, [el('button', { text: 'Close', onclick: closeSheet })]));
      sheet.hidden = false;
      return;
    }
    // A retry reuses the earlier attempt's id, and the server keeps that
    // attempt's verdict and text, so the panel shows them and locks them.
    var attempt = S.attempt;
    var verdicts = [['approve', 'Approve'], ['changes_requested', 'Request changes'], ['comment', 'Comment']];
    var radios = verdicts.map(function (v) {
      var r = el('input', { type: 'radio', name: 'sm-verdict', value: v[0] });
      r.checked = v[0] === (attempt ? attempt.verdict : 'comment');
      r.disabled = !!attempt;
      return el('label', {}, [r, v[1]]);
    });
    var holdCheck = el('input', {type:'checkbox'});
    // A standing hold shows ticked; unticking it releases the hold with
    // the review (sm#2685).
    // Only the hold shown here can be released: one placed after the form
    // opened is left alone.
    var shownHold = !!S.mergeHold;
    holdCheck.checked = shownHold;
    var body = el('textarea', { placeholder: 'Overall comment (optional)' });
    if (attempt) { body.value = attempt.body; body.disabled = true; }
    var submit = el('button', { class: 'p', text: attempt ? 'Submit again' : S.reopenTarget && S.reopenTarget.kind === 'new_pr' ? 'Open PR from ' + S.reopenTarget.base + ' and submit' : S.reopenTarget && S.reopenTarget.kind === 'reopen' ? 'Reopen PR #' + S.reopenTarget.pr + ' and submit' : S.reopenTarget && S.reopenTarget.kind === 'attach' ? 'Submit to PR #' + S.reopenTarget.pr : 'Submit review', onclick: function () {
      var picked = root.querySelector ? root.querySelector('input[name=sm-verdict]:checked') : null;
      submit.disabled = true;
      msg.className = 'muted';
      msg.textContent = 'Submitting…';
      refreshDrafts().then(function () {
        if (draftKey(currentDrafts()) !== shownKey) {
          renderReview('The drafts changed on another device. Check them, then submit.');
          return;
        }
        if (!S.attempt) S.attempt = { id: newId(), verdict: picked ? picked.value : 'comment', body: body.value, hold: holdCheck.checked, release_hold: shownHold && !holdCheck.checked };
        return api('POST', '/review', { submission_id: S.attempt.id, sha: CONFIG.sha, verdict: S.attempt.verdict, body: S.attempt.body, hold: !!S.attempt.hold, release_hold: !!S.attempt.release_hold })
          .then(function (res) {
            S.attempt = null;
            S.drafts = S.drafts.filter(function (d) { return d.commit_sha !== CONFIG.sha; });
            markers();
            closeSheet();
            reviewSent(res);
          });
      }).catch(function (err) {
        // Another device's submission of this revision takes over: resume
        // that one (shown, locked) or, once it is done, start afresh.
        if (err.status === 409 && err.body && 'unfinished_review' in err.body) {
          S.attempt = err.body.unfinished_review;
          renderReview(err.message);
          return;
        }
        // Keep the attempt: the server reconciles a retry against GitHub,
        // so resubmitting can never post the review twice. A 4xx says what
        // must change first, so a bare retry is not offered.
        var refused = err.status >= 400 && err.status < 500;
        renderReview(err.message + (refused ? '' : ' Submitting again is safe.'));
      });
    } });
    if (S.reopenTarget && S.reopenTarget.kind === 'refused') {submit.disabled = true; msg.className = 'err'; msg.textContent = S.reopenTarget.reason;}
    // Actions above the overall comment, clear of the on-screen keyboard.
    [el('div', { class: 'row' }, radios),
      el('label', {}, [holdCheck, S.mergeHold ? 'Keep the merge hold by ' + S.mergeHold.placed_by + ' (untick to release it)' : 'Hold merge until I release it']),
      el('div', { class: 'row' }, [el('button', { text: 'Cancel', onclick: closeSheet }), submit]),
      msg,
      attempt ? el('div', { class: 'muted', text: 'Retrying your earlier submission with its verdict and text.' }) : null,
      body
    ].forEach(function (c) { if (c) sheet.appendChild(c); });
    sheet.hidden = false;
    placeSheet();
  }


  // ---- message reply (sm#1580) ------------------------------------------
  // Reply mode swaps the review panel for a box fixed to the bottom of the
  // visible area: overall text plus every passage comment go to the agent
  // as one message. One submission id is kept until the server confirms,
  // so a retry after a lost response delivers once.
  var replyPanel = el('div', { class: 'reply' });
  var repliesHost = null;
  var replyAttempt = null;
  var replyBox = null;
  var replyNotice = '';
  S.state = CONFIG.state;
  function renderReplies() {
    if (!MSG) return;
    if (!repliesHost) {
      repliesHost = document.createElement('section');
      repliesHost.id = 'sm-replies';
      (document.querySelector('article') || document.body).insertAdjacentElement('afterend', repliesHost);
    }
    clear(repliesHost);
    repliesHost.appendChild(el('h3', { text: 'Your replies' }));
    if (!S.replies.length) repliesHost.appendChild(el('p', { class: 'sm-meta', text: 'none yet' }));
    S.replies.forEach(function (r) {
      var item = el('div', { class: 'sm-reply' });
      item.style.cssText = 'border-left:3px solid color-mix(in srgb,currentColor 25%,transparent);padding-left:.75rem;margin:.75rem 0';
      item.appendChild(el('p', { class: 'sm-meta', text: (r.created_at || '').slice(0, 16).replace('T', ' ') + ' UTC' }));
      if (r.body) item.appendChild(el('p', { text: r.body }));
      (r.comments || []).forEach(function (c) {
        if (c.quote) item.appendChild(el('blockquote', { text: c.quote.length > 300 ? c.quote.slice(0, 300) + '…' : c.quote }));
        item.appendChild(el('p', { text: c.body }));
      });
      repliesHost.appendChild(item);
    });
  }
  function padForPanel() {
    document.body.style.paddingBottom = MODE === 'review' ? '' : (replyPanel.offsetHeight + 24) + 'px';
  }
  function switchToRead() {
    MODE = 'read';
    S.canComment = false;
    hideChip(); closeComposer(); closeSheet();
    renderBar(); renderReply();
  }
  function renderReply() {
    if (!MSG) return;
    var draft = replyBox ? replyBox.value : '';
    clear(replyPanel);
    if (MODE === 'read') {
      replyPanel.appendChild(el('div', { class: 'ro', text: 'No agent is left to reply to' }));
      padForPanel();
      return;
    }
    var n = currentDrafts().length;
    replyBox = el('textarea', { rows: '1', placeholder: 'Reply to ' + (CONFIG.replyTo || 'the agent') + '…' });
    replyBox.value = draft;
    var grow = function () {
      replyBox.style.height = 'auto';
      var line = parseFloat(getComputedStyle(replyBox).lineHeight) || 20;
      replyBox.style.height = Math.min(replyBox.scrollHeight, line * 6 + 16) + 'px';
      padForPanel();
    };
    replyBox.addEventListener('input', grow);
    var msg = el('div', { class: replyNotice ? 'err' : 'muted', text: replyNotice });
    var send = el('button', { class: 'p', text: n ? 'Send (' + n + ' comment' + (n === 1 ? '' : 's') + ')' : 'Send', onclick: function () {
      var shown = draftKey(currentDrafts());
      send.disabled = true;
      msg.className = 'muted'; msg.textContent = 'Sending…';
      refreshDrafts().then(function () {
        if (draftKey(currentDrafts()) !== shown) {
          replyNotice = 'The comments changed on another device. Check them, then send.';
          renderReply();
          return;
        }
        if (!replyBox.value.trim() && !currentDrafts().length) {
          send.disabled = false; msg.className = 'err'; msg.textContent = 'Write a reply or add a comment first.';
          return;
        }
        if (!replyAttempt) replyAttempt = newId();
        return api('POST', '/reply', { submission_id: replyAttempt, body: replyBox.value }).then(function (res) {
          replyAttempt = null;
          replyNotice = '';
          S.drafts = [];
          S.replies.push(res);
          if (S.state !== 'handled') S.state = 'replied';
          replyBox.value = '';
          markers(); renderBar(); renderReplies(); renderReply();
          var ok = replyPanel.querySelector('.muted');
          if (ok) { ok.className = 'ok'; ok.textContent = 'Sent to ' + (res.delivered_to_session_name || CONFIG.replyTo || 'the agent'); }
        });
      }).catch(function (err) {
        if (err.status === 409 && /No agent is left/.test(err.message)) { switchToRead(); return; }
        send.disabled = false;
        msg.className = 'err';
        msg.textContent = err.message + (replyAttempt ? ' Sending again is safe.' : '');
      });
    } });
    var handled = S.state === 'needs_you' ? el('button', { text: 'Handled', onclick: function () {
      handled.disabled = true;
      api('POST', '/handled').then(function () { S.state = 'handled'; renderBar(); renderReply(); },
        function (err) { handled.disabled = false; msg.className = 'err'; msg.textContent = err.message; });
    } }) : null;
    [replyBox, msg, el('div', { class: 'row' }, [handled, send])].forEach(function (c) { if (c) replyPanel.appendChild(c); });
    requestAnimationFrame(grow);
  }

  document.addEventListener('keydown', function (e) { if (e.key === 'Escape') { closeSheet(); closeComposer(); hideChip(); } });
  // First in `ui`, so the chip, composer sheet and banners sit above it.
  if (MSG) { ui.insertBefore(replyPanel, ui.firstChild); renderReplies(); renderReply(); }
  renderBar();
  renderBanner();
  markers();
  carryDrafts();
  pollHead();
  loadThreads();
  setInterval(pollHead, 60000);
  document.addEventListener('visibilitychange', pollHead);
})
