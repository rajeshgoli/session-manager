package li.rajeshgo.sm.ui.watch

import android.annotation.SuppressLint
import android.content.Intent
import android.content.Context
import android.print.PrintManager
import android.graphics.Bitmap
import android.net.Uri
import android.webkit.ClientCertRequest
import android.webkit.WebResourceError
import android.webkit.WebResourceRequest
import android.webkit.WebResourceResponse
import android.webkit.WebView
import android.webkit.WebViewClient
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.Link
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import java.net.URI
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import li.rajeshgo.sm.data.model.SessionClaim
import li.rajeshgo.sm.data.model.SessionDoc
import li.rajeshgo.sm.data.model.SessionMessage
import li.rajeshgo.sm.data.remote.DeviceClientCertificate
import li.rajeshgo.sm.data.remote.HttpClientFactory
import li.rajeshgo.sm.data.repository.SettingsRepository
import li.rajeshgo.sm.ui.theme.BorderStrong
import li.rajeshgo.sm.ui.theme.Cyan
import li.rajeshgo.sm.ui.theme.Panel
import li.rajeshgo.sm.ui.theme.Rose
import li.rajeshgo.sm.ui.theme.TextMuted
import li.rajeshgo.sm.ui.inbox.ThreadScreen
import li.rajeshgo.sm.ui.inbox.ThreadTarget

/** What the reader needs to load owner pages (`/docs/`, `/history`, `/t/`) as the app: the API base, the SM device bearer token and the Cloudflare device certificate. */
class DocReaderAuth(
    val serverUrl: String,
    val accessToken: String,
    clientCertificate: DeviceClientCertificate?,
    /** Loads the certificate again when it was missing at open (a transient keystore failure). */
    val reloadCertificate: suspend () -> DeviceClientCertificate? = { null },
    /** The app's HTTP client, device certificate included, for the doc page's API calls (sm#2796). Null: the page uses `fetch`. */
    val apiClient: (suspend () -> okhttp3.OkHttpClient)? = null,
) {
    @Volatile
    var clientCertificate: DeviceClientCertificate? = clientCertificate

    val headers: Map<String, String> get() = mapOf("Authorization" to "Bearer $accessToken")
}

/** The signed-in device's reader auth, or null when signed out. */
suspend fun loadDocReaderAuth(settingsRepository: SettingsRepository): DocReaderAuth? {
    val serverUrl = settingsRepository.serverUrl.first().trim()
    val accessToken = settingsRepository.accessToken.first().trim()
    if (serverUrl.isBlank() || accessToken.isBlank()) return null
    val factory = HttpClientFactory(settingsRepository)
    return DocReaderAuth(
        serverUrl = serverUrl,
        accessToken = accessToken,
        clientCertificate = factory.deviceClientCertificate(),
        reloadCertificate = { factory.deviceClientCertificate() },
        apiClient = { factory.create(includeLogging = false) },
    )
}

private const val DOC_VERSION_LENGTH = 12

fun docStateLabel(state: String): String = when (state) {
    "new" -> "New"
    "updated" -> "Updated"
    "review_requested" -> "Review requested"
    "reviewed" -> "Reviewed"
    "read" -> "Read"
    else -> state.replace('_', ' ').replaceFirstChar { it.uppercaseChar() }
}

/** `<repo-name>/<path in repo>`, the name `sm doc` uses. */
fun docDisplayName(doc: SessionDoc): String =
    doc.name?.takeIf(String::isNotBlank) ?: "${doc.repo.substringAfterLast('/')}/${doc.path}"

/** The readable reader path `/docs/<repo-name>/<path>?version=<sha12>`. Built locally only when an older server sends no `reader_path`; never the id route. */
fun docReaderPath(doc: SessionDoc): String =
    doc.readerPath?.takeIf { it.startsWith("/docs/") }
        ?: readableDocPath(doc.repo, doc.path, doc.latestCommitSha)

fun readableDocPath(repo: String, path: String, commitSha: String): String {
    val encoded = (listOf(repo.substringAfterLast('/')) + path.split('/'))
        .joinToString("/", transform = ::percentEncodeSegment)
    return "/docs/$encoded?version=${commitSha.take(DOC_VERSION_LENGTH)}"
}

private fun percentEncodeSegment(segment: String): String = buildString {
    segment.toByteArray(Charsets.UTF_8).forEach { byte ->
        val char = (byte.toInt() and 0xFF).toChar()
        if (char in 'A'..'Z' || char in 'a'..'z' || char in '0'..'9' || char in "-_.~") append(char)
        else append("%%%02X".format(byte.toInt() and 0xFF))
    }
}

fun readerUrl(serverUrl: String, path: String): String = serverUrl.trim().trimEnd('/') + path

/** The claim's ticket page `/t/<repo-name>/<n>`, built locally when an older server sends no `history_path`. */
fun claimHistoryPath(claim: SessionClaim): String =
    claim.historyPath?.takeIf { it.startsWith("/t/") }
        ?: "/t/${percentEncodeSegment(claim.repo.substringAfterLast('/'))}/${claim.number}"

/** `Ticket #1452` or `PR #1470`; the repo name is added when a session holds work in more than one repo. */
fun workClaimLabel(claim: SessionClaim, withRepo: Boolean): String {
    val kind = if (claim.kind == "pr") "PR" else "Ticket"
    val repo = if (withRepo) "${claim.repo.substringAfterLast('/')} " else ""
    return "$kind $repo#${claim.number}" + if (claim.mergeHold != null) " ⏸" else ""
}

/** The Work line's claims: tickets first, then PRs, each in claim order. */
fun workClaims(claims: List<SessionClaim>): List<SessionClaim> = claims.sortedBy { if (it.kind == "pr") 1 else 0 }

/** A page the reader opens: a doc, or an owner page such as `/history` or a ticket page. */
data class ReaderPage(
    val title: String,
    val subtitle: String,
    val path: String,
    /** The doc's `browser_url`, the host the copy-link button shares; without one it shares the app host's URL. */
    val browserUrl: String? = null,
    /** Owner pages show the loaded page's own title and path, since the owner moves between them, and have no copy-link button. */
    val followsPage: Boolean = false,
)

/** The reader page for an owner message (sm#1580): its page at `/messages/<id>`. */
fun messageReaderPage(message: SessionMessage): ReaderPage = ReaderPage(
    title = message.title,
    subtitle = "Message",
    path = message.readerPath.takeIf { it.startsWith("/messages/") } ?: "/messages/${message.id}",
)

fun messageStateLabel(state: String): String = when (state) {
    "new" -> "New"
    "read" -> "Read"
    "needs_you" -> "Needs you"
    "replied" -> "Replied"
    "handled" -> "Handled"
    else -> state.replace('_', ' ').replaceFirstChar { it.uppercaseChar() }
}

fun docReaderPage(doc: SessionDoc): ReaderPage = ReaderPage(
    title = doc.title.ifBlank { docDisplayName(doc) },
    subtitle = docDisplayName(doc),
    path = docReaderPath(doc),
    browserUrl = doc.browserUrl,
)

fun ownerReaderPage(title: String, path: String): ReaderPage =
    ReaderPage(title = title, subtitle = path, path = path, followsPage = true)

/**
 * The reader page for an opened sm link on the owner's browser host
 * (`https://<linkHost>/docs/…`, `/messages/…`, `/t/…`, `/history` or `/guestbook`), or null when the link
 * is not one. The reader loads the same path and query from the app's server;
 * a doc's link stays the page's shared link.
 */
fun readerPageForLink(url: String, linkHost: String): ReaderPage? {
    val uri = runCatching { URI(url) }.getOrNull() ?: return null
    if (linkHost.isBlank() || !uri.scheme.equals("https", ignoreCase = true) ||
        !uri.host.equals(linkHost.trim(), ignoreCase = true)
    ) return null
    val rawPath = uri.rawPath.orEmpty()
    val path = rawPath + uri.rawQuery?.let { "?$it" }.orEmpty() + uri.rawFragment?.let { "#$it" }.orEmpty()
    return when {
        rawPath.startsWith("/docs/") && rawPath.length > "/docs/".length -> {
            val name = uri.path.removePrefix("/docs/")
            ReaderPage(title = "", subtitle = name, path = path, browserUrl = url)
        }
        rawPath.startsWith("/messages/") && rawPath.length > "/messages/".length ->
            ReaderPage(title = "Message", subtitle = uri.path.removePrefix("/messages/"), path = path, browserUrl = url)
        rawPath.startsWith("/t/") -> ownerReaderPage("Ticket", path)
        rawPath == "/inbox" || rawPath.startsWith("/inbox/") -> ownerReaderPage("Inbox", path)
        rawPath == "/history" -> ownerReaderPage("History", path)
        rawPath == "/guestbook" -> ownerReaderPage("Guestbook", path)
        else -> null
    }
}

/**
 * The link to share for the page on screen: the same path and query on the
 * owner's browser host (`browser_url`), so it opens in a laptop browser. The
 * app's own API host needs the device certificate, so it is only the fallback.
 */
fun shareUrl(currentUrl: String, browserUrl: String?): String {
    val browserOrigin = browserUrl?.let(::originOf) ?: return currentUrl
    val current = runCatching { URI(currentUrl) }.getOrNull() ?: return currentUrl
    val query = current.rawQuery?.let { "?$it" }.orEmpty()
    val fragment = current.rawFragment?.let { "#$it" }.orEmpty()
    return "$browserOrigin${current.rawPath}$query$fragment"
}

private fun originOf(url: String): String? {
    val uri = runCatching { URI(url) }.getOrNull() ?: return null
    val scheme = uri.scheme ?: return null
    val authority = uri.rawAuthority ?: return null
    return "$scheme://$authority"
}

/**
 * How the reader answers a TLS client-certificate request (sm#2789). WebView remembers a proceed or a
 * cancel for that host and port until the app process dies, so one cancel to the sm host makes every
 * later page load reach Cloudflare without the device certificate, which refuses it with a 403.
 */
enum class ClientCertAnswer {
    /** The sm host, certificate in hand: send it. */
    Proceed,

    /** The sm host, but the certificate did not load: load it again, then send it or ignore. */
    Reload,

    /** Any other host: never send it the device certificate. */
    Cancel,
}

fun clientCertAnswer(serverUrl: String, requestHost: String?, hasCertificate: Boolean): ClientCertAnswer {
    val serverHost = runCatching { URI(serverUrl.trim()).host }.getOrNull()
    if (serverHost == null || requestHost == null || !requestHost.equals(serverHost, ignoreCase = true)) {
        return ClientCertAnswer.Cancel
    }
    return if (hasCertificate) ClientCertAnswer.Proceed else ClientCertAnswer.Reload
}

enum class DocNavigation {
    /** A same-origin owner page: reload it through `loadUrl` with the device auth headers. */
    Reload,

    /** A fragment jump inside the page on screen: let the WebView scroll. */
    InPage,

    /** Anything else (GitHub, external links, other sm routes): the system browser. */
    External,

    /** A link to a web page that is one of the app's tabs: stay on the page on screen. */
    Ignore,
}

fun docNavigation(serverUrl: String, currentUrl: String?, targetUrl: String): DocNavigation {
    val target = runCatching { URI(targetUrl) }.getOrNull() ?: return DocNavigation.External
    val server = runCatching { URI(serverUrl.trim()) }.getOrNull() ?: return DocNavigation.External
    if (sameOrigin(server, target) && isAppTabPath(target.rawPath.orEmpty())) return DocNavigation.Ignore
    if (!sameOrigin(server, target) || !isOwnerPagePath(target.rawPath.orEmpty())) {
        return DocNavigation.External
    }
    val current = currentUrl?.let { runCatching { URI(it) }.getOrNull() }
    if (target.rawFragment != null && current != null && withoutFragment(current) == withoutFragment(target)) {
        return DocNavigation.InPage
    }
    return DocNavigation.Reload
}

/**
 * The pages that stay in the reader: docs, owner messages (sm#1580), Inbox pages (sm#1647) and ticket
 * pages. The web's Watch, History and Guestbook (`/watch`, `/`, `/history`, `/guestbook`) are the app's
 * own tabs, so the reader never loads them (spec 1782 J4).
 */
fun isOwnerPagePath(path: String): Boolean =
    path.startsWith("/docs/") || path.startsWith("/messages/") || path.startsWith("/t/") ||
        path == "/inbox" || path.startsWith("/inbox/")

/** The web pages that are the app's own tabs: a link to one does nothing in the reader. */
fun isAppTabPath(path: String): Boolean =
    path == "/watch" || path == "/" || path.isEmpty() || path == "/history" || path.startsWith("/history/") || path == "/guestbook"

private fun sameOrigin(a: URI, b: URI): Boolean =
    a.scheme.equals(b.scheme, ignoreCase = true) &&
        a.host != null && a.host.equals(b.host, ignoreCase = true) &&
        effectivePort(a) == effectivePort(b)

private fun effectivePort(uri: URI): Int = when {
    uri.port != -1 -> uri.port
    uri.scheme.equals("https", ignoreCase = true) -> 443
    uri.scheme.equals("http", ignoreCase = true) -> 80
    else -> -1
}

private fun withoutFragment(uri: URI): String = uri.toString().substringBefore('#')

/**
 * The statuses Cloudflare answers with while sm-server is down, which it is for a few
 * seconds on every restart (sm#1622): origin refused (502), unavailable (503), timed
 * out (504) and tunnel unreachable (530). Anything else is the server's own answer.
 */
fun isServerDownStatus(status: Int): Boolean = status == 502 || status == 503 || status == 504 || status == 530

/** WebView load errors that mean the server could not be reached, rather than a bad page. */
fun isServerDownError(errorCode: Int): Boolean = errorCode == WebViewClient.ERROR_CONNECT ||
    errorCode == WebViewClient.ERROR_HOST_LOOKUP || errorCode == WebViewClient.ERROR_TIMEOUT ||
    errorCode == WebViewClient.ERROR_IO

private val READER_RETRY_DELAYS_MS = listOf(1_000L, 2_000L, 4_000L, 8_000L, 8_000L, 8_000L)

/**
 * How long to wait before reloading a page after [failures] failed loads in a row: 0 for a
 * manual Retry (no failures since), then 1, 2, 4, 8, 8, 8 s, about 30 s in all. Null once
 * that is spent: the reader stops and says the server is unreachable.
 */
fun readerRetryDelayMs(failures: Int): Long? =
    if (failures <= 0) 0L else READER_RETRY_DELAYS_MS.getOrNull(failures - 1)

/** A page the server could not serve: [failures] loads of [url] have failed since the last manual Retry. */
private data class ReaderOutage(val url: String, val failures: Int)

/**
 * Whether the main-frame load in flight has failed. WebView can report an HTTP error before
 * `onPageStarted`, so the flag is reset where the reader starts each load ([loadOwnerPage]),
 * not in a page callback.
 */
private class ReaderLoad {
    var failed = false
}

private fun WebView.loadOwnerPage(url: String, auth: DocReaderAuth, load: ReaderLoad) {
    load.failed = false
    // The page load carries the screen and nav headers as the app's own requests do (spec 2170 A.5).
    loadUrl(url, auth.headers + li.rajeshgo.sm.data.remote.ClientNav.headers())
}

@Composable
fun DocReaderOverlay(
    page: ReaderPage,
    loadAuth: suspend () -> DocReaderAuth?,
    onClose: () -> Unit,
    onCopyLink: (String) -> Unit,
    /** Extra buttons before Close, such as the Inbox's Agent (sm#1647). */
    actions: (@Composable () -> Unit)? = null,
) {
    li.rajeshgo.sm.ui.navigation.ScreenName("doc")
    val auth by produceState<Result<DocReaderAuth?>?>(null, page) { value = runCatching { loadAuth() } }
    // Our own back stack: WebView history navigation would re-request pages
    // without the auth headers, so back reloads the previous URL with them.
    val history = remember(page) { mutableStateListOf<String>() }
    var webViewRef by remember { mutableStateOf<WebView?>(null) }
    val context = androidx.compose.ui.platform.LocalContext.current
    var loading by remember { mutableStateOf(true) }
    var loadedTitle by remember(page) { mutableStateOf<String?>(null) }
    var askThread by remember(page) { mutableStateOf<ThreadTarget?>(null) }
    var outage by remember(page) { mutableStateOf<ReaderOutage?>(null) }
    val readerLoad = remember(page) { ReaderLoad() }
    val readyAuth = auth?.getOrNull()
    // The owner Share panel (sm#2865 H): shown once the doc's shares load; hidden when sharing is off.
    var loads by remember(page) { mutableStateOf(0) }
    var sharePage by remember(page) { mutableStateOf<DocSharePage?>(null) }
    var shareListing by remember(page) { mutableStateOf<DocShareListing?>(null) }
    var shareOpen by remember(page) { mutableStateOf(false) }
    val shareApi = remember(readyAuth) {
        readyAuth?.apiClient?.let { client -> DocShareApi(readyAuth.serverUrl, docShareTransport(client, readyAuth.accessToken)) }
    }
    LaunchedEffect(loads, shareApi) {
        val webView = webViewRef ?: return@LaunchedEffect
        val api = shareApi ?: return@LaunchedEffect
        val evaluated = kotlinx.coroutines.suspendCancellableCoroutine<String?> { done ->
            webView.evaluateJavascript(DOC_SHARE_PAGE_SCRIPT) { if (done.isActive) done.resumeWith(Result.success(it)) }
        }
        val docPage = docSharePage(evaluated)
        if (docPage == null) {
            sharePage = null
            shareListing = null
            return@LaunchedEffect
        }
        sharePage = docPage
        shareListing = (api.list(docPage.docId) as? DocShareResult.Ok)?.listing
    }
    val currentPath = history.lastOrNull()?.let { runCatching { URI(it).rawPath }.getOrNull() }
    // A doc opened from a link has no known title until the page loads.
    val title = if (page.followsPage || page.title.isBlank()) loadedTitle ?: page.title.ifBlank { page.subtitle } else page.title
    val subtitle = if (page.followsPage) currentPath?.takeIf(String::isNotEmpty) ?: page.subtitle else page.subtitle

    // Reload a page the server could not serve, backing off; keyed on the outage so a Retry
    // tap cancels the pending wait, and a second tap before the load answers is a no-op.
    LaunchedEffect(outage) {
        val down = outage ?: return@LaunchedEffect
        val wait = readerRetryDelayMs(down.failures) ?: return@LaunchedEffect
        delay(wait)
        val webView = webViewRef ?: return@LaunchedEffect
        if (readyAuth != null) webView.loadOwnerPage(down.url, readyAuth, readerLoad)
    }

    BackHandler(enabled = askThread == null) {
        val webView = webViewRef
        if (readyAuth != null && webView != null && history.size > 1) {
            history.removeAt(history.lastIndex)
            outage = null
            webView.loadOwnerPage(history.last(), readyAuth, readerLoad)
        } else {
            onClose()
        }
    }

    Surface(modifier = Modifier.fillMaxSize(), color = MaterialTheme.colorScheme.background) {
        // Edge-to-edge windows don't resize for the keyboard: pad the reader
        // so the page (and its comment box) ends above it.
        Column(modifier = Modifier.fillMaxSize().imePadding()) {
            Surface(color = Panel, border = androidx.compose.foundation.BorderStroke(1.dp, BorderStrong)) {
                Row(
                    modifier = Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 6.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    Column(modifier = Modifier.weight(1f)) {
                        Text(
                            text = title,
                            style = MaterialTheme.typography.titleMedium,
                            color = MaterialTheme.colorScheme.onSurface,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                        Text(
                            text = subtitle,
                            style = MaterialTheme.typography.labelSmall,
                            color = TextMuted,
                            fontFamily = FontFamily.Monospace,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                    if (readyAuth != null && !page.followsPage) {
                        IconButton(onClick = {
                            val current = webViewRef?.url ?: history.lastOrNull() ?: readerUrl(readyAuth.serverUrl, page.path)
                            onCopyLink(shareUrl(current, page.browserUrl))
                        }) {
                            Icon(Icons.Rounded.Link, contentDescription = "Copy doc link", tint = Cyan)
                        }
                    }
                    actions?.invoke()
                    val shares = shareListing
                    if (sharePage != null && shares != null) {
                        DocShareButton(count = shares.shares.count { it.active }, onClick = { shareOpen = true })
                    }
                    if (readyAuth != null && (currentPath ?: page.path).startsWith("/docs/")) {
                        OutlinedButton(
                            onClick = {
                                webViewRef?.evaluateJavascript("window.__smDoc && window.__smDoc.config && window.__smDoc.config.docId") { idJson ->
                                    val docId = runCatching { org.json.JSONArray("[$idJson]").getString(0) }.getOrNull()?.takeIf { it.isNotBlank() && it != "null" }
                                    if (docId == null) {
                                        android.widget.Toast.makeText(context, "Doc is still loading", android.widget.Toast.LENGTH_SHORT).show()
                                    } else {
                                        webViewRef?.evaluateJavascript("window.getSelection().toString()") { quoteJson ->
                                            val quote = runCatching { org.json.JSONArray("[$quoteJson]").getString(0) }.getOrNull()?.takeIf { it.isNotBlank() }
                                            askThread = ThreadTarget(null, null, title, docId, quote)
                                        }
                                    }
                                }
                            },
                            contentPadding = PaddingValues(horizontal = 10.dp, vertical = 2.dp),
                        ) { Text("Ask") }
                        OutlinedButton(
                            onClick = {
                                webViewRef?.let { view ->
                                    val manager = context.getSystemService(Context.PRINT_SERVICE) as PrintManager
                                    manager.print(title, view.createPrintDocumentAdapter(title), null)
                                }
                            },
                            enabled = webViewRef != null && !loading,
                            contentPadding = PaddingValues(horizontal = 10.dp, vertical = 2.dp),
                        ) { Text("Print") }
                    }
                    OutlinedButton(
                        onClick = onClose,
                        modifier = Modifier.height(40.dp),
                        contentPadding = PaddingValues(horizontal = 10.dp, vertical = 2.dp),
                        shape = RoundedCornerShape(10.dp),
                    ) { Text("Close") }
                }
            }
            when {
                auth == null -> Box(Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
                    CircularProgressIndicator(color = Cyan)
                }
                readyAuth == null -> Box(Modifier.fillMaxSize().padding(24.dp), contentAlignment = Alignment.Center) {
                    Text(
                        text = auth?.exceptionOrNull()?.message ?: "Sign in to open this page",
                        color = Rose,
                        style = MaterialTheme.typography.bodyMedium,
                    )
                }
                else -> {
                    if (loading) LinearProgressIndicator(modifier = Modifier.fillMaxWidth(), color = Cyan)
                    Box(modifier = Modifier.fillMaxSize()) {
                        DocReaderWebView(
                            auth = readyAuth,
                            initialUrl = readerUrl(readyAuth.serverUrl, page.path),
                            history = history,
                            load = readerLoad,
                            onWebView = { webViewRef = it },
                            onLoading = { loading = it },
                            onLoaded = { pageTitle ->
                                outage = null
                                loadedTitle = pageTitle
                                loads++
                            },
                            onServerDown = { url ->
                                val failures = outage?.takeIf { it.url == url }?.failures ?: 0
                                outage = ReaderOutage(url, failures + 1)
                            },
                        )
                        outage?.let { down ->
                            ReaderOutagePanel(
                                gaveUp = readerRetryDelayMs(down.failures) == null,
                                onRetry = { outage = down.copy(failures = 0) },
                            )
                        }
                    }
                }
            }
        }
    }
    val openShare = sharePage
    val openListing = shareListing
    if (shareOpen && openShare != null && openListing != null && shareApi != null) {
        DocSharePanel(page = openShare, api = shareApi, listing = openListing, onListing = { shareListing = it }, onDismiss = { shareOpen = false })
    }
    askThread?.let { target ->
        ThreadScreen(
            target = target,
            onClose = { askThread = null },
            onOpenTerminal = {},
            onMessage = { message -> android.widget.Toast.makeText(context, message, android.widget.Toast.LENGTH_SHORT).show() },
        )
    }
}

@SuppressLint("SetJavaScriptEnabled")
@Composable
private fun DocReaderWebView(
    auth: DocReaderAuth,
    initialUrl: String,
    history: MutableList<String>,
    load: ReaderLoad,
    onWebView: (WebView?) -> Unit,
    onLoading: (Boolean) -> Unit,
    onLoaded: (title: String?) -> Unit,
    onServerDown: (url: String) -> Unit,
) {
    var webViewRef by remember { mutableStateOf<WebView?>(null) }
    var apiBridge by remember { mutableStateOf<DocApiBridge?>(null) }
    val scope = rememberCoroutineScope()
    DisposableEffect(Unit) {
        onDispose {
            apiBridge?.close()
            apiBridge = null
            webViewRef?.destroy()
            webViewRef = null
            onWebView(null)
        }
    }
    AndroidView(
        modifier = Modifier.fillMaxSize(),
        factory = { context ->
            WebView(context).apply {
                settings.javaScriptEnabled = true
                settings.domStorageEnabled = true
                settings.allowFileAccess = false
                settings.allowContentAccess = false
                settings.useWideViewPort = true
                settings.loadWithOverviewMode = true
                settings.builtInZoomControls = true
                settings.displayZoomControls = false
                // The doc page's API calls go through the app's client, which always presents the
                // device certificate (sm#2796); doc_client.js uses it when present.
                val bridge = auth.apiClient?.let { client ->
                    DocApiBridge(this, auth.serverUrl, client).also {
                        it.pageUrl = initialUrl
                        addJavascriptInterface(it, DocApiBridge.NAME)
                    }
                }
                apiBridge = bridge
                webViewClient = object : WebViewClient() {
                    override fun shouldOverrideUrlLoading(view: WebView, request: WebResourceRequest): Boolean {
                        if (!request.isForMainFrame) return false
                        val target = request.url.toString()
                        return when (docNavigation(auth.serverUrl, history.lastOrNull(), target)) {
                            DocNavigation.InPage -> false
                            DocNavigation.Ignore -> true
                            DocNavigation.Reload -> {
                                // WebView drops custom headers on page-initiated navigations and
                                // redirects, so every owner page is loaded again with them.
                                if (request.isRedirect && history.isNotEmpty()) history[history.lastIndex] = target
                                else history.add(target)
                                view.loadOwnerPage(target, auth, load)
                                true
                            }
                            DocNavigation.External -> {
                                runCatching {
                                    context.startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(target)).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
                                }
                                true
                            }
                        }
                    }

                    override fun onReceivedClientCertRequest(view: WebView, request: ClientCertRequest) {
                        val certificate = auth.clientCertificate
                        when (clientCertAnswer(auth.serverUrl, request.host, certificate != null)) {
                            ClientCertAnswer.Proceed ->
                                request.proceed(certificate!!.privateKey, certificate.certificateChain)
                            ClientCertAnswer.Cancel -> request.cancel()
                            // Never cancel the sm host: WebView would remember it (sm#2789).
                            // ignore() is not remembered, so the next request asks again.
                            ClientCertAnswer.Reload -> scope.launch {
                                val reloaded = runCatching { withContext(Dispatchers.IO) { auth.reloadCertificate() } }.getOrNull()
                                if (reloaded != null) {
                                    auth.clientCertificate = reloaded
                                    request.proceed(reloaded.privateKey, reloaded.certificateChain)
                                } else {
                                    android.util.Log.w("DocReader", "No device certificate for ${request.host}; the page loads without it")
                                    request.ignore()
                                }
                            }
                        }
                    }

                    // Cloudflare's error page while sm-server restarts (sm#1622): the reader
                    // covers it and reloads instead of leaving a bare "Bad gateway" on screen.
                    override fun onReceivedHttpError(view: WebView, request: WebResourceRequest, errorResponse: WebResourceResponse) {
                        if (request.isForMainFrame && isServerDownStatus(errorResponse.statusCode)) {
                            load.failed = true
                            onServerDown(request.url.toString())
                        }
                    }

                    override fun onReceivedError(view: WebView, request: WebResourceRequest, error: WebResourceError) {
                        if (request.isForMainFrame && isServerDownError(error.errorCode)) {
                            load.failed = true
                            onServerDown(request.url.toString())
                        }
                    }

                    override fun onPageStarted(view: WebView, url: String?, favicon: Bitmap?) {
                        bridge?.pageUrl = url
                        onLoading(true)
                    }

                    override fun onPageFinished(view: WebView, url: String?) {
                        view.evaluateJavascript("document.documentElement.dataset.theme='dark'", null)
                        onLoading(false)
                        // WebView reports the URL as the title of a page without one.
                        if (!load.failed) onLoaded(view.title?.takeIf { it.isNotBlank() && it != url })
                    }
                }
                history.clear()
                history.add(initialUrl)
                loadOwnerPage(initialUrl, auth, load)
                webViewRef = this
                onWebView(this)
            }
        },
    )
}

/** Covers the WebView while the server is down: retrying on its own until [gaveUp], and a Retry button throughout. */
@Composable
private fun ReaderOutagePanel(gaveUp: Boolean, onRetry: () -> Unit) {
    Surface(modifier = Modifier.fillMaxSize(), color = MaterialTheme.colorScheme.background) {
        Column(
            modifier = Modifier.fillMaxSize().padding(24.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp, Alignment.CenterVertically),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            Text(
                text = if (gaveUp) "sm server unreachable" else "sm server is restarting",
                style = MaterialTheme.typography.titleMedium,
                color = if (gaveUp) Rose else MaterialTheme.colorScheme.onSurface,
            )
            Text(
                text = if (gaveUp) "Stopped retrying. Tap Retry to try again." else "Retrying…",
                style = MaterialTheme.typography.bodyMedium,
                color = TextMuted,
            )
            OutlinedButton(onClick = onRetry, shape = RoundedCornerShape(10.dp)) { Text("Retry") }
        }
    }
}
