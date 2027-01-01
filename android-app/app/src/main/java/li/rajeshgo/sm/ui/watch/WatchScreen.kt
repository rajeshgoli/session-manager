package li.rajeshgo.sm.ui.watch

import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.imePadding
import androidx.compose.runtime.key
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.input.KeyboardType
import android.annotation.SuppressLint
import android.os.Handler
import android.os.Looper
import android.webkit.JavascriptInterface
import android.webkit.WebResourceRequest
import android.webkit.WebResourceResponse
import android.webkit.WebSettings
import android.webkit.WebView
import android.webkit.WebViewClient
import android.content.Intent
import android.net.Uri
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.detectVerticalDragGestures
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.rounded.OpenInNew
import androidx.compose.material.icons.rounded.ContentCopy
import androidx.compose.material.icons.rounded.Notifications
import androidx.compose.material.icons.rounded.NotificationsActive
import androidx.compose.material.icons.rounded.NotificationsNone
import androidx.compose.material.icons.rounded.QuestionAnswer
import androidx.compose.material.icons.rounded.Refresh
import androidx.compose.material.icons.rounded.RestartAlt
import androidx.compose.material.icons.rounded.MoreVert
import androidx.compose.material.icons.rounded.Terminal
import androidx.compose.material.icons.rounded.UnfoldLess
import androidx.compose.material.icons.rounded.UnfoldMore
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.AssistChip
import androidx.compose.material3.AssistChipDefaults
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.material.icons.rounded.MoreHoriz
import androidx.compose.runtime.Composable
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.draw.drawBehind
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.alpha
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.toArgb
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.style.TextDecoration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.viewmodel.compose.viewModel
import kotlin.coroutines.coroutineContext
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import org.json.JSONObject
import java.io.ByteArrayInputStream
import li.rajeshgo.sm.data.model.ClientSession
import li.rajeshgo.sm.data.model.SessionDetail
import li.rajeshgo.sm.data.model.SessionClaim
import li.rajeshgo.sm.data.model.SessionDoc
import li.rajeshgo.sm.data.model.SessionMessage
import li.rajeshgo.sm.data.model.SessionJob
import li.rajeshgo.sm.ui.navigation.AppBottomNav
import li.rajeshgo.sm.ui.navigation.AppMenuActions
import li.rajeshgo.sm.ui.navigation.AppTopBar
import li.rajeshgo.sm.ui.navigation.Routes
import li.rajeshgo.sm.ui.theme.Amber
import li.rajeshgo.sm.ui.theme.Border
import li.rajeshgo.sm.ui.theme.BorderStrong
import li.rajeshgo.sm.ui.theme.Cyan
import li.rajeshgo.sm.ui.theme.Emerald
import li.rajeshgo.sm.ui.theme.Fuchsia
import li.rajeshgo.sm.ui.theme.Panel
import li.rajeshgo.sm.ui.theme.PanelElevated
import li.rajeshgo.sm.ui.theme.PanelMuted
import li.rajeshgo.sm.ui.theme.Rose
import li.rajeshgo.sm.ui.theme.TextMuted
import li.rajeshgo.sm.ui.theme.TextSecondary
import li.rajeshgo.sm.ui.theme.Violet
import li.rajeshgo.sm.ui.update.UpdateAvailabilityViewModel
import li.rajeshgo.sm.ui.update.UpdateReadyBanner
import li.rajeshgo.sm.ui.queue.waitingJobCount
import li.rajeshgo.sm.util.launchTermuxAttach
import li.rajeshgo.sm.util.termuxAttachCommand

private const val WATCH_AUTO_REFRESH_MS = 5000L
private const val WATCH_TOAST_MS = 3500L

@OptIn(ExperimentalLayoutApi::class)
@Composable
fun WatchScreen(
    onNavigateToInbox: () -> Unit,
    onNavigateToBoard: () -> Unit,
    onNavigateToQueue: () -> Unit,
    menu: AppMenuActions,
    viewModel: WatchViewModel = viewModel(),
    updateViewModel: UpdateAvailabilityViewModel = viewModel(),
) {
    val state by viewModel.uiState.collectAsState()
    val updateState by updateViewModel.uiState.collectAsState()
    var creating by remember { mutableStateOf(false) }
    var cloneSource by remember { mutableStateOf<ClientSession?>(null) }
    var createBusy by remember { mutableStateOf(false) }
    var createError by remember { mutableStateOf<String?>(null) }
    var query by remember { mutableStateOf("") }
    var filter by remember { mutableStateOf("all") }
    var toast by remember { mutableStateOf<String?>(null) }
    // Terminal text waiting in the copy dialog (#2547).
    var copyText by remember { mutableStateOf<TerminalCopy?>(null) }
    var openPage by remember { mutableStateOf<ReaderPage?>(null) }
    var followDialogSession by remember { mutableStateOf<ClientSession?>(null) }
    var pendingNotificationAction by remember { mutableStateOf<(() -> Unit)?>(null) }

    // By attention (the server's sections) unless the owner picked By repo in the menu (spec 1782 J2).
    var byRepo by rememberSaveable { mutableStateOf(false) }
    // Hidden shells leave the sections for a folded tray at the end (sm#2460).
    val listed = remember(state.sessions) { state.sessions.filterNot(::isHiddenShell) }
    val hiddenShells = remember(state.sessions, filter, query) { hiddenShells(state.sessions, filter, query) }
    var trayOpen by rememberSaveable { mutableStateOf(false) }
    val attention = remember(listed, filter, query) { attentionGroups(listed, filter, query) }
    val sections = remember(listed, filter, query) {
        filterSections(buildSections(listed), filter, query)
    }
    val activeSections = remember(sections) { sliceSections(sections, TreeSlice.Active) }
    val idleSections = remember(sections) { sliceSections(sections, TreeSlice.Idle) }
    val sessionsById = remember(state.sessions) { state.sessions.associateBy { it.id } }
    val context = LocalContext.current
    val showTitles by remember(context) { li.rajeshgo.sm.data.repository.SettingsRepository(context.applicationContext).agentTitles }
        .collectAsState(initial = true)
    val lifecycleOwner = LocalLifecycleOwner.current
    var isResumed by remember {
        mutableStateOf(lifecycleOwner.lifecycle.currentState.isAtLeast(Lifecycle.State.RESUMED))
    }
    val notificationPermission = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
        if (!granted) toast = NOTIFICATIONS_OFF_MESSAGE
        pendingNotificationAction?.invoke()
        pendingNotificationAction = null
    }
    // Android 13+ needs permission to show notifications; ask on the first follow and follow either way.
    val withNotificationPermission: (() -> Unit) -> Unit = { action ->
        if (android.os.Build.VERSION.SDK_INT >= 33 &&
            androidx.core.content.ContextCompat.checkSelfPermission(context, android.Manifest.permission.POST_NOTIFICATIONS) !=
            android.content.pm.PackageManager.PERMISSION_GRANTED
        ) {
            pendingNotificationAction = action
            notificationPermission.launch(android.Manifest.permission.POST_NOTIFICATIONS)
        } else {
            action()
        }
    }
    val follow = FollowUi(
        followedSessionIds = state.followedSessionIds,
        followedJobIds = state.followedJobIds,
        onFollow = { session -> followDialogSession = session },
        onUnfollow = { session ->
            viewModel.unfollowSession(session) { result -> toast = result.exceptionOrNull()?.message ?: result.getOrNull() }
        },
        onToggleJob = { job ->
            val toggle = {
                viewModel.toggleJobFollow(job) { result -> toast = result.exceptionOrNull()?.message ?: result.getOrNull() }
            }
            if (job.id in state.followedJobIds) toggle() else withNotificationPermission(toggle)
        },
    )
    // A tapped follow notification: open the report, else expand the agent's card.
    val pendingFollowOpen = li.rajeshgo.sm.push.FollowOpenRequests.pending
    val onFollowOpenConsumed = { li.rajeshgo.sm.push.FollowOpenRequests.pending = null }
    LaunchedEffect(pendingFollowOpen, state.sessions) {
        // Message and review notifications open in the Inbox tab.
        val open = pendingFollowOpen?.takeIf { !it.inbox } ?: return@LaunchedEffect
        val readerPath = open.readerPath
        if (readerPath != null) {
            openPage = ReaderPage(title = open.title.ifBlank { "Completion report" }, subtitle = readerPath, path = readerPath)
            onFollowOpenConsumed()
            return@LaunchedEffect
        }
        if (state.sessions.isEmpty() && state.loading) return@LaunchedEffect
        filter = "all"
        query = open.sessionId.orEmpty()
        val session = state.sessions.firstOrNull { it.id == open.sessionId }
        if (session != null) {
            viewModel.expandSession(session)
        } else {
            open.sessionId?.let { id -> viewModel.openHistoricalSession(id) { toast = it } }
        }
        onFollowOpenConsumed()
    }
    // New session from any screen's menu opens the create sheet here.
    val pendingNewSession = li.rajeshgo.sm.ui.navigation.NewSessionRequests.pending
    LaunchedEffect(pendingNewSession) {
        if (!pendingNewSession) return@LaunchedEffect
        cloneSource = null
        createError = null
        creating = true
        li.rajeshgo.sm.ui.navigation.NewSessionRequests.pending = false
    }
    // An opened sm link: show it in the reader.
    val pendingReaderLink = li.rajeshgo.sm.ui.navigation.ReaderLinkRequests.pending
    LaunchedEffect(pendingReaderLink) {
        val page = pendingReaderLink ?: return@LaunchedEffect
        openPage = page
        li.rajeshgo.sm.ui.navigation.ReaderLinkRequests.pending = null
    }
    val openAttach: (ClientSession) -> Unit = { session ->
        if (session.kind == "shell") {
            viewModel.openPlainTerminal(session.id)
        } else if (session.mobileTerminal?.supported == true) {
            viewModel.openMobileTerminal(session) { result ->
                toast = result.exceptionOrNull()?.message ?: result.getOrNull()
            }
        } else {
            val attach = session.termuxAttach
            if (attach == null) {
                toast = "Attach metadata unavailable"
            } else {
                launchTermuxAttach(context, attach)
                    .onSuccess { toast = "Opening Termux for ${sessionDisplayName(session)}" }
                    .onFailure { error -> toast = error.message ?: "Attach failed" }
            }
        }
    }

    // An agent's ⌨ from the Inbox thread or the Board opens its terminal here.
    val pendingTerminal = li.rajeshgo.sm.ui.navigation.TerminalOpenRequests.pending
    LaunchedEffect(pendingTerminal, state.sessions) {
        val sessionId = pendingTerminal ?: return@LaunchedEffect
        if (state.sessions.isEmpty() && state.loading) return@LaunchedEffect
        li.rajeshgo.sm.ui.navigation.TerminalOpenRequests.pending = null
        val session = state.sessions.firstOrNull { it.id == sessionId }
        if (session != null) openAttach(session) else toast = "That agent has no terminal now"
    }

    androidx.compose.runtime.DisposableEffect(lifecycleOwner) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_STOP) viewModel.setTerminalForeground(false)
            if (event == Lifecycle.Event.ON_START) viewModel.setTerminalForeground(true)
            isResumed = lifecycleOwner.lifecycle.currentState.isAtLeast(Lifecycle.State.RESUMED)
        }
        lifecycleOwner.lifecycle.addObserver(observer)
        onDispose {
            lifecycleOwner.lifecycle.removeObserver(observer)
        }
    }

    LaunchedEffect(isResumed, state.serverUrl, state.userEmail) {
        if (!isResumed || state.serverUrl.isBlank()) {
            return@LaunchedEffect
        }
        viewModel.refresh()
        updateViewModel.refresh()
        while (coroutineContext.isActive) {
            delay(WATCH_AUTO_REFRESH_MS)
            viewModel.refresh()
        }
    }

    LaunchedEffect(toast) {
        val currentToast = toast ?: return@LaunchedEffect
        delay(WATCH_TOAST_MS)
        if (toast == currentToast) {
            toast = null
        }
    }

    Box(
        modifier = Modifier
            .fillMaxSize()
            .background(MaterialTheme.colorScheme.background)
            .statusBarsPadding()
            .navigationBarsPadding(),
    ) {
        if (state.loading) {
            Box(modifier = Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
                CircularProgressIndicator(color = Cyan)
            }
            return@Box
        }

        LazyColumn(
            modifier = Modifier.fillMaxSize(),
            contentPadding = androidx.compose.foundation.layout.PaddingValues(start = 16.dp, top = 16.dp, end = 16.dp, bottom = 128.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            item {
                AppTopBar(
                    title = "Watch",
                    menu = menu,
                    subtitle = buildString {
                        append("Last sync ")
                        append(formatDateTime(state.lastSync))
                        if (state.userEmail.isNotBlank()) append(" • ${state.userEmail}")
                    },
                    busy = state.refreshing,
                    current = Routes.WATCH,
                    onRefresh = { viewModel.refresh() },
                    refreshBar = state.revalidating,
                    menuEntries = { close ->
                        DropdownMenuItem(
                            text = { Text(if (byRepo) "By attention" else "By repo") },
                            onClick = { close(); byRepo = !byRepo },
                        )
                    },
                    updateViewModel = updateViewModel,
                )
            }

            item {
                SessionFilters(
                    sessions = state.sessions,
                    query = query,
                    filter = filter,
                    onQueryChange = { query = it },
                    onFilterChange = { filter = it },
                )
            }

            item {
                HostRestartBanner(refreshKey = state.lastSync, onChanged = { viewModel.refresh() })
            }

            updateState.availableUpdate?.let { update ->
                item {
                    UpdateReadyBanner(
                        update = update,
                        onOpenSettings = menu.onOpenSettings,
                    )
                }
            }

            if (state.error != null) {
                item {
                    Text(
                        text = state.error.orEmpty(),
                        color = Rose,
                        style = MaterialTheme.typography.bodySmall,
                    )
                }
            }

            val rowActions = WatchRowActions(
                onToggleExpanded = { viewModel.toggleExpanded(it) },
                onOpenAttach = openAttach,
                onClone = { cloneSource = it; createError = null; creating = true },
                onCopyAttach = { session ->
                    val command = session.termuxAttach?.let(::termuxAttachCommand)
                    if (command == null) {
                        toast = "Attach command unavailable"
                    } else {
                        val clipboard = context.getSystemService(android.content.ClipboardManager::class.java)
                        clipboard?.setPrimaryClip(android.content.ClipData.newPlainText("sm attach", command))
                        toast = "Attach command copied"
                    }
                },
                onOpenTelegram = { session ->
                    val link = telegramLink(session)
                    if (link == null) {
                        toast = "Telegram thread unavailable"
                    } else {
                        runCatching {
                            context.startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(link)).apply {
                                addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                            })
                        }.onFailure { error ->
                            toast = error.message ?: "Unable to open Telegram"
                        }
                    }
                },
                onWhat = viewModel::requestWhat,
                onUpdateWhat = viewModel::updateWhat,
                onRegenerateWhat = viewModel::regenerateWhat,
                onKill = { session ->
                    viewModel.retireSession(session.id) { result ->
                        toast = result.exceptionOrNull()?.message ?: "Retired ${session.id}"
                    }
                },
                onUpdateShell = { session, name, hidden ->
                    viewModel.updateShell(session.id, name, hidden) { result ->
                        toast = result.exceptionOrNull()?.message?.let { if (it.contains("name_too_long")) "Shell names are at most 40 characters." else it }
                            ?: when {
                                hidden == true -> "Hid ${session.name}. It keeps running."
                                hidden == false -> "${session.name} is back in the list"
                                name.isNullOrBlank() -> "Name reset"
                                else -> "Renamed to ${name.trim()}"
                            }
                    }
                },
                onAnswered = { session ->
                    viewModel.answerNeedsYou(session) { result -> toast = result.exceptionOrNull()?.message ?: result.getOrNull() }
                },
                onOpenPage = { openPage = it },
                follow = follow,
            )
            val rowState = WatchRowState(sessionsById, state.expandedSessionIds, state.detailsBySessionId, state.whatBySessionId, showTitles)
            if (if (byRepo) sections.isEmpty() && hiddenShells.isEmpty() else attention.isEmpty() && hiddenShells.isEmpty()) {
                item {
                    EmptyState(query = query, filter = filter)
                }
            } else if (!byRepo) {
                attention.forEach { group ->
                    item(key = "section-${group.section}") {
                        SectionHeading(group.label, sectionColor(group.section))
                    }
                    items(group.sessions, key = { "attention-${it.id}" }) { session ->
                        SessionRow(session, depth = 0, rowState, rowActions)
                    }
                }
            } else {
                activeSections.forEach { section ->
                    item(key = "repo-${section.repoKey}") {
                        SectionHeading("${section.repoLabel.removeSuffix("/")} · Active", Cyan)
                    }
                    items(section.roots, key = { "active-${it.session.id}" }) { root ->
                        WatchTree(root, depth = 0, slice = TreeSlice.Active, rowState, rowActions)
                    }
                }
                idleSections.forEach { section ->
                    item(key = "idle-repo-${section.repoKey}") {
                        SectionHeading("${section.repoLabel.removeSuffix("/")} · Idle", TextMuted)
                    }
                    items(section.roots, key = { "idle-${it.session.id}" }) { root ->
                        WatchTree(root, depth = 0, slice = TreeSlice.Idle, rowState, rowActions)
                    }
                }
            }
            if (hiddenShells.isNotEmpty()) {
                item(key = "hidden-shells") {
                    Text(
                        "Hidden · ${hiddenShells.size} ${if (trayOpen) "⌄" else "›"}",
                        style = MaterialTheme.typography.labelLarge, color = TextMuted,
                        modifier = Modifier.fillMaxWidth().clickable { trayOpen = !trayOpen }.padding(horizontal = 4.dp, vertical = 12.dp),
                    )
                }
                if (trayOpen) items(hiddenShells, key = { "hidden-${it.id}" }) { session ->
                    SessionRow(session, depth = 0, rowState, rowActions)
                }
            }


        }

        Box(
            modifier = Modifier
                .align(Alignment.BottomCenter)
                .padding(horizontal = 16.dp, vertical = 16.dp),
        ) {
            AppBottomNav(
                currentRoute = Routes.WATCH,
                onInbox = onNavigateToInbox,
                onWatch = {},
                onBoard = onNavigateToBoard,
                onQueue = onNavigateToQueue,
                queueBadge = waitingJobCount(state.sessions),
            )
        }

        if (toast != null) {
            Box(modifier = Modifier.fillMaxSize(), contentAlignment = Alignment.BottomCenter) {
                Surface(
                    modifier = Modifier.padding(start = 16.dp, end = 16.dp, bottom = 88.dp),
                    shape = RoundedCornerShape(999.dp),
                    color = PanelElevated,
                    border = androidx.compose.foundation.BorderStroke(1.dp, BorderStrong),
                ) {
                    Text(
                        text = toast.orEmpty(),
                        modifier = Modifier.padding(horizontal = 16.dp, vertical = 10.dp),
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurface,
                    )
                }
            }
        }

        if (creating) {
            CreateSessionSheet(cloneSource, state.sessions, viewModel::sessionModels, viewModel::sessionAgentTypes, createBusy, createError, onDismiss = { creating = false }, onCreateTerminal = { cwd, name ->
                createBusy = true
                createError = null
                viewModel.createPlainTerminal(cwd, name) { result ->
                    createBusy = false
                    result.onSuccess { creating = false }
                    result.onFailure { createError = it.message ?: "Could not create terminal" }
                }
            }) { request ->
                createBusy = true
                createError = null
                viewModel.createSession(request) { result ->
                    createBusy = false
                    result.onSuccess { creating = false; toast = it }
                    result.onFailure { createError = it.message ?: "Could not create session" }
                }
            }
        }
        ShellTermuxDialogs(state, viewModel::setupTermuxShell, viewModel::dismissShellSetup, viewModel::dismissShellError, viewModel::useExistingShellKey)
        state.terminal?.let { terminal ->
            MobileTerminalOverlay(
                terminal = terminal,
                onInputChange = viewModel::updateTerminalInput,
                onSend = { viewModel.sendTerminalInput(sendEnter = true) },
                onChangeModel = viewModel::openTerminalModelMenu,
                onTerminalInput = viewModel::sendTerminalData,
                onTerminalResize = viewModel::resizeTerminal,
                onTerminalPageScroll = viewModel::sendTerminalPageScroll,
                onRendererStatus = viewModel::markTerminalRendererStatus,
                onRendererReady = viewModel::markTerminalRendererReady,
                onRendererError = viewModel::markTerminalRendererError,
                onRendererWritten = viewModel::markTerminalRendererWritten,
                onDetach = viewModel::detachTerminal,
                onReconnect = viewModel::reconnectTerminal,
                onCopy = { screen, all ->
                    copyText = TerminalCopy(screen = screen, all = all.ifBlank { terminal.copyBuffer })
                },
            )
        }
        copyText?.let { copy ->
            val clip = { text: String, done: String ->
                val clipboard = context.getSystemService(android.content.ClipboardManager::class.java)
                clipboard?.setPrimaryClip(android.content.ClipData.newPlainText("sm terminal", text))
                copyText = null
                toast = done
            }
            TerminalCopyDialog(
                text = copy.screen,
                onCopyScreen = { clip(copy.screen, "Screen copied") },
                onCopyAll = { clip(copy.all, "Terminal history copied") },
                onDismiss = { copyText = null },
            )
        }
        followDialogSession?.let { session ->
            FollowDialog(
                session = session,
                ownerName = state.ownerName,
                onDismiss = { followDialogSession = null },
                onFollow = { message ->
                    followDialogSession = null
                    withNotificationPermission {
                        viewModel.followSession(session, message) { result ->
                            toast = result.exceptionOrNull()?.message ?: result.getOrNull()
                        }
                    }
                },
            )
        }
        openPage?.let { page ->
            // A new page (a notification tapped while reading) gets a fresh reader:
            // the WebView loads its page only when it is created.
            androidx.compose.runtime.key(page) {
                DocReaderOverlay(
                    page = page,
                    loadAuth = viewModel::docReaderAuth,
                    onClose = { openPage = null },
                    onCopyLink = { link ->
                        val clipboard = context.getSystemService(android.content.ClipboardManager::class.java)
                        clipboard?.setPrimaryClip(android.content.ClipData.newPlainText("sm doc", link))
                        toast = "Doc link copied"
                    },
                )
            }
        }
    }
}

@Composable
private fun MobileTerminalOverlay(
    terminal: TerminalUiState,
    onInputChange: (String) -> Unit,
    onSend: () -> Unit,
    onChangeModel: () -> Unit,
    onTerminalInput: (String) -> Unit,
    onTerminalResize: (cols: Int, rows: Int) -> Unit,
    onTerminalPageScroll: (up: Boolean) -> Unit,
    onRendererStatus: (String) -> Unit,
    onRendererReady: (cols: Int, rows: Int) -> Unit,
    onRendererError: (String) -> Unit,
    onRendererWritten: (sequence: Long, bytes: Int) -> Unit,
    onDetach: () -> Unit,
    onReconnect: () -> Unit,
    onCopy: (screen: String, all: String) -> Unit,
) {
    var copyRequest by remember { mutableStateOf(0L) }
    val controls = remember(terminal.connectionGeneration) { TerminalControls() }
    var actionsOpen by remember { mutableStateOf(false) }
    var notesOpen by remember { mutableStateOf(false) }
    val keyboard = androidx.compose.ui.platform.LocalSoftwareKeyboardController.current
    val focus = androidx.compose.ui.platform.LocalFocusManager.current
    BackHandler(onBack = onDetach)

    Surface(
        modifier = Modifier.fillMaxSize(),
        color = MaterialTheme.colorScheme.background,
    ) {
        Column(
            modifier = Modifier
                .fillMaxSize()
                .imePadding()
                .padding(12.dp),
            verticalArrangement = Arrangement.spacedBy(6.dp),
        ) {
            Surface(
                shape = RoundedCornerShape(12.dp),
                color = Panel,
                border = androidx.compose.foundation.BorderStroke(1.dp, BorderStrong),
            ) {
                Row(
                    modifier = Modifier.fillMaxWidth().padding(horizontal = 10.dp, vertical = 6.dp),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Column(modifier = Modifier.weight(1f)) {
                        Text(
                            text = terminal.title,
                            style = MaterialTheme.typography.titleMedium,
                            color = MaterialTheme.colorScheme.onSurface,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                        Text(
                            text = terminalConnectionLabel(terminal.status),
                            style = MaterialTheme.typography.labelSmall,
                            color = if (terminal.error == null) Cyan else Rose,
                            fontFamily = FontFamily.Monospace,
                        )

                    }
                    OutlinedButton(
                        onClick = onDetach,
                        modifier = Modifier.height(44.dp),
                        contentPadding = PaddingValues(horizontal = 10.dp, vertical = 2.dp),
                    ) {
                        Text("Close")
                    }
                }
            }

            if (terminal.status in setOf("failed", "detached")) {
                TextButton(onClick = onReconnect) { Text("Reconnect") }
            }
            terminal.error?.let { error ->
                Text(
                    text = error,
                    color = Rose,
                    style = MaterialTheme.typography.bodySmall,
                )
            }

            Surface(
                modifier = Modifier.weight(1f).fillMaxWidth(),
                shape = RoundedCornerShape(12.dp),
                color = Color.Black,
                border = androidx.compose.foundation.BorderStroke(1.dp, BorderStrong),
            ) {
                key(terminal.connectionGeneration) {
                TerminalWebView(
                    terminal = terminal,
                    copyRequest = copyRequest,
                    controls = controls,
                    onInput = onTerminalInput,
                    onResize = onTerminalResize,
                    onPageScroll = onTerminalPageScroll,
                    onRendererStatus = onRendererStatus,
                    onRendererReady = onRendererReady,
                    onRendererError = onRendererError,
                    onRendererWritten = onRendererWritten,
                    onCopyText = onCopy,
                )
                }
            }

            Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(4.dp)) {
                val connected = terminal.status == "attached"
                listOf("up" to "↑", "down" to "↓", "left" to "←", "right" to "→", "enter" to "↵").forEach { (key, label) ->
                    OutlinedButton(
                        onClick = { controls.sendKey(key, onTerminalInput) },
                        enabled = connected && controls.canSend(key),
                        modifier = Modifier.weight(1f).height(48.dp).semantics { contentDescription = if (key == "enter") "Enter" else "${key.replaceFirstChar(Char::uppercaseChar)} arrow" },
                        contentPadding = PaddingValues(0.dp),
                    ) { Text(label, style = MaterialTheme.typography.titleLarge) }
                }
                Box(Modifier.weight(1f)) {
                    OutlinedButton(onClick = { actionsOpen = true }, modifier = Modifier.fillMaxWidth().height(48.dp), contentPadding = PaddingValues(0.dp)) {
                        Icon(Icons.Rounded.MoreHoriz, "Terminal actions")
                    }
                    DropdownMenu(expanded = actionsOpen, onDismissRequest = { actionsOpen = false }) {
                        if (supportsSessionCloning(terminal.provider)) {
                            DropdownMenuItem(text = { Text("Change model") }, enabled = connected, onClick = {
                                actionsOpen = false; focus.clearFocus(); keyboard?.hide(); onChangeModel()
                            })
                            HorizontalDivider()
                        }
                        listOf("esc" to "Escape", "tab" to "Tab", "shift-tab" to "Shift + Tab", "backspace" to "Backspace", "ctrl-c" to "Interrupt (Ctrl-C)").forEach { (key, label) ->
                            DropdownMenuItem(text = { Text(label) }, enabled = connected, onClick = { actionsOpen = false; controls.sendKey(key, onTerminalInput) })
                        }
                        HorizontalDivider()
                        DropdownMenuItem(text = { Text("Copy terminal") }, onClick = { actionsOpen = false; copyRequest += 1 })
                        DropdownMenuItem(text = { Text("Type note into terminal") }, enabled = connected, onClick = { actionsOpen = false; notesOpen = true })
                    }
                }
            }

            if (notesOpen) TerminalNotesDialog(onDismiss = { notesOpen = false }, onType = { note ->
                onTerminalInput("\u001b[200~$note\u001b[201~")
                notesOpen = false
            })

            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(6.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                OutlinedTextField(
                    value = terminal.inputDraft,
                    onValueChange = onInputChange,
                    modifier = Modifier.weight(1f),
                    label = { Text("Message agent") },
                    keyboardOptions = KeyboardOptions(capitalization = KeyboardCapitalization.Sentences, keyboardType = KeyboardType.Text),
                    singleLine = false,
                    maxLines = 6,
                )
                Button(
                    onClick = {
                        onSend()
                        focus.clearFocus(force = true)
                        keyboard?.hide()
                    },
                    enabled = terminal.status == "attached" && terminal.inputDraft.isNotBlank(),
                    modifier = Modifier.height(42.dp),
                    contentPadding = ButtonDefaults.ContentPadding,
                ) {
                    Text("Send")
                }
            }
        }
    }
}

/** What Copy terminal found: the rows on screen (or the selection), and the whole buffer. */
private data class TerminalCopy(val screen: String, val all: String)

/**
 * The terminal's screen as it is now, wherever it is scrolled, selectable with
 * Android's own handles: long-press, drag the handles, then Copy in the menu that
 * appears. Copy screen takes it all; Copy all history takes the whole buffer (#2547, #2549).
 */
@Composable
private fun TerminalCopyDialog(text: String, onCopyScreen: () -> Unit, onCopyAll: () -> Unit, onDismiss: () -> Unit) {
    val vertical = rememberScrollState()
    androidx.compose.material3.AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text("Copy from terminal") },
        text = {
            androidx.compose.foundation.text.selection.SelectionContainer {
                Text(
                    text = text,
                    modifier = Modifier.heightIn(max = 480.dp).verticalScroll(vertical).horizontalScroll(rememberScrollState()),
                    style = MaterialTheme.typography.bodySmall,
                    fontFamily = FontFamily.Monospace,
                    softWrap = false,
                )
            }
        },
        confirmButton = { TextButton(onClick = onCopyScreen) { Text("Copy screen") } },
        dismissButton = {
            Row {
                TextButton(onClick = onDismiss) { Text("Close") }
                TextButton(onClick = onCopyAll) { Text("Copy all history") }
            }
        },
    )
}

@Composable
private fun TerminalNotesDialog(onDismiss: () -> Unit, onType: (String) -> Unit) {
    val notes: li.rajeshgo.sm.ui.notes.NotesViewModel = androidx.lifecycle.viewmodel.compose.viewModel()
    val state by notes.state.collectAsState()
    androidx.compose.material3.AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text("Type note into terminal") },
        text = {
            Column(Modifier.heightIn(max = 420.dp).verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                OutlinedTextField(value = state.query, onValueChange = notes::search, label = { Text("Search notes") }, singleLine = true)
                state.hits.forEach { hit ->
                    TextButton(onClick = { notes.withNoteText(hit.id, onType) }) {
                        Text(hit.title.ifBlank { "Untitled" } + " · " + hit.snippet.take(60), maxLines = 2)
                    }
                }
                state.status.takeIf(String::isNotBlank)?.let { Text(it) }
            }
        },
        confirmButton = { TextButton(onClick = onDismiss) { Text("Close") } },
    )
}

@SuppressLint("SetJavaScriptEnabled")
@Suppress("DEPRECATION")
@Composable
private fun TerminalWebView(
    terminal: TerminalUiState,
    copyRequest: Long,
    controls: TerminalControls,
    onInput: (String) -> Unit,
    onResize: (cols: Int, rows: Int) -> Unit,
    onPageScroll: (up: Boolean) -> Unit,
    onRendererStatus: (String) -> Unit,
    onRendererReady: (cols: Int, rows: Int) -> Unit,
    onRendererError: (String) -> Unit,
    onRendererWritten: (sequence: Long, bytes: Int) -> Unit,
    onCopyText: (screen: String, all: String) -> Unit,
) {
    var deliveredSequence by remember { mutableStateOf(0L) }
    var deliveredCopyRequest by remember { mutableStateOf(0L) }
    var terminalReady by remember { mutableStateOf(false) }
    var webViewRef by remember { mutableStateOf<WebView?>(null) }
    var claudePageScrollRemainder by remember { mutableStateOf(0f) }
    var draggingScrollbar by remember { mutableStateOf(false) }
    val historyScrollbarVisible = remember { mutableStateOf(false) }
    val density = LocalDensity.current.density
    val claudeDirectPageScroll = terminal.provider == "claude"

    androidx.compose.runtime.DisposableEffect(Unit) {
        onDispose {
            controls.rendererReady = false
            controls.sendArrow = null
            webViewRef?.destroy()
            webViewRef = null
        }
    }

    AndroidView(
        modifier = Modifier
            .fillMaxSize()
            .pointerInput(density, claudeDirectPageScroll) {
                detectVerticalDragGestures(
                    onDragStart = { position ->
                        claudePageScrollRemainder = 0f
                        // Match the 28 CSS-pixel history rail in terminal.html.
                        draggingScrollbar = historyScrollbarVisible.value &&
                            position.x >= size.width - 28f * density
                        if (draggingScrollbar) webViewRef?.evaluateJavascript(
                            "window.smBeginScrollbarDrag(${position.y / density}, true);", null,
                        )
                    },
                    onDragEnd = {
                        claudePageScrollRemainder = 0f
                        draggingScrollbar = false
                        webViewRef?.evaluateJavascript("window.smEndScrollbarDrag();", null)
                    },
                    onDragCancel = {
                        claudePageScrollRemainder = 0f
                        draggingScrollbar = false
                        webViewRef?.evaluateJavascript("window.smEndScrollbarDrag();", null)
                    },
                ) { change, dragAmount ->
                        change.consume()
                        if (draggingScrollbar && !historyScrollbarVisible.value) {
                            draggingScrollbar = false
                            webViewRef?.evaluateJavascript("window.smEndScrollbarDrag();", null)
                        }
                        if (draggingScrollbar) {
                            webViewRef?.evaluateJavascript(
                                "window.smDragScrollbar(${change.position.y / density});", null,
                            )
                            return@detectVerticalDragGestures
                        }
                        val cssDelta = -dragAmount / density
                        if (claudeDirectPageScroll) {
                            claudePageScrollRemainder += cssDelta
                            val threshold = 72f
                            if (claudePageScrollRemainder <= -threshold) {
                                onPageScroll(true)
                                claudePageScrollRemainder = 0f
                            } else if (claudePageScrollRemainder >= threshold) {
                                onPageScroll(false)
                                claudePageScrollRemainder = 0f
                            }
                            return@detectVerticalDragGestures
                        }
                        val cssX = change.position.x / density
                        val cssY = change.position.y / density
                        webViewRef?.evaluateJavascript(
                            "window.smScrollPixels($cssDelta, $cssX, $cssY);",
                            null,
                        )
                }
            },
        factory = { context ->
            WebView(context).apply {
                controls.sendArrow = { key -> evaluateJavascript("window.smSendKey(${jsString(key)});", null) }
                setBackgroundColor(android.graphics.Color.rgb(5, 8, 13))
                settings.javaScriptEnabled = true
                settings.domStorageEnabled = false
                settings.allowContentAccess = false
                settings.allowFileAccess = false
                settings.allowFileAccessFromFileURLs = false
                settings.allowUniversalAccessFromFileURLs = false
                settings.cacheMode = WebSettings.LOAD_NO_CACHE
                settings.blockNetworkLoads = false
                webViewClient = object : WebViewClient() {
                    override fun shouldOverrideUrlLoading(view: WebView?, request: WebResourceRequest?): Boolean {
                        val url = request?.url ?: return true
                        return url.scheme != "https" || url.host != TERMINAL_ASSET_HOST
                    }

                    override fun shouldInterceptRequest(
                        view: WebView?,
                        request: WebResourceRequest?,
                    ): WebResourceResponse {
                        return terminalAssetResponse(context, request?.url)
                    }
                }
                addJavascriptInterface(
                    TerminalJavascriptBridge(
                        onInput = onInput,
                        onResize = onResize,
                        onCopyText = onCopyText,
                        onStatus = onRendererStatus,
                        onReady = { cols, rows ->
                            terminalReady = true
                            controls.rendererReady = true
                            onRendererReady(cols, rows)
                        },
                        onError = { message ->
                            controls.rendererReady = false
                            onRendererError(message)
                        },
                        onWritten = onRendererWritten,
                        onScrollbarVisibility = { historyScrollbarVisible.value = it },
                    ),
                    "TerminalBridge",
                )
                loadUrl(TERMINAL_ASSET_URL)
                webViewRef = this
            }
        },
        update = { webView ->
            // Configure provider-owned history before delivering its output.
            if (terminalReady) webView.evaluateJavascript("window.smSetProvider(${jsString(terminal.provider.orEmpty())});", null)
            webView.evaluateJavascript("window.smSetStatus(${jsString(terminal.status)});", null)
            if (terminalReady) {
                terminal.outputFrames
                    .filter { it.sequence > deliveredSequence }
                    .forEach { frame ->
                        if (frame.encoding == "base64") {
                            webView.evaluateJavascript("window.smWriteBase64(${frame.sequence}, ${jsString(frame.data)});", null)
                        } else {
                            webView.evaluateJavascript("window.smWriteText(${frame.sequence}, ${jsString(frame.data)});", null)
                        }
                        deliveredSequence = frame.sequence
                    }
            }
            if (copyRequest != deliveredCopyRequest) {
                deliveredCopyRequest = copyRequest
                webView.evaluateJavascript("window.smCopySelection();", null)
            }
        },
    )
}

private fun terminalDiagnostics(terminal: TerminalUiState): String {
    val frameSummary = "${terminal.outputFrameCount} frames/${formatDiagnosticBytes(terminal.outputByteCount)}"
    val ackSummary = if (terminal.rendererLastAckSequence > 0) {
        "ack ${terminal.rendererLastAckSequence}/${terminal.outputSequence}"
    } else {
        "ack -/${terminal.outputSequence}"
    }
    val rendererMessage = terminal.rendererError ?: terminal.rendererStatus
    return "$rendererMessage • $frameSummary • $ackSummary"
}

private fun formatDiagnosticBytes(bytes: Long): String {
    if (bytes < 1024) {
        return "${bytes}B"
    }
    if (bytes < 1024 * 1024) {
        return "${bytes / 1024}KiB"
    }
    return "${bytes / (1024 * 1024)}MiB"
}

private const val TERMINAL_ASSET_HOST = "sm-terminal.local"
private const val TERMINAL_ASSET_URL = "https://$TERMINAL_ASSET_HOST/terminal.html"

private fun terminalAssetResponse(context: android.content.Context, uri: Uri?): WebResourceResponse {
    if (uri?.scheme != "https" || uri.host != TERMINAL_ASSET_HOST) {
        return blockedTerminalAssetResponse()
    }
    val assetPath = when (uri.path) {
        "/terminal.html" -> "sm_terminal/terminal.html"
        "/terminal_keys.js" -> "sm_terminal/terminal_keys.js"
        "/vendor/xterm.css" -> "sm_terminal/vendor/xterm.css"
        "/vendor/xterm.js" -> "sm_terminal/vendor/xterm.js"
        "/vendor/addon-fit.js" -> "sm_terminal/vendor/addon-fit.js"
        "/vendor/addon-unicode-graphemes.js" -> "sm_terminal/vendor/addon-unicode-graphemes.js"
        else -> return blockedTerminalAssetResponse()
    }
    val mimeType = when {
        assetPath.endsWith(".html") -> "text/html"
        assetPath.endsWith(".css") -> "text/css"
        assetPath.endsWith(".js") -> "application/javascript"
        else -> "application/octet-stream"
    }
    return try {
        WebResourceResponse(mimeType, "UTF-8", context.assets.open(assetPath)).apply {
            setResponseHeaders(mapOf("Cache-Control" to "no-store"))
        }
    } catch (_: Exception) {
        WebResourceResponse(
            "text/plain",
            "UTF-8",
            404,
            "Not Found",
            mapOf("Cache-Control" to "no-store"),
            ByteArrayInputStream(ByteArray(0)),
        )
    }
}

private fun blockedTerminalAssetResponse(): WebResourceResponse {
    return WebResourceResponse(
        "text/plain",
        "UTF-8",
        403,
        "Forbidden",
        mapOf("Cache-Control" to "no-store"),
        ByteArrayInputStream(ByteArray(0)),
    )
}

private class TerminalJavascriptBridge(
    private val onInput: (String) -> Unit,
    private val onResize: (cols: Int, rows: Int) -> Unit,
    private val onCopyText: (screen: String, all: String) -> Unit,
    private val onStatus: (String) -> Unit,
    private val onReady: (cols: Int, rows: Int) -> Unit,
    private val onError: (String) -> Unit,
    private val onWritten: (sequence: Long, bytes: Int) -> Unit,
    private val onScrollbarVisibility: (Boolean) -> Unit,
) {
    private val mainHandler = Handler(Looper.getMainLooper())

    @JavascriptInterface
    fun scrollbarVisibility(visible: Boolean) {
        mainHandler.post { onScrollbarVisibility(visible) }
    }

    @JavascriptInterface
    fun input(data: String) {
        mainHandler.post { onInput(data) }
    }

    @JavascriptInterface
    fun resize(cols: Int, rows: Int) {
        mainHandler.post { onResize(cols, rows) }
    }

    @JavascriptInterface
    fun copy(screen: String, all: String) {
        mainHandler.post { onCopyText(screen, all) }
    }

    @JavascriptInterface
    fun status(message: String) {
        mainHandler.post { onStatus(message) }
    }

    @JavascriptInterface
    fun ready(cols: Int, rows: Int) {
        mainHandler.post { onReady(cols, rows) }
    }

    @JavascriptInterface
    fun error(message: String) {
        mainHandler.post { onError(message) }
    }

    @JavascriptInterface
    fun written(sequence: String, bytes: Int) {
        val parsedSequence = sequence.toLongOrNull() ?: 0L
        mainHandler.post { onWritten(parsedSequence, bytes) }
    }
}

private fun jsString(value: String): String = JSONObject.quote(value)

@Composable
private fun StudioSshToggleCard(
    enabled: Boolean,
    status: String,
    host: String,
    busy: Boolean,
    error: String?,
    onToggle: (Boolean) -> Unit,
) {
    val displayHost = host.ifBlank { "studio-ssh.rajeshgo.li" }
    Surface(
        shape = RoundedCornerShape(18.dp),
        color = Panel,
        border = androidx.compose.foundation.BorderStroke(1.dp, Border),
    ) {
        Column(
            modifier = Modifier.fillMaxWidth().padding(horizontal = 14.dp, vertical = 12.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Row(modifier = Modifier.weight(1f), verticalAlignment = Alignment.CenterVertically) {
                    Box(modifier = Modifier.size(9.dp).background(studioSshStatusTint(status), CircleShape))
                    Spacer(Modifier.width(10.dp))
                    Column(modifier = Modifier.weight(1f)) {
                        Text(
                            text = "Studio SSH",
                            style = MaterialTheme.typography.titleMedium,
                            color = MaterialTheme.colorScheme.onSurface,
                        )
                        Spacer(Modifier.height(2.dp))
                        Text(
                            text = displayHost,
                            style = MaterialTheme.typography.labelSmall,
                            color = TextMuted,
                            fontFamily = FontFamily.Monospace,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                }
                Spacer(Modifier.width(10.dp))
                Row(verticalAlignment = Alignment.CenterVertically) {
                    StatusChip(label = status, tint = studioSshStatusTint(status))
                    Spacer(Modifier.width(10.dp))
                    Switch(
                        checked = enabled,
                        onCheckedChange = { desired -> if (!busy) onToggle(desired) },
                        enabled = !busy,
                    )
                }
            }
            Text(
                text = "ssh studio-away",
                style = MaterialTheme.typography.labelSmall,
                color = Cyan,
                fontFamily = FontFamily.Monospace,
            )
            error?.let { message ->
                Text(
                    text = message,
                    style = MaterialTheme.typography.bodySmall,
                    color = Rose,
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis,
                )
            }
        }
    }
}

private fun studioSshStatusTint(status: String): Color = when (status.lowercase()) {
    "on" -> Emerald
    "starting" -> Amber
    "error" -> Rose
    else -> TextMuted
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun SessionFilters(
    sessions: List<ClientSession>,
    query: String,
    filter: String,
    onQueryChange: (String) -> Unit,
    onFilterChange: (String) -> Unit,
) {
    var filtersOpen by remember { mutableStateOf(false) }
    Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        OutlinedTextField(
            value = query, onValueChange = onQueryChange, modifier = Modifier.weight(1f),
            placeholder = { Text("Search agents") }, singleLine = true, shape = RoundedCornerShape(14.dp),
        )
        Box {
            TextButton(onClick = { filtersOpen = true }) {
                Text(if (filter == "all") "All agents" else filter.replaceFirstChar { it.titlecase() })
            }
            DropdownMenu(filtersOpen, { filtersOpen = false }) {
                listOf("all", "running", "idle", "stopped").forEach { candidate ->
                    DropdownMenuItem(text = { Text(if (candidate == "all") "All agents" else candidate.replaceFirstChar { it.titlecase() }) }, onClick = { onFilterChange(candidate); filtersOpen = false })
                }
            }
        }
    }
}

@Composable
private fun SummaryBadge(label: String, tint: Color) {
    Surface(
        shape = RoundedCornerShape(999.dp),
        color = tint.copy(alpha = 0.12f),
        border = androidx.compose.foundation.BorderStroke(1.dp, tint.copy(alpha = 0.24f)),
    ) {
        Text(
            text = label,
            modifier = Modifier.padding(horizontal = 10.dp, vertical = 6.dp),
            style = MaterialTheme.typography.labelSmall,
            color = tint,
            fontWeight = FontWeight.Medium,
        )
    }
}

/** A coloured bold section word, as in the Inbox. */
@Composable
private fun SectionHeading(title: String, color: Color) {
    Text(
        text = title,
        style = MaterialTheme.typography.labelSmall,
        fontWeight = FontWeight.Bold,
        color = color,
        modifier = Modifier.padding(top = 8.dp, start = 2.dp),
    )
}

/** Section heading colours (spec 1782 A3). */
private fun sectionColor(section: String): Color = when (section) {
    "blocked" -> Rose
    "you" -> Fuchsia
    "finished" -> Cyan
    "waiting_long", "waiting" -> Amber
    "moving" -> Emerald
    else -> TextMuted
}

/** A row's left edge: its section colour; red for a quiet job or a stalled agent. */
private fun sectionEdgeColor(session: ClientSession): Color {
    val section = attentionSection(session)
    return when {
        section == "waiting_long" && session.attention?.reason in setOf("quiet", "stalled") -> Rose
        section == "idle" || section == "stopped" -> Border
        else -> sectionColor(section)
    }
}

private fun jobsToneColor(tone: String?): Color = when (tone) {
    "green" -> Emerald
    "amber" -> Amber
    "red" -> Rose
    // Something the agent left running, not something waiting on you.
    "background" -> Cyan
    else -> TextSecondary
}

/** What every Watch row reads. */
private class WatchRowState(
    val sessionsById: Map<String, ClientSession>,
    val expandedSessionIds: Set<String>,
    val detailsById: Map<String, SessionDetail>,
    val whatById: Map<String, WhatUiState>,
    val showTitles: Boolean,
)

/** What every Watch row can do. */
private class WatchRowActions(
    val onToggleExpanded: (ClientSession) -> Unit,
    val onOpenAttach: (ClientSession) -> Unit,
    val onClone: (ClientSession) -> Unit,
    val onCopyAttach: (ClientSession) -> Unit,
    val onOpenTelegram: (ClientSession) -> Unit,
    val onWhat: (ClientSession) -> Unit,
    val onUpdateWhat: (ClientSession) -> Unit,
    val onRegenerateWhat: (ClientSession) -> Unit,
    val onKill: (ClientSession) -> Unit,
    val onUpdateShell: (ClientSession, String?, Boolean?) -> Unit,
    val onAnswered: (ClientSession) -> Unit,
    val onOpenPage: (ReaderPage) -> Unit,
    val follow: FollowUi,
)

@Composable
private fun WatchTree(
    node: WatchSessionNode,
    depth: Int,
    slice: TreeSlice,
    rowState: WatchRowState,
    actions: WatchRowActions,
) {
    if (!nodeMatchesSlice(node, slice)) {
        return
    }

    val renderNode = shouldRenderNode(node, slice)
    if (renderNode) {
        SessionRow(node.session, depth, rowState, actions)
    }

    val childDepth = if (renderNode) depth + 1 else depth

    node.sameRepoChildren
        .filter { nodeMatchesSlice(it, slice) }
        .forEach { child ->
            WatchTree(child, childDepth, slice, rowState, actions)
    }

    node.crossRepoGroups.forEach { group ->
        val visibleChildren = group.children.filter { nodeMatchesSlice(it, slice) }
        if (visibleChildren.isEmpty()) {
            return@forEach
        }
        val groupDepth = if (renderNode) depth + 1 else depth
        Text(
            text = "${group.repoLabel} (${group.repoKey})",
            modifier = Modifier.padding(start = (groupDepth * 18).dp, top = 2.dp, bottom = 6.dp),
            style = MaterialTheme.typography.labelSmall,
            color = TextMuted,
            fontFamily = FontFamily.Monospace,
        )
        visibleChildren.forEach { child ->
            WatchTree(child, groupDepth + 1, slice, rowState, actions)
        }
    }
}

/**
 * One agent in the Board and Inbox style (spec 1782 J1): a panel with a left edge
 * in its section colour, the name and tags, then the facts line (J2), then what it
 * needs from the owner, with ✓, or its finished summary.
 */
@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun SessionRow(
    session: ClientSession,
    depth: Int,
    rowState: WatchRowState,
    actions: WatchRowActions,
) {
    val parentLabel = parentLabel(session, rowState.sessionsById)
    val expanded = session.id in rowState.expandedSessionIds
    val detail = rowState.detailsById[session.id]
    val whatState = rowState.whatById[session.id]
    val onToggleExpanded = { actions.onToggleExpanded(session) }
    val onOpenAttach = { actions.onOpenAttach(session) }
    val onClone = { actions.onClone(session) }
    val onCopyAttach = { actions.onCopyAttach(session) }
    val onOpenTelegram = { actions.onOpenTelegram(session) }
    val onWhat = { actions.onWhat(session) }
    val onUpdateWhat = { actions.onUpdateWhat(session) }
    val onRegenerateWhat = { actions.onRegenerateWhat(session) }
    val onKill = { actions.onKill(session) }
    var confirmRetire by remember(session.id) { mutableStateOf(false) }
    val retire: () -> Unit = {
        if (session.facts?.finished != null && session.facts.agent?.state == "idle") onKill()
        else confirmRetire = true
    }
    if (confirmRetire) androidx.compose.material3.AlertDialog(
        onDismissRequest = { confirmRetire = false },
        title = { Text(if (session.kind == "shell") "Close ${session.name}?" else "Retire ${session.name}?") },
        text = { Text(if (session.kind == "shell") "Any processes running in it will stop." else "Its current turn will end.") },
        confirmButton = { androidx.compose.material3.TextButton(onClick = { confirmRetire = false; onKill() }) { Text(if (session.kind == "shell") "Close shell" else "Retire") } },
        dismissButton = { androidx.compose.material3.TextButton(onClick = { confirmRetire = false }) { Text("Cancel") } },
    )
    val onOpenPage = actions.onOpenPage
    val follow = actions.follow
    val followed = session.id in follow.followedSessionIds
    var showHandoff by remember(session.id) { mutableStateOf(false) }
    var showHandoffNow by remember(session.id) { mutableStateOf(false) }
    if (showHandoff) li.rajeshgo.sm.ui.handoff.ContextHandoffDialog(session, onDismiss = { showHandoff = false })
    if (showHandoffNow) li.rajeshgo.sm.ui.handoff.ContextHandoffDialog(session, { showHandoffNow = false }, showNow = true)
    if (session.kind == "shell") {
        ShellWatchCard(session, expanded, onToggleExpanded, onOpenAttach, retire, depth) { name, hidden -> actions.onUpdateShell(session, name, hidden) }
        return
    }
    val attachSupported = session.mobileTerminal?.supported == true || session.termuxAttach?.supported == true
    val context = LocalContext.current
    val remoteControlUrl = remoteControlUrl(session)
    val remoteControlLabel = remoteControlLabel(session)
    val openAgent: () -> Unit = {
        val opened = remoteControlUrl != null && openRemoteControl(context, remoteControlUrl)
        if (!opened) onOpenAttach()
    }
    val canOpenAgent = remoteControlUrl != null || attachSupported
    val hasSummary = whatState?.entries?.isNotEmpty() == true
    val section = attentionSection(session)
    val edge = sectionEdgeColor(session)
    // Idle and stopped agents without a ticket recede (spec 1782 A3).
    val faded = (section == "idle" || section == "stopped") && ticketLabel(session) == null
    val now = java.time.OffsetDateTime.now()
    Surface(
        modifier = Modifier.padding(start = (depth * 14).dp).alpha(if (faded) 0.6f else 1f),
        shape = RoundedCornerShape(12.dp),
        color = Panel,
        border = androidx.compose.foundation.BorderStroke(1.dp, Border),
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .drawBehind { drawRect(edge, size = androidx.compose.ui.geometry.Size(3.dp.toPx(), size.height)) }
                .padding(start = 3.dp),
        ) {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .clickable { if (canOpenAgent) openAgent() else onToggleExpanded() }
                    .padding(start = 12.dp, end = 4.dp, top = 10.dp, bottom = 10.dp),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Column(modifier = Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(3.dp)) {
                    Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                        Text(
                            text = sessionDisplayName(session),
                            style = MaterialTheme.typography.titleSmall,
                            fontWeight = FontWeight.SemiBold,
                            color = MaterialTheme.colorScheme.onSurface,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                            modifier = Modifier.weight(1f, fill = false),
                        )
                        Tag(providerTag(session.provider), providerTint(session.provider))
                        if (session.isMaintainer) Tag("MAINTAINER", Cyan)
                        if (followed) {
                            Icon(Icons.Rounded.NotificationsActive, contentDescription = "Following", tint = Amber, modifier = Modifier.size(16.dp))
                        }
                    }
                    if (rowState.showTitles) ticketTitle(session)?.let { title ->
                        Text(
                            text = title,
                            style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.onSurface.copy(alpha = 0.78f),
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                    val facts = rowFactsLine(session, now)
                    val jobsText = session.facts?.jobs?.text
                    Text(
                        text = buildAnnotatedString {
                            if (jobsText != null && facts.endsWith(jobsText)) {
                                append(facts.removeSuffix(jobsText))
                                withStyle(SpanStyle(color = jobsToneColor(session.facts?.jobs?.tone))) { append(jobsText) }
                            } else {
                                append(facts)
                            }
                        },
                        style = MaterialTheme.typography.bodySmall,
                        color = TextSecondary,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                    )
                    val you = youLine(session, now)
                    val finished = finishedLine(session)
                    if (you != null) {
                        Row(verticalAlignment = Alignment.CenterVertically) {
                            val youTone = if (session.facts?.you?.kind == "blocked") Rose else Fuchsia
                            Text(you, style = MaterialTheme.typography.bodySmall, color = youTone, maxLines = 2, overflow = TextOverflow.Ellipsis, modifier = Modifier.weight(1f))
                            if (session.facts?.you?.dismissible == true) {
                                Text(
                                    "✓",
                                    color = Fuchsia,
                                    style = MaterialTheme.typography.titleSmall,
                                    fontWeight = FontWeight.Bold,
                                    modifier = Modifier
                                        .padding(start = 8.dp)
                                        .clip(RoundedCornerShape(4.dp))
                                        .background(Fuchsia.copy(alpha = 0.16f))
                                        .clickable(onClickLabel = "Mark answered") { actions.onAnswered(session) }
                                        .padding(horizontal = 10.dp, vertical = 4.dp),
                                )
                            }
                        }
                    } else if (finished != null) {
                        Text(finished, style = MaterialTheme.typography.bodySmall, color = Cyan, maxLines = 2, overflow = TextOverflow.Ellipsis, modifier = Modifier.weight(1f))
                        if (!isStoppedSession(session)) androidx.compose.material3.TextButton(onClick = retire) { Text("Retire") }
                    }
                }
                Row(verticalAlignment = Alignment.CenterVertically) {
                    if (remoteControlUrl != null) {
                        IconButton(onClick = openAgent) {
                            Icon(Icons.AutoMirrored.Rounded.OpenInNew, contentDescription = remoteControlLabel, tint = Emerald)
                        }
                    } else if (attachSupported) {
                        IconButton(onClick = onOpenAttach) {
                            Icon(Icons.Rounded.Terminal, contentDescription = "Attach", tint = Emerald)
                        }
                    }
                    IconButton(onClick = onToggleExpanded) {
                        Icon(
                            if (expanded) Icons.Rounded.UnfoldLess else Icons.Rounded.UnfoldMore,
                            contentDescription = if (expanded) "Collapse" else "Expand",
                            tint = TextSecondary,
                        )
                    }
                }
            }

            if (expanded) {
                HorizontalDivider(color = Border)
                Column(modifier = Modifier.fillMaxWidth().padding(12.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                    statusSummary(session)?.let { status ->
                        Text(status, style = MaterialTheme.typography.bodySmall, color = Cyan, maxLines = 3, overflow = TextOverflow.Ellipsis)
                    }
                    if (session.handoff != null || session.contextPercent != null || detail?.contextPercentage != null) {
                        li.rajeshgo.sm.ui.handoff.ContextHandoffStatus(session, session.contextPercent ?: detail?.contextPercentage)
                    }
                    Text(
                        text = buildString {
                            if (parentLabel != "-") append("Parent $parentLabel • ")
                            append(lastSummary(session))
                            append(" • ")
                            append(formatAge(session.lastActivity, session.activityState))
                        },
                        style = MaterialTheme.typography.bodySmall,
                        color = TextMuted,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                    )
                    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                        StatusChip(label = projectedStatusLabel(session), tint = statusTint(session))
                        StatusChip(label = providerTag(session.provider), tint = providerTint(session.provider))
                        if (session.role != null) StatusChip(label = session.role, tint = Violet)
                    }
                    var actionsExpanded by remember { mutableStateOf(false) }
                    FlowRow(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(8.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                        if (remoteControlUrl != null) {
                            ActionPill(label = remoteControlLabel, icon = Icons.AutoMirrored.Rounded.OpenInNew, onClick = openAgent, tint = Emerald)
                        }
                        if (attachSupported) {
                            ActionPill(label = "Open terminal", icon = Icons.Rounded.Terminal, onClick = onOpenAttach, tint = Emerald)
                        }
                        if (!isStoppedSession(session)) androidx.compose.material3.TextButton(onClick = retire) { Text("Retire", color = Rose) }
                        if (!isStoppedSession(session)) androidx.compose.material3.TextButton(onClick = { showHandoff = true }) { Text("Hand off…") }
                        Box {
                            IconButton(onClick = { actionsExpanded = true }) { Icon(Icons.Rounded.MoreVert, "Agent actions", tint = TextSecondary) }
                            DropdownMenu(actionsExpanded, { actionsExpanded = false }) {
                                if (!isStoppedSession(session)) DropdownMenuItem(text = { Text("Hand off now") }, onClick = { actionsExpanded = false; showHandoffNow = true })
                                if (supportsSessionCloning(session.provider)) DropdownMenuItem(text = { Text("Clone") }, onClick = { actionsExpanded = false; onClone() })
                                if (remoteControlUrl != null && attachSupported) DropdownMenuItem(text = { Text("Open terminal") }, onClick = { actionsExpanded = false; onOpenAttach() })
                                if (attachSupported) DropdownMenuItem(text = { Text("Copy attach command") }, onClick = { actionsExpanded = false; onCopyAttach() })
                                if (telegramLink(session) != null) DropdownMenuItem(text = { Text("Open in Telegram") }, onClick = { actionsExpanded = false; onOpenTelegram() })
                                if (followed) {
                                    DropdownMenuItem(text = { Text("Unfollow") }, onClick = { actionsExpanded = false; follow.onUnfollow(session) })
                                } else {
                                    DropdownMenuItem(text = { Text("Follow") }, enabled = !isStoppedSession(session), onClick = { actionsExpanded = false; follow.onFollow(session) })
                                }
                            }
                        }
                    }
                    session.facts?.finished?.text?.takeIf { it.isNotBlank() }?.let { message ->
                        Text("Last turn", style = MaterialTheme.typography.titleSmall)
                        MarkdownText(message)
                    }
                    AgentWorkSections(session, onOpenPage, follow)
                    if (hasSummary || whatState?.status?.let { it != "idle" } == true) {
                        AgentDisclosure("Summary", relativeSummaryAge(whatState?.entries?.lastOrNull()?.createdAt)) {
                            whatState?.let { WhatSummarySection(it, onUpdateWhat, onRegenerateWhat) }
                        }
                    } else {
                        TextButton(onClick = onWhat) { Text("Summarize progress") }
                    }
                    val activity = detail?.actionLines.orEmpty().filterNot { it == "-" || it.startsWith("n/a") }
                    if (activity.isNotEmpty()) AgentDisclosure("Recent activity", "${activity.size} recent actions") {
                        activity.forEach { ActivityDetail(it, null, TextSecondary) }
                    }
                    AgentDisclosure("Session details", listOfNotNull(session.model, session.reasoningEffort?.let { "$it effort" }).joinToString(" · ").ifBlank { session.provider ?: "Claude" }) {
                        ActivityDetail("Workspace", session.workingDir, TextSecondary)
                        ActivityDetail("Session ID", session.id, TextMuted)
                        session.pendingAdoptionProposals.filter { (it.status ?: "pending") == "pending" }.forEach {
                            ActivityDetail("Adoption request", "From ${it.proposerName ?: it.proposerSessionId ?: "another agent"}", Violet)
                        }
                        detail?.lastError?.let { ActivityDetail("Attention needed", it, Rose) }
                    }
                    AgentDisclosure("Terminal preview", "View recent output") {
                        Text(detail?.tailLines?.joinToString("\n") ?: "Loading output…", style = MaterialTheme.typography.bodySmall, color = TextSecondary, fontFamily = FontFamily.Monospace)
                    }
                    if (session.mobileTerminal?.supported == false && session.termuxAttach?.supported != true) {
                        StatusChip(label = session.mobileTerminal.reason ?: "mobile attach unavailable", tint = TextMuted)
                    } else if (session.termuxAttach?.supported == false && session.mobileTerminal?.supported != true) {
                        StatusChip(label = session.termuxAttach.reason ?: "attach unavailable", tint = TextMuted)
                    }
                }
            }
        }
    }
}

@Composable
private fun AgentDisclosure(title: String, subtitle: String, content: @Composable () -> Unit) {
    var open by remember { mutableStateOf(false) }
    Surface(color = Panel, shape = RoundedCornerShape(10.dp)) {
        Column {
            Row(Modifier.fillMaxWidth().clickable { open = !open }.padding(12.dp), verticalAlignment = Alignment.CenterVertically) {
                Column(Modifier.weight(1f)) {
                    Text(title, style = MaterialTheme.typography.titleSmall, color = TextSecondary)
                    Text(subtitle, style = MaterialTheme.typography.bodySmall, color = TextMuted, maxLines = 1, overflow = TextOverflow.Ellipsis)
                }
                Icon(if (open) Icons.Rounded.UnfoldLess else Icons.Rounded.UnfoldMore, if (open) "Hide $title" else "Show $title", tint = TextMuted)
            }
            if (open) Column(Modifier.fillMaxWidth().padding(horizontal = 12.dp).padding(bottom = 12.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) { content() }
        }
    }
}

/** Follow state and actions for agents and queue jobs (sm#1569). */
private class FollowUi(
    val followedSessionIds: Set<String>,
    val followedJobIds: Set<String>,
    val onFollow: (ClientSession) -> Unit,
    val onUnfollow: (ClientSession) -> Unit,
    val onToggleJob: (SessionJob) -> Unit,
)

/** A queued or running job with a bell: outline when not followed, filled when followed. */
@Composable
private fun FollowableJobDetail(job: SessionJob, detail: String?, follow: FollowUi) {
    val followed = job.id in follow.followedJobIds
    Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
        Box(Modifier.weight(1f)) {
            ActivityDetail(job.label, detail, if (job.state == "running") Emerald else Amber)
        }
        IconButton(onClick = { follow.onToggleJob(job) }) {
            Icon(
                if (followed) Icons.Rounded.Notifications else Icons.Rounded.NotificationsNone,
                contentDescription = if (followed) "Unfollow ${job.label}" else "Follow ${job.label}",
                tint = if (followed) Amber else TextMuted,
            )
        }
    }
}

@Composable
private fun FollowDialog(session: ClientSession, ownerName: String, onDismiss: () -> Unit, onFollow: (String) -> Unit) {
    var message by remember(session.id) { mutableStateOf(defaultFollowMessage(ownerName)) }
    var edited by remember(session.id) { mutableStateOf(false) }
    // The owner's name can arrive after the dialog opens; refresh the
    // default draft then, but never text the owner has changed.
    LaunchedEffect(ownerName) { if (!edited) message = defaultFollowMessage(ownerName) }
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text("Follow ${sessionDisplayName(session)}") },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                OutlinedTextField(
                    value = message,
                    onValueChange = { message = it; edited = true },
                    modifier = Modifier.fillMaxWidth(),
                    minLines = 5,
                    maxLines = 10,
                    label = { Text("Message to the agent") },
                )
                Text(
                    "Clear the message to follow without telling the agent",
                    style = MaterialTheme.typography.bodySmall,
                    color = TextMuted,
                )
            }
        },
        confirmButton = { TextButton(onClick = { onFollow(message) }) { Text("Follow") } },
        dismissButton = { TextButton(onClick = onDismiss) { Text("Cancel") } },
    )
}

@Composable
private fun ActivityDetail(title: String, detail: String?, tint: Color) {
    Row(horizontalArrangement = Arrangement.spacedBy(10.dp)) {
        Box(Modifier.padding(top = 6.dp).size(6.dp).background(tint, CircleShape))
        Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
            Text(title, style = MaterialTheme.typography.bodyMedium, color = tint)
            detail?.takeIf { it.isNotBlank() }?.let { Text(it, style = MaterialTheme.typography.bodySmall, color = TextMuted) }
        }
    }
}

@Composable
private fun AgentWorkSections(session: ClientSession, onOpenPage: (ReaderPage) -> Unit, follow: FollowUi) {
    val claims = workClaims(session.obligations?.claims.orEmpty())
    if (claims.isNotEmpty()) WorkLine(claims, onOpenPage)
    val messages = session.obligations?.messages.orEmpty()
    if (messages.isNotEmpty()) {
        Surface(color = Fuchsia.copy(alpha = 0.06f), shape = RoundedCornerShape(10.dp)) {
            Column(Modifier.fillMaxWidth().padding(vertical = 8.dp)) {
                Text("Messages", style = MaterialTheme.typography.titleSmall, color = Fuchsia, modifier = Modifier.padding(horizontal = 14.dp, vertical = 6.dp))
                messages.forEach { message -> MessageRow(message, onClick = { onOpenPage(messageReaderPage(message)) }) }
            }
        }
    }
    val docs = session.obligations?.docs.orEmpty()
    if (docs.isNotEmpty()) {
        Surface(color = Emerald.copy(alpha = 0.06f), shape = RoundedCornerShape(10.dp)) {
            Column(Modifier.fillMaxWidth().padding(vertical = 8.dp)) {
                Text("Docs", style = MaterialTheme.typography.titleSmall, color = Emerald, modifier = Modifier.padding(horizontal = 14.dp, vertical = 6.dp))
                docs.forEach { doc -> DocRow(doc, onClick = { onOpenPage(docReaderPage(doc)) }) }
            }
        }
    }
    val waiting = session.obligations?.waitingOn.orEmpty()
    val reviews = waiting.filter { it.kind == "review" }
    val reviewHistory = session.obligations?.reviewHistory.orEmpty()
    if (reviews.isNotEmpty() || reviewHistory.isNotEmpty()) {
        Surface(color = Violet.copy(alpha = 0.07f), shape = RoundedCornerShape(10.dp)) {
            Column(Modifier.fillMaxWidth().padding(14.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                Text("Reviews", style = MaterialTheme.typography.titleSmall, color = Violet)
                if (reviews.isEmpty()) Text("No reviews pending", style = MaterialTheme.typography.bodySmall, color = TextMuted)
                reviews.forEach { review ->
                    ActivityDetail("Waiting for ${review.label}", "${review.state.replace('_', ' ')} · ${relativeSummaryAge(review.since)}", Violet)
                    if (review.lastError != null) AgentDisclosure("Review check needs attention", "View details") {
                        Text(review.lastError, style = MaterialTheme.typography.bodySmall, color = Amber)
                    }
                }
                if (reviewHistory.isNotEmpty()) AgentDisclosure("Review history", "${reviewHistory.sumOf { it.landedCount }} reviews received · ${reviewHistory.size} pull requests") {
                    reviewHistory.forEach { review ->
                        ActivityDetail("${review.repo.substringAfterLast('/')} #${review.prNumber}", "${review.landedCount} received · ${review.landedRequestedByAgent} of ${review.requestedByAgent} requested by this agent received", Violet)
                    }
                }
            }
        }
    }
    if (session.backgroundJobs.isNotEmpty()) {
        Surface(color = Cyan.copy(alpha = 0.06f), shape = RoundedCornerShape(10.dp)) {
            Column(Modifier.fillMaxWidth().padding(14.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                Text("Running in the background", style = MaterialTheme.typography.titleSmall, color = Cyan)
                session.backgroundJobs.forEach { job ->
                    Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                        Text(
                            job.command,
                            fontFamily = FontFamily.Monospace,
                            style = MaterialTheme.typography.bodySmall,
                            maxLines = 2,
                            overflow = TextOverflow.Ellipsis,
                        )
                        Text(backgroundJobLine(job), style = MaterialTheme.typography.bodySmall, color = TextSecondary)
                    }
                }
            }
        }
    }
    val activeJobs = session.jobs.filter { it.state in listOf("pending", "running") }
    if (waiting.any { it.kind != "review" } || activeJobs.isNotEmpty()) {
        Surface(color = Cyan.copy(alpha = 0.06f), shape = RoundedCornerShape(10.dp)) {
            Column(Modifier.fillMaxWidth().padding(14.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                Text(if (isWaitingForResult(session)) "Waiting for results" else "In progress", style = MaterialTheme.typography.titleSmall, color = Cyan)
                activeJobs.take(2).forEach { job ->
                    FollowableJobDetail(job, jobSummary(job).removePrefix("${job.label} · "), follow)
                }
                if (activeJobs.size > 2 || activeJobs.any { it.holding?.detail != null }) {
                    AgentDisclosure(if (activeJobs.size > 2) "All ${activeJobs.size} jobs" else "Queue details", "${activeJobs.count { it.state == "running" }} running · ${activeJobs.count { it.state == "pending" }} queued") {
                        activeJobs.forEach { job ->
                            FollowableJobDetail(job, listOfNotNull(jobSummary(job).removePrefix("${job.label} · "), job.holding?.detail).distinct().joinToString("\n"), follow)
                        }
                    }
                }
                waiting.filter { it.kind != "review" && (it.kind != "queue_job" || activeJobs.isEmpty()) }.forEach { wait ->
                    ActivityDetail(wait.label, listOf(wait.state.replace('_', ' '), ageFromIso(wait.since)).filter { it.isNotBlank() }.joinToString(" · "), Cyan)
                    if (wait.lastError != null || wait.lastPolledAt != null) AgentDisclosure("Check details", wait.lastPolledAt?.let { "Last checked ${ageFromIso(it)} ago" } ?: "Check needs attention") {
                        Text(wait.lastError ?: "Waiting for the next result.", style = MaterialTheme.typography.bodySmall, color = if (wait.lastError != null) Amber else TextSecondary)
                    }
                }
            }
        }
    }
    val finished = session.jobs.filter { it.state !in listOf("pending", "running") }
    if (finished.isNotEmpty()) AgentDisclosure("Recent job history", "${finished.size} finished jobs") {
        finished.forEach { job -> ActivityDetail(job.label, jobSummary(job).removePrefix("${job.label} · "), if (job.exitCode == null || job.exitCode == 0) TextSecondary else Rose) }
    }
}

/** "Work  Ticket #1452 · PR #1470": each claim opens its ticket page in the reader. */
@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun WorkLine(claims: List<SessionClaim>, onOpenPage: (ReaderPage) -> Unit) {
    val withRepo = claims.map { it.repo }.distinct().size > 1
    Surface(color = Cyan.copy(alpha = 0.06f), shape = RoundedCornerShape(10.dp)) {
        Row(
            modifier = Modifier.fillMaxWidth().padding(horizontal = 14.dp, vertical = 4.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            Text("Work", style = MaterialTheme.typography.titleSmall, color = Cyan)
            FlowRow(verticalArrangement = Arrangement.Center) {
                claims.forEachIndexed { index, claim ->
                    if (index > 0) Text(" · ", style = MaterialTheme.typography.bodyMedium, color = TextMuted, modifier = Modifier.padding(vertical = 8.dp))
                    val label = workClaimLabel(claim, withRepo)
                    Text(
                        text = label,
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.onSurface,
                        fontFamily = FontFamily.Monospace,
                        textDecoration = TextDecoration.Underline,
                        modifier = Modifier
                            .clickable { onOpenPage(ownerReaderPage(claim.title.ifBlank { label }, claimHistoryPath(claim))) }
                            .padding(vertical = 8.dp),
                    )
                }
            }
        }
    }
}

/** One message the agent sent the owner: title, state chip, age (sm#1580). */
@Composable
private fun MessageRow(message: SessionMessage, onClick: () -> Unit) {
    Row(
        modifier = Modifier.fillMaxWidth().clickable(onClick = onClick).padding(horizontal = 14.dp, vertical = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Text(message.title.ifBlank { "Message" }, style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurface, maxLines = 2, overflow = TextOverflow.Ellipsis)
            Text("Sent ${relativeSummaryAge(message.createdAt).replaceFirstChar { it.lowercaseChar() }}", style = MaterialTheme.typography.bodySmall, color = TextMuted, maxLines = 1)
        }
        StatusChip(label = messageStateLabel(message.state), tint = messageStateTint(message.state))
    }
}

private fun messageStateTint(state: String): Color = when (state) {
    "needs_you" -> Fuchsia
    "new" -> Cyan
    "replied" -> Emerald
    else -> TextMuted
}

@Composable
private fun DocRow(doc: SessionDoc, onClick: () -> Unit) {
    Row(
        modifier = Modifier.fillMaxWidth().clickable(onClick = onClick).padding(horizontal = 14.dp, vertical = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Text(doc.title.ifBlank { docDisplayName(doc) }, style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurface, maxLines = 2, overflow = TextOverflow.Ellipsis)
            Text("Published ${relativeSummaryAge(doc.publishedAt).replaceFirstChar { it.lowercaseChar() }}", style = MaterialTheme.typography.bodySmall, color = TextMuted, maxLines = 1)
            if (doc.reviewUndelivered) Text("Review not delivered: author retired", style = MaterialTheme.typography.bodySmall, color = Amber, maxLines = 1)
            if (doc.sharedWith > 0) Text("Shared with ${doc.sharedWith}", style = MaterialTheme.typography.bodySmall, color = Cyan, maxLines = 1)
        }
        StatusChip(label = docStateLabel(doc.state), tint = docStateTint(doc.state))
    }
}

private fun docStateTint(state: String): Color = when (state) {
    "new" -> Cyan
    "updated" -> Amber
    "review_requested" -> Fuchsia
    "reviewed" -> Emerald
    else -> TextMuted
}

@Composable
private fun WhatSummarySection(
    state: WhatUiState,
    onUpdate: () -> Unit,
    onRegenerate: () -> Unit,
) {
    val busy = state.status == "pending" || state.status == "running"
    HorizontalDivider(color = Border)
    Column(
        modifier = Modifier.fillMaxWidth(),
        verticalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Row(
            modifier = Modifier.fillMaxWidth(),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.SpaceBetween,
        ) {
            Text(
                text = "Summary",
                style = MaterialTheme.typography.titleMedium,
                color = MaterialTheme.colorScheme.onSurface,
            )
            if (busy) {
                StatusChip(
                    label = if (state.activeMode == WhatRequestMode.Update) "updating" else "summarizing",
                    tint = Cyan,
                )
            }
        }

        state.entries.forEachIndexed { index, entry ->
            if (index > 0) {
                HorizontalDivider(color = Border)
            }
            Text(
                text = "${if (entry.isUpdate) "Update" else "Summary"} · ${relativeSummaryAge(entry.createdAt)}",
                style = MaterialTheme.typography.labelMedium, color = TextMuted,
            )
            MarkdownText(entry.markdown)
        }

        if (busy) {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                CircularProgressIndicator(
                    modifier = Modifier.size(18.dp),
                    strokeWidth = 2.dp,
                    color = Cyan,
                )
                Text(
                    text = if (state.activeMode == WhatRequestMode.Update) {
                        "Checking what changed..."
                    } else {
                        "Generating a fresh summary..."
                    },
                    color = TextSecondary,
                    style = MaterialTheme.typography.bodySmall,
                )
            }
        }

        state.error?.takeIf { state.status == "failed" || state.status == "timed_out" }?.let { error ->
            Text(
                text = error,
                color = Rose,
                style = MaterialTheme.typography.bodySmall,
            )
        }

        if (!busy) {
            Row(
                modifier = Modifier.horizontalScroll(rememberScrollState()),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                if (state.entries.isNotEmpty()) {
                    ActionPill(
                        label = "Update",
                        icon = Icons.Rounded.Refresh,
                        onClick = onUpdate,
                        tint = Cyan,
                    )
                }
                ActionPill(
                    label = if (state.entries.isEmpty()) "Try again" else "Regenerate",
                    icon = Icons.Rounded.RestartAlt,
                    onClick = onRegenerate,
                    tint = Violet,
                )
            }
        }
    }
}

@Composable
internal fun MarkdownText(markdown: String, richLinks: Boolean = false) {
    val context = androidx.compose.ui.platform.LocalContext.current
    val markwon = remember(context, richLinks) {
        io.noties.markwon.Markwon.builder(context).apply {
            if (richLinks) {
                usePlugin(io.noties.markwon.linkify.LinkifyPlugin.create(android.text.util.Linkify.WEB_URLS))
                usePlugin(io.noties.markwon.ext.tables.TablePlugin.create(context))
                usePlugin(io.noties.markwon.movement.MovementMethodPlugin.create(io.noties.markwon.ext.tables.TableAwareMovementMethod.create()))
            }
        }.build()
    }
    val textColor = MaterialTheme.colorScheme.onSurface.toArgb()
    val linkColor = Cyan.toArgb()
    androidx.compose.ui.viewinterop.AndroidView(
        modifier = Modifier.fillMaxWidth(),
        factory = { viewContext ->
            android.widget.TextView(viewContext).apply {
                setTextIsSelectable(true)
                movementMethod = android.text.method.LinkMovementMethod.getInstance()
                setLineSpacing(0f, 1.15f)
                setPadding(0, 0, 0, 0)
                textSize = 15f
            }
        },
        update = { textView ->
            textView.setTextColor(textColor)
            textView.setLinkTextColor(linkColor)
            markwon.setMarkdown(textView, markdown)
        },
    )
}

/** A 4 dp tag with a faint tint, as on the Board and Inbox (spec 1782 J1). */
@Composable
private fun Tag(label: String, tint: Color) {
    Text(
        label,
        color = tint,
        style = MaterialTheme.typography.labelSmall,
        fontWeight = FontWeight.Bold,
        maxLines = 1,
        modifier = Modifier
            .background(tint.copy(alpha = 0.16f), RoundedCornerShape(4.dp))
            .padding(horizontal = 5.dp, vertical = 1.dp),
    )
}

@Composable
private fun StatusChip(label: String, tint: Color) = Tag(label, tint)

@Composable
private fun ActionPill(label: String, icon: androidx.compose.ui.graphics.vector.ImageVector, onClick: () -> Unit, tint: Color = Emerald) {
    AssistChip(
        onClick = onClick,
        label = { Text(label, maxLines = 1) },
        leadingIcon = { Icon(icon, contentDescription = null, tint = tint) },
        colors = AssistChipDefaults.assistChipColors(containerColor = PanelMuted, labelColor = MaterialTheme.colorScheme.onSurface),
        border = AssistChipDefaults.assistChipBorder(enabled = true, borderColor = tint.copy(alpha = 0.32f)),
    )
}

@Composable
private fun EmptyState(query: String, filter: String) {
    Card(colors = CardDefaults.cardColors(containerColor = Panel), border = androidx.compose.foundation.BorderStroke(1.dp, Border)) {
        Column(modifier = Modifier.fillMaxWidth().padding(32.dp), horizontalAlignment = Alignment.CenterHorizontally) {
            Text("No sessions matched", style = MaterialTheme.typography.titleLarge, color = MaterialTheme.colorScheme.onSurface)
            Spacer(Modifier.height(8.dp))
            Text(
                text = if (query.isNotBlank() || filter != "all") "Adjust the filter or search query." else "Waiting for session-manager to report sessions.",
                style = MaterialTheme.typography.bodyMedium,
                color = TextSecondary,
            )
        }
    }
}

private fun telegramLink(session: ClientSession): String? {
    val chatId = session.telegramChatId ?: return null
    val threadId = session.telegramThreadId ?: return null
    val normalizedChatId = chatId.toString().removePrefix("-").removePrefix("100")
    return "https://t.me/c/$normalizedChatId/$threadId"
}

private enum class TreeSlice {
    Active,
    Idle,
}

private fun nodeMatchesSlice(node: WatchSessionNode, slice: TreeSlice): Boolean {
    return when (slice) {
        TreeSlice.Active -> hasActiveBranch(node)
        TreeSlice.Idle -> hasIdleBranch(node)
    }
}

private fun shouldRenderNode(node: WatchSessionNode, slice: TreeSlice): Boolean {
    return when (slice) {
        TreeSlice.Active -> hasActiveBranch(node)
        TreeSlice.Idle -> !isActiveSession(node.session) && hasIdleBranch(node)
    }
}

private fun sliceSections(sections: List<WatchSection>, slice: TreeSlice): List<WatchSection> {
    return sections.mapNotNull { section ->
        val roots = section.roots
            .filter { nodeMatchesSlice(it, slice) }
            .sortedWith(
                compareByDescending<WatchSessionNode> { nodeSliceFreshness(it, slice) }
                    .thenBy { sessionDisplayName(it.session).lowercase() }
                    .thenBy { it.session.id }
            )
        if (roots.isEmpty()) null else section.copy(roots = roots)
    }.sortedWith(
        compareByDescending<WatchSection> { sectionSliceFreshness(it, slice) }
            .thenBy { it.repoLabel.lowercase() }
            .thenBy { it.repoKey }
    )
}

private fun sectionSliceFreshness(section: WatchSection, slice: TreeSlice): Long {
    return section.roots.maxOfOrNull { nodeSliceFreshness(it, slice) } ?: Long.MIN_VALUE
}

private fun nodeSliceFreshness(node: WatchSessionNode, slice: TreeSlice): Long {
    val ownFreshness = when (slice) {
        TreeSlice.Active -> if (isActiveSession(node.session)) sessionLastActivityEpoch(node.session) else Long.MIN_VALUE
        TreeSlice.Idle -> if (!isActiveSession(node.session)) sessionLastActivityEpoch(node.session) else Long.MIN_VALUE
    }
    val childFreshness = node.sameRepoChildren.maxOfOrNull { nodeSliceFreshness(it, slice) } ?: Long.MIN_VALUE
    val crossRepoFreshness = node.crossRepoGroups
        .flatMap { it.children }
        .maxOfOrNull { nodeSliceFreshness(it, slice) } ?: Long.MIN_VALUE
    return maxOf(ownFreshness, childFreshness, crossRepoFreshness)
}

private fun sessionLastActivityEpoch(session: ClientSession): Long {
    return parseIso(session.lastActivity)?.toEpochSecond() ?: Long.MIN_VALUE
}

private fun statusTint(session: ClientSession): Color = when (sessionVisualState(session)) {
    SessionVisualState.Active -> Emerald
    SessionVisualState.Stopped -> Rose
    SessionVisualState.Inactive -> TextSecondary
}

private fun activityTint(state: String?): Color = when (activityLabel(state)) {
    "working" -> Emerald
    "thinking" -> Cyan
    "background" -> Cyan
    "waiting" -> Amber
    "approve" -> Fuchsia
    "stopped" -> Rose
    else -> TextSecondary
}

internal fun providerTint(provider: String?): Color = when (provider) {
    "codex-fork" -> Cyan
    "claude" -> Fuchsia
    "agy" -> Emerald
    "codex-app", "opencode" -> Violet
    else -> TextSecondary
}

@Composable
private fun relativeSummaryAge(timestamp: String?): String {
    var now by remember { mutableStateOf(java.time.OffsetDateTime.now()) }
    LaunchedEffect(timestamp) {
        while (true) { now = java.time.OffsetDateTime.now(); kotlinx.coroutines.delay(60_000) }
    }
    return summaryAgeLabel(timestamp, now)
}

/** Remote Control link for a live session (Claude or Antigravity), or null when the terminal is the only way in. */
internal fun remoteControlUrl(session: ClientSession): String? =
    session.remoteControl?.url?.takeIf {
        it.startsWith("https://claude.ai/code/") || it.startsWith("https://antigravity.google.com/r/")
    }

internal fun remoteControlLabel(session: ClientSession): String =
    if (session.remoteControl?.provider == "agy" || session.remoteControl?.url?.startsWith("https://antigravity.google.com/r/") == true) {
        "Open in Antigravity"
    } else {
        "Open in Claude"
    }

/** Opens the link (Android hands claude.ai and antigravity.google.com links to their apps/PWA); false if nothing could open it. */
private fun openRemoteControl(context: android.content.Context, url: String): Boolean =
    runCatching {
        context.startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(url)).apply {
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        })
    }.isSuccess
