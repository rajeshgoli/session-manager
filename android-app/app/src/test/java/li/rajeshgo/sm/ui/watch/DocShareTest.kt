package li.rajeshgo.sm.ui.watch

import java.net.URLDecoder
import kotlinx.coroutines.test.runTest
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.jsonObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class DocShareTest {
    private val server = "https://sm-app.example.com/"
    private val newSha = "b".repeat(40)
    private val oldSha = "a".repeat(40)
    private val lenient = Json { ignoreUnknownKeys = true }
    private val revisions = listOf(DocRevision(newSha, "2026-12-22T09:00:00Z"), DocRevision(oldSha, "2026-12-20T09:00:00Z"))

    private fun share(id: String, name: String, email: String, sha: String, active: Boolean = true, review: String = "null") =
        """{"id":"$id","name":"$name","email":"$email","commit_sha":"$sha","shared_at":"2026-12-20T10:00:00Z",""" +
            """"expires_at":"2027-01-19T10:00:00Z","active":$active,"revoked_at":null,"link":"https://review.example.com/s/$id/a.html","last_review":$review}"""

    private class Recorder(val answers: MutableList<Pair<Int, String>>) {
        val calls = mutableListOf<DocShareCall>()
        val send: suspend (DocShareCall) -> Pair<Int, String> = { call -> calls += call; answers.removeAt(0) }
    }

    @Test
    fun listHidesTheButtonWhenSharingIsOffOrRefused() = runTest {
        val recorder = Recorder(mutableListOf(404 to """{"detail":"Sharing is not set up"}""", 403 to """{"detail":"Agents cannot manage shares"}"""))
        val api = DocShareApi(server, recorder.send)
        assertEquals(DocShareResult.Hidden, api.list("7d70c8aa"))
        assertEquals(DocShareResult.Hidden, api.list("7d70c8aa"))
        assertEquals(DocShareCall("GET", "https://sm-app.example.com/docs/7d70c8aa/shares", null), recorder.calls[0])
    }

    @Test
    fun shareRevokeAndRetryCallTheOwnerRoutes() = runTest {
        val failed = """{"submission_id":"sub-1","submitted_at":"2026-12-21T10:00:00Z","verdict":"comment","status":"failed","error":"PR is locked"}"""
        val listing = """{"enabled":true,"shares":[${share("shr_a", "Alice Chen", "alice@example.com", newSha, review = failed)}]}"""
        val recorder = Recorder(mutableListOf(200 to listing, 200 to listing, 202 to """{"submission_id":"sub-1","status":"queued"}""", 200 to listing, 502 to """{"detail":"Cloudflare did not accept the new reviewer; nothing was shared"}"""))
        val api = DocShareApi(server, recorder.send)

        val shared = api.share("7d70c8aa", newSha, " Section 3 ", listOf(ShareRecipient("Alice Chen", "Alice@Example.com"))) as DocShareResult.Ok
        assertEquals("shr_a", shared.listing.shares.single().id)
        val post = recorder.calls[0]
        assertEquals("POST", post.method)
        assertEquals("https://sm-app.example.com/docs/7d70c8aa/shares", post.url)
        assertEquals(
            Json.parseToJsonElement("""{"commit_sha":"$newSha","note":"Section 3","recipients":[{"name":"Alice Chen","email":"Alice@Example.com"}]}"""),
            Json.parseToJsonElement(post.body!!),
        )

        api.revoke("7d70c8aa", "shr_a")
        assertEquals(DocShareCall("POST", "https://sm-app.example.com/docs/7d70c8aa/shares/shr_a/revoke", "{}"), recorder.calls[1])

        val share = shared.listing.shares.single()
        assertEquals("sub-1", retrySubmission(share))
        assertTrue(lastReviewText(share.lastReview).endsWith("was not posted: PR is locked"))
        assertTrue(api.retry("7d70c8aa", "shr_a", "sub-1") is DocShareResult.Ok)
        assertEquals(DocShareCall("POST", "https://sm-app.example.com/docs/7d70c8aa/shares/shr_a/reviews/sub-1/retry", "{}"), recorder.calls[2])
        assertEquals("GET", recorder.calls[3].method)

        val refused = api.share("7d70c8aa", newSha, "", listOf(ShareRecipient("B", "b@example.com")))
        assertEquals(DocShareResult.Failed("Cloudflare did not accept the new reviewer; nothing was shared"), refused)
        assertTrue("a blank note is left out", Json.parseToJsonElement(recorder.calls[4].body!!).jsonObject["note"] == null)
    }

    @Test
    fun theEmailIntentCarriesSubjectNoteLinkAndTheCodeLine() {
        val mailto = shareMailto("alice@example.com", "Board letter", "Please focus on section 3", "https://review.example.com/s/shr_a/a.html")
        assertTrue(mailto.startsWith("mailto:alice@example.com?subject="))
        val query = mailto.substringAfter('?').split('&').associate { it.substringBefore('=') to URLDecoder.decode(it.substringAfter('='), "UTF-8") }
        assertEquals("Review request: Board letter", query["subject"])
        assertEquals("Please focus on section 3\n\nhttps://review.example.com/s/shr_a/a.html\n\n$SHARE_MAIL_LINE", query["body"])
        assertTrue("spaces are %20, not +", !mailto.contains('+'))
    }

    @Test
    fun shareAgainOffersOlderAndExpiredReviewersOnly() {
        val listing = lenient.decodeFromString(
            DocShareListing.serializer(),
            """{"enabled":true,"shares":[${share("shr_a", "A", "a@x.co", oldSha)},${share("shr_b", "B", "b@x.co", newSha)},${share("shr_c", "C", "c@x.co", newSha, active = false)}]}""",
        )
        assertEquals(listOf("shr_a", "shr_c"), shareAgainCandidates(listing.shares, revisions, newSha).map { it.id })
        assertEquals(emptyList<String>(), shareAgainCandidates(listing.shares.take(2), revisions, oldSha).map { it.id })
        assertTrue(newerRevisionAvailable(listing.shares[0], revisions))
        assertEquals(listOf("shr_b"), sharedNow(listing.shares, listOf(ShareRecipient("B", "B@X.co"))).map { it.id })
    }

    @Test
    fun recipientsAreCheckedBeforeSharing() {
        assertEquals(listOf(ShareRecipient("Alice", "a@x.co")), recipientsFrom(listOf(ShareRecipient(" Alice ", " a@x.co "), ShareRecipient("", ""))).getOrThrow())
        assertEquals("Add a name and email.", recipientsFrom(listOf(ShareRecipient("", ""))).exceptionOrNull()?.message)
        assertEquals("nope is not an email address.", recipientsFrom(listOf(ShareRecipient("A", "nope"))).exceptionOrNull()?.message)
        assertEquals("A@X.co is listed twice.", recipientsFrom(listOf(ShareRecipient("A", "a@x.co"), ShareRecipient("B", "A@X.co"))).exceptionOrNull()?.message)
    }

    @Test
    fun theReaderConfigBecomesThePanelsPage() {
        val evaluated = Json.encodeToString(kotlinx.serialization.serializer<String>(),
            """{"docId":"7d70c8aa","title":"Board letter","sha":"$newSha","revisions":[{"sha":"$newSha","publishedAt":"2026-12-22T09:00:00Z"}]}""")
        val page = docSharePage(evaluated)!!
        assertEquals("7d70c8aa", page.docId)
        assertEquals(newSha, page.sha)
        assertEquals(listOf(DocRevision(newSha, "2026-12-22T09:00:00Z")), page.revisions)
        assertNull(docSharePage("null"))
        assertNull(docSharePage(null))
        assertEquals("Looks good", shareVerdictLabel("approve"))
    }
}
