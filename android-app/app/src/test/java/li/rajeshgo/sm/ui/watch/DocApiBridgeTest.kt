package li.rajeshgo.sm.ui.watch

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class DocApiBridgeTest {
    private val server = "https://sm-app.example.com"
    private val page = "https://sm-app.example.com/docs/repo/docs/working/plan.html"

    @Test
    fun docApiCallsFromAnSmPageGoToTheSmHost() {
        assertEquals("https://sm-app.example.com/docs/7d70c8aa/drafts", docApiUrl(server, page, "POST", "/docs/7d70c8aa/drafts"))
        assertEquals("https://sm-app.example.com/docs/7d70c8aa/drafts/d-1_x", docApiUrl(" $server ", page, "patch", "/docs/7d70c8aa/drafts/d-1_x"))
        assertEquals("https://sm-app.example.com/docs/7d70c8aa", docApiUrl(server, page, "GET", "/docs/7d70c8aa"))
        // The reader's revision poll keeps its query (`pollHead`).
        assertEquals("https://sm-app.example.com/docs/7d70c8aa/head?sha=0123abcd", docApiUrl(server, page, "GET", "/docs/7d70c8aa/head?sha=0123abcd"))
    }

    @Test
    fun theBridgeRefusesOtherPagesMethodsAndPaths() {
        // A page from another host, or none yet.
        assertNull(docApiUrl(server, "https://evil.example.com/x.html", "POST", "/docs/7d70c8aa/drafts"))
        assertNull(docApiUrl(server, null, "POST", "/docs/7d70c8aa/drafts"))
        // Only the doc client's methods.
        assertNull(docApiUrl(server, page, "PUT", "/docs/7d70c8aa/drafts"))
        // Only /docs/<8-hex id>/..., no traversal, query, scheme or other host.
        assertNull(docApiUrl(server, page, "POST", "/sessions/abc/retire"))
        assertNull(docApiUrl(server, page, "POST", "/docs/repo/a.html"))
        assertNull(docApiUrl(server, page, "POST", "/docs/7d70c8aa/../../sessions"))
        assertNull(docApiUrl(server, page, "POST", "/docs/7d70c8aa//x"))
        assertNull(docApiUrl(server, page, "GET", "/docs/7d70c8aa/head?sha=a#frag"))
        assertNull(docApiUrl(server, page, "GET", "/docs/7d70c8aa/head?sha=a b"))
        assertNull(docApiUrl(server, page, "GET", "/docs/7d70c8aa/../x?sha=a"))
        assertNull(docApiUrl(server, page, "GET", "//evil.example.com/docs/7d70c8aa"))
        assertNull(docApiUrl(server, page, "GET", "https://evil.example.com/docs/7d70c8aa"))
    }

    @Test
    fun theBridgeSendsThePageTokenButNeverTheDeviceToken() {
        assertEquals(
            listOf("Accept" to "application/json", "Content-Type" to "application/json", "X-SM-Doc-Token" to "smdt_t", "x-sm-bg" to "1"),
            docApiHeaders("smdt_t", background = true, hasBody = true),
        )
        assertEquals(listOf("Accept" to "application/json"), docApiHeaders(null, background = false, hasBody = false))
        assertEquals(listOf("Accept" to "application/json"), docApiHeaders("a\r\nAuthorization: x", background = false, hasBody = false))
    }
}
