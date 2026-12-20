package li.rajeshgo.sm.ui.watch

import java.net.URLEncoder
import java.time.Instant
import java.time.ZoneId
import java.time.format.DateTimeFormatter
import java.util.Locale
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.contentOrNull
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.put
import kotlinx.serialization.json.putJsonArray
import kotlinx.serialization.json.addJsonObject
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody.Companion.toRequestBody

/*
 * The owner Share panel's data and calls (sm#2865 appendix D and H). The calls go out with the
 * device bearer token, as the app's own requests do: the share routes accept only the owner's
 * browser or enrolled phone and refuse the doc page token, so they cannot go through the page's
 * DocApiBridge.
 */

@Serializable
data class DocShareLastReview(
    @SerialName("submission_id") val submissionId: String? = null,
    @SerialName("submitted_at") val submittedAt: String = "",
    val verdict: String = "",
    val status: String = "",
    val error: String? = null,
)

@Serializable
data class DocShare(
    val id: String,
    val name: String = "",
    val email: String = "",
    @SerialName("commit_sha") val commitSha: String = "",
    @SerialName("shared_at") val sharedAt: String = "",
    @SerialName("expires_at") val expiresAt: String = "",
    val active: Boolean = false,
    val link: String = "",
    @SerialName("last_review") val lastReview: DocShareLastReview? = null,
)

@Serializable
data class DocShareListing(val enabled: Boolean = false, val shares: List<DocShare> = emptyList())

/** What the reader page tells the panel: the doc, the revision on screen, and its publishes newest first. */
data class DocSharePage(val docId: String, val title: String, val sha: String, val revisions: List<DocRevision>)

data class DocRevision(val sha: String, val publishedAt: String)

data class ShareRecipient(val name: String, val email: String)

data class DocShareCall(val method: String, val url: String, val body: String?)

sealed interface DocShareResult {
    /** Sharing is not set up (404) or this device may not manage shares (403): no Share button. */
    data object Hidden : DocShareResult
    data class Ok(val listing: DocShareListing) : DocShareResult
    data class Failed(val message: String) : DocShareResult
}

private val shareJson = Json { ignoreUnknownKeys = true; coerceInputValues = true }

/** D1–D3 and the failed-review retry, over a transport that returns status and body. */
class DocShareApi(serverUrl: String, private val send: suspend (DocShareCall) -> Pair<Int, String>) {
    private val base = serverUrl.trim().trimEnd('/')

    private fun sharesUrl(docId: String) = "$base/docs/${segment(docId)}/shares"

    suspend fun list(docId: String): DocShareResult = listing(send(DocShareCall("GET", sharesUrl(docId), null)), hideOnRefusal = true)

    suspend fun share(docId: String, sha: String, note: String, recipients: List<ShareRecipient>): DocShareResult =
        listing(send(DocShareCall("POST", sharesUrl(docId), shareRequestBody(sha, note, recipients).toString())))

    suspend fun revoke(docId: String, shareId: String): DocShareResult =
        listing(send(DocShareCall("POST", "${sharesUrl(docId)}/${segment(shareId)}/revoke", "{}")))

    /** Re-queues a failed reviewer review (answers 202), then reads D1 again. */
    suspend fun retry(docId: String, shareId: String, submissionId: String): DocShareResult {
        val (status, text) = send(DocShareCall("POST", "${sharesUrl(docId)}/${segment(shareId)}/reviews/${segment(submissionId)}/retry", "{}"))
        if (status !in 200..299) return DocShareResult.Failed(errorDetail(status, text))
        return list(docId)
    }

    private fun listing(answer: Pair<Int, String>, hideOnRefusal: Boolean = false): DocShareResult {
        val (status, text) = answer
        if (hideOnRefusal && (status == 404 || status == 403)) return DocShareResult.Hidden
        if (status !in 200..299) return DocShareResult.Failed(errorDetail(status, text))
        val listing = runCatching { shareJson.decodeFromString(DocShareListing.serializer(), text) }.getOrNull()
            ?: return DocShareResult.Failed("sm sent an answer the app could not read")
        return if (listing.enabled) DocShareResult.Ok(listing) else DocShareResult.Hidden
    }

    private fun segment(value: String) = URLEncoder.encode(value, "UTF-8").replace("+", "%20")
}

/** The server's `detail`, else a plain line for the status. */
fun errorDetail(status: Int, text: String): String {
    val detail = runCatching {
        (shareJson.parseToJsonElement(text) as JsonObject)["detail"]?.jsonPrimitive?.contentOrNull
    }.getOrNull()
    return detail?.takeIf { it.isNotBlank() } ?: if (status == 0) "Couldn't reach sm" else "sm answered $status"
}

/** D2's body; a blank note is left out, which clears the reviewer's note. */
fun shareRequestBody(sha: String, note: String, recipients: List<ShareRecipient>): JsonObject = buildJsonObject {
    put("commit_sha", sha)
    note.trim().takeIf { it.isNotEmpty() }?.let { put("note", it) }
    putJsonArray("recipients") {
        recipients.forEach { recipient ->
            addJsonObject {
                put("name", recipient.name)
                put("email", recipient.email)
            }
        }
    }
}

/** The HTTP transport: the app's client (device certificate) plus the device bearer token. */
fun docShareTransport(client: suspend () -> OkHttpClient, accessToken: String): suspend (DocShareCall) -> Pair<Int, String> = { call ->
    withContext(Dispatchers.IO) {
        runCatching {
            val builder = Request.Builder().url(call.url)
                .header("Accept", "application/json")
                .header("Authorization", "Bearer ${accessToken.trim()}")
            val body = call.body?.toRequestBody("application/json".toMediaType())
            client().newCall(builder.method(call.method, body).build()).execute().use { response ->
                response.code to (response.body?.string() ?: "")
            }
        }.getOrElse { 0 to "" }
    }
}

private fun revisionIndex(revisions: List<DocRevision>, sha: String) = revisions.indexOfFirst { it.sha == sha }

/** Reviewers "Share again" offers: those on an older revision than the screen, and expired shares. */
fun shareAgainCandidates(shares: List<DocShare>, revisions: List<DocRevision>, sha: String): List<DocShare> {
    val here = revisionIndex(revisions, sha)
    return shares.filter { share ->
        when {
            !share.active -> true
            share.commitSha == sha -> false
            else -> {
                val there = revisionIndex(revisions, share.commitSha)
                here < 0 || there < 0 || there > here
            }
        }
    }
}

fun newerRevisionAvailable(share: DocShare, revisions: List<DocRevision>): Boolean =
    revisions.isNotEmpty() && revisionIndex(revisions, share.commitSha) != 0

private val EMAIL = Regex("^[^\\s@]+@[^\\s@]+\\.[^\\s@]+$")

/** The Add people rows as recipients, or the first problem to show. Blank rows are skipped. */
fun recipientsFrom(rows: List<ShareRecipient>): Result<List<ShareRecipient>> {
    val seen = mutableSetOf<String>()
    val recipients = mutableListOf<ShareRecipient>()
    for (row in rows) {
        val name = row.name.trim()
        val email = row.email.trim()
        if (name.isEmpty() && email.isEmpty()) continue
        val problem = when {
            name.isEmpty() -> "Add a name for $email."
            name.length > 80 -> "${name.take(20)}… is longer than 80 characters."
            !EMAIL.matches(email) -> if (email.isEmpty()) "Add an email for $name." else "$email is not an email address."
            !seen.add(email.lowercase()) -> "$email is listed twice."
            else -> null
        }
        if (problem != null) return Result.failure(IllegalArgumentException(problem))
        recipients += ShareRecipient(name, email)
    }
    if (recipients.isEmpty()) return Result.failure(IllegalArgumentException("Add a name and email."))
    if (recipients.size > 20) return Result.failure(IllegalArgumentException("Share with at most 20 people at a time."))
    return Result.success(recipients)
}

/** The shares a D2 answer holds for the people just shared with, in the order sent. */
fun sharedNow(shares: List<DocShare>, recipients: List<ShareRecipient>): List<DocShare> =
    recipients.mapNotNull { recipient -> shares.firstOrNull { it.email == recipient.email.trim().lowercase() } }

const val SHARE_MAIL_LINE = "When you open it, Cloudflare will email you a one-time code to confirm it's you. The link only works for this email address."

private fun mailEncode(value: String) = URLEncoder.encode(value, "UTF-8").replace("+", "%20")

/** The invitation the owner sends from their own mail: a `mailto:` for an ACTION_SENDTO intent. */
fun shareMailto(email: String, title: String, note: String, link: String): String {
    val body = listOf(note.trim(), link, SHARE_MAIL_LINE).filter { it.isNotEmpty() }.joinToString("\n\n")
    val subject = "Review request: ${title.ifBlank { "a document" }}"
    return "mailto:${mailEncode(email).replace("%40", "@")}?subject=${mailEncode(subject)}&body=${mailEncode(body)}"
}

/** A reviewer's verdict in their words (G1): never "Approved". */
fun shareVerdictLabel(verdict: String): String = when (verdict) {
    "approve" -> "Looks good"
    "changes_requested" -> "Needs changes"
    "comment" -> "Comments only"
    else -> verdict
}

private val SHORT_DATE = DateTimeFormatter.ofPattern("d MMM", Locale.getDefault())

fun shareShortDate(iso: String): String =
    runCatching { SHORT_DATE.format(Instant.parse(iso).atZone(ZoneId.systemDefault())) }.getOrDefault("")

fun seesRevisionDate(share: DocShare, revisions: List<DocRevision>): String =
    shareShortDate(revisions.firstOrNull { it.sha == share.commitSha }?.publishedAt ?: share.sharedAt)

fun lastReviewText(review: DocShareLastReview?): String = when {
    review == null -> "No review yet"
    review.status == "failed" -> "Review of ${shareShortDate(review.submittedAt)} was not posted" + (review.error?.takeIf { it.isNotBlank() }?.let { ": $it" } ?: "")
    review.status == "queued" || review.status == "submitting" -> "Sending review · ${shareVerdictLabel(review.verdict)}"
    else -> "Reviewed ${shareShortDate(review.submittedAt)} · ${shareVerdictLabel(review.verdict)}"
}

/** A failed review Retry can send again: its submission id, or null. */
fun retrySubmission(share: DocShare): String? =
    share.lastReview?.takeIf { it.status == "failed" }?.submissionId?.takeIf { it.isNotBlank() }

/** The page script that reads what the panel needs from the reader's config. */
const val DOC_SHARE_PAGE_SCRIPT =
    "(function(){var c=window.__smDoc&&window.__smDoc.config;if(!c||!c.docId)return null;" +
        "return JSON.stringify({docId:c.docId,title:c.title||'',sha:c.sha||''," +
        "revisions:(c.revisions||[]).map(function(r){return {sha:r.sha,publishedAt:r.publishedAt||''};})});})()"

@Serializable
private data class PageConfig(val docId: String = "", val title: String = "", val sha: String = "", val revisions: List<PageRevision> = emptyList())

@Serializable
private data class PageRevision(val sha: String = "", val publishedAt: String = "")

/** Reads [DOC_SHARE_PAGE_SCRIPT]'s answer: evaluateJavascript hands back a JSON string literal. */
fun docSharePage(evaluated: String?): DocSharePage? {
    val inner = runCatching { shareJson.parseToJsonElement(evaluated ?: return null).jsonPrimitive.contentOrNull }.getOrNull() ?: return null
    val config = runCatching { shareJson.decodeFromString(PageConfig.serializer(), inner) }.getOrNull() ?: return null
    if (config.docId.isBlank() || config.sha.isBlank()) return null
    return DocSharePage(config.docId, config.title, config.sha, config.revisions.map { DocRevision(it.sha, it.publishedAt) })
}
