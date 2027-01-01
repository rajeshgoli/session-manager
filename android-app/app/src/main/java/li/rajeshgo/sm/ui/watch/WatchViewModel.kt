package li.rajeshgo.sm.ui.watch

import android.app.Application
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import okhttp3.Response
import okhttp3.WebSocket
import okhttp3.WebSocketListener
import org.json.JSONObject
import java.util.UUID
import li.rajeshgo.sm.data.model.ClientBootstrapResponse
import li.rajeshgo.sm.data.model.ClientSession
import li.rajeshgo.sm.data.model.SessionDetail
import li.rajeshgo.sm.data.model.SessionJob
import li.rajeshgo.sm.data.repository.ScreenCache
import li.rajeshgo.sm.data.repository.SessionManagerAuthException
import li.rajeshgo.sm.data.repository.SessionManagerBackendUnavailableException
import li.rajeshgo.sm.data.repository.SessionManagerRepository
import li.rajeshgo.sm.data.repository.SessionManagerTransientException
import li.rajeshgo.sm.data.repository.SettingsRepository
import li.rajeshgo.sm.data.security.DeviceKeyManager
import li.rajeshgo.sm.push.FollowPush

data class TerminalUiState(
    val sessionId: String,
    val title: String,
    val provider: String? = null,
    val status: String = "connecting",
    val rendererCols: Int = 0,
    val rendererRows: Int = 0,
    val rendererStatus: String = "renderer loading",
    val rendererLastAckSequence: Long = 0L,
    val rendererError: String? = null,
    val outputFrameCount: Int = 0,
    val outputByteCount: Long = 0L,
    val outputFrames: List<TerminalOutputFrame> = emptyList(),
    val outputSequence: Long = 0L,
    val copyBuffer: String = "",
    val inputDraft: String = "",
    val connectionGeneration: Int = 0,
    val error: String? = null,
) {
    /** Keep every byte until xterm has parsed it; ANSI frames are not snapshots. */
    fun enqueueOutput(frame: TerminalOutputFrame): TerminalUiState = copy(
        outputFrames = outputFrames + frame,
        outputSequence = frame.sequence,
    )

    fun acknowledgeOutput(sequence: Long): TerminalUiState {
        val acknowledged = sequence.coerceAtMost(outputSequence)
        return copy(
            outputFrames = outputFrames.filter { it.sequence > acknowledged },
            rendererLastAckSequence = maxOf(rendererLastAckSequence, acknowledged),
        )
    }
}

data class TerminalOutputFrame(
    val sequence: Long,
    val data: String,
    val encoding: String = "text",
    val serverSequence: Long? = null,
    val retainedChars: Int = 0,
)

data class WatchUiState(
    val serverUrl: String = "",
    val userEmail: String = "",
    val bootstrap: ClientBootstrapResponse? = null,
    val sessions: List<ClientSession> = emptyList(),
    val expandedSessionIds: Set<String> = emptySet(),
    val detailsBySessionId: Map<String, SessionDetail> = emptyMap(),
    val whatBySessionId: Map<String, WhatUiState> = emptyMap(),
    val loading: Boolean = true,
    val refreshing: Boolean = false,
    /** Showing the last agents from [ScreenCache] while the first read runs (spec 1782 J5). */
    val revalidating: Boolean = false,
    val studioSshEnabled: Boolean = false,
    val studioSshStatus: String = "off",
    val studioSshHost: String = "",
    val studioSshBusy: Boolean = false,
    val studioSshError: String? = null,
    val terminal: TerminalUiState? = null,
    val shellSetupId: String? = null,
    val shellHasExistingKey: Boolean = false,
    val shellAttachStatus: String? = null,
    val shellAttachError: String? = null,
    val lastSync: String? = null,
    val error: String? = null,
    /** Agents and queue jobs the owner follows (sm#1569). */
    val followedSessionIds: Set<String> = emptySet(),
    val followedJobIds: Set<String> = emptySet(),
    val pushConfigured: Boolean = false,
    /** How sm names the owner (`owner_name`, sm#1580). */
    val ownerName: String = DEFAULT_OWNER_NAME,
)

class WatchViewModel(application: Application, private val savedState: androidx.lifecycle.SavedStateHandle) : AndroidViewModel(application) {

    private val settingsRepository = SettingsRepository(application)
    private val sessionRepository = SessionManagerRepository(settingsRepository)
    private val deviceKeyManager = DeviceKeyManager(application)
    private val termuxSetup = application.getSharedPreferences("termux-setup", android.content.Context.MODE_PRIVATE)
    private var refreshJob: Job? = null
    private val whatRequestJobs = mutableMapOf<String, Job>()
    // Bumped on every Studio SSH toggle so status reads that began before the
    // latest toggle can be discarded instead of applying stale pre-toggle data.
    private var studioSshStatusGeneration = 0
    private var terminalSocket: WebSocket? = null
    private var terminalWriter: TerminalFrameWriter? = null
    private var terminalReconnect: (() -> Unit)? = null
    private var terminalReconnectJob: Job? = null
    private var terminalForeground = true
    private var terminalConnectionGeneration = 0
    private var terminalAttachToken: String? = null
    private var pendingTerminalResize: Pair<Int, Int>? = null

    private val _uiState = MutableStateFlow(
        ScreenCache.watch.let { cached ->
            WatchUiState(sessions = cached.orEmpty(), loading = cached == null, revalidating = cached != null)
        },
    )
    val uiState: StateFlow<WatchUiState> = _uiState

    /** Server URL, bearer token and device certificate for the doc reader; null when signed out. */
    suspend fun docReaderAuth(): DocReaderAuth? = loadDocReaderAuth(settingsRepository)

    init {
        viewModelScope.launch {
            val persistedWhat = settingsRepository.loadWhatSummaries()
                .associate { summary -> summary.targetSessionId to summary.toUiState() }
            _uiState.value = _uiState.value.copy(whatBySessionId = persistedWhat)
            val serverUrl = settingsRepository.serverUrl.first()
            val accessToken = settingsRepository.accessToken.first()
            val userEmail = settingsRepository.userEmail.first()
            if (serverUrl.isBlank() || accessToken.isBlank()) {
                _uiState.value = _uiState.value.copy(loading = false, userEmail = userEmail)
                return@launch
            }
            val bootstrap = runCatching { sessionRepository.fetchBootstrap(serverUrl) }.getOrNull()
            _uiState.value = _uiState.value.copy(serverUrl = serverUrl, userEmail = userEmail, bootstrap = bootstrap)
            refresh(initial = true)
            // Every start re-sends the push token: Firebase may have rotated it while the app was closed.
            launch { FollowPush.registerToken(getApplication()) }
        }
    }

    private suspend fun refreshFollows(serverUrl: String, accessToken: String) {
        runCatching { sessionRepository.fetchFollows(serverUrl, accessToken) }
            .onSuccess { response ->
                val active = response.follows.filter { it.isActive }
                _uiState.value = _uiState.value.copy(
                    followedSessionIds = active.filter { it.targetKind == "session" }.map { it.sessionId }.toSet(),
                    followedJobIds = active.mapNotNull { it.jobId }.toSet(),
                    pushConfigured = response.pushConfigured,
                    ownerName = response.ownerName?.trim()?.takeIf { it.isNotEmpty() } ?: DEFAULT_OWNER_NAME,
                )
            }
    }

    private suspend fun signedInOrNull(): Pair<String, String>? {
        val serverUrl = settingsRepository.serverUrl.first()
        val accessToken = settingsRepository.accessToken.first()
        return if (serverUrl.isBlank() || accessToken.isBlank()) null else serverUrl to accessToken
    }

    /** Follows the agent; a non-blank message goes to it as `[sm follow]`. */
    fun followSession(session: ClientSession, message: String, onComplete: (Result<String>) -> Unit) {
        viewModelScope.launch {
            val (serverUrl, accessToken) = signedInOrNull()
                ?: return@launch onComplete(Result.failure(IllegalStateException("Sign in to follow agents")))
            val result = sessionRepository.followSession(serverUrl, accessToken, session.id, message)
            result.onSuccess {
                _uiState.value = _uiState.value.copy(followedSessionIds = _uiState.value.followedSessionIds + session.id)
            }
            onComplete(result.map { "Following ${sessionDisplayName(session)}" })
        }
    }

    fun unfollowSession(session: ClientSession, onComplete: (Result<String>) -> Unit) {
        viewModelScope.launch {
            val (serverUrl, accessToken) = signedInOrNull()
                ?: return@launch onComplete(Result.failure(IllegalStateException("Sign in to follow agents")))
            val result = sessionRepository.unfollowSession(serverUrl, accessToken, session.id)
            result.onSuccess {
                _uiState.value = _uiState.value.copy(followedSessionIds = _uiState.value.followedSessionIds - session.id)
            }
            onComplete(result.map { "Stopped following ${sessionDisplayName(session)}" })
        }
    }

    fun toggleJobFollow(job: SessionJob, onComplete: (Result<String>) -> Unit) {
        viewModelScope.launch {
            val (serverUrl, accessToken) = signedInOrNull()
                ?: return@launch onComplete(Result.failure(IllegalStateException("Sign in to follow jobs")))
            val label = job.label.ifBlank { job.id }
            val followed = job.id in _uiState.value.followedJobIds
            val result = if (followed) {
                sessionRepository.unfollowJob(serverUrl, accessToken, job.id).map { "Stopped following $label" }
            } else {
                sessionRepository.followJob(serverUrl, accessToken, job.id).map { "Following $label" }
            }
            result.onSuccess {
                val ids = _uiState.value.followedJobIds
                _uiState.value = _uiState.value.copy(followedJobIds = if (followed) ids - job.id else ids + job.id)
            }
            onComplete(result)
        }
    }

    override fun onCleared() {
        terminalReconnect = null
        terminalReconnectJob?.cancel()
        whatRequestJobs.values.forEach { it.cancel() }
        whatRequestJobs.clear()
        terminalAttachToken = null
        pendingTerminalResize = null
        terminalSocket?.close(1000, "viewmodel cleared")
        terminalSocket = null
        terminalWriter = null
        super.onCleared()
    }

    // An explicit Open agent may target a retired session, outside the live roster.
    private var openedHistoricalSession: ClientSession? = null

    fun openHistoricalSession(sessionId: String, onError: (String) -> Unit) {
        viewModelScope.launch {
            try {
                val session = sessionRepository.fetchSession(settingsRepository.serverUrl.first(), settingsRepository.accessToken.first(), sessionId)
                openedHistoricalSession = session
                _uiState.value = _uiState.value.copy(sessions = (_uiState.value.sessions + session).distinctBy { it.id })
                expandSession(session)
            } catch (cancel: kotlinx.coroutines.CancellationException) {
                throw cancel
            } catch (error: Exception) {
                onError("Couldn't open this agent. Try again.")
            }
        }
    }

    fun refresh(initial: Boolean = false) {
        if (refreshJob?.isActive == true) {
            return
        }
        refreshJob = viewModelScope.launch {
            try {
                val serverUrl = settingsRepository.serverUrl.first()
                val accessToken = settingsRepository.accessToken.first()
                val userEmail = settingsRepository.userEmail.first()
                if (serverUrl.isBlank() || accessToken.isBlank()) {
                    _uiState.value = _uiState.value.copy(
                        loading = false,
                        refreshing = false,
                        userEmail = userEmail,
                        error = "Sign in to load sessions",
                    )
                    return@launch
                }
                _uiState.value = _uiState.value.copy(loading = initial && _uiState.value.sessions.isEmpty(), refreshing = !initial, error = null)
                val expandedSessionIds = _uiState.value.expandedSessionIds
                runCatching { sessionRepository.fetchSessions(serverUrl, accessToken) }
                    .onSuccess { liveSessions ->
                        val sessions = (liveSessions + listOfNotNull(openedHistoricalSession)).distinctBy { it.id }
                        val sessionIds = sessions.map { it.id }.toSet()
                        val preservedDetails = _uiState.value.detailsBySessionId.filterKeys { it in sessionIds }
                        val preservedWhat = _uiState.value.whatBySessionId.filterKeys { it in sessionIds }
                        _uiState.value = _uiState.value.copy(
                            sessions = sessions,
                            detailsBySessionId = preservedDetails,
                            whatBySessionId = preservedWhat,
                            loading = false,
                            refreshing = false,
                            userEmail = userEmail,
                            lastSync = java.time.OffsetDateTime.now().toString(),
                            error = null,
                        )
                        val restoreId = savedState.get<String>("terminalSessionId")
                        if (_uiState.value.terminal == null && restoreId != null) {
                            sessions.firstOrNull { it.id == restoreId }?.let { openMobileTerminal(it) {} }
                        }
                        openAfterCreateId?.let { id ->
                            sessions.firstOrNull { it.id == id }?.let { created ->
                                openAfterCreateId = null
                                if (_uiState.value.terminal == null && created.mobileTerminal?.supported == true) openMobileTerminal(created) {}
                            }
                        }
                        sessions
                            .filter { it.id in expandedSessionIds && it.id !in preservedDetails }
                            .forEach { loadDetail(it) }
                        refreshFollows(serverUrl, accessToken)
                    }
                    .onFailure { error ->
                        when (error) {
                            is SessionManagerAuthException -> {
                                settingsRepository.clearAuth()
                                _uiState.value = _uiState.value.copy(
                                    loading = false,
                                    refreshing = false,
                                    sessions = emptyList(),
                                    expandedSessionIds = emptySet(),
                                    detailsBySessionId = emptyMap(),
                                    lastSync = null,
                                    userEmail = "",
                                    error = error.message ?: "Session expired. Sign in again.",
                                )
                            }
                            is SessionManagerBackendUnavailableException -> {
                                _uiState.value = _uiState.value.copy(
                                    loading = false,
                                    refreshing = false,
                                    userEmail = userEmail,
                                    error = error.message
                                        ?: "Session Manager backend is unreachable from the ingress host.",
                                )
                            }
                            is SessionManagerTransientException -> {
                                _uiState.value = _uiState.value.copy(
                                    loading = false,
                                    refreshing = false,
                                    userEmail = userEmail,
                                    error = error.message ?: "Server temporarily unavailable. Retrying soon.",
                                )
                            }
                            else -> {
                                _uiState.value = _uiState.value.copy(
                                    loading = false,
                                    refreshing = false,
                                    userEmail = userEmail,
                                    error = error.message ?: "Failed to refresh sessions",
                                )
                            }
                        }
                    }
            } finally {
                refreshJob = null
                _uiState.value = _uiState.value.copy(revalidating = false)
            }
        }
    }

    /**
     * ✓ Answered (spec 1782 C4): the owner answered this agent elsewhere. The row
     * takes the returned facts at once; the next read moves it to its new section.
     */
    fun answerNeedsYou(session: ClientSession, onComplete: (Result<String>) -> Unit) {
        viewModelScope.launch {
            val (serverUrl, accessToken) = signedInOrNull()
                ?: return@launch onComplete(Result.failure(IllegalStateException("Sign in to answer agents")))
            val result = sessionRepository.answerNeedsYou(serverUrl, accessToken, session.id)
            result.onSuccess { facts ->
                _uiState.value = _uiState.value.copy(
                    sessions = _uiState.value.sessions.map { if (it.id == session.id) it.copy(facts = facts ?: it.facts?.copy(you = null)) else it },
                )
                refresh()
            }
            onComplete(result.map { "Marked answered" })
        }
    }

    /** Expands the card without toggling; a follow notification for the agent opens it. */
    fun expandSession(session: ClientSession) {
        if (session.id in _uiState.value.expandedSessionIds) return
        toggleExpanded(session)
    }

    fun toggleExpanded(session: ClientSession) {
        val expanded = _uiState.value.expandedSessionIds.toMutableSet()
        if (!expanded.add(session.id)) {
            expanded.remove(session.id)
        } else if (!_uiState.value.detailsBySessionId.containsKey(session.id)) {
            loadDetail(session)
        }
        _uiState.value = _uiState.value.copy(expandedSessionIds = expanded)
    }

    fun loadDetail(session: ClientSession) {
        if (session.kind == "shell") return
        viewModelScope.launch {
            val serverUrl = settingsRepository.serverUrl.first()
            val accessToken = settingsRepository.accessToken.first()
            if (serverUrl.isBlank() || accessToken.isBlank()) {
                return@launch
            }
            runCatching { sessionRepository.fetchSessionDetail(serverUrl, accessToken, session) }
                .onSuccess { detail ->
                    _uiState.value = _uiState.value.copy(
                        detailsBySessionId = _uiState.value.detailsBySessionId + (session.id to detail)
                    )
                }
                .onFailure { error ->
                    _uiState.value = _uiState.value.copy(
                        detailsBySessionId = _uiState.value.detailsBySessionId + (session.id to SessionDetail(lastError = error.message))
                    )
                }
        }
    }

    fun requestWhat(session: ClientSession) {
        if (whatRequestJobs[session.id]?.isActive == true) {
            return
        }
        val mode = if (_uiState.value.whatBySessionId[session.id]?.entries.isNullOrEmpty()) {
            WhatRequestMode.Full
        } else {
            WhatRequestMode.Update
        }
        startWhatRequest(session, mode)
    }

    fun updateWhat(session: ClientSession) {
        if (whatRequestJobs[session.id]?.isActive != true) {
            startWhatRequest(session, WhatRequestMode.Update)
        }
    }

    fun regenerateWhat(session: ClientSession) {
        whatRequestJobs.remove(session.id)?.cancel()
        startWhatRequest(session, WhatRequestMode.Full)
    }

    private fun startWhatRequest(
        session: ClientSession,
        mode: WhatRequestMode,
    ) {
        val current = _uiState.value.whatBySessionId[session.id]
            ?: WhatUiState(session.id, sessionDisplayName(session))
        val initial = current.copy(
            targetName = sessionDisplayName(session),
            requestId = null,
            status = "pending",
            activeMode = mode,
            createdAt = null,
            finishedAt = null,
            error = null,
        )
        _uiState.value = _uiState.value.copy(
            whatBySessionId = _uiState.value.whatBySessionId + (session.id to initial),
        )

        val job = viewModelScope.launch {
            try {
                val serverUrl = settingsRepository.serverUrl.first()
                val accessToken = settingsRepository.accessToken.first()
                if (serverUrl.isBlank() || accessToken.isBlank()) {
                    updateWhatFailure(session, "Sign in to request a summary")
                    return@launch
                }

                val prompt = if (mode == WhatRequestMode.Update) {
                    buildWhatUpdatePrompt(initial.entries)
                } else {
                    null
                }
                sessionRepository
                    .runWhatRequest(serverUrl, accessToken, session.id, prompt) { record ->
                        updateWhatRecord(session, record)
                    }
                    .getOrElse { error ->
                        if (error is CancellationException) {
                            throw error
                        }
                        updateWhatFailure(session, error.message ?: "Summary request failed")
                        return@launch
                    }
                _uiState.value.whatBySessionId[session.id]
                    ?.takeIf { it.entries.isNotEmpty() }
                    ?.let { settingsRepository.saveWhatSummary(it.toPersisted()) }
            } catch (error: CancellationException) {
                throw error
            } catch (error: Throwable) {
                updateWhatFailure(session, error.message ?: "Unable to refresh summary")
            }
        }
        whatRequestJobs[session.id] = job
        job.invokeOnCompletion {
            if (whatRequestJobs[session.id] === job) {
                whatRequestJobs.remove(session.id)
            }
        }
    }

    private fun updateWhatRecord(
        session: ClientSession,
        record: li.rajeshgo.sm.data.model.WhatRequestRecord,
    ) {
        val current = _uiState.value.whatBySessionId[session.id]
            ?: WhatUiState(session.id, sessionDisplayName(session))
        _uiState.value = _uiState.value.copy(
            whatBySessionId = _uiState.value.whatBySessionId +
                (session.id to current.withRecord(record)),
        )
    }

    private fun updateWhatFailure(session: ClientSession, message: String) {
        val current = _uiState.value.whatBySessionId[session.id]
            ?: WhatUiState(session.id, sessionDisplayName(session))
        _uiState.value = _uiState.value.copy(
            whatBySessionId = _uiState.value.whatBySessionId +
                (session.id to current.copy(status = "failed", activeMode = null, error = message)),
        )
    }

    fun createPlainTerminal(cwd: String, name: String?, onComplete: (Result<Unit>) -> Unit) {
        viewModelScope.launch {
            val result = try {
                val created = sessionRepository.createPlainTerminal(settingsRepository.serverUrl.first(), settingsRepository.accessToken.first(), deviceKeyManager.deviceKeyId(), cwd, name)
                refresh()
                openPlainTerminal(created.id)
                Result.success(Unit)
            } catch (error: CancellationException) { throw error }
            catch (error: Exception) { Result.failure(sessionRepository.classifyWriteFailure(error)) }
            onComplete(result)
        }
    }

    fun openPlainTerminal(id: String) {
        if (_uiState.value.shellAttachStatus != null) return
        viewModelScope.launch {
            _uiState.value = _uiState.value.copy(shellAttachStatus = "Checking Termux setup…", shellAttachError = null)
            try {
                val keys = sessionRepository.deviceSshKeys(settingsRepository.serverUrl.first(), settingsRepository.accessToken.first(), deviceKeyManager.deviceKeyId())
                val configured = termuxSetup.getString("configuredFingerprint", null)
                val active = keys.filter { it.revokedAt == null }
                if (active.none { it.fingerprint == configured }) {
                    _uiState.value = _uiState.value.copy(shellSetupId = id, shellHasExistingKey = active.isNotEmpty())
                } else attachPlainTerminal(id)
            } catch (error: CancellationException) { throw error }
            catch (error: Exception) { _uiState.value = _uiState.value.copy(shellAttachError = error.message ?: "Could not open Termux") }
            finally { _uiState.value = _uiState.value.copy(shellAttachStatus = null) }
        }
    }

    fun dismissShellSetup() { _uiState.value = _uiState.value.copy(shellSetupId = null, shellAttachError = null) }
    fun dismissShellError() { _uiState.value = _uiState.value.copy(shellAttachError = null) }

    fun useExistingShellKey() {
        val id = _uiState.value.shellSetupId ?: return
        if (!_uiState.value.shellHasExistingKey || _uiState.value.shellAttachStatus != null) return
        dismissShellSetup()
        viewModelScope.launch {
            try {
                attachPlainTerminal(id)
            } catch (error: CancellationException) { throw error }
            catch (error: Exception) { _uiState.value = _uiState.value.copy(shellAttachError = error.message ?: "Could not open Termux") }
            finally { _uiState.value = _uiState.value.copy(shellAttachStatus = null) }
        }
    }

    fun setupTermuxShell() {
        val id = _uiState.value.shellSetupId ?: return
        if (_uiState.value.shellAttachStatus != null) return
        viewModelScope.launch {
            _uiState.value = _uiState.value.copy(shellAttachStatus = "Setting up Termux…", shellAttachError = null)
            try {
                val base = settingsRepository.serverUrl.first()
                val token = settingsRepository.accessToken.first()
                val home = sessionRepository.plainTerminalRoute(base, token, id, "home")
                val stdout = li.rajeshgo.sm.util.TermuxCommandResultReceiver.run(
                    getApplication(), li.rajeshgo.sm.util.termuxPrepareKeyScript(home),
                )
                val key = li.rajeshgo.sm.util.termuxPublicKey(stdout)
                val fingerprint = li.rajeshgo.sm.util.termuxFingerprint(key)
                val device = deviceKeyManager.deviceKeyId()
                val previous = sessionRepository.deviceSshKeys(base, token, device).find { it.fingerprint == fingerprint }
                check(previous?.revokedAt == null) { "This Termux key was revoked. Move it aside in Termux before creating a replacement." }
                if (previous == null) sessionRepository.registerDeviceSshKey(base, token, device, key)
                // Change routes only after the public key is accepted. A failed setup stays retryable.
                li.rajeshgo.sm.util.TermuxCommandResultReceiver.run(
                    getApplication(), li.rajeshgo.sm.util.termuxShellSetupScript(home, key),
                )
                termuxSetup.edit().putString("configuredFingerprint", fingerprint).apply()
                _uiState.value = _uiState.value.copy(shellSetupId = null)
                attachPlainTerminal(id, home)
            } catch (error: CancellationException) { throw error }
            catch (error: Exception) { _uiState.value = _uiState.value.copy(shellAttachError = error.message ?: "Termux setup failed") }
            finally { _uiState.value = _uiState.value.copy(shellAttachStatus = null) }
        }
    }

    private suspend fun attachPlainTerminal(id: String, readyHome: li.rajeshgo.sm.data.model.PlainTerminalRoute? = null) {
        val base = settingsRepository.serverUrl.first()
        val token = settingsRepository.accessToken.first()
        val home = readyHome ?: sessionRepository.plainTerminalRoute(base, token, id, "home")
        _uiState.value = _uiState.value.copy(shellAttachStatus = "Checking home network…")
        val route = if (sessionRepository.plainTerminalAtHome(home)) home else {
            _uiState.value = _uiState.value.copy(shellAttachStatus = "Opening tunnel…")
            sessionRepository.plainTerminalRoute(base, token, id, "away")
        }
        li.rajeshgo.sm.util.launchTermuxAttach(getApplication(), li.rajeshgo.sm.data.model.TermuxAttachMetadata(
            supported = true, sshCommand = route.command, tmuxSession = route.tmuxSession)).getOrThrow()
    }

    private var openAfterCreateId: String? = null

    fun createSession(request: li.rajeshgo.sm.data.model.CreateSessionRequest, onComplete: (Result<String>) -> Unit) {
        viewModelScope.launch {
            val serverUrl = settingsRepository.serverUrl.first()
            val accessToken = settingsRepository.accessToken.first()
            if (serverUrl.isBlank() || accessToken.isBlank()) {
                onComplete(Result.failure(IllegalStateException("Sign in to create a session")))
                return@launch
            }
            val result = sessionRepository.createSession(serverUrl, accessToken, request)
            // The owner opens a new agent's terminal after almost every start (sm#2529);
            // refresh attaches it once the session list carries it.
            result.onSuccess { created ->
                openAfterCreateId = created.id
                refresh()
            }
            onComplete(result.map { "Session created" })
        }
    }

    fun retireSession(sessionId: String, onComplete: (Result<Unit>) -> Unit) {
        viewModelScope.launch {
            val serverUrl = settingsRepository.serverUrl.first()
            val accessToken = settingsRepository.accessToken.first()
            val result = if (serverUrl.isBlank() || accessToken.isBlank()) {
                Result.failure(IllegalStateException(SIGN_IN_TO_RETIRE_SESSIONS_MESSAGE))
            } else {
                if (_uiState.value.sessions.any { it.id == sessionId && it.kind == "shell" }) {
                    runCatching { sessionRepository.retirePlainTerminal(serverUrl, accessToken, sessionId) }
                } else sessionRepository.retireSession(serverUrl, accessToken, sessionId)
            }
            if (result.exceptionOrNull() is SessionManagerAuthException) {
                settingsRepository.clearAuth()
                _uiState.value = _uiState.value.copy(
                    sessions = emptyList(),
                    expandedSessionIds = emptySet(),
                    detailsBySessionId = emptyMap(),
                    whatBySessionId = emptyMap(),
                    lastSync = null,
                    userEmail = "",
                )
            }
            if (result.isSuccess) {
                settingsRepository.clearWhatSummary(sessionId)
                _uiState.value = _uiState.value.copy(
                    sessions = _uiState.value.sessions.filterNot { it.id == sessionId },
                    expandedSessionIds = _uiState.value.expandedSessionIds - sessionId,
                    detailsBySessionId = _uiState.value.detailsBySessionId - sessionId,
                    whatBySessionId = _uiState.value.whatBySessionId - sessionId,
                )
            }
            onComplete(result)
        }
    }

    /** Rename (blank restores the default) or hide a shell, then refresh the list (sm#2460). */
    fun updateShell(sessionId: String, name: String? = null, hidden: Boolean? = null, onComplete: (Result<Unit>) -> Unit) {
        viewModelScope.launch {
            val serverUrl = settingsRepository.serverUrl.first()
            val accessToken = settingsRepository.accessToken.first()
            val result = if (serverUrl.isBlank() || accessToken.isBlank()) {
                Result.failure(IllegalStateException(SIGN_IN_TO_RETIRE_SESSIONS_MESSAGE))
            } else sessionRepository.updatePlainTerminal(serverUrl, accessToken, sessionId, name, hidden)
            if (result.isSuccess && hidden != null) {
                _uiState.value = _uiState.value.copy(sessions = _uiState.value.sessions.map { if (it.id == sessionId) it.copy(hidden = hidden) else it })
            }
            onComplete(result)
            if (result.isSuccess) refresh()
        }
    }

    fun openMobileTerminal(session: ClientSession, onComplete: (Result<String>) -> Unit) {
        if (session.kind == "shell") { openPlainTerminal(session.id); return }
        viewModelScope.launch {
            val serverUrl = settingsRepository.serverUrl.first()
            val accessToken = settingsRepository.accessToken.first()
            val actorEmail = settingsRepository.userEmail.first()
            if (serverUrl.isBlank() || accessToken.isBlank() || actorEmail.isBlank()) {
                onComplete(Result.failure(IllegalStateException("Sign in to attach")))
                return@launch
            }
            terminalReconnectJob?.cancel()
            terminalSocket?.cancel()
            terminalSocket = null
            terminalWriter = null
            val attachToken = UUID.randomUUID().toString()
            terminalAttachToken = attachToken
            pendingTerminalResize = null
            val path = sessionRepository.mobileAttachTicketPath(
                baseUrl = serverUrl,
                sessionId = session.id,
                advertisedEndpoint = session.mobileTerminal?.ticketEndpoint,
            )
            savedState["terminalSessionId"] = session.id
            _uiState.value = _uiState.value.copy(
                terminal = TerminalUiState(
                    sessionId = session.id,
                    title = sessionDisplayName(session),
                    provider = session.provider,
                    status = "requesting ticket",
                    inputDraft = savedState.get<String>("terminalDraft:${session.id}").orEmpty(),
                )
            )
            var completionSent = false

            fun completeOnce(result: Result<String>) {
                if (!completionSent) {
                    completionSent = true
                    onComplete(result)
                }
            }

            fun failInitialAttach(error: Throwable) {
                updateTerminalIfCurrent(attachToken) { it.copy(status = "failed", error = error.message) }
                completeOnce(Result.failure(error))
            }

            suspend fun connectSocket(attempt: Int) {
                if (terminalAttachToken != attachToken || !terminalForeground) {
                    return
                }
                val connectionGeneration = ++terminalConnectionGeneration
                fun isCurrent() = terminalAttachToken == attachToken &&
                    connectionGeneration == terminalConnectionGeneration && terminalForeground
                updateTerminalIfCurrent(attachToken) {
                    it.copy(
                        status = if (attempt == 0) "requesting ticket" else "retrying attach",
                        error = if (attempt == 0) null else it.error,
                    )
                }
                val proof = runCatching {
                    deviceKeyManager.signTicketRequest(
                        method = "POST",
                        path = path,
                        sessionId = session.id,
                        actorEmail = actorEmail,
                    )
                }.getOrElse { error ->
                    if (error is CancellationException) throw error
                    if (isCurrent()) failInitialAttach(error)
                    return
                }
                if (!isCurrent()) return
                val freshAccessToken = settingsRepository.accessToken.first()
                if (freshAccessToken.isBlank() || settingsRepository.serverUrl.first() != serverUrl || settingsRepository.userEmail.first() != actorEmail) {
                    failInitialAttach(IllegalStateException("Sign in to reconnect"))
                    return
                }
                if (!isCurrent()) return
                val ticketResult = sessionRepository.createMobileAttachTicket(serverUrl, freshAccessToken, session.id, proof)
                if (!isCurrent()) return
                ticketResult.onFailure { error ->
                    if (error is SessionManagerTransientException || error is SessionManagerBackendUnavailableException || error is java.io.IOException) {
                        updateTerminalIfCurrent(attachToken) { it.copy(status = "reconnecting", error = "Connection interrupted. Your draft is saved.") }
                        terminalReconnectJob = viewModelScope.launch {
                            delay((1000L * (attempt + 1)).coerceAtMost(15_000L))
                            if (connectionGeneration == terminalConnectionGeneration) connectSocket(attempt + 1)
                        }
                    } else failInitialAttach(error)
                    return
                }
                val ticket = ticketResult.getOrThrow()
                val wsNonce = UUID.randomUUID().toString()
                val wsSignature = runCatching {
                    deviceKeyManager.signWebSocketAuth(
                        ticketId = ticket.ticketId,
                        sessionId = session.id,
                        actorEmail = actorEmail,
                        deviceKeyId = ticket.deviceKeyId,
                        nonce = wsNonce,
                    )
                }.getOrElse { error ->
                    if (error is CancellationException) throw error
                    if (isCurrent()) failInitialAttach(error)
                    return
                }
                if (!isCurrent()) return
                terminalWriter = null
                terminalSocket?.close(1000, if (attempt == 0) "new attach" else "retry attach")
                updateTerminalIfCurrent(attachToken) { it.copy(outputFrames = emptyList(), copyBuffer = "", connectionGeneration = connectionGeneration) }
                val outputBudget = TerminalOutputBudget()
                val overflowReported = java.util.concurrent.atomic.AtomicBoolean(false)
                terminalOutputBudget = outputBudget
                terminalSocket = sessionRepository.openMobileTerminalSocket(ticket, freshAccessToken, object : WebSocketListener() {
                    override fun onOpen(webSocket: WebSocket, response: Response) {
                        val frame = JSONObject()
                            .put("type", "auth")
                            .put("output_ack", true)
                            .put("ticket_id", ticket.ticketId)
                            .put("ticket_secret", ticket.ticketSecret)
                            .put("device_key_id", ticket.deviceKeyId)
                            .put("nonce", wsNonce)
                            .put("signature", wsSignature.signature)
                            .put("ml_dsa_65_signature", wsSignature.mlDsa65Signature)
                        viewModelScope.launch {
                            if (terminalSocket != webSocket || !isCurrent()) {
                                webSocket.cancel()
                                return@launch
                            }
                            val writer = TerminalFrameWriter()
                            if (!writer.authenticate(frame.toString(), webSocket::send)) {
                                webSocket.cancel()
                                return@launch
                            }
                            terminalWriter = writer
                            sendPendingTerminalResize()
                            updateTerminalIfCurrent(attachToken) { it.copy(status = "authenticating", error = null) }
                        }
                    }

                    override fun onMessage(webSocket: WebSocket, text: String) {
                        // Reserve before posting to Main: even queued callbacks must be bounded.
                        // Older servers lack flow control; fail visibly instead of losing ANSI bytes.
                        if (!outputBudget.reserve(text.length)) {
                            if (!overflowReported.compareAndSet(false, true)) return
                            viewModelScope.launch {
                                if (terminalSocket == webSocket) {
                                    terminalSocket = null
                                    terminalWriter = null
                                    webSocket.cancel()
                                    updateTerminalIfCurrent(attachToken) { it.copy(
                                        status = "failed",
                                        error = "Terminal output exceeded the renderer buffer. Reconnect to reload the session.",
                                    ) }
                                }
                            }
                            return
                        }
                        val payload = runCatching { JSONObject(text) }.getOrNull()
                        if (payload == null) {
                            outputBudget.release(text.length)
                            return
                        }
                        val isOutput = payload.optString("type") == "output"
                        if (!isOutput) outputBudget.release(text.length)
                        viewModelScope.launch {
                            if (terminalSocket != webSocket) {
                                return@launch
                            }
                            when (payload.optString("type")) {
                                "output" -> updateTerminalIfCurrent(attachToken) { current ->
                                    val data = payload.optString("data")
                                    val encoding = payload.optString("encoding", "text")
                                    val mode = payload.optString("mode")
                                    val sequence = current.outputSequence + 1
                                    val byteCount = terminalOutputByteCount(data, encoding)
                                    current.enqueueOutput(TerminalOutputFrame(
                                        sequence, data, encoding,
                                        if (payload.has("sequence")) payload.getLong("sequence") else null,
                                        text.length,
                                    )).copy(
                                        status = "attached",
                                        outputFrameCount = current.outputFrameCount + 1,
                                        outputByteCount = current.outputByteCount + byteCount,
                                        copyBuffer = if (encoding == "base64") {
                                            current.copyBuffer
                                        } else if (mode == "snapshot") {
                                            data
                                        } else {
                                            (current.copyBuffer + data).takeLast(200_000)
                                        },
                                        error = null,
                                    )
                                }
                                "status" -> updateTerminalIfCurrent(attachToken) {
                                    val status = payload.optString("state", it.status)
                                    it.copy(status = terminalStatusAfterServerEvent(it.status, status))
                                }
                                "error" -> updateTerminalIfCurrent(attachToken) {
                                    it.copy(error = "Connection interrupted. Reconnecting with your draft saved.")
                                }
                                "exit" -> updateTerminalIfCurrent(attachToken) { it.copy(status = if (payload.optString("reason") == "max_attach_seconds") "reconnecting" else "detached") }
                            }
                        }
                    }

                    override fun onFailure(webSocket: WebSocket, t: Throwable, response: Response?) {
                        viewModelScope.launch {
                            if (terminalSocket != webSocket || terminalAttachToken != attachToken) {
                                return@launch
                            }
                            val message = mobileTerminalSocketFailureMessage(t, response)
                            val retryable = response?.code == null || response.code in setOf(404, 408, 426, 429, 500, 502, 503, 504)
                            terminalSocket = null
                            terminalWriter = null
                            if (retryable && terminalForeground) {
                                updateTerminalIfCurrent(attachToken) { it.copy(status = "reconnecting", error = "Connection interrupted. Your draft is saved.") }
                                delay((1000L * (attempt + 1)).coerceAtMost(15_000L))
                                if (connectionGeneration == terminalConnectionGeneration) connectSocket(attempt + 1)
                            } else updateTerminalIfCurrent(attachToken) { it.copy(status = "failed", error = message) }
                        }
                    }

                    override fun onClosing(webSocket: WebSocket, code: Int, reason: String) {
                        webSocket.close(code, reason)
                    }

                    override fun onClosed(webSocket: WebSocket, code: Int, reason: String) {
                        viewModelScope.launch {
                            if (terminalSocket != webSocket || terminalAttachToken != attachToken) return@launch
                            terminalSocket = null
                            terminalWriter = null
                            if (terminalForeground && retryTerminalClose(code, reason)) {
                                updateTerminalIfCurrent(attachToken) { it.copy(status = "reconnecting", error = null) }
                                delay((1000L * (attempt + 1)).coerceAtMost(15_000L))
                                if (connectionGeneration == terminalConnectionGeneration) connectSocket(attempt + 1)
                            } else updateTerminalIfCurrent(attachToken) { it.copy(status = "detached", error = terminalCloseMessage(reason)) }
                        }
                    }

                })
                completeOnce(Result.success("Opening terminal for ${sessionDisplayName(session)}"))
            }

            terminalReconnect = {
                terminalReconnectJob?.cancel()
                terminalReconnectJob = viewModelScope.launch { connectSocket(attempt = 0) }
            }
            terminalReconnect?.invoke()
        }
    }

    suspend fun sessionAgentTypes(): List<li.rajeshgo.sm.ui.watch.AgentTypeChoice> {
        return li.rajeshgo.sm.ui.watch.agentTypeChoices(sessionRepository.fetchOwnerSettings(settingsRepository.serverUrl.first(), settingsRepository.accessToken.first()))
    }

    suspend fun sessionModels(provider: String, workingDir: String): li.rajeshgo.sm.data.model.SessionModelsResponse = sessionRepository.fetchSessionModelCatalog(
        settingsRepository.serverUrl.first(), settingsRepository.accessToken.first(), provider, workingDir,
    )

    fun setTerminalForeground(foreground: Boolean) {
        terminalForeground = foreground
        if (!foreground) {
            terminalConnectionGeneration++
            terminalReconnectJob?.cancel()
            // Close with a frame so the server frees this attach now; an abrupt
            // cancel can leave it open behind the tunnel (sm#1763).
            terminalSocket?.close(1000, "backgrounded")
            terminalSocket = null
            terminalWriter = null
            _uiState.value = _uiState.value.copy(terminal = _uiState.value.terminal?.copy(status = "paused", error = null))
        } else if (terminalSocket == null && _uiState.value.terminal != null) {
            terminalReconnect?.invoke()
        }
    }

    fun reconnectTerminal() {
        terminalConnectionGeneration++
        terminalSocket?.cancel()
        terminalSocket = null
        terminalWriter = null
        terminalReconnect?.invoke()
    }

    fun updateTerminalInput(value: String) {
        _uiState.value.terminal?.let { savedState["terminalDraft:${it.sessionId}"] = value }
        _uiState.value = _uiState.value.copy(
            terminal = _uiState.value.terminal?.copy(inputDraft = value)
        )
    }

    fun markTerminalRendererStatus(message: String) {
        _uiState.value = _uiState.value.copy(
            terminal = _uiState.value.terminal?.copy(rendererStatus = message)
        )
    }

    fun markTerminalRendererReady(cols: Int, rows: Int) {
        rememberTerminalResize(cols, rows)
        sendPendingTerminalResize()
        _uiState.value = _uiState.value.copy(
            terminal = _uiState.value.terminal?.copy(
                rendererCols = cols,
                rendererRows = rows,
                rendererStatus = "renderer ready ${cols}x${rows}",
                rendererError = null,
            )
        )
    }

    fun markTerminalRendererError(message: String) {
        _uiState.value = _uiState.value.copy(
            terminal = _uiState.value.terminal?.copy(
                rendererStatus = "renderer error",
                rendererError = message,
            )
        )
    }

    private var terminalOutputBudget: TerminalOutputBudget? = null

    fun markTerminalRendererWritten(sequence: Long, bytes: Int) {
        val acknowledged = _uiState.value.terminal?.outputFrames
            ?.filter { it.sequence <= sequence }.orEmpty()
        acknowledged.forEach { terminalOutputBudget?.release(it.retainedChars) }
        acknowledged.lastOrNull()?.serverSequence?.let { serverSequence ->
            terminalWriter?.send(JSONObject().put("type", "output_ack")
                .put("sequence", serverSequence).toString())
        }
        _uiState.value = _uiState.value.copy(
            terminal = _uiState.value.terminal?.let { terminal ->
                terminal.acknowledgeOutput(sequence).copy(
                    rendererStatus = "renderer wrote frame $sequence (${bytes}B)",
                    rendererError = null,
                )
            }
        )
    }

    fun sendTerminalInput(sendEnter: Boolean = false) {
        val terminal = _uiState.value.terminal ?: return
        val writer = terminalWriter ?: return
        if (terminal.status != "attached" || terminal.inputDraft.isBlank()) return
        // Bracketed paste keeps multiline prompts intact; Enter submits separately.
        val data = "\u001b[200~" + terminal.inputDraft + "\u001b[201~"
        val accepted = writer.send(JSONObject().put("type", "input").put("data", data).toString())
        val submitted = !sendEnter || (accepted && writer.send(JSONObject().put("type", "key").put("key", "enter").toString()))
        if (accepted && submitted) updateTerminalInput("")
    }

    fun openTerminalModelMenu() {
        val terminal = _uiState.value.terminal ?: return
        val writer = terminalWriter ?: return
        if (terminal.status != "attached" || !supportsSessionCloning(terminal.provider)) return
        // Clear only the remote prompt line. Keep the native draft untouched.
        if (writer.send(JSONObject().put("type", "input").put("data", "\u0015\u001b[200~/model\u001b[201~").toString())) {
            writer.send(JSONObject().put("type", "key").put("key", "enter").toString())
        }
    }

    fun sendTerminalData(data: String) {
        if (data.isEmpty()) {
            return
        }
        terminalWriter?.send(JSONObject().put("type", "input").put("data", data).toString())
    }

    fun sendTerminalKey(key: String) {
        terminalWriter?.send(JSONObject().put("type", "key").put("key", key).toString())
    }

    fun sendTerminalPageScroll(up: Boolean) {
        sendTerminalData(if (up) "\u001b[5~" else "\u001b[6~")
    }

    fun resizeTerminal(cols: Int, rows: Int) {
        if (!rememberTerminalResize(cols, rows)) {
            return
        }
        sendPendingTerminalResize()
    }

    fun detachTerminal() {
        savedState.remove<String>("terminalSessionId")
        terminalReconnect = null
        terminalConnectionGeneration++
        terminalReconnectJob?.cancel()
        terminalAttachToken = null
        pendingTerminalResize = null
        terminalWriter?.send(JSONObject().put("type", "detach").toString())
        terminalSocket?.close(1000, "detach")
        terminalSocket = null
        terminalWriter = null
        _uiState.value = _uiState.value.copy(terminal = null)
        refresh()
    }

    private fun updateTerminalIfCurrent(
        attachToken: String,
        transform: (TerminalUiState) -> TerminalUiState,
    ) {
        if (terminalAttachToken != attachToken) {
            return
        }
        val current = _uiState.value.terminal ?: return
        _uiState.value = _uiState.value.copy(terminal = transform(current))
    }

    private fun rememberTerminalResize(cols: Int, rows: Int): Boolean {
        if (cols !in 10..300 || rows !in 2..120) {
            return false
        }
        pendingTerminalResize = cols to rows
        return true
    }

    private fun sendPendingTerminalResize() {
        val writer = terminalWriter ?: return
        val (cols, rows) = pendingTerminalResize ?: return
        writer.send(terminalResizeFrame(cols, rows).toString())
    }

    private fun terminalResizeFrame(cols: Int, rows: Int): JSONObject {
        return JSONObject()
            .put("type", "resize")
            .put("cols", cols)
            .put("rows", rows)
    }

    private fun terminalOutputByteCount(data: String, encoding: String): Long {
        return if (encoding == "base64") {
            val padding = data.takeLastWhile { it == '=' }.length
            ((data.length * 3) / 4 - padding).coerceAtLeast(0).toLong()
        } else {
            data.length.toLong()
        }
    }

    private fun mobileTerminalSocketFailureMessage(error: Throwable, response: Response?): String {
        return when (response?.code) {
            401 -> "Sign in again in Settings to reconnect. Your draft is saved."
            403 -> "Device access was refused. Check device enrollment in Settings. Your draft is saved."
            else -> "Couldn't connect. Retry when your connection is available. Your draft is saved."
        }
    }

    fun refreshStudioSshStatus() {
        viewModelScope.launch {
            val serverUrl = settingsRepository.serverUrl.first()
            val accessToken = settingsRepository.accessToken.first()
            if (serverUrl.isBlank() || accessToken.isBlank()) {
                return@launch
            }
            if (_uiState.value.studioSshBusy) {
                return@launch
            }
            val generation = studioSshStatusGeneration
            runCatching { sessionRepository.fetchStudioSshStatus(serverUrl, accessToken) }
                .onSuccess { status ->
                    // A user toggle may have started (and possibly finished) while this
                    // read was in flight; discard responses older than the latest toggle.
                    if (_uiState.value.studioSshBusy || studioSshStatusGeneration != generation) {
                        return@onSuccess
                    }
                    _uiState.value = _uiState.value.copy(
                        studioSshEnabled = status.enabled,
                        studioSshStatus = status.status,
                        studioSshHost = status.host.ifBlank { _uiState.value.studioSshHost },
                        studioSshError = status.error,
                    )
                }
        }
    }

    fun toggleStudioSsh(enabled: Boolean, onComplete: (Result<String>) -> Unit) {
        viewModelScope.launch {
            if (_uiState.value.studioSshBusy) {
                return@launch
            }
            val serverUrl = settingsRepository.serverUrl.first()
            val accessToken = settingsRepository.accessToken.first()
            if (serverUrl.isBlank() || accessToken.isBlank()) {
                onComplete(Result.failure(IllegalStateException("Sign in to toggle Studio SSH")))
                return@launch
            }
            // Invalidate any status read already in flight so its (pre-toggle) result is dropped.
            studioSshStatusGeneration++
            // Optimistic: reflect the desired state immediately.
            _uiState.value = _uiState.value.copy(
                studioSshBusy = true,
                studioSshEnabled = enabled,
                studioSshStatus = if (enabled) "starting" else "off",
                studioSshError = null,
            )
            val result = sessionRepository.setStudioSsh(serverUrl, accessToken, enabled)
                .map { status ->
                    _uiState.value = _uiState.value.copy(
                        studioSshEnabled = status.enabled,
                        studioSshStatus = status.status,
                        studioSshHost = status.host.ifBlank { _uiState.value.studioSshHost },
                        studioSshError = status.error,
                    )
                    if (enabled) "Studio SSH starting" else "Studio SSH off"
                }
            if (result.exceptionOrNull() is SessionManagerAuthException) {
                settingsRepository.clearAuth()
                _uiState.value = _uiState.value.copy(
                    sessions = emptyList(),
                    expandedSessionIds = emptySet(),
                    detailsBySessionId = emptyMap(),
                    whatBySessionId = emptyMap(),
                    lastSync = null,
                    userEmail = "",
                )
            }
            result.onFailure { error ->
                // Revert the optimistic desired state; the next poll reconciles from the server.
                _uiState.value = _uiState.value.copy(
                    studioSshEnabled = !enabled,
                    studioSshStatus = "error",
                    studioSshError = error.message,
                )
            }
            _uiState.value = _uiState.value.copy(studioSshBusy = false)
            onComplete(result)
        }
    }
}
