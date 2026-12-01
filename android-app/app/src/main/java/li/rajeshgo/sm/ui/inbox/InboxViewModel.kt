package li.rajeshgo.sm.ui.inbox

import android.app.Application
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import java.net.URLDecoder
import java.time.LocalDate
import java.time.OffsetDateTime
import java.time.ZoneId
import java.time.format.DateTimeFormatter
import java.time.format.TextStyle
import java.time.temporal.ChronoUnit
import java.util.Locale
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import li.rajeshgo.sm.data.model.InboxResponse
import li.rajeshgo.sm.data.model.InboxRow
import li.rajeshgo.sm.data.model.InboxWaitingItem
import li.rajeshgo.sm.data.repository.INBOX_CACHE_KEY
import li.rajeshgo.sm.data.repository.ScreenCache
import li.rajeshgo.sm.data.repository.SessionManagerAuthException
import li.rajeshgo.sm.data.repository.SessionManagerRepository
import li.rajeshgo.sm.data.repository.SettingsRepository
import li.rajeshgo.sm.ui.watch.DocReaderAuth
import li.rajeshgo.sm.ui.watch.loadDocReaderAuth

/**
 * The Inbox tab's badge, shared by every screen's bottom nav (sm#1647):
 * process-wide Compose state for the same reason as FollowOpenRequests.
 * It counts what waits on the owner (sm#2700 D), the web badge's number.
 */
object InboxBadge {
    var waiting by mutableStateOf(0)
    var red by mutableStateOf(false)

    fun update(waitingItems: List<InboxWaitingItem>) {
        waiting = waitingItems.size
        red = waitingItems.any { it.tone == "red" }
    }

    fun update(response: InboxResponse) = update(response.waiting)
}

data class InboxUiState(
    val waiting: List<InboxWaitingItem> = emptyList(),
    /** History (or search results), newest first, every page loaded so far. */
    val rows: List<InboxRow> = emptyList(),
    /** The cursor of the next older page; null once history is all loaded. */
    val nextBefore: String? = null,
    val loading: Boolean = true,
    val loadingMore: Boolean = false,
    val refreshing: Boolean = false,
    /** Showing the last first page from [ScreenCache] while the first read runs (spec 1782 J5). */
    val revalidating: Boolean = false,
    val error: String? = null,
    val signedOut: Boolean = false,
    /** The search text as typed; the server filters on it after a short pause. */
    val query: String = "",
    /** The Docs chip: only threads holding a doc. */
    val docs: Boolean = false,
    /** Review requests no reviewer could take (sm#1768 D7), shown first. */
    val noReviewer: List<li.rajeshgo.sm.data.model.NoReviewerRequest> = emptyList(),
    /** A Retry now, Review it myself or Dismiss in flight, by request id. */
    val reviewBusy: String? = null,
) {
    /** Search or the Docs chip is on: the waiting section hides and the list is "Results". */
    val searching: Boolean get() = query.isNotBlank() || docs
}

/** The Inbox as last seen, or a loading state when it has never been read. */
fun cachedInboxState(): InboxUiState {
    val cached = ScreenCache.inbox[INBOX_CACHE_KEY]
    return InboxUiState(
        waiting = cached?.waiting.orEmpty(),
        rows = cached?.rows.orEmpty(),
        nextBefore = cached?.nextBefore,
        loading = cached == null,
        revalidating = cached != null,
    )
}

/** Whether [row] sorts after the history cursor `<newest_at>|<thread_key>` (C.3, exclusive). */
private fun olderThan(row: InboxRow, cursor: String): Boolean {
    val at = cursor.substringBefore('|')
    val key = cursor.substringAfter('|', "")
    return row.newestAt < at || (row.newestAt == at && row.threadKey < key)
}

/** Rows in order, each thread once (its first, newest place). */
private fun distinctThreads(rows: List<InboxRow>): List<InboxRow> = rows.distinctBy { it.threadKey }

/** An older page after the rows already shown. */
fun appendInboxPage(rows: List<InboxRow>, page: List<InboxRow>): List<InboxRow> = distinctThreads(rows + page)

/**
 * A refreshed first page over the pages already loaded: the new page, then
 * the loaded rows older than its end, so no thread falls between pages when
 * new threads push old ones off the first page. Returns rows and the next cursor.
 */
fun mergeInboxFirstPage(page: InboxResponse, loaded: List<InboxRow>, loadedNext: String?): Pair<List<InboxRow>, String?> {
    val end = page.nextBefore ?: return distinctThreads(page.rows) to null
    val older = loaded.filter { olderThan(it, end) }
    if (older.isEmpty()) return distinctThreads(page.rows) to end
    return distinctThreads(page.rows + older) to loadedNext
}

/** History as the list draws it: without the threads that wait, unless searching (sm#2700 C.3). */
fun inboxHistory(rows: List<InboxRow>, waiting: List<InboxWaitingItem>, searching: Boolean): List<InboxRow> {
    if (searching) return rows
    val waits = waiting.mapNotNull { it.threadKey }.toSet()
    return rows.filterNot { it.threadKey in waits }
}

/**
 * The heading a history row sits under, in local time (sm#2700 B.3): Today,
 * Yesterday, a weekday for the last seven days, "Nov 20", then "Nov 2025"
 * past a year.
 */
fun inboxDayLabel(
    iso: String,
    today: LocalDate = LocalDate.now(),
    zone: ZoneId = ZoneId.systemDefault(),
    locale: Locale = Locale.getDefault(),
): String {
    val day = runCatching { OffsetDateTime.parse(iso).atZoneSameInstant(zone).toLocalDate() }.getOrNull() ?: return "Earlier"
    val days = ChronoUnit.DAYS.between(day, today)
    return when {
        days <= 0 -> "Today"
        days == 1L -> "Yesterday"
        days < 7 -> day.dayOfWeek.getDisplayName(TextStyle.FULL, locale)
        !day.isBefore(today.minusYears(1)) -> day.format(DateTimeFormatter.ofPattern("MMM d", locale))
        else -> day.format(DateTimeFormatter.ofPattern("MMM yyyy", locale))
    }
}

/** Consecutive rows under their day heading. */
fun inboxByDay(rows: List<InboxRow>, today: LocalDate = LocalDate.now(), zone: ZoneId = ZoneId.systemDefault()): List<Pair<String, List<InboxRow>>> {
    val out = mutableListOf<Pair<String, MutableList<InboxRow>>>()
    for (row in rows) {
        val label = inboxDayLabel(row.newestAt, today, zone)
        if (out.lastOrNull()?.first == label) out.last().second += row else out += label to mutableListOf(row)
    }
    return out
}

private val WAITING_KIND_LABELS = mapOf(
    "blocked" to "blocked", "ask" to "asks you", "message" to "message", "review" to "review",
    "prompt" to "Allow prompt", "ready" to "ready", "lane_done" to "lane done",
    "auto_start_failed" to "auto-start failed", "started" to "started", "follow" to "follow",
)

/** The quiet label after a waiting item's name. */
fun waitingKindLabel(kind: String): String = WAITING_KIND_LABELS[kind] ?: kind

/** Where a waiting item opens on the phone. */
sealed interface WaitingOpen {
    data class Thread(val target: ThreadTarget) : WaitingOpen
    data class Terminal(val sessionId: String) : WaitingOpen
    data object Board : WaitingOpen
    data class Page(val path: String) : WaitingOpen
}

/** The badge menu's target, read for the phone: a thread, an agent's terminal, the Board, or an sm page. */
fun waitingOpen(item: InboxWaitingItem): WaitingOpen {
    val path = item.open.substringBefore('#')
    val bare = path.substringBefore('?')
    if (bare == "/inbox") {
        val ref = path.substringAfter('?', "").split('&')
            .firstOrNull { it.startsWith("open=") }?.removePrefix("open=")
            ?.let { URLDecoder.decode(it, "UTF-8") }.orEmpty()
        if (ref.startsWith("work:")) return WaitingOpen.Thread(ThreadTarget(ref.removePrefix("work:"), item.sessionId, item.who))
        if (ref.startsWith("thread:")) return WaitingOpen.Thread(ThreadTarget(null, ref.removePrefix("thread:"), item.who))
    }
    if (bare.startsWith("/terminal/")) return WaitingOpen.Terminal(URLDecoder.decode(bare.removePrefix("/terminal/"), "UTF-8"))
    if (bare == "/board" || bare.startsWith("/board/")) return WaitingOpen.Board
    item.threadKey?.let { return WaitingOpen.Thread(ThreadTarget(it, item.sessionId, item.who)) }
    item.sessionId?.let { return WaitingOpen.Thread(ThreadTarget(null, it, item.who)) }
    return WaitingOpen.Page(item.open)
}

/** The waiting items a thread shows: its own thread key, or its agent's thread when the item has no key. */
fun waitingItemsFor(waiting: List<InboxWaitingItem>, key: String?, sessionId: String?): List<InboxWaitingItem> =
    waiting.filter { item ->
        (key != null && item.threadKey == key) ||
            (sessionId != null && item.threadKey == null && item.sessionId == sessionId)
    }

/** ✓ Clear (sm#2700 B.5): each item's own endpoint; the first failure, else success. */
suspend fun clearWaiting(repository: SessionManagerRepository, url: String, token: String, items: List<InboxWaitingItem>): Result<Unit> {
    for (item in items) {
        val result: Result<*>? = when (item.clear) {
            "answered" -> item.sessionId?.let { repository.answerNeedsYou(url, token, it) }
            "done" -> item.threadKey?.let { repository.markInboxDone(url, token, it) }
            else -> null
        }
        result?.exceptionOrNull()?.let { return Result.failure(it) }
    }
    return Result.success(Unit)
}

private const val SEARCH_PAUSE_MS = 250L

class InboxViewModel(application: Application) : AndroidViewModel(application) {
    private val settingsRepository = SettingsRepository(application)
    private val repository = SessionManagerRepository(settingsRepository)
    private var loadJob: Job? = null
    private var moreJob: Job? = null
    private var searchJob: Job? = null
    /** The search the list shows; [InboxUiState.query] runs ahead of it while typing. */
    private var shownQuery = ""
    private var shownDocs = false

    private val _uiState = MutableStateFlow(cachedInboxState())
    val uiState: StateFlow<InboxUiState> = _uiState

    private suspend fun credentials(): Pair<String, String>? {
        val serverUrl = settingsRepository.serverUrl.first()
        val token = settingsRepository.accessToken.first()
        if (serverUrl.isBlank() || token.isBlank()) {
            _uiState.update { it.copy(loading = false, refreshing = false, revalidating = false, signedOut = true) }
            return null
        }
        return serverUrl to token
    }

    suspend fun docReaderAuth(): DocReaderAuth? = loadDocReaderAuth(settingsRepository)

    /** Search text: the list follows it after a short pause. */
    fun setQuery(text: String) {
        _uiState.update { it.copy(query = text) }
        searchJob?.cancel()
        searchJob = viewModelScope.launch {
            delay(SEARCH_PAUSE_MS)
            restart()
        }
    }

    fun setDocs(on: Boolean) {
        if (on == _uiState.value.docs) return
        _uiState.update { it.copy(docs = on) }
        restart()
    }

    /** Closes search: the waiting section and history return. */
    fun clearSearch() {
        searchJob?.cancel()
        _uiState.update { it.copy(query = "", docs = false) }
        restart()
    }

    /** A new search (or none): the list starts again from its first page. */
    private fun restart() {
        val q = _uiState.value.query.trim()
        val docs = _uiState.value.docs
        if (q == shownQuery && docs == shownDocs) return
        loadJob?.cancel()
        loadJob = null
        moreJob?.cancel()
        moreJob = null
        shownQuery = q
        shownDocs = docs
        val searching = q.isNotEmpty() || docs
        val cached = if (searching) null else ScreenCache.inbox[INBOX_CACHE_KEY]
        _uiState.update {
            it.copy(
                waiting = cached?.waiting ?: it.waiting,
                rows = cached?.rows.orEmpty(),
                nextBefore = cached?.nextBefore,
                loading = cached == null,
                loadingMore = false,
                error = null,
            )
        }
        refresh()
    }

    /** Reloads the first page; `pull` shows the pull-to-refresh spinner. */
    fun refresh(pull: Boolean = false) {
        if (loadJob?.isActive == true) return
        if (pull) _uiState.update { it.copy(refreshing = true) }
        val q = shownQuery
        val docs = shownDocs
        val searching = q.isNotEmpty() || docs
        loadJob = viewModelScope.launch {
            val (url, token) = credentials() ?: return@launch
            // An older server has no review status; the Inbox still loads.
            val noReviewer = if (searching) _uiState.value.noReviewer else runCatching {
                repository.fetchReviewStatus(url, token).needsYou
            }.getOrElse { if (it is CancellationException) throw it else _uiState.value.noReviewer }
            // Keep as many rows as the list already shows, in one read when it can.
            val shown = _uiState.value.rows.size
            val limit = if (shown > 50) minOf(shown, 200) else null
            runCatching { repository.fetchInbox(url, token, q = q.ifEmpty { null }, docs = docs, limit = limit) }
                .onSuccess { response ->
                    if (!searching) InboxBadge.update(response)
                    _uiState.update {
                        if (shownQuery != q || shownDocs != docs) return@update it
                        val (rows, next) = mergeInboxFirstPage(response, it.rows, it.nextBefore)
                        it.copy(
                            waiting = if (searching) it.waiting else response.waiting,
                            rows = rows,
                            nextBefore = next,
                            noReviewer = noReviewer,
                            loading = false, refreshing = false, revalidating = false, error = null, signedOut = false,
                        )
                    }
                }
                .onFailure { error ->
                    // A new search cancelled this load; the new one owns the state.
                    if (error is CancellationException) throw error
                    if (error is SessionManagerAuthException) {
                        settingsRepository.clearAuth()
                        _uiState.update { it.copy(loading = false, refreshing = false, revalidating = false, signedOut = true) }
                    } else {
                        _uiState.update {
                            it.copy(loading = false, refreshing = false, revalidating = false, error = error.message ?: "Couldn't load the Inbox")
                        }
                    }
                }
        }
    }

    /** The next older page, when the list scrolls near its end. */
    fun loadMore() {
        val state = _uiState.value
        val before = state.nextBefore ?: return
        if (state.loading || state.loadingMore || state.error != null) return
        val q = shownQuery
        val docs = shownDocs
        _uiState.update { it.copy(loadingMore = true) }
        moreJob = viewModelScope.launch {
            val (url, token) = credentials() ?: return@launch _uiState.update { it.copy(loadingMore = false) }
            runCatching { repository.fetchInbox(url, token, before = before, q = q.ifEmpty { null }, docs = docs) }
                .onSuccess { page ->
                    _uiState.update {
                        if (shownQuery != q || shownDocs != docs || it.nextBefore != before) it.copy(loadingMore = false)
                        else it.copy(rows = appendInboxPage(it.rows, page.rows), nextBefore = page.nextBefore, loadingMore = false)
                    }
                }
                .onFailure { error ->
                    if (error is CancellationException) throw error
                    _uiState.update { it.copy(loadingMore = false, error = error.message ?: "Couldn't load older threads") }
                }
        }
    }

    /** The no-reviewer item's three answers that go to the server. */
    enum class NoReviewerAnswer { Retry, Owner, Dismiss }

    /** Sends [answer] for the no-reviewer item; [onResult] gets the failure's text, or null. */
    fun answerNoReviewer(requestId: String, answer: NoReviewerAnswer, onResult: (String?) -> Unit) {
        if (_uiState.value.reviewBusy != null) return
        _uiState.update { it.copy(reviewBusy = requestId) }
        viewModelScope.launch {
            val (url, token) = credentials() ?: return@launch
            val result = when (answer) {
                NoReviewerAnswer.Retry -> repository.retryReviewRequest(url, token, requestId)
                NoReviewerAnswer.Owner -> repository.ownReviewRequest(url, token, requestId)
                NoReviewerAnswer.Dismiss -> repository.dismissReviewRequest(url, token, requestId)
            }
            _uiState.update { it.copy(reviewBusy = null) }
            onResult(result.exceptionOrNull()?.let { it.message ?: "Request failed" })
            reload()
        }
    }

    /** ✓ Clear on a waiting row: it leaves the list at once; a failure puts it back and says why. */
    fun clear(item: InboxWaitingItem, onResult: (String?) -> Unit) {
        if (item.clear == "none") return
        val before = _uiState.value.waiting
        _uiState.update { state -> state.copy(waiting = state.waiting.filterNot { it.key == item.key }) }
        InboxBadge.update(_uiState.value.waiting)
        viewModelScope.launch {
            val (url, token) = credentials() ?: return@launch
            clearWaiting(repository, url, token, listOf(item))
                .onSuccess { onResult(null); reload() }
                .onFailure { error ->
                    _uiState.update { it.copy(waiting = before) }
                    InboxBadge.update(before)
                    onResult(error.message ?: "Clear failed")
                }
        }
    }

    /** Reloads now, even when a poll is running. */
    fun reload() {
        loadJob?.cancel()
        loadJob = null
        refresh()
    }
}

/** Refreshes [InboxBadge] for screens other than the Inbox. */
class InboxBadgeRefresher(application: Application) {
    private val settingsRepository = SettingsRepository(application)
    private val repository = SessionManagerRepository(settingsRepository)

    suspend fun refresh() {
        val serverUrl = settingsRepository.serverUrl.first()
        val token = settingsRepository.accessToken.first()
        if (serverUrl.isBlank() || token.isBlank()) return
        runCatching { repository.fetchInbox(serverUrl, token, background = true) }
            .onSuccess(InboxBadge::update)
    }
}
