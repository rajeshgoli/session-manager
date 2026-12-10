package li.rajeshgo.sm.ui.watch

import android.os.Handler
import android.os.Looper
import android.util.Log
import android.webkit.JavascriptInterface
import android.webkit.WebView
import java.net.URI
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody.Companion.toRequestBody
import org.json.JSONObject

/**
 * The doc page's API calls (drafts, review, assign, ...) sent through the app's own HTTP client
 * (sm#2796). WebView answers the server's client-certificate request on its own terms, and a
 * connection it opens without the device certificate reaches Cloudflare Access as `MTLS Status:
 * NONE` and gets a 403 that never reaches sm. The app's client always presents the certificate.
 *
 * The bridge changes only the transport. It sends the page's own headers (its per-doc token among
 * them) and never the device bearer token, so a page gains no access it did not have through
 * `fetch`. It serves only `/docs/<doc id>/...` on the sm host, and only while the WebView shows a
 * page from that host.
 */
class DocApiBridge(
    private val webView: WebView,
    private val serverUrl: String,
    private val client: suspend () -> OkHttpClient,
) {
    @Volatile
    var pageUrl: String? = null

    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private val main = Handler(Looper.getMainLooper())
    private val clientLock = Mutex()
    private var built: OkHttpClient? = null

    @JavascriptInterface
    fun request(id: String, method: String, path: String, docToken: String?, background: Boolean, body: String?) {
        val target = docApiUrl(serverUrl, pageUrl, method, path)
        if (target == null) {
            finish(id, 0, "")
            return
        }
        scope.launch {
            val (status, text) = runCatching {
                val http = clientLock.withLock { built ?: client().also { built = it } }
                val builder = Request.Builder().url(target)
                docApiHeaders(docToken, background, body != null).forEach { (name, value) -> builder.header(name, value) }
                val upper = method.uppercase()
                val payload = when {
                    body != null -> body.toRequestBody(JSON)
                    upper == "GET" || upper == "DELETE" -> null
                    else -> ByteArray(0).toRequestBody(null)
                }
                http.newCall(builder.method(upper, payload).build()).execute().use { response ->
                    response.code to (response.body?.string() ?: "")
                }
            }.getOrElse { error ->
                Log.w(TAG, "doc API $method $path failed", error)
                0 to ""
            }
            finish(id, status, text)
        }
    }

    fun close() = scope.cancel()

    private fun finish(id: String, status: Int, text: String) {
        val script = "window.__smDocApiDone && window.__smDocApiDone(${JSONObject.quote(id)},$status,${JSONObject.quote(text)})"
        main.post { runCatching { webView.evaluateJavascript(script, null) } }
    }

    companion object {
        const val NAME = "SmDocApi"
        private const val TAG = "DocApiBridge"
        private val JSON = "application/json".toMediaType()
    }
}

private val DOC_API_PATH = Regex("^/docs/[0-9a-fA-F]{8}(/[A-Za-z0-9_\\-/]*)?$")

/** A query the doc client sends, such as `sha=<commit>` on `/head`: plain name=value pairs. */
private val DOC_API_QUERY = Regex("^[A-Za-z0-9_\\-.=&%]*$")
private val DOC_API_METHODS = setOf("GET", "POST", "PATCH", "DELETE")
/**
 * The absolute URL a bridged doc API call goes to, or null when the bridge must refuse it: a page not
 * on the sm host, a method the doc client does not use, or a path outside `/docs/<doc id>/`. A plain
 * query (`/head?sha=...`) is kept.
 */
fun docApiUrl(serverUrl: String, pageUrl: String?, method: String, path: String): String? {
    val server = runCatching { URI(serverUrl.trim()) }.getOrNull() ?: return null
    val scheme = server.scheme ?: return null
    val authority = server.rawAuthority ?: return null
    val page = pageUrl?.let { runCatching { URI(it) }.getOrNull() } ?: return null
    if (!scheme.equals(page.scheme, ignoreCase = true) || !authority.equals(page.rawAuthority, ignoreCase = true)) return null
    if (method.uppercase() !in DOC_API_METHODS) return null
    val route = path.substringBefore('?')
    val query = path.substringAfter('?', "")
    if (!DOC_API_PATH.matches(route) || route.contains("//") || !DOC_API_QUERY.matches(query)) return null
    return "$scheme://$authority$path"
}

/**
 * The headers of a bridged call: the page's per-doc token and background flag, as its `fetch` sent
 * them. Never Authorization or Cookie, so the call carries no more access than the page has.
 */
fun docApiHeaders(docToken: String?, background: Boolean, hasBody: Boolean): List<Pair<String, String>> = buildList {
    add("Accept" to "application/json")
    if (hasBody) add("Content-Type" to "application/json")
    docToken?.trim()?.takeIf { it.isNotEmpty() && it.none { c -> c == '\n' || c == '\r' } }?.let { add("X-SM-Doc-Token" to it) }
    if (background) add("x-sm-bg" to "1")
}
