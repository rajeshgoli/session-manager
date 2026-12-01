package li.rajeshgo.sm.ui.inbox

import android.widget.Toast
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.Close
import androidx.compose.material.icons.rounded.Search
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.SwipeToDismissBox
import androidx.compose.material3.SwipeToDismissBoxValue
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.pulltorefresh.PullToRefreshBox
import androidx.compose.material3.rememberSwipeToDismissBoxState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.viewmodel.compose.viewModel
import java.time.Duration
import java.time.OffsetDateTime
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.filter
import kotlinx.coroutines.isActive
import li.rajeshgo.sm.data.model.InboxRow
import li.rajeshgo.sm.data.model.InboxWaitingItem
import li.rajeshgo.sm.push.FollowOpen
import li.rajeshgo.sm.push.FollowOpenRequests
import li.rajeshgo.sm.ui.navigation.AppBottomNav
import li.rajeshgo.sm.ui.navigation.AppMenuActions
import li.rajeshgo.sm.ui.navigation.AppTopBar
import li.rajeshgo.sm.ui.navigation.ReviewSettingsRequests
import li.rajeshgo.sm.ui.navigation.Routes
import li.rajeshgo.sm.ui.navigation.TerminalOpenRequests
import li.rajeshgo.sm.ui.queue.rememberResumed
import li.rajeshgo.sm.ui.queue.shortDuration
import li.rajeshgo.sm.ui.theme.Amber
import li.rajeshgo.sm.ui.theme.Border
import li.rajeshgo.sm.ui.theme.Cyan
import li.rajeshgo.sm.ui.theme.CyanDeep
import li.rajeshgo.sm.ui.theme.Emerald
import li.rajeshgo.sm.ui.theme.Fuchsia
import li.rajeshgo.sm.ui.theme.Panel
import li.rajeshgo.sm.ui.theme.Rose
import li.rajeshgo.sm.ui.theme.TextMuted
import li.rajeshgo.sm.ui.theme.TextSecondary
import li.rajeshgo.sm.ui.theme.Violet
import li.rajeshgo.sm.ui.watch.DocReaderOverlay
import li.rajeshgo.sm.ui.watch.ReaderPage

private const val INBOX_REFRESH_MS = 30_000L

/** Rows from the end of the list at which the next older page loads. */
private const val PAGE_AHEAD_ROWS = 8

/** The page a doc opens in the reader: its newest revision, not its thread. */
fun inboxReaderPage(row: InboxRow): ReaderPage = ReaderPage(
    title = row.title,
    subtitle = if (row.kind == "doc") listOfNotNull(row.repo.ifBlank { null }, row.prNumber?.let { "PR #$it" }).joinToString(" · ")
    else row.repo,
    path = row.docUrl ?: row.url,
)

/** Doc rows open the doc; ticket, PR and agent threads open natively (spec 1782 J3). */
fun inboxThreadTarget(row: InboxRow): ThreadTarget? =
    if (row.kind == "doc") null else ThreadTarget(row.threadKey.ifBlank { null }, row.sessionId, row.title)

/** A history row's third line (sm#2700 B.3): its agents, then its repo. */
fun inboxRowDetail(row: InboxRow): String =
    listOf(row.agents.joinToString(", "), row.repo).filter { it.isNotBlank() }.joinToString(" · ")

private val MARKDOWN_LINK = Regex("""\[([^\[\]]*)]\([^)\s]*\)?""")

/** A preview line as text: link labels without their addresses, no emphasis or code marks. */
fun plainPreview(text: String): String =
    MARKDOWN_LINK.replace(text) { it.groupValues[1] }.replace("**", "").replace("__", "").replace("`", "")

private fun toneColor(tone: String?): Color = if (tone == "red") Rose else Fuchsia

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun InboxScreen(
    onNavigateToWatch: () -> Unit,
    onNavigateToBoard: () -> Unit,
    onNavigateToQueue: () -> Unit,
    menu: AppMenuActions,
    viewModel: InboxViewModel = viewModel(),
) {
    val state by viewModel.uiState.collectAsState()
    val resumed = rememberResumed()
    val context = LocalContext.current
    val toast = { text: String -> Toast.makeText(context, text, Toast.LENGTH_SHORT).show() }
    var openRow by remember { mutableStateOf<InboxRow?>(null) }
    var openThread by remember { mutableStateOf<ThreadTarget?>(null) }
    var searchOpen by rememberSaveable { mutableStateOf(state.searching) }
    val reading = openRow != null || openThread != null
    var now by remember { mutableStateOf(OffsetDateTime.now()) }
    // Kept while a thread is open over the list, so Back lands where you were.
    val listState = rememberLazyListState()
    val focusManager = LocalFocusManager.current
    // An opened thread or doc takes the screen; the search keyboard goes away.
    LaunchedEffect(reading) { if (reading) focusManager.clearFocus() }

    // Reload while shown, and when a page opened from here closes.
    LaunchedEffect(resumed, reading) {
        if (!resumed || reading) return@LaunchedEffect
        while (isActive) {
            viewModel.refresh()
            now = OffsetDateTime.now()
            delay(INBOX_REFRESH_MS)
        }
    }
    // Near the end of the list, the next older page loads (sm#2700 B.3 step 4).
    LaunchedEffect(listState, state.nextBefore) {
        if (state.nextBefore == null) return@LaunchedEffect
        snapshotFlow {
            val info = listState.layoutInfo
            (info.visibleItemsInfo.lastOrNull()?.index ?: -1) >= info.totalItemsCount - PAGE_AHEAD_ROWS
        }.distinctUntilChanged().filter { it }.collect { viewModel.loadMore() }
    }
    // A tapped message or review notification opens its page here, so Back lands on the Inbox.
    val pendingOpen = FollowOpenRequests.pending
    LaunchedEffect(pendingOpen) {
        val open = pendingOpen?.takeIf { it.inbox } ?: return@LaunchedEffect
        val path = open.readerPath ?: return@LaunchedEffect
        // The overnight summary (sm#2494) opens the Inbox itself.
        if (path == "/inbox") {
            FollowOpenRequests.pending = null
            return@LaunchedEffect
        }
        threadTargetForPath(path, open.title.ifBlank { "Inbox" })?.let { target ->
            openThread = target
            FollowOpenRequests.pending = null
            return@LaunchedEffect
        }
        openRow = InboxRow(
            threadKey = open.sessionId?.let { "agent:$it" }.orEmpty(),
            kind = if (path.startsWith("/docs/")) "doc" else "agent",
            title = open.title.ifBlank { "Inbox" },
            url = path,
            sessionId = open.sessionId,
        )
        FollowOpenRequests.pending = null
    }

    val openWaiting = { item: InboxWaitingItem ->
        when (val open = waitingOpen(item)) {
            is WaitingOpen.Thread -> openThread = open.target
            is WaitingOpen.Terminal -> {
                TerminalOpenRequests.pending = open.sessionId
                onNavigateToWatch()
            }
            is WaitingOpen.Board -> {
                if (open.lane > 0) li.rajeshgo.sm.ui.board.BoardLinkRequests.pending = open.lane
                onNavigateToBoard()
            }
            is WaitingOpen.Page -> openRow = InboxRow(kind = "page", title = item.who, url = open.path, sessionId = item.sessionId)
        }
    }
    val openHistory = { row: InboxRow -> inboxThreadTarget(row)?.let { openThread = it } ?: run { openRow = row } }
    val readLatest = { row: InboxRow -> openRow = row.copy(kind = "doc") }

    Box(
        modifier = Modifier
            .fillMaxSize().statusBarsPadding().navigationBarsPadding()
            .background(MaterialTheme.colorScheme.background),
    ) {
        PullToRefreshBox(
            isRefreshing = state.refreshing,
            onRefresh = { viewModel.refresh(pull = true) },
            modifier = Modifier.fillMaxSize(),
        ) {
            LazyColumn(
                state = listState,
                modifier = Modifier.fillMaxSize(),
                contentPadding = PaddingValues(start = 16.dp, end = 16.dp, top = 16.dp, bottom = 112.dp),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                item(key = "top") {
                    AppTopBar(
                        title = "Inbox",
                        menu = menu,
                        busy = state.refreshing,
                        refreshBar = state.revalidating,
                        current = Routes.INBOX,
                        onRefresh = { viewModel.refresh(pull = true) },
                        actions = {
                            IconButton(onClick = {
                                if (searchOpen) viewModel.clearSearch()
                                searchOpen = !searchOpen
                            }) {
                                Icon(
                                    if (searchOpen) Icons.Rounded.Close else Icons.Rounded.Search,
                                    contentDescription = if (searchOpen) "Close search" else "Search threads and docs",
                                    tint = TextSecondary,
                                )
                            }
                        },
                    )
                }
                if (searchOpen) {
                    item(key = "search") {
                        // The field takes the keyboard when search opens.
                        val focus = remember { FocusRequester() }
                        LaunchedEffect(Unit) { if (state.query.isEmpty()) focus.requestFocus() }
                        Row(
                            Modifier.fillMaxWidth().padding(top = 4.dp),
                            horizontalArrangement = Arrangement.spacedBy(6.dp),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            OutlinedTextField(
                                value = state.query,
                                onValueChange = viewModel::setQuery,
                                placeholder = { Text("Search threads and docs") },
                                singleLine = true,
                                keyboardOptions = KeyboardOptions(imeAction = ImeAction.Search),
                                keyboardActions = KeyboardActions(onSearch = { focusManager.clearFocus() }),
                                modifier = Modifier.weight(1f).focusRequester(focus),
                            )
                            FilterChip("Docs", selected = state.docs) { viewModel.setDocs(!state.docs) }
                        }
                    }
                }
                item(key = "status") {
                    state.error?.let { Text(it, color = Amber, style = MaterialTheme.typography.bodySmall) }
                    if (state.signedOut) Text("Sign in to load the Inbox", color = Rose)
                }
                if (!state.searching) {
                    items(state.noReviewer, key = { "review-${it.id}" }) { request ->
                        NoReviewerCard(
                            request = request,
                            busy = state.reviewBusy != null,
                            onRetry = {
                                viewModel.answerNoReviewer(request.id, InboxViewModel.NoReviewerAnswer.Retry) { error ->
                                    toast(error ?: "Asked for a review again")
                                }
                            },
                            onChangePolicy = { ReviewSettingsRequests.pending = true },
                            onReviewMyself = {
                                viewModel.answerNoReviewer(request.id, InboxViewModel.NoReviewerAnswer.Owner) { error ->
                                    toast(error ?: "The author waits for your PR review")
                                }
                            },
                            onDismiss = {
                                viewModel.answerNoReviewer(request.id, InboxViewModel.NoReviewerAnswer.Dismiss) { error ->
                                    toast(error ?: "Dismissed")
                                }
                            },
                        )
                    }
                }
                val history = inboxHistory(state.rows, state.waiting, state.searching)
                if (state.loading && history.isEmpty() && state.waiting.isEmpty()) {
                    item(key = "loading") {
                        Box(Modifier.fillMaxWidth().padding(32.dp), contentAlignment = Alignment.Center) {
                            CircularProgressIndicator(color = Cyan)
                        }
                    }
                } else if (state.searching) {
                    item(key = "h-results") { Heading("Results", TextMuted) }
                    if (history.isEmpty() && !state.loading) {
                        item(key = "no-results") { Text("Nothing matches.", color = TextMuted, modifier = Modifier.padding(vertical = 16.dp)) }
                    }
                    items(history, key = { "r-${it.threadKey}" }) { row ->
                        HistoryRowCard(
                            row, now,
                            onClick = { if (state.docs && row.docUrl != null) readLatest(row) else openHistory(row) },
                            link = when {
                                row.docUrl == null || row.kind == "doc" -> null
                                state.docs -> "Thread ›" to { openHistory(row) }
                                else -> "Read ›" to { readLatest(row) }
                            },
                        )
                    }
                } else if (!state.signedOut) {
                    if (state.waiting.isEmpty()) {
                        item(key = "h-waiting") { Heading("Nothing waits on you", Emerald) }
                    } else {
                        item(key = "h-waiting") { Heading("Waiting on you · ${state.waiting.size}", Fuchsia) }
                        items(state.waiting, key = { "w-${it.key}" }) { item ->
                            if (item.clear == "none") WaitingRowCard(item, now) { openWaiting(item) }
                            else key(item.key) {
                                SwipeToClear(onClear = { viewModel.clear(item) { error -> if (error != null) toast(error) } }) {
                                    WaitingRowCard(item, now) { openWaiting(item) }
                                }
                            }
                        }
                    }
                    inboxByDay(history).forEach { (day, rows) ->
                        item(key = "d-$day") { Heading(day, TextMuted) }
                        items(rows, key = { "t-${it.threadKey}" }) { row ->
                            HistoryRowCard(
                                row, now,
                                onClick = { openHistory(row) },
                                link = if (row.docUrl != null && row.kind != "doc") "Read ›" to { readLatest(row) } else null,
                            )
                        }
                    }
                }
                if (state.loadingMore) {
                    item(key = "more") {
                        Text("Loading older threads…", color = TextMuted, style = MaterialTheme.typography.bodySmall, modifier = Modifier.padding(8.dp))
                    }
                }
            }
        }

        Box(modifier = Modifier.align(Alignment.BottomCenter).padding(horizontal = 16.dp, vertical = 16.dp)) {
            AppBottomNav(
                currentRoute = Routes.INBOX,
                onInbox = {},
                onWatch = onNavigateToWatch,
                onBoard = onNavigateToBoard,
                onQueue = onNavigateToQueue,
            )
        }

        openThread?.let { target ->
            ThreadScreen(
                target = target,
                onClose = { openThread = null },
                onOpenTerminal = { sessionId ->
                    openThread = null
                    TerminalOpenRequests.pending = sessionId
                    onNavigateToWatch()
                },
                onMessage = toast,
                onOpenThread = { openThread = it },
                waiting = waitingItemsFor(state.waiting, target.key, target.sessionId),
                // The thread stays open; it moves into history on the next read (B.5).
                onCleared = viewModel::reload,
            )
        }

        openRow?.let { row ->
            val page = inboxReaderPage(row)
            key(page) {
                DocReaderOverlay(
                    page = page,
                    loadAuth = viewModel::docReaderAuth,
                    onClose = { openRow = null },
                    onCopyLink = { link ->
                        val clipboard = context.getSystemService(android.content.ClipboardManager::class.java)
                        clipboard?.setPrimaryClip(android.content.ClipData.newPlainText("sm link", link))
                        toast("Link copied")
                    },
                    actions = row.sessionId?.takeIf { row.kind == "agent" }?.let { sessionId ->
                        {
                            OutlinedButton(
                                onClick = {
                                    openRow = null
                                    FollowOpenRequests.pending = FollowOpen(sessionId, null, row.title)
                                    onNavigateToWatch()
                                },
                                modifier = Modifier.height(40.dp),
                                contentPadding = PaddingValues(horizontal = 10.dp, vertical = 2.dp),
                                shape = RoundedCornerShape(10.dp),
                            ) { Text("Agent") }
                        }
                    },
                )
            }
        }
    }
}

@Composable
private fun Heading(text: String, color: Color) {
    Text(
        text,
        style = MaterialTheme.typography.labelMedium,
        fontWeight = FontWeight.Bold,
        color = color,
        modifier = Modifier.padding(top = 10.dp, start = 2.dp),
    )
}

/** sm#1768 Figure 7C: a PR no reviewer could take, one line per reviewer tried, and its answers. */
@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun NoReviewerCard(
    request: li.rajeshgo.sm.data.model.NoReviewerRequest,
    busy: Boolean,
    onRetry: () -> Unit,
    onChangePolicy: () -> Unit,
    onReviewMyself: () -> Unit,
    onDismiss: () -> Unit,
) {
    Surface(
        color = Panel,
        shape = RoundedCornerShape(12.dp),
        border = BorderStroke(1.dp, Amber.copy(alpha = 0.55f)),
        modifier = Modifier.fillMaxWidth(),
    ) {
        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            Text("Needs you", color = Amber, style = MaterialTheme.typography.labelSmall, fontWeight = FontWeight.Bold)
            Text("PR #${request.prNumber} has no reviewer", style = MaterialTheme.typography.titleSmall, fontWeight = FontWeight.Bold)
            Text(
                "${request.repo.substringAfter('/')} · ${request.authorName}",
                style = MaterialTheme.typography.labelSmall,
                color = TextMuted,
            )
            request.steps.forEach { step ->
                Text("${step.label}: ${step.reason}", style = MaterialTheme.typography.bodySmall, color = TextSecondary)
            }
            FlowRow(horizontalArrangement = Arrangement.spacedBy(4.dp)) {
                TextButton(onClick = onRetry, enabled = !busy, contentPadding = PaddingValues(horizontal = 6.dp)) { Text("Retry now") }
                TextButton(onClick = onChangePolicy, enabled = !busy, contentPadding = PaddingValues(horizontal = 6.dp)) { Text("Change policy") }
                TextButton(onClick = onReviewMyself, enabled = !busy, contentPadding = PaddingValues(horizontal = 6.dp)) { Text("Review it myself") }
                TextButton(onClick = onDismiss, enabled = !busy, contentPadding = PaddingValues(horizontal = 6.dp)) { Text("Dismiss") }
            }
        }
    }
}

@Composable
private fun FilterChip(label: String, selected: Boolean, onClick: () -> Unit) {
    Surface(
        onClick = onClick,
        shape = RoundedCornerShape(999.dp),
        color = if (selected) CyanDeep else Color.Transparent,
        border = BorderStroke(1.dp, if (selected) CyanDeep else Border),
    ) {
        Text(
            label,
            color = if (selected) Cyan else TextSecondary,
            style = MaterialTheme.typography.labelMedium,
            modifier = Modifier.padding(horizontal = 12.dp, vertical = 5.dp),
        )
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun SwipeToClear(onClear: () -> Unit, content: @Composable () -> Unit) {
    // The swipe never settles dismissed: the row leaves with the list update,
    // and a failed Clear springs back. One Clear per swipe: the callback can
    // repeat while the swipe settles.
    var sent by remember { mutableStateOf(false) }
    val dismissState = rememberSwipeToDismissBoxState(
        confirmValueChange = { value ->
            if (value == SwipeToDismissBoxValue.StartToEnd && !sent) {
                sent = true
                onClear()
            }
            false
        },
    )
    // A row still listed a moment later (Clear failed) can be swiped again.
    LaunchedEffect(sent) {
        if (sent) {
            delay(1_000)
            sent = false
        }
    }
    SwipeToDismissBox(
        state = dismissState,
        enableDismissFromEndToStart = false,
        backgroundContent = {
            Box(
                Modifier.fillMaxSize().background(CyanDeep, RoundedCornerShape(10.dp)).padding(start = 18.dp),
                contentAlignment = Alignment.CenterStart,
            ) { Text("✓ Clear", color = Cyan, fontWeight = FontWeight.Bold) }
        },
    ) { content() }
}

/** One thing that waits on you: tone dot, who, what kind, age, and up to two lines of what. */
@Composable
private fun WaitingRowCard(item: InboxWaitingItem, now: OffsetDateTime, onClick: () -> Unit) {
    val tone = toneColor(item.tone)
    Surface(
        onClick = onClick,
        color = Panel,
        shape = RoundedCornerShape(10.dp),
        border = BorderStroke(1.dp, tone.copy(alpha = 0.55f)),
        modifier = Modifier.fillMaxWidth(),
    ) {
        Row(Modifier.padding(12.dp), verticalAlignment = Alignment.Top) {
            Box(Modifier.padding(top = 6.dp, end = 10.dp).size(8.dp).background(tone, CircleShape))
            Column(Modifier.weight(1f)) {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Text(
                        item.who,
                        style = MaterialTheme.typography.titleSmall,
                        fontWeight = FontWeight.Bold,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                        modifier = Modifier.weight(1f, fill = false),
                    )
                    Text(
                        " · ${waitingKindLabel(item.kind)}",
                        style = MaterialTheme.typography.labelSmall,
                        color = TextMuted,
                        maxLines = 1,
                        modifier = Modifier.weight(1f),
                    )
                    Text(age(item.at, now), style = MaterialTheme.typography.labelSmall, color = TextMuted)
                }
                if (item.what.isNotBlank()) {
                    Text(
                        item.what,
                        style = MaterialTheme.typography.bodyMedium,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                        modifier = Modifier.padding(top = 2.dp),
                    )
                }
            }
        }
    }
}

/** A thread in history: title, one line of preview, agents and repo, age; a dot and bold title when unread. */
@Composable
private fun HistoryRowCard(row: InboxRow, now: OffsetDateTime, onClick: () -> Unit, link: Pair<String, () -> Unit>?) {
    Surface(
        onClick = onClick,
        color = Panel,
        shape = RoundedCornerShape(10.dp),
        border = BorderStroke(1.dp, Border),
        modifier = Modifier.fillMaxWidth(),
    ) {
        Row(Modifier.padding(12.dp), verticalAlignment = Alignment.Top) {
            val dot = when {
                row.waitingTone != null -> toneColor(row.waitingTone)
                row.unread -> Cyan
                else -> Color.Transparent
            }
            Box(Modifier.padding(top = 6.dp, end = 10.dp).size(7.dp).background(dot, CircleShape))
            Column(Modifier.weight(1f)) {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    if (row.kind == "doc") {
                        Text(
                            "DOC",
                            color = Violet,
                            style = MaterialTheme.typography.labelSmall,
                            fontWeight = FontWeight.Bold,
                            modifier = Modifier
                                .background(Violet.copy(alpha = 0.18f), RoundedCornerShape(4.dp))
                                .padding(horizontal = 5.dp, vertical = 1.dp),
                        )
                        Box(Modifier.width(6.dp))
                    }
                    Text(
                        row.title,
                        style = MaterialTheme.typography.titleSmall,
                        fontWeight = if (row.unread) FontWeight.Bold else FontWeight.Normal,
                        color = if (row.unread) MaterialTheme.colorScheme.onSurface else TextSecondary,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                        modifier = Modifier.weight(1f),
                    )
                    Text(age(row.newestAt, now), style = MaterialTheme.typography.labelSmall, color = TextMuted)
                }
                Text(
                    plainPreview(row.preview),
                    style = MaterialTheme.typography.bodyMedium,
                    color = if (row.preview.startsWith("Finished") || row.verdict == "approve") Emerald else TextSecondary,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.padding(top = 2.dp),
                )
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Text(
                        inboxRowDetail(row),
                        style = MaterialTheme.typography.labelSmall,
                        fontFamily = FontFamily.Monospace,
                        color = TextMuted,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                        modifier = Modifier.weight(1f).padding(top = 3.dp),
                    )
                    link?.let { (text, onLink) ->
                        TextButton(onClick = onLink, modifier = Modifier.height(32.dp), contentPadding = PaddingValues(horizontal = 6.dp)) {
                            Text(text, color = TextSecondary)
                        }
                    }
                }
            }
        }
    }
}

private fun age(timestamp: String, now: OffsetDateTime): String =
    runCatching { shortDuration(Duration.between(OffsetDateTime.parse(timestamp), now).seconds) }.getOrDefault("")
