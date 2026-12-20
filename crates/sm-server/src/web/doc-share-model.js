// The owner Share panel's logic (sm#2865 appendix H), kept free of the UI so tests import it.

/** A reviewer's verdict as the owner and the reviewer read it (G1): never "Approved". */
export const SHARE_VERDICTS = { approve: 'Looks good', changes_requested: 'Needs changes', comment: 'Comments only' };
export const verdictLabel = (verdict) => SHARE_VERDICTS[verdict] || verdict || '';

/** "20 Dec": the panel's dates. */
export function shortDate(value) {
  const date = new Date(value);
  return Number.isNaN(date.getTime()) ? '' : date.toLocaleDateString([], { month: 'short', day: 'numeric' });
}

/** Position of a revision in the reader's list, newest first; -1 when it is not there. */
const indexOf = (revisions, sha) => (revisions || []).findIndex((r) => r.sha === sha);

/** The publish date of the revision a reviewer sees, else when it was shared with them. */
export function seesDate(share, revisions) {
  const revision = (revisions || []).find((r) => r.sha === share.commit_sha);
  return shortDate(revision?.publishedAt || share.shared_at);
}

/** The doc has a publish newer than the one this reviewer sees. */
export function newerAvailable(share, revisions) {
  const at = indexOf(revisions, share.commit_sha);
  return !!revisions?.length && at !== 0;
}

/**
 * Reviewers "Share again" offers (H2): those who see an older revision than the one on screen, and
 * expired shares, which a re-share renews. A share on a newer revision than the screen is left alone.
 */
export function shareAgainCandidates(shares, revisions, sha) {
  const here = indexOf(revisions, sha);
  return (shares || []).filter((share) => {
    if (!share.active) return true;
    if (share.commit_sha === sha) return false;
    const there = indexOf(revisions, share.commit_sha);
    return here < 0 || there < 0 || there > here;
  });
}

export const activeShareCount = (shares) => (shares || []).filter((share) => share.active).length;

const EMAIL = /^[^\s@]+@[^\s@]+\.[^\s@]+$/;

/**
 * The rows of "Add people" as D2 recipients, or the first problem to show. Blank rows are skipped;
 * the server checks again.
 */
export function recipientsFrom(rows) {
  const recipients = [];
  const seen = new Set();
  for (const row of rows || []) {
    const name = (row.name || '').trim();
    const email = (row.email || '').trim();
    if (!name && !email) continue;
    if (!name) return { error: `Add a name for ${email}.` };
    if (name.length > 80) return { error: `${name.slice(0, 20)}… is longer than 80 characters.` };
    if (!EMAIL.test(email)) return { error: email ? `${email} is not an email address.` : `Add an email for ${name}.` };
    if (seen.has(email.toLowerCase())) return { error: `${email} is listed twice.` };
    seen.add(email.toLowerCase());
    recipients.push({ name, email });
  }
  if (!recipients.length) return { error: 'Add a name and email.' };
  if (recipients.length > 20) return { error: 'Share with at most 20 people at a time.' };
  return { recipients };
}

/** D2's body: an empty note is left out, which clears the reviewer's note. */
export function shareBody(sha, note, recipients) {
  const body = { commit_sha: sha, recipients: recipients.map(({ name, email }) => ({ name, email })) };
  const text = (note || '').trim();
  if (text) body.note = text;
  return body;
}

/** The shares a D2 answer holds for the people just shared with, in the order they were sent. */
export function sharedNow(shares, recipients) {
  return recipients
    .map(({ email }) => (shares || []).find((share) => share.email === email.trim().toLowerCase()))
    .filter(Boolean);
}

export const MAIL_LINE = "When you open it, Cloudflare will email you a one-time code to confirm it's you. The link only works for this email address.";

/** The invitation the owner sends from their own mail (H2 Email). */
export function mailtoHref({ email, title, note, link }) {
  const body = [(note || '').trim(), link, MAIL_LINE].filter(Boolean).join('\n\n');
  return `mailto:${encodeURIComponent(email).replace(/%40/g, '@')}?subject=${encodeURIComponent(`Review request: ${title || 'a document'}`)}&body=${encodeURIComponent(body)}`;
}

/** The last review line of a reviewer row: "Reviewed 20 Dec · Needs changes". */
export function lastReviewText(review) {
  if (!review) return 'No review yet';
  const date = shortDate(review.submitted_at);
  if (review.status === 'failed') return `Review of ${date} was not posted${review.error ? `: ${review.error}` : ''}`;
  if (review.status === 'queued' || review.status === 'submitting') return `Sending review · ${verdictLabel(review.verdict)}`;
  return `Reviewed ${date} · ${verdictLabel(review.verdict)}`;
}

/** A failed review the owner can send again (G4): its retry route, or null. */
export function retryPath(docId, share) {
  const review = share?.last_review;
  if (review?.status !== 'failed' || !review.submission_id) return null;
  return `/docs/${encodeURIComponent(docId)}/shares/${encodeURIComponent(share.id)}/reviews/${encodeURIComponent(review.submission_id)}/retry`;
}
