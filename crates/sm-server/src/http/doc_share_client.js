// The reviewer page on the share host (sm#2865, appendix F). doc_client.js
// runs first in share mode and owns passage comments and their drafts; this
// adds the page's own parts: the header, the footer that sends a review,
// the reviewer's unsent comments on an earlier revision, and what they sent.
(function () {
  'use strict';
  var S = window.__smDoc;
  if (!S || S.config.mode !== 'share' || S.share) return;
  var C = S.config;
  var R = S.share = { sent: (C.sent || []).slice(), verdict: null, attempt: null, sending: false, notice: null };
  var coarse = !!(window.matchMedia && window.matchMedia('(pointer: coarse)').matches);
  var VERDICTS = [['approve', 'Looks good'], ['changes_requested', 'Needs changes'], ['comment', 'Comments only']];
  var LABELS = { approve: 'Looks good', changes_requested: 'Needs changes', comment: 'Comments only' };
  var CSS = [
    ':host{all:initial;display:block}',
    '[hidden]{display:none!important}',
    '*{box-sizing:border-box;font:' + (coarse ? '16px' : '14px') + '/1.45 -apple-system,BlinkMacSystemFont,"Segoe UI",sans-serif;color:#1f2328}',
    '.card{border:1px solid #d0d7de;border-radius:10px;background:#fff;padding:12px 14px;display:flex;flex-direction:column;gap:8px}',
    '.t{font-weight:650;font-size:' + (coarse ? '18px' : '16px') + '}',
    '.m{color:#59636e}.ok{color:#1a7f37}.err{color:#cf222e}',
    '.note{border-left:4px solid #2563eb;background:#eff6ff;border-radius:6px;padding:8px 10px;white-space:pre-wrap;word-break:break-word}',
    '.ban{background:#fff8c5;border-radius:6px;padding:8px 10px}',
    '.pre{background:#ede9fe;border-radius:6px;padding:8px 10px;font-weight:600}',
    'h3{margin:4px 0 0;font-weight:650;font-size:15px}',
    '.item{border:1px solid #e5e7eb;border-radius:8px;padding:8px 10px;display:flex;flex-direction:column;gap:4px;background:#fff}',
    '.q{border-left:3px solid #d0d7de;padding-left:8px;color:#59636e;max-height:4.5em;overflow:hidden;white-space:pre-wrap}',
    '.b{white-space:pre-wrap;word-break:break-word}',
    '.row{display:flex;gap:8px;flex-wrap:wrap;align-items:center}.sp{flex:1}',
    'button{cursor:pointer;border:1px solid #d0d7de;border-radius:8px;padding:' + (coarse ? '10px 14px' : '6px 12px') + ';background:#f6f8fa}',
    'button[aria-pressed=true]{background:#1f2328;border-color:#1f2328;color:#fff}',
    'button.p{background:#1f883d;border-color:#1f883d;color:#fff;font-weight:600}button.d{color:#cf222e}button:disabled{opacity:.45;cursor:default}',
    '.foot{position:fixed;left:0;right:0;bottom:0;background:#fff;border-top:1px solid #d0d7de;box-shadow:0 -2px 12px rgba(0,0,0,.18);padding:8px 12px;display:flex;flex-direction:column;gap:6px}',
    'textarea{width:100%;min-height:0;resize:none;padding:8px;border:1px solid #d0d7de;border-radius:8px;background:#fff}'
  ].join('\n');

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
  function store(key, value) {
    try { if (value === undefined) return localStorage.getItem(key); if (value === null) localStorage.removeItem(key); else localStorage.setItem(key, value); } catch (e) { return null; }
  }
  function day(iso) {
    var d = new Date(iso);
    return isNaN(d) ? '' : d.toLocaleDateString(undefined, { day: 'numeric', month: 'short', year: 'numeric' });
  }
  function plural(n, word) { return n + ' ' + word + (n === 1 ? '' : 's'); }
  // A part of the page with its own styles. Named like doc_client.js's
  // bubbles, so selecting text in it never offers a passage comment.
  function part(kind) {
    var h = document.createElement('sm-doc-bubble');
    h.setAttribute('data-kind', kind);
    h.style.cssText = 'all:initial;display:block;margin:12px 0';
    var r = h.attachShadow ? h.attachShadow({ mode: 'open' }) : h;
    r.appendChild(el('style', { text: CSS }));
    var box = el('div');
    r.appendChild(box);
    return { host: h, box: box };
  }
  function currentDrafts() { return S.drafts.filter(function (d) { return d.commit_sha === C.sha; }); }
  function earlierDrafts() { return S.drafts.filter(function (d) { return d.commit_sha !== C.sha; }); }

  // ---- header ----------------------------------------------------------
  var header = part('share-header');
  document.body.insertBefore(header.host, document.body.firstChild);
  var seenKey = 'sm-share-seen:' + C.shareId;
  var seen = C.preview ? C.shared_at : store(seenKey);
  // After a re-share, the first visit says so once.
  var updated = seen ? seen !== C.shared_at : C.rounds > 1;
  if (!C.preview) store(seenKey, C.shared_at);
  (function renderHeader() {
    var card = el('div', { class: 'card' }, [
      C.preview ? el('div', { class: 'pre', text: 'Preview — this is what ' + C.reviewer_name + ' sees' }) : null,
      updated ? el('div', { class: 'ban', text: 'Updated ' + day(C.shared_at) + ' — ' + C.owner_name + ' shared a new revision.' }) : null,
      el('div', { class: 't', text: C.title }),
      el('div', { class: 'm', text: 'Shared by ' + C.owner_name + ' for your review · ' + day(C.shared_at) }),
      C.note ? el('div', { class: 'note', text: C.note }) : null,
      C.canComment ? el('div', { class: 'm', text: coarse ? 'Tap a paragraph, or select a passage, to comment on it.' : 'Select a passage to comment on it.' }) : null
    ]);
    header.box.appendChild(card);
  })();

  // ---- unsent earlier comments and what was sent ------------------------
  var lists = part('share-sent');
  document.body.appendChild(lists.host);
  var deleteArmed = null;
  function renderLists() {
    clear(lists.box);
    var earlier = earlierDrafts();
    if (earlier.length && !C.preview) {
      lists.box.appendChild(el('h3', { text: 'Unsent comments on the earlier revision' }));
      lists.box.appendChild(el('div', { class: 'm', text: 'These were written on a revision you are no longer shown. They will not be sent.' }));
      earlier.forEach(function (d) {
        lists.box.appendChild(el('div', { class: 'item' }, [
          d.quote ? el('div', { class: 'q', text: d.quote }) : null,
          el('div', { class: 'b', text: d.body }),
          el('div', { class: 'row' }, [el('span', { class: 'sp' }), el('button', { class: 'd', text: deleteArmed === d.id ? 'Tap again to delete' : 'Delete', onclick: function (e) {
            if (deleteArmed !== d.id) { deleteArmed = d.id; renderLists(); return; }
            deleteArmed = null;
            e.currentTarget.disabled = true;
            S.api('DELETE', '/drafts/' + d.id).then(function () {
              S.drafts = S.drafts.filter(function (x) { return x.id !== d.id; });
              S.refresh();
            }, function (err) { R.notice = { kind: 'err', text: err.message }; renderLists(); updateFooter(); });
          } })])
        ]));
      });
    }
    if (R.sent.length) {
      lists.box.appendChild(el('h3', { text: 'What you sent' }));
      R.sent.forEach(function (s) {
        // A review sm could not post is the owner's to handle: it reads as sent.
        var sending = s.status === 'queued' || s.status === 'submitting';
        lists.box.appendChild(el('div', { class: 'item' }, [
          el('div', { class: 'row' }, [el('strong', { text: LABELS[s.verdict] || s.verdict }), el('span', { class: 'm', text: day(s.submitted_at) + ' · ' + (sending ? 'Sending…' : 'Sent') })]),
          s.body ? el('div', { class: 'b', text: s.body }) : null
        ].concat((s.comments || []).map(function (c) {
          return el('div', { class: 'item' }, [c.quote ? el('div', { class: 'q', text: c.quote }) : null, el('div', { class: 'b', text: c.body })]);
        }))));
      });
    }
    lists.host.hidden = !lists.box.firstChild;
  }

  // ---- footer: send a review --------------------------------------------
  var foot = null, overall = null, sendButton = null, message = null, verdictButtons = [];
  var overallKey = 'sm-share-overall:' + C.shareId + ':' + C.sha;
  function padBody() {
    document.body.style.paddingBottom = foot ? (foot.host.offsetHeight + 24) + 'px' : '';
  }
  function grow() {
    overall.style.height = 'auto';
    var line = parseFloat(getComputedStyle(overall).lineHeight) || 20;
    overall.style.height = Math.min(overall.scrollHeight, line * 5 + 18) + 'px';
    padBody();
  }
  function updateFooter() {
    if (!foot) return;
    var n = currentDrafts().length;
    verdictButtons.forEach(function (b) { b.setAttribute('aria-pressed', String(b.value === R.verdict)); b.disabled = R.sending; });
    sendButton.textContent = 'Send review' + (n ? ' (' + plural(n, 'comment') + ')' : '');
    sendButton.disabled = !R.verdict || R.sending;
    overall.disabled = R.sending;
    message.className = R.notice ? R.notice.kind : 'm';
    message.textContent = R.notice ? R.notice.text : (R.verdict ? '' : 'Pick a verdict to send your review.');
    padBody();
  }
  function reloadHead() {
    return S.api('GET', '/head').then(function (head) {
      R.sent = head.sent || [];
      S.drafts = head.drafts || [];
      S.refresh();
    });
  }
  function sendReview() {
    if (!R.verdict || R.sending) return;
    // One id per attempt, kept until the server answers, so a retry after a
    // lost answer is the same review.
    if (!R.attempt) R.attempt = { id: S.newId(), verdict: R.verdict, body: overall.value.trim() };
    R.sending = true;
    R.notice = { kind: 'm', text: 'Sending…' };
    updateFooter();
    S.api('POST', '/review', { submission_id: R.attempt.id, sha: C.sha, verdict: R.attempt.verdict, body: R.attempt.body }).then(function () {
      R.attempt = null;
      R.sending = false;
      R.verdict = null;
      overall.value = '';
      store(overallKey, null);
      S.drafts = earlierDrafts();
      R.notice = { kind: 'ok', text: 'Sent to ' + C.owner_name + '.' };
      grow();
      S.refresh();
      reloadHead().catch(function () { /* the list catches up on the next load */ });
    }, function (err) {
      R.sending = false;
      // Refused for a reason the reviewer must fix: start a fresh attempt next time.
      if (err.status >= 400 && err.status < 500 && err.status !== 409) R.attempt = null;
      R.notice = { kind: 'err', text: err.message };
      updateFooter();
    });
  }
  if (C.canComment) {
    var host = el('div');
    host.style.cssText = 'pointer-events:auto';
    var r = host.attachShadow ? host.attachShadow({ mode: 'open' }) : host;
    r.appendChild(el('style', { text: CSS }));
    overall = el('textarea', { rows: '1', maxlength: '20000', placeholder: 'Overall comment (optional)', 'aria-label': 'Overall comment' });
    overall.value = store(overallKey) || '';
    overall.addEventListener('input', function () { store(overallKey, overall.value || null); grow(); });
    verdictButtons = VERDICTS.map(function (v) {
      var b = el('button', { type: 'button', 'aria-pressed': 'false', text: v[1], onclick: function () {
        R.verdict = R.verdict === v[0] ? null : v[0];
        if (R.attempt && R.attempt.verdict !== R.verdict) R.attempt = null;
        R.notice = null;
        updateFooter();
      } });
      b.value = v[0];
      return b;
    });
    sendButton = el('button', { class: 'p', type: 'button', onclick: sendReview });
    message = el('div', { class: 'm', 'aria-live': 'polite' });
    var box = el('div', { class: 'foot' }, [overall, el('div', { class: 'row' }, verdictButtons.concat([el('span', { class: 'sp' }), sendButton])), message]);
    r.appendChild(box);
    // First child, so the composer, chip and banners paint over the footer.
    S.ui.insertBefore(host, S.ui.firstChild);
    // The fixed box, not its host, has the height.
    foot = { host: box };
    S.bottomInset = function () { return box.offsetHeight; };
    window.addEventListener('resize', padBody);
    requestAnimationFrame(grow);
  }

  S.onChange = function () { renderLists(); updateFooter(); };
  S.onChange();
})();
