package li.rajeshgo.sm.data.model

import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable

@Serializable
data class AuthSessionResponse(
    val enabled: Boolean = false,
    val authenticated: Boolean = false,
    val bypass: Boolean = false,
    val email: String? = null,
    val name: String? = null,
    @SerialName("auth_type")
    val authType: String? = null,
    val error: String? = null,
)

@Serializable
data class ClientBootstrapResponse(
    val auth: BootstrapAuth = BootstrapAuth(),
    @SerialName("external_access")
    val externalAccess: ExternalAccess = ExternalAccess(),
    @SerialName("session_open_defaults")
    val sessionOpenDefaults: SessionOpenDefaults = SessionOpenDefaults(),
)

@Serializable
data class BootstrapAuth(
    val mode: String = "",
    @SerialName("session_endpoint")
    val sessionEndpoint: String = "",
    @SerialName("login_endpoint")
    val loginEndpoint: String = "",
    @SerialName("logout_endpoint")
    val logoutEndpoint: String = "",
    @SerialName("device_auth_endpoint")
    val deviceAuthEndpoint: String = "",
    @SerialName("device_auth_token_type")
    val deviceAuthTokenType: String = "Bearer",
    @SerialName("google_server_client_id")
    val googleServerClientId: String? = null,
)

@Serializable
data class ExternalAccess(
    @SerialName("public_http_host")
    val publicHttpHost: String? = null,
    @SerialName("public_ssh_host")
    val publicSshHost: String? = null,
    @SerialName("ssh_username")
    val sshUsername: String? = null,
    @SerialName("termux_attach_supported")
    val termuxAttachSupported: Boolean = false,
    @SerialName("mobile_terminal_supported")
    val mobileTerminalSupported: Boolean = false,
    @SerialName("mobile_terminal_ws_url")
    val mobileTerminalWsUrl: String? = null,
)

@Serializable
data class SessionOpenDefaults(
    @SerialName("preferred_action")
    val preferredAction: String = "details",
    @SerialName("termux_package")
    val termuxPackage: String = "com.termux",
)

@Serializable
data class DeviceGoogleAuthRequest(
    @SerialName("id_token")
    val idToken: String,
)

@Serializable
data class DeviceGoogleAuthResponse(
    @SerialName("access_token")
    val accessToken: String,
    @SerialName("token_type")
    val tokenType: String = "Bearer",
    @SerialName("expires_at")
    val expiresAt: String,
    val email: String,
    val name: String? = null,
)

@Serializable
data class DeviceEnrollmentRequest(
    @SerialName("device_id")
    val deviceId: String,
    @SerialName("device_name")
    val deviceName: String,
    @SerialName("csr_pem")
    val csrPem: String,
    @SerialName("public_key_pem")
    val publicKeyPem: String,
)

@Serializable
data class DeviceEnrollmentResponse(
    @SerialName("device_id")
    val deviceId: String,
    @SerialName("device_name")
    val deviceName: String? = null,
    @SerialName("certificate_chain_pem")
    val certificateChainPem: String,
    @SerialName("expires_at")
    val expiresAt: String? = null,
)

@Serializable
data class AppArtifactMetadata(
    @SerialName("artifact_hash")
    val artifactHash: String? = null,
    @SerialName("size_bytes")
    val sizeBytes: Long? = null,
    @SerialName("uploaded_at")
    val uploadedAt: String? = null,
    @SerialName("uploaded_by")
    val uploadedBy: String? = null,
    @SerialName("version_code")
    val versionCode: Int? = null,
    @SerialName("version_name")
    val versionName: String? = null,
    @SerialName("release_notes") val releaseNotes: String? = null,
)

@Serializable
data class StudioSshToggleRequest(
    val enabled: Boolean,
)

@Serializable
data class StudioSshStatusResponse(
    val enabled: Boolean = false,
    val status: String = "off",
    val host: String = "",
    @SerialName("sshd_listening")
    val sshdListening: Boolean = false,
    @SerialName("tunnel_running")
    val tunnelRunning: Boolean = false,
    val error: String? = null,
)

@Serializable
data class SessionListResponse(
    val sessions: List<ClientSession> = emptyList(),
)

@Serializable
data class WhatRequestBody(
    @SerialName("delivery_mode")
    val deliveryMode: String,
    val prompt: String? = null,
)

@Serializable
data class WhatRequestRecord(
    @SerialName("request_id")
    val requestId: String,
    @SerialName("target_session_id")
    val targetSessionId: String,
    @SerialName("target_provider")
    val targetProvider: String,
    val status: String,
    @SerialName("created_at")
    val createdAt: String,
    @SerialName("started_at")
    val startedAt: String? = null,
    @SerialName("finished_at")
    val finishedAt: String? = null,
    val result: String? = null,
    val error: String? = null,
)

@Serializable
data class ClientSession(
    val id: String,
    val name: String,
    @SerialName("working_dir")
    val workingDir: String,
    val status: String,
    @SerialName("created_at")
    val createdAt: String,
    @SerialName("last_activity")
    val lastActivity: String,
    @SerialName("tmux_session")
    val tmuxSession: String,
    val provider: String? = null,
    val model: String? = null,
    @SerialName("reasoning_effort") val reasoningEffort: String? = null,
    val obligations: SessionObligations? = null,
    @SerialName("last_ticket") val lastTicket: SessionClaim? = null,
    val jobs: List<SessionJob> = emptyList(),
    @SerialName("friendly_name")
    val friendlyName: String? = null,
    @SerialName("telegram_chat_id")
    val telegramChatId: Long? = null,
    @SerialName("telegram_thread_id")
    val telegramThreadId: Long? = null,
    @SerialName("current_task")
    val currentTask: String? = null,
    @SerialName("git_remote_url")
    val gitRemoteUrl: String? = null,
    @SerialName("parent_session_id")
    val parentSessionId: String? = null,
    @SerialName("last_handoff_path")
    val lastHandoffPath: String? = null,
    @SerialName("context_percent")
    val contextPercent: Double? = null,
    val handoff: HandoffPolicy? = null,
    @SerialName("agent_status_text")
    val agentStatusText: String? = null,
    @SerialName("agent_status_at")
    val agentStatusAt: String? = null,
    @SerialName("agent_task_completed_at")
    val agentTaskCompletedAt: String? = null,
    @SerialName("is_em")
    val isEm: Boolean = false,
    val role: String? = null,
    /** Shells only: kept out of the sections, in the Hidden tray (sm#2460). */
    val hidden: Boolean = false,
    @SerialName("activity_state")
    val activityState: String? = null,
    @SerialName("last_tool_call")
    val lastToolCall: String? = null,
    @SerialName("last_tool_name")
    val lastToolName: String? = null,
    @SerialName("last_action_summary")
    val lastActionSummary: String? = null,
    @SerialName("last_action_at")
    val lastActionAt: String? = null,
    @SerialName("tokens_used")
    val tokensUsed: Int = 0,
    @SerialName("context_monitor_enabled")
    val contextMonitorEnabled: Boolean = false,
    @SerialName("pending_adoption_proposals")
    val pendingAdoptionProposals: List<AdoptionProposal> = emptyList(),
    val aliases: List<String> = emptyList(),
    @SerialName("is_maintainer")
    val isMaintainer: Boolean = false,
    @SerialName("attach_descriptor")
    val attachDescriptor: AttachDescriptor? = null,
    @SerialName("termux_attach")
    val termuxAttach: TermuxAttachMetadata? = null,
    @SerialName("mobile_terminal")
    val mobileTerminal: MobileTerminalMetadata? = null,
    @SerialName("primary_action")
    val primaryAction: PrimaryAction? = null,
    @SerialName("remote_control")
    val remoteControl: RemoteControlLink? = null,
    val kind: String = "agent",
    /** From `/watch/state`, joined by id: the server's three facts and attention section (spec 1782 B). */
    val facts: AgentFacts? = null,
    /** From `GET /watch/state` (sm#2412). */
    @SerialName("background_jobs") val backgroundJobs: List<BackgroundJob> = emptyList(),
    val attention: AgentAttention? = null,
)

/** `GET /watch/state`: only the fields the phone draws. */
@Serializable
data class WatchStateResponse(val sessions: List<WatchStateSession> = emptyList())

@Serializable
data class WatchStateSession(
    val id: String,
    val kind: String = "agent",
    val name: String = "",
    val state: String = "idle",
    @SerialName("working_dir") val workingDir: String = "",
    @SerialName("last_activity") val lastActivity: String = "",
    @SerialName("last_ticket") val lastTicket: SessionClaim? = null,
    val facts: AgentFacts? = null,
    val attention: AgentAttention? = null,
    @SerialName("background_jobs") val backgroundJobs: List<BackgroundJob> = emptyList(),
    /** A shell the owner hid; it stays live in a folded Hidden tray (sm#2460). */
    val hidden: Boolean = false,
)

/** A command an idle agent left running outside the queue (sm#2412). */
@Serializable
data class BackgroundJob(
    val pid: Long = 0,
    val command: String = "",
    @SerialName("started_at") val startedAt: String? = null,
    @SerialName("memory_bytes") val memoryBytes: Long? = null,
)

@Serializable
data class AgentFacts(
    val agent: AgentStateFact? = null,
    val jobs: JobsFact? = null,
    val you: YouFact? = null,
    val finished: FinishedFact? = null,
    val text: String? = null,
)

/** `working`, `idle` or `stopped`, since [since]. */
@Serializable
data class AgentStateFact(val state: String = "idle", val since: String? = null)

/** The agent's queue jobs and Codex review, as one line; [tone] is green, amber, red or null. */
@Serializable
data class JobsFact(
    val running: Int = 0,
    val waiting: Int = 0,
    val quiet: Boolean = false,
    val tone: String? = null,
    val text: String? = "No jobs",
)

/** What the agent needs from the owner: a message, a doc review or an Allow prompt. */
@Serializable
data class YouFact(
    val kind: String = "message",
    val since: String? = null,
    val text: String = "",
    val more: Int = 0,
    @SerialName("message_ids") val messageIds: List<String> = emptyList(),
    val dismissible: Boolean = false,
)

/** The agent ran `sm task-complete`; [text] is its last turn message, null while it is still writing. */
@Serializable
data class FinishedFact(val at: String? = null, val text: String? = null, val read: Boolean = false)

@Serializable
data class AgentAttention(
    val section: String = "idle",
    val reason: String? = null,
    @SerialName("order_key") val orderKey: String = "",
)

/** `POST /sessions/{id}/needs-you/answered`: the session's facts after clearing. */
@Serializable
data class NeedsYouAnsweredResponse(val facts: AgentFacts? = null)

@Serializable
data class AdoptionProposal(
    @SerialName("proposer_session_id")
    val proposerSessionId: String? = null,
    @SerialName("proposer_name")
    val proposerName: String? = null,
    @SerialName("created_at")
    val createdAt: String? = null,
    val status: String? = null,
)

@Serializable
data class AttachDescriptor(
    @SerialName("attach_supported")
    val attachSupported: Boolean = true,
    val message: String? = null,
    @SerialName("tmux_session")
    val tmuxSession: String? = null,
    @SerialName("runtime_mode")
    val runtimeMode: String? = null,
)

@Serializable
data class TermuxAttachMetadata(
    val supported: Boolean = false,
    val reason: String? = null,
    val transport: String? = null,
    @SerialName("ssh_host")
    val sshHost: String? = null,
    @SerialName("ssh_username")
    val sshUsername: String? = null,
    @SerialName("ssh_proxy_command")
    val sshProxyCommand: String? = null,
    @SerialName("ssh_command")
    val sshCommand: String? = null,
    @SerialName("tmux_session")
    val tmuxSession: String? = null,
    @SerialName("runtime_mode")
    val runtimeMode: String? = null,
    @SerialName("termux_package")
    val termuxPackage: String? = null,
)

@Serializable
data class MobileTerminalMetadata(
    val supported: Boolean = false,
    val reason: String? = null,
    val transport: String? = null,
    @SerialName("ticket_endpoint")
    val ticketEndpoint: String? = null,
    @SerialName("ws_url")
    val wsUrl: String? = null,
    @SerialName("tmux_session")
    val tmuxSession: String? = null,
    @SerialName("tmux_socket_name")
    val tmuxSocketName: String? = null,
    @SerialName("runtime_mode")
    val runtimeMode: String? = null,
    @SerialName("requires_device_key")
    val requiresDeviceKey: Boolean = true,
)

@Serializable
class TerminalSignature(
    @SerialName("public_key") val publicKey: String,
    val signature: String,
)

@Serializable
data class MobileAttachTicketRequest(
    val mode: String = "terminal",
    @SerialName("ml_dsa_65") val mlDsa65: TerminalSignature? = null,
)

@Serializable
data class MobileAttachTicketResponse(
    @SerialName("ticket_id")
    val ticketId: String,
    @SerialName("ticket_secret")
    val ticketSecret: String,
    @SerialName("device_key_id")
    val deviceKeyId: String,
    @SerialName("ws_url")
    val wsUrl: String,
    @SerialName("expires_at")
    val expiresAt: String,
)

/** Link that opens the session in its provider's own app (Claude Remote Control). */
@Serializable
data class RemoteControlLink(
    val provider: String? = null,
    val url: String? = null,
)

@Serializable
data class PrimaryAction(
    val type: String? = null,
    val label: String? = null,
    val reason: String? = null,
)

@Serializable
data class OutputResponse(
    val output: String? = null,
)

@Serializable
data class ToolCallsResponse(
    @SerialName("tool_calls")
    val toolCalls: List<ToolCallRow> = emptyList(),
)

@Serializable
data class ToolCallRow(
    val timestamp: String? = null,
    @SerialName("tool_name")
    val toolName: String? = null,
)

@Serializable
data class ActivityActionsResponse(
    val actions: List<ActivityActionRow> = emptyList(),
)

@Serializable
data class ActivityActionRow(
    @SerialName("summary_text")
    val summaryText: String? = null,
    @SerialName("action_kind")
    val actionKind: String? = null,
    val status: String? = null,
    @SerialName("started_at")
    val startedAt: String? = null,
    @SerialName("ended_at")
    val endedAt: String? = null,
)

@Serializable
data class RetireSessionResponse(
    val status: String? = null,
    val error: String? = null,
)

@Serializable
data class RetireSessionRequest(
    @SerialName("requester_session_id")
    val requesterSessionId: String? = null,
)

@Serializable
data class SessionDetail(
    val actionLines: List<String> = emptyList(),
    val tailLines: List<String> = emptyList(),
    val contextPercentage: Double? = null,
    val contextState: String? = null,
    val lastError: String? = null,
    val fetchedAt: Long = System.currentTimeMillis(),
)

@Serializable
data class ContextSnapshotResponse(
    @SerialName("session_id")
    val sessionId: String,
    @SerialName("used_percentage")
    val usedPercentage: Double? = null,
    val state: String = "unknown",
)

@Serializable
data class PersistedWhatSummaryEntry(
    val requestId: String,
    val markdown: String,
    val createdAt: String,
    val isUpdate: Boolean,
)

@Serializable
data class PersistedWhatSummary(
    val targetSessionId: String,
    val targetName: String,
    val entries: List<PersistedWhatSummaryEntry>,
    val updatedAt: String,
)

@Serializable
data class CreateSessionRequest(
    val provider: String,
    @SerialName("working_dir") val workingDir: String,
    val model: String? = null,
    @SerialName("reasoning_effort") val reasoningEffort: String?,
    val name: String? = null,
    @SerialName("initial_message") val initialMessage: String? = null,
)

@Serializable
data class CreatedSession(val id: String)

@Serializable
data class SessionObligationsResponse(val sessions: List<SessionObligations> = emptyList())

@Serializable
data class SessionObligations(
    @SerialName("session_id") val sessionId: String,
    @SerialName("waiting_on") val waitingOn: List<WaitingObligation> = emptyList(),
    @SerialName("review_history") val reviewHistory: List<ReviewHistory> = emptyList(),
    val docs: List<SessionDoc> = emptyList(),
    /** Active work claims (`sm ticket`, `sm pr`); schema 3 and later. */
    val claims: List<SessionClaim> = emptyList(),
    /** Messages this agent sent the owner in the last 30 days, newest first; schema 4 and later (sm#1580). */
    val messages: List<SessionMessage> = emptyList(),
)

/** A message an agent sent the owner with `sm send <person>` (sm#1580). */
@Serializable
data class SessionMessage(
    val id: String = "",
    val title: String = "",
    /** `new`, `read`, `needs_you`, `replied` or `handled`. */
    val state: String = "",
    @SerialName("created_at") val createdAt: String? = null,
    @SerialName("reader_path") val readerPath: String = "",
)

/** A ticket or PR this session holds. `history_path` is its ticket page, `/t/<repo-name>/<n>`. */
@Serializable
data class MergeHold(
    @SerialName("placed_by") val placedBy: String = "",
    @SerialName("placed_at") val placedAt: String = "",
    val reason: String? = null,
)

@Serializable
data class SessionClaim(
    @SerialName("merge_hold") val mergeHold: MergeHold? = null,
    val kind: String = "",
    val repo: String = "",
    val number: Long = 0,
    val title: String = "",
    val state: String = "",
    @SerialName("claimed_at") val claimedAt: String? = null,
    val source: String = "",
    @SerialName("history_path") val historyPath: String? = null,
)

/** A doc this session published for the owner (`sm doc publish`). The internal doc id is deliberately not parsed: every link uses the readable form. */
@Serializable
data class SessionDoc(
    val title: String = "",
    val state: String = "",
    val repo: String = "",
    val path: String = "",
    @SerialName("pr_number") val prNumber: Long? = null,
    @SerialName("latest_commit_sha") val latestCommitSha: String = "",
    @SerialName("published_at") val publishedAt: String? = null,
    val name: String? = null,
    @SerialName("reader_path") val readerPath: String? = null,
    @SerialName("browser_url") val browserUrl: String? = null,
    /** The latest review reached no session: the author was retired with no parent. */
    @SerialName("review_undelivered") val reviewUndelivered: Boolean = false,
    /** Active shares with outside reviewers (sm#2865 D4). */
    @SerialName("shared_with") val sharedWith: Int = 0,
)

@Serializable
data class WaitingObligation(
    val kind: String = "",
    val label: String = "",
    val state: String = "",
    val since: String? = null,
    @SerialName("last_polled_at") val lastPolledAt: String? = null,
    @SerialName("last_error") val lastError: String? = null,
)

@Serializable
data class ReviewHistory(
    val repo: String = "",
    @SerialName("pr_number") val prNumber: Long = 0,
    @SerialName("landed_count") val landedCount: Int = 0,
    @SerialName("requested_by_agent") val requestedByAgent: Int = 0,
    @SerialName("landed_requested_by_agent") val landedRequestedByAgent: Int = 0,
)

@Serializable
data class SessionJobsResponse(val jobs: List<SessionJob> = emptyList())

@Serializable
data class JobHolding(val summary: String? = null, val detail: String? = null)

@Serializable
data class SessionJob(
    val id: String,
    val label: String = "",
    val state: String = "",
    val pid: Long? = null,
    @SerialName("requester_session_id") val requesterSessionId: String? = null,
    @SerialName("notify_session_id") val notifySessionId: String? = null,
    @SerialName("holding_reason") val holdingReason: String? = null,
    val holding: JobHolding? = null,
    /** Set while the owner's Start now run is going (sm#1627). */
    @SerialName("owner_forced_at") val ownerForcedAt: String? = null,
    /** When the owner pinned it (sm#2475): memory pressure stops it last. */
    @SerialName("pinned_at") val pinnedAt: String? = null,
    @SerialName("queued_at") val queuedAt: String? = null,
    @SerialName("started_at") val startedAt: String? = null,
    @SerialName("finished_at") val finishedAt: String? = null,
    @SerialName("exit_code") val exitCode: Int? = null,
    // Queue page fields (sm#1609); absent from older servers.
    val type: String? = null,
    @SerialName("notify_name") val notifyName: String? = null,
    val cwd: String? = null,
    val argv: List<String>? = null,
    @SerialName("script_path") val scriptPath: String? = null,
    @SerialName("timeout_seconds") val timeoutSeconds: Long? = null,
    @SerialName("max_wait_seconds") val maxWaitSeconds: Long? = null,
    @SerialName("cpu_percent") val cpuPercent: Int? = null,
    @SerialName("gpu_percent") val gpuPercent: Int? = null,
    @SerialName("memory_bytes") val memoryBytes: Long? = null,
    val position: Int? = null,
    @SerialName("wait_deadline_at") val waitDeadlineAt: String? = null,
    @SerialName("ended_reason") val endedReason: String? = null,
    @SerialName("ended_summary") val endedSummary: String? = null,
    /** Live use while running (sm#1714). */
    val usage: JobUsage? = null,
    /** Review jobs only (sm#1768 appendix I2). */
    val review: JobReview? = null,
    /** Shell jobs only (sm#2412): a command sm took into the queue. */
    val shell: ShellJobInfo? = null,
) {
    fun isAwaitedBy(sessionId: String): Boolean =
        (notifySessionId?.takeIf(String::isNotBlank) ?: requesterSessionId) == sessionId
}

@Serializable
data class SessionModelsResponse(val models: List<String> = emptyList(), val catalog: List<String> = emptyList(), val available: Boolean = true, val reason: String? = null) {
    val canStartLocal: Boolean get() = available && models.isNotEmpty()
}

@Serializable
data class HostStatus(
    val available: Boolean = false,
    val host: String? = null,
    @SerialName("sampled_at") val sampledAt: String? = null,
    @SerialName("memory_total_bytes") val memoryTotalBytes: Long? = null,
    @SerialName("memory_used_bytes") val memoryUsedBytes: Long? = null,
    @SerialName("memory_pressure") val memoryPressure: String? = null,
    @SerialName("cpu_percent") val cpuPercent: Double? = null,
    @SerialName("gpu_percent") val gpuPercent: Double? = null,
    @SerialName("memory_available_bytes") val memoryAvailableBytes: Long? = null,
    val source: String? = null,
    // The running queue jobs' part of each figure (sm#1714); absent from older servers.
    @SerialName("queue_memory_bytes") val queueMemoryBytes: Long? = null,
    @SerialName("queue_cpu_percent") val queueCpuPercent: Double? = null,
    @SerialName("queue_gpu_percent") val queueGpuPercent: Double? = null,
)

/** A shell job's reservation and measured use (sm#2412). */
@Serializable
data class ShellJobInfo(
    @SerialName("reserved_bytes") val reservedBytes: Long? = null,
    @SerialName("current_bytes") val currentBytes: Long? = null,
    @SerialName("peak_bytes") val peakBytes: Long? = null,
    @SerialName("over_reservation") val overReservation: Boolean = false,
    @SerialName("adopted_at") val adoptedAt: String? = null,
    val detached: Boolean = false,
)

/** A running queue job's live use, as share of the whole Mac (sm#1714). */
@Serializable
data class JobUsage(
    @SerialName("memory_bytes") val memoryBytes: Long? = null,
    @SerialName("cpu_percent") val cpuPercent: Double? = null,
    @SerialName("gpu_percent") val gpuPercent: Double? = null,
)

/** `POST /client/queue/jobs/{id}/start` (sm#2383): ask before a memory risk. */
@Serializable
data class StartNowBody(@SerialName("ask_if_risky") val askIfRisky: Boolean)

/** `GET /client/queue` (sm#1609). */
@Serializable
data class QueueOverview(
    @SerialName("generated_at") val generatedAt: String? = null,
    @SerialName("owner_name") val ownerName: String? = null,
    val host: HostStatus? = null,
    @SerialName("local_model") val localModel: LocalModelCard? = null,
    val slots: QueueSlots = QueueSlots(),
    val running: List<SessionJob> = emptyList(),
    val queued: List<SessionJob> = emptyList(),
    val ended: List<SessionJob> = emptyList(),
)

@Serializable
data class SlotCount(val running: Int = 0, val max: Int = 0)

@Serializable
data class QueueSlots(
    val running: Int = 0,
    val max: Int = 0,
    @SerialName("by_type") val byType: Map<String, SlotCount> = emptyMap(),
)

/** `GET /client/queue/stats`: the "Held back?" card. */
@Serializable
data class QueueStats(
    val available: Boolean = false,
    val hours: Int = 0,
    val waiting: List<QueueWaitingGroup> = emptyList(),
    @SerialName("by_type") val byType: List<QueueTypeStats> = emptyList(),
)

@Serializable
data class QueueWaitingGroup(
    val group: String = "",
    @SerialName("job_seconds") val jobSeconds: Long = 0,
    @SerialName("headroom_job_seconds") val headroomJobSeconds: Long = 0,
    @SerialName("unknown_job_seconds") val unknownJobSeconds: Long = 0,
)

@Serializable
data class QueueTypeStats(
    val type: String = "",
    val jobs: Int = 0,
    @SerialName("peak_rss_p50_bytes") val peakRssP50Bytes: Long? = null,
    @SerialName("peak_rss_p95_bytes") val peakRssP95Bytes: Long? = null,
    @SerialName("peak_rss_max_bytes") val peakRssMaxBytes: Long? = null,
    @SerialName("cpu_cores_p95") val cpuCoresP95: Double? = null,
)

/** `GET /client/utilization/series`: the Mac usage charts. */
@Serializable
data class UtilizationSeries(
    val available: Boolean = false,
    val hours: Int = 0,
    @SerialName("bucket_seconds") val bucketSeconds: Long = 0,
    val start: String? = null,
    val end: String? = null,
    @SerialName("memory_total_bytes") val memoryTotalBytes: Long? = null,
    val buckets: List<UtilizationBucket> = emptyList(),
    val summary: UtilizationSummary? = null,
)

@Serializable
data class UtilizationBucket(
    val start: String = "",
    val samples: Int = 0,
    @SerialName("cpu_avg") val cpuAvg: Double? = null,
    @SerialName("cpu_max") val cpuMax: Double? = null,
    @SerialName("gpu_avg") val gpuAvg: Double? = null,
    @SerialName("gpu_max") val gpuMax: Double? = null,
    @SerialName("mem_used_avg") val memUsedAvg: Long? = null,
    @SerialName("mem_used_max") val memUsedMax: Long? = null,
    @SerialName("mem_available_min") val memAvailableMin: Long? = null,
    @SerialName("pressure_max") val pressureMax: Int? = null,
    val running: Map<String, Double> = emptyMap(),
    @SerialName("pending_max") val pendingMax: Int? = null,
)

@Serializable
data class UtilizationSummary(
    @SerialName("covered_seconds") val coveredSeconds: Long = 0,
    @SerialName("cpu_avg") val cpuAvg: Double? = null,
    @SerialName("cpu_busy_seconds") val cpuBusySeconds: Long = 0,
    @SerialName("gpu_avg") val gpuAvg: Double? = null,
    @SerialName("mem_used_max") val memUsedMax: Long? = null,
    @SerialName("pressure_elevated_seconds") val pressureElevatedSeconds: Long = 0,
    @SerialName("headroom_seconds") val headroomSeconds: Long = 0,
    @SerialName("unknown_seconds") val unknownSeconds: Long = 0,
)

/** Body of `POST /queue-jobs/{id}/cancel`; a null note cancels silently. */
@Serializable
data class CancelQueueJobBody(val note: String? = null)

@Serializable
data class QueueJobLog(
    @SerialName("job_id") val jobId: String = "",
    val text: String = "",
)

/** Body of `POST /sessions/{id}/follow`; a null or blank message follows silently. */
@Serializable
data class FollowSessionRequest(
    val message: String?,
)

/** An owner follow of an agent or a queue job (sm#1569). */
@Serializable
data class OwnerFollow(
    val id: String,
    @SerialName("target_kind") val targetKind: String = "session",
    @SerialName("session_id") val sessionId: String = "",
    @SerialName("session_name") val sessionName: String = "",
    @SerialName("job_id") val jobId: String? = null,
    @SerialName("job_label") val jobLabel: String? = null,
    val state: String = "",
    @SerialName("fire_reason") val fireReason: String? = null,
    @SerialName("report_reader_path") val reportReaderPath: String? = null,
) {
    val isActive: Boolean get() = state == "active"
}

@Serializable
data class FollowsResponse(
    @SerialName("push_configured") val pushConfigured: Boolean = false,
    /** How sm names the owner (sm#1580); builds the Follow dialog's default message. */
    @SerialName("owner_name") val ownerName: String? = null,
    val follows: List<OwnerFollow> = emptyList(),
)

@Serializable
data class PushTokenRequest(
    val token: String,
    @SerialName("device_id") val deviceId: String? = null,
    @SerialName("device_name") val deviceName: String,
    @SerialName("app_version") val appVersion: String,
)

@Serializable
data class DeletePushTokenRequest(
    val token: String,
)

@Serializable
data class TestPushFailure(
    @SerialName("device_name") val deviceName: String = "",
    val error: String = "",
)

@Serializable
data class TestPushResponse(
    val sent: Int = 0,
    val failed: List<TestPushFailure> = emptyList(),
)

/**
 * `GET /inbox?format=json&layout=2` (sm#2700 C.3): what waits on the owner,
 * then every other thread newest first, a page at a time.
 */
@Serializable
data class InboxResponse(
    /** What waits on the owner, blocked first, then newest; absent while searching. */
    val waiting: List<InboxWaitingItem> = emptyList(),
    /** The cursor of the next older page, or null at the end of history. */
    @SerialName("next_before") val nextBefore: String? = null,
    /** Open rows that need the owner: the tab badge. */
    @SerialName("needs_you_count") val needsYouCount: Int = 0,
    /** Threads whose agent ran `sm blocked` (sm#2494); also counted in [needsYouCount]. */
    @SerialName("blocked_count") val blockedCount: Int = 0,
    /** Any Open row is new: the tab dot. */
    @SerialName("has_new") val hasNew: Boolean = false,
    val rows: List<InboxRow> = emptyList(),
)

/** One Inbox thread: an agent's exchange with the owner, or one doc across its revisions. */
@Serializable
data class InboxRow(
    @SerialName("thread_key") val threadKey: String = "",
    /** `agent` or `doc`. */
    val kind: String = "",
    val title: String = "",
    val repo: String = "",
    /** Agent: `live` or `ended`. Doc: its state (`new`, `updated`, `review_requested`, `reviewed`, `read`). */
    val status: String = "",
    /** A doc's latest posted verdict: `approve`, `changes_requested` or `comment`. */
    val verdict: String? = null,
    @SerialName("pr_number") val prNumber: Long? = null,
    /** A doc's latest revision's publisher. */
    val author: String? = null,
    /** `needs_you`, `new` or `earlier`. */
    val group: String = "",
    val preview: String = "",
    @SerialName("newest_at") val newestAt: String = "",
    @SerialName("message_count") val messageCount: Int = 0,
    @SerialName("revision_count") val revisionCount: Int = 0,
    @SerialName("open_asks") val openAsks: Int = 0,
    /** The page the row opens: the agent thread, or the doc. */
    val url: String = "",
    val done: Boolean = false,
    @SerialName("session_id") val sessionId: String? = null,
    @SerialName("doc_id") val docId: String? = null,
    /** The reader page of the thread's doc; a `doc` row opens it (spec 1782 J3). */
    @SerialName("doc_url") val docUrl: String? = null,
    @SerialName("doc_count") val docCount: Int = 0,
    @SerialName("folded_by") val foldedBy: String? = null,
    val agents: List<String> = emptyList(),
    /** For your information and not yet read: a dot and a bold title, no count. */
    val unread: Boolean = false,
    /** In search results, the tone of a thread that waits on the owner: `red`, `magenta` or null. */
    @SerialName("waiting_tone") val waitingTone: String? = null,
)

/** One thing that waits on the owner (sm#2700 C.2); the web badge lists the same items. */
@Serializable
data class InboxWaitingItem(
    val key: String = "",
    val who: String = "",
    /** `blocked`, `ask`, `message`, `review`, `prompt`, `ready`, `lane_done`, `auto_start_failed`, `started` or `follow`. */
    val kind: String = "",
    val what: String = "",
    val at: String = "",
    /** `red` for blocked, else `magenta`. */
    val tone: String = "magenta",
    /** The sm path it opens: `/inbox?open=work:<key>`, `/inbox?open=thread:<id>`, `/terminal/<id>` or a Board lane. */
    val open: String = "",
    @SerialName("thread_key") val threadKey: String? = null,
    @SerialName("session_id") val sessionId: String? = null,
    /** What ✓ Clear calls: `answered`, `done` or `none`. */
    val clear: String = "none",
)

/** `GET /inbox/thread/{key}?format=json` (sm#1835): one work thread, oldest item first. */
@Serializable
data class InboxThread(
    @SerialName("thread_key") val threadKey: String = "",
    val title: String = "",
    val status: String = "",
    val repo: String = "",
    @SerialName("can_send") val canSend: Boolean = false,
    @SerialName("reply_to") val replyTo: InboxReplyTarget? = null,
    @SerialName("reply_options") val replyOptions: List<InboxReplyOption> = emptyList(),
    val items: List<InboxThreadItem> = emptyList(),
    /** The id of the newest item that makes the thread wait on the owner (sm#2700 C.5). */
    @SerialName("waiting_item_id") val waitingItemId: String? = null,
    /** What Assign to agent offers, when an sm alert here can take it (sm#2414). */
    val assign: AssignChoices? = null,
)

@Serializable
data class AssignChoices(
    val types: List<AssignType> = emptyList(),
    val default: String? = null,
    val repo: String? = null,
)

@Serializable
data class AssignType(val name: String = "", val detail: String = "")

/** An sm alert's action: `assign`, or `assigned` with the agent it went to. */
@Serializable
data class InboxAlert(val action: String = "", val agent: AlertAgent? = null)

@Serializable
data class AlertAgent(
    val id: String = "",
    val name: String = "",
    val live: Boolean = false,
    @SerialName("thread_path") val threadPath: String = "",
)

@Serializable
data class AssignAlertRequest(@SerialName("agent_type") val agentType: String? = null)

@Serializable
data class AssignAlertResponse(
    @SerialName("session_id") val sessionId: String = "",
    val name: String = "",
    @SerialName("thread_path") val threadPath: String = "",
)

@Serializable
data class InboxReplyTarget(
    val id: String? = null,
    val name: String? = null,
    val restores: Boolean = false,
    @SerialName("retired_at") val retiredAt: String? = null,
)

@Serializable
data class InboxReplyOption(
    val id: String = "",
    val name: String = "",
    val status: String = "",
    @SerialName("can_send") val canSend: Boolean = false,
    @SerialName("recipient_id") val recipientId: String? = null,
    @SerialName("recipient_name") val recipientName: String? = null,
    val restores: Boolean = false,
    @SerialName("retired_at") val retiredAt: String? = null,
)

/** One thread item; [kind] says which fields it carries. */
@Serializable
data class InboxThreadItem(
    /** `message`, `owner` (your reply or note), `turn`, `agent_reply` or `event`. */
    val kind: String = "",
    val id: String? = null,
    val at: String = "",
    val title: String? = null,
    val markdown: String? = null,
    /** A message's state: `new`, `read`, `needs you`, `replied` or `handled`. */
    val state: String? = null,
    @SerialName("needs_you") val needsYou: Boolean = false,
    /** Sent with `sm blocked` (sm#2494): shown as "Blocked on you". */
    val blocked: Boolean = false,
    val body: String? = null,
    val quotes: List<InboxQuote> = emptyList(),
    /** Who an owner item went to, when not the thread's own agent. */
    val to: String? = null,
    val text: String? = null,
    /** An event's page on the sm host: a doc revision or a completion report. */
    val link: String? = null,
    val sender: InboxSender? = null,
    val type: String? = null,
    @SerialName("doc_id") val docId: String? = null,
    val pr: Long? = null,
    val sha: String? = null,
    @SerialName("review_state") val reviewState: String? = null,
    val alert: InboxAlert? = null,
)

@Serializable
data class InboxQuote(val quote: String = "", val body: String = "")

@Serializable
data class InboxSender(val id: String = "", val name: String = "", val status: String = "")

/** `POST /inbox/thread/{key}/send`: delivered once per [submissionId]. */
@Serializable
data class InboxSendRequest(
    @SerialName("submission_id") val submissionId: String,
    val body: String,
    val to: String? = null,
)

@Serializable
data class DocAskTarget(
    val author: DocAskAgent? = null,
    val default: String = "reader",
    val reader: DocAskAgent? = null,
    @SerialName("thread_key") val threadKey: String = "",
    @SerialName("first_published_at") val firstPublishedAt: String = "",
)

@Serializable
data class DocAskAgent(
    val id: String = "",
    val name: String = "",
    val state: String = "",
    val live: Boolean = false,
    val restorable: Boolean = false,
    @SerialName("context_tokens") val contextTokens: Long? = null,
)

@Serializable
data class DocAskRequest(val text: String, val quote: String? = null, val target: String)

@Serializable
data class InboxDoneRequest(
    @SerialName("thread_key") val threadKey: String,
)

/** `GET /guestbook?format=json` (sm#1660): signed entries, newest first. */
@Serializable
data class GuestbookResponse(
    val entries: List<GuestbookEntry> = emptyList(),
    /** The `before` cursor for the next older page; null on the last page. */
    @SerialName("next_before") val nextBefore: Long? = null,
)

/** One agent's note, signed as it finished. */
@Serializable
data class GuestbookEntry(
    val id: Long = 0,
    @SerialName("session_id") val sessionId: String = "",
    @SerialName("session_name") val sessionName: String = "",
    val provider: String = "",
    val model: String? = null,
    /** `owner/name` slugs. */
    val repos: List<String> = emptyList(),
    val claims: List<GuestbookClaim> = emptyList(),
    @SerialName("signed_at") val signedAt: String = "",
    /** The note, markdown. */
    val text: String = "",
)

/** A ticket or PR the agent held when it signed. */
@Serializable
data class GuestbookClaim(
    val repo: String = "",
    val number: Long = 0,
    /** `ticket` or `pr`. */
    val kind: String = "",
    val title: String = "",
)

/** `GET /history/agents` (sm#1661): agents no longer live, newest first. */
@Serializable
data class AgentHistoryResponse(
    val agents: List<AgentHistoryRow> = emptyList(),
    /** The `before` cursor for the next older page; null on the last page. */
    @SerialName("next_before") val nextBefore: String? = null,
    /** Agents matching the search across every page. */
    val total: Int = 0,
)

@Serializable
data class AgentHistoryRow(
    val id: String = "",
    val name: String = "",
    val provider: String = "",
    val model: String? = null,
    val role: String? = null,
    @SerialName("working_dir") val workingDir: String = "",
    val node: String = "",
    @SerialName("parent_session_id") val parentSessionId: String? = null,
    /** `retired` or `stopped`. */
    val state: String = "",
    @SerialName("ended_at") val endedAt: String = "",
    @SerialName("last_status") val lastStatus: String? = null,
    val restorable: Boolean = true,
    @SerialName("unrestorable_reason") val unrestorableReason: String? = null,
    val work: AgentWork = AgentWork(),
)

/** What an agent worked on, newest first, at most 20 of each. */
@Serializable
data class AgentWork(
    val tickets: List<AgentWorkItem> = emptyList(),
    val prs: List<AgentWorkItem> = emptyList(),
    val docs: List<AgentWorkDoc> = emptyList(),
)

@Serializable
data class AgentWorkItem(
    val repo: String = "",
    val number: Long = 0,
    val title: String = "",
    val state: String = "",
    val url: String = "",
    /** `/t/<repo-name>/<n>`. */
    @SerialName("history_path") val historyPath: String = "",
)

@Serializable
data class AgentWorkDoc(
    val id: String = "",
    /** `<repo-name>/<path>`. */
    val name: String = "",
    val title: String = "",
    val state: String = "",
    @SerialName("reader_path") val readerPath: String = "",
)

/** `GET /client/board` (sm#1665 appendix F): lanes, their tickets, and the Board count. */
@Serializable
data class BoardResponse(
    @SerialName("generated_at") val generatedAt: String = "",
    val unseen: BoardUnseen = BoardUnseen(),
    val repos: List<BoardRepo> = emptyList(),
    val lanes: List<BoardLane> = emptyList(),
    val other: List<BoardOtherGroup> = emptyList(),
    @SerialName("start_defaults") val startDefaults: BoardStartDefaults = BoardStartDefaults(),
    @SerialName("auto_start_paused") val autoStartPaused: Boolean = false,
)

@Serializable
data class BoardUnseen(
    val count: Int = 0,
    @SerialName("lane_ids") val laneIds: List<Long> = emptyList(),
)

@Serializable
data class BoardRepo(
    val repo: String = "",
    @SerialName("last_ok_at") val lastOkAt: String? = null,
    val stale: Boolean = false,
    val error: String? = null,
)

@Serializable
data class BoardLane(
    val id: Long = 0,
    val rank: Int = 0,
    val goal: BoardGoal = BoardGoal(),
    @SerialName("added_at") val addedAt: String = "",
    @SerialName("added_by_name") val addedByName: String = "",
    val counts: BoardCounts = BoardCounts(),
    /** The lane has a board alert the owner has not seen. */
    val unseen: Boolean = false,
    @SerialName("longest_chain") val longestChain: List<BoardRef> = emptyList(),
    val stale: Boolean = false,
    val cycles: List<List<BoardRef>> = emptyList(),
    /** In row order: needs you, ready, in progress, blocked, then done. */
    val tickets: List<BoardTicket> = emptyList(),
    val changes: List<BoardChange> = emptyList(),
    /** The lane's review policy, keyed by its goal; null uses the repo's or the default. */
    @SerialName("review_policy") val reviewPolicy: ReviewPolicy? = null,
)

@Serializable
data class BoardGoal(
    val repo: String = "",
    val number: Long = 0,
    val title: String = "",
    val url: String = "",
    /** `close_ready` puts Close in the lane header (spec 1782 H2); `standing` marks the Bugs lane's goal. */
    val state: String = "",
    @SerialName("sub_issues") val subIssues: BoardSubIssues = BoardSubIssues(),
)

@Serializable
data class BoardSubIssues(val total: Int = 0, val done: Int = 0)

@Serializable
data class BoardCounts(
    @SerialName("needs_you") val needsYou: Int = 0,
    @SerialName("close_ready") val closeReady: Int = 0,
    val ready: Int = 0,
    @SerialName("in_progress") val inProgress: Int = 0,
    val blocked: Int = 0,
    val done: Int = 0,
)

@Serializable
data class BoardRef(val repo: String = "", val number: Long = 0)

@Serializable
data class BoardTicket(
    @SerialName("not_before") val notBefore: String? = null,
    @SerialName("waiting_until") val waitingUntil: String? = null,
    val repo: String = "",
    val number: Long = 0,
    val title: String = "",
    val url: String = "",
    /** `needs_you`, `close_ready`, `ready`, `in_progress`, `blocked`, `standing` or `done`. */
    val state: String = "blocked",
    /** Done only: `completed`, `not_planned`, `duplicate` or `missing`. */
    @SerialName("done_reason") val doneReason: String? = null,
    @SerialName("needs_you") val needsYou: BoardNeedsYou? = null,
    @SerialName("waits_on") val waitsOn: List<BoardWaitsOn> = emptyList(),
    val holder: BoardHolder? = null,
    val prs: List<BoardPr> = emptyList(),
    /** Lane rows only; tickets outside every lane have none. */
    val chain: Int? = null,
    @SerialName("on_longest_chain") val onLongestChain: Boolean = false,
    @SerialName("sub_issues_done") val subIssuesDone: Boolean = false,
    @SerialName("also_in") val alsoIn: List<BoardAlsoIn> = emptyList(),
    /** `working_while_blocked`, `holder_stopped`, `merged_not_closed`, `cycle` or `stale`. */
    val warnings: List<String> = emptyList(),
    val new: Boolean = false,
    @SerialName("closed_at") val closedAt: String? = null,
    /** Set only when the ticket has its own review policy. */
    @SerialName("review_policy") val reviewPolicy: ReviewPolicy? = null,
    /** The active review request on the ticket's PR. */
    val review: BoardTicketReview? = null,
    @SerialName("sub_issues") val subIssues: BoardSubIssues = BoardSubIssues(),
    /** Started with Start anyway while blocked; shown until the ticket closes. */
    @SerialName("started_early") val startedEarly: Boolean = false,
    /** The holder's running and waiting queue jobs. */
    val jobs: List<BoardJob> = emptyList(),
    /** The holder's Inbox thread, when it has items. */
    val thread: BoardThread? = null,
    /** The holder's obligation docs, at most 3. */
    val docs: List<BoardDoc> = emptyList(),
    val tier: String? = null,
    @SerialName("auto_start") val autoStart: BoardAutoStart? = null,
)

@Serializable
data class BoardAutoStart(
    @SerialName("agent_type") val agentType: String? = null,
    val provider: String = "claude",
    val model: String? = null,
    val effort: String? = null,
    val brief: String? = null,
    val state: String = "waiting",
    @SerialName("last_error") val lastError: String? = null,
)

@Serializable
data class BoardAutoStartChoice(
    val repo: String,
    val number: Long,
    @SerialName("agent_type") val agentType: String? = null,
    val provider: String,
    val model: String? = null,
    @SerialName("reasoning_effort") val reasoningEffort: String? = null,
    val brief: String? = null,
)

@Serializable
data class OwnerNote(
    val id: String = "", val title: String = "", val body: String = "",
    val version: Long = 0, @SerialName("updated_at") val updatedAt: String = "",
)

@Serializable
data class OwnerNoteHit(
    val id: String = "", val title: String = "", val snippet: String = "",
    val chars: Int = 0, @SerialName("updated_at") val updatedAt: String = "",
)

@Serializable
data class OwnerNoteWrite(val body: String, val title: String? = null, @SerialName("if_version") val ifVersion: Long? = null)

@Serializable
data class OwnerNoteRevision(val version: Long, val at: String = "", val body: String? = null)

@Serializable
data class OwnerNoteRestore(val version: Long)

@Serializable
data class OwnerIssueRequest(val repo: String, val title: String, val body: String)

@Serializable
data class OwnerIssueCreated(val number: Long, val url: String)

@Serializable
data class BoardJob(
    val id: String = "",
    val label: String = "",
    /** `running`, `waiting` or `quiet`. */
    val state: String = "",
    val type: String = "",
    val since: String? = null,
    @SerialName("quiet_since") val quietSince: String? = null,
)

@Serializable
data class BoardThread(
    val key: String = "",
    @SerialName("needs_you") val needsYou: Boolean = false,
    val count: Int = 0,
)

@Serializable
data class BoardDoc(
    val title: String = "",
    @SerialName("reader_path") val readerPath: String = "",
    val state: String = "",
)

@Serializable
data class BoardNeedsYou(
    /** `message` or `review`. */
    val kind: String = "",
    val text: String = "",
    /** A path on the sm host: `/messages/<id>` or the doc's page. */
    val url: String = "",
)

@Serializable
data class BoardWaitsOn(val repo: String = "", val number: Long = 0, val state: String = "")

@Serializable
data class BoardHolder(
    @SerialName("session_id") val sessionId: String = "",
    val name: String = "",
    /** `working`, `idle` or `stopped`. */
    val state: String = "",
    val provider: String = "",
    /** When the agent entered [state]. */
    val since: String? = null,
)

@Serializable
data class BoardPr(
    val repo: String = "",
    val number: Long = 0,
    val state: String = "",
    val url: String = "",
    /** sm's own review record for the PR (spec 1782 H4). */
    val review: BoardPrReview? = null,
)

@Serializable
data class BoardPrReview(
    /** `you` or `codex`. */
    val by: String = "",
    val round: Int = 0,
    /** `approved`, `changes_requested` or `comments`. */
    val verdict: String? = null,
    @SerialName("waiting_since") val waitingSince: String? = null,
)

@Serializable
data class BoardAlsoIn(@SerialName("lane_id") val laneId: Long = 0, val rank: Int = 0)

@Serializable
data class BoardChange(val ts: String = "", val kind: String = "", val text: String = "")

@Serializable
data class BoardOtherGroup(val repo: String = "", val tickets: List<BoardTicket> = emptyList())

@Serializable
data class BoardStartDefaults(
    val provider: String = "claude",
    val model: String? = null,
    @SerialName("reasoning_effort") val reasoningEffort: String = "high",
)

@Serializable
data class BoardBadge(val count: Int = 0)

@Serializable
data class BoardOrderRequest(@SerialName("lane_ids") val laneIds: List<Long>)

@Serializable
data class BoardLaneRequest(val repo: String, val number: Long)

@Serializable
data class BoardLaneAdded(val message: String = "")

/** `GET /client/board/start-options`: the checkout, name and brief Start fills in. */
@Serializable
data class BoardStartOptions(
    @SerialName("working_dir") val workingDir: String = "",
    val name: String = "",
    val brief: String = "",
    @SerialName("review_policy") val reviewPolicy: StartReviewPolicy? = null,
)

@Serializable
data class BoardStartRequest(
    val repo: String,
    val number: Long,
    /** `claude` or `codex-fork`. */
    val provider: String,
    val model: String? = null,
    @SerialName("reasoning_effort") val reasoningEffort: String? = null,
    val name: String? = null,
    val brief: String? = null,
    /** Stores the ticket's review policy, set by the owner, before the author starts. */
    val reviewer: Reviewer? = null,
    /** Start anyway: start a blocked ticket (spec 1782 H3). */
    @SerialName("start_blocked") val startBlocked: Boolean = false,
)

@Serializable
data class BoardCloseRequest(val repo: String, val number: Long)

@Serializable
data class BoardStarted(@SerialName("session_id") val sessionId: String = "", val name: String = "")

/** `POST /client/bug-reports` (spec 1859 A1). */
@OptIn(kotlinx.serialization.ExperimentalSerializationApi::class)
@Serializable
data class BugReportRequest(
    val text: String,
    /** Always `android` from this app; sent although it is the default. */
    @kotlinx.serialization.EncodeDefault val client: String = "android",
    @SerialName("client_version") val clientVersion: String,
    val page: String,
    val route: String,
    @SerialName("page_data") val pageData: kotlinx.serialization.json.JsonObject,
    @SerialName("screenshot_png") val screenshotPng: String? = null,
    /** Present when "Start an agent" is on. */
    val start: BugReportStart? = null,
)

@Serializable
data class BugReportStart(
    /** `claude` or `codex-fork`. */
    val provider: String,
    val model: String? = null,
    @SerialName("reasoning_effort") val reasoningEffort: String? = null,
    val reviewer: Reviewer? = null,
)

@Serializable
data class BugReportIssue(
    val repo: String = "",
    val number: Long = 0,
    val url: String = "",
    val title: String = "",
)

@Serializable
data class BugReportFiled(
    @SerialName("bug_id") val bugId: String = "",
    val issue: BugReportIssue = BugReportIssue(),
    @SerialName("facts_url") val factsUrl: String? = null,
    @SerialName("on_board") val onBoard: Boolean = true,
    @SerialName("board_note") val boardNote: String? = null,
    val started: BoardStarted? = null,
    @SerialName("start_error") val startError: String? = null,
)

/** `GET /client/bug-reports/options`: where a bug is filed and where its agent works. */
@Serializable
data class BugReportOptions(
    val repo: String = "",
    @SerialName("working_dir") val workingDir: String? = null,
    @SerialName("review_policy") val reviewPolicy: StartReviewPolicy? = null,
)

/** Wording comes from the same server snapshot as the web Queue card. */
@Serializable
data class LocalModelCard(
    val state: String = "unloaded",
    @SerialName("model_text") val modelText: String = "unloaded",
    @SerialName("seats_text") val seatsText: String = "0 of 0",
    @SerialName("memory_text") val memoryText: String = "Unknown",
    @SerialName("reload_text") val reloadText: String? = null,
)
