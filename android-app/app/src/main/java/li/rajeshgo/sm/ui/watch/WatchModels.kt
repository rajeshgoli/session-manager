package li.rajeshgo.sm.ui.watch

import java.time.Duration
import java.time.OffsetDateTime
import java.time.format.DateTimeParseException
import li.rajeshgo.sm.data.model.BackgroundJob
import li.rajeshgo.sm.data.model.ClientSession
import li.rajeshgo.sm.data.model.PersistedWhatSummary
import li.rajeshgo.sm.data.model.PersistedWhatSummaryEntry
import li.rajeshgo.sm.data.model.SessionDetail
import li.rajeshgo.sm.data.model.WhatRequestRecord


data class WatchSection(
    val repoKey: String,
    val repoLabel: String,
    val roots: List<WatchSessionNode>,
)

data class WatchSessionNode(
    val session: ClientSession,
    val sameRepoChildren: List<WatchSessionNode>,
    val crossRepoGroups: List<WatchRepoGroup>,
)

data class WatchRepoGroup(
    val repoKey: String,
    val repoLabel: String,
    val children: List<WatchSessionNode>,
)

const val RETIRE_SESSION_ACTION_LABEL = "Retire"
const val SIGN_IN_TO_RETIRE_SESSIONS_MESSAGE = "Sign in to retire sessions"

enum class SessionVisualState {
    Active,
    Inactive,
    Stopped,
}

enum class WhatRequestMode {
    Full,
    Update,
}

data class WhatSummaryEntry(
    val requestId: String,
    val markdown: String,
    val createdAt: String,
    val isUpdate: Boolean,
)

data class WhatUiState(
    val targetSessionId: String,
    val targetName: String,
    val entries: List<WhatSummaryEntry> = emptyList(),
    val requestId: String? = null,
    val status: String = "idle",
    val activeMode: WhatRequestMode? = null,
    val createdAt: String? = null,
    val finishedAt: String? = null,
    val error: String? = null,
)

fun WhatUiState.isTerminal(): Boolean = status in setOf("completed", "failed", "timed_out")

fun WhatUiState.withRecord(record: WhatRequestRecord): WhatUiState {
    val completedEntry = record.result
        ?.trim()
        ?.takeIf { record.status == "completed" && it.isNotEmpty() }
        ?.takeIf { result -> entries.none { it.requestId == record.requestId && it.markdown == result } }
        ?.let { result ->
            WhatSummaryEntry(
                requestId = record.requestId,
                markdown = result,
                createdAt = record.finishedAt ?: record.createdAt,
                isUpdate = activeMode == WhatRequestMode.Update,
            )
        }
    val updatedEntries = when {
        completedEntry == null -> entries
        activeMode == WhatRequestMode.Full -> listOf(completedEntry)
        else -> entries + completedEntry
    }
    return copy(
        entries = updatedEntries,
        requestId = record.requestId,
        status = record.status,
        createdAt = record.createdAt,
        finishedAt = record.finishedAt,
        error = record.error,
        activeMode = activeMode.takeUnless { record.status in setOf("completed", "failed", "timed_out") },
    )
}

fun WhatUiState.toPersisted(): PersistedWhatSummary {
    return PersistedWhatSummary(
        targetSessionId = targetSessionId,
        targetName = targetName,
        entries = entries.map { entry ->
            PersistedWhatSummaryEntry(
                requestId = entry.requestId,
                markdown = entry.markdown,
                createdAt = entry.createdAt,
                isUpdate = entry.isUpdate,
            )
        },
        updatedAt = entries.lastOrNull()?.createdAt ?: OffsetDateTime.now().toString(),
    )
}

fun PersistedWhatSummary.toUiState(): WhatUiState {
    return WhatUiState(
        targetSessionId = targetSessionId,
        targetName = targetName,
        entries = entries.map { entry ->
            WhatSummaryEntry(
                requestId = entry.requestId,
                markdown = entry.markdown,
                createdAt = entry.createdAt,
                isUpdate = entry.isUpdate,
            )
        },
        status = if (entries.isEmpty()) "idle" else "completed",
    )
}

fun buildWhatUpdatePrompt(entries: List<WhatSummaryEntry>): String {
    val prefix = "Summarize only what has changed since this prior summary. " +
        "Do not repeat unchanged work. Most recent prior summary excerpt: "
    val priorSummary = entries
        .joinToString(" ") { it.markdown }
        .replace(Regex("\\s+"), " ")
        .trim()
    return prefix + priorSummary.takeLastUtf8Bytes(4 * 1024 - prefix.toByteArray().size)
}

private fun String.takeLastUtf8Bytes(maxBytes: Int): String {
    val output = StringBuilder()
    var index = length
    var usedBytes = 0
    while (index > 0) {
        val codePoint = codePointBefore(index)
        val value = String(Character.toChars(codePoint))
        val bytes = value.toByteArray().size
        if (usedBytes + bytes > maxBytes) break
        output.insert(0, value)
        usedBytes += bytes
        index -= Character.charCount(codePoint)
    }
    return output.toString()
}

fun sessionDisplayName(session: ClientSession): String {
    return (if (session.kind == "shell") "▹ " else "") + (session.friendlyName?.takeIf { it.isNotBlank() } ?: session.name.ifBlank { session.id })
}

fun repoKey(workingDir: String): String = workingDir.trim().ifBlank { "unknown" }

fun repoLabel(workingDir: String): String {
    val normalized = repoKey(workingDir)
    return normalized.substringAfterLast('/').ifBlank { normalized } + "/"
}

private fun sortSessions(left: ClientSession, right: ClientSession): Int {
    return compareValuesBy(
        left,
        right,
        { sessionPriority(it) },
        { sessionDisplayName(it).lowercase() },
        { it.id },
    )
}

private fun sessionPriority(session: ClientSession): Int {
    return when {
        isOperationallyActive(session) -> 0
        session.status == "idle" -> 1
        session.status == "stopped" -> 2
        else -> 3
    }
}

fun isActiveSession(session: ClientSession): Boolean = sessionPriority(session) == 0

fun isOperationallyActive(session: ClientSession): Boolean {
    val rawActivity = session.activityState?.trim()
    val activity = activityLabel(rawActivity)
    return when {
        activity == "working" || activity == "thinking" || activity == "waiting" || activity == "background" ||
            activity == "approve" -> true
        !rawActivity.isNullOrEmpty() -> false
        else -> session.status == "running"
    }
}

fun sessionVisualState(session: ClientSession): SessionVisualState {
    return when {
        session.status == "stopped" -> SessionVisualState.Stopped
        isOperationallyActive(session) -> SessionVisualState.Active
        else -> SessionVisualState.Inactive
    }
}

fun projectedStatusLabel(session: ClientSession): String {
    val rawActivity = session.activityState?.trim()
    val activity = activityLabel(rawActivity)
    return when {
        session.status == "stopped" -> "stopped"
        isWaitingForResult(session) -> "waiting for result"
        isOperationallyActive(session) -> activity
        !rawActivity.isNullOrEmpty() -> activity
        session.status == "running" -> "running"
        session.status.isNotBlank() -> session.status
        else -> "idle"
    }
}

private fun nodePriority(node: WatchSessionNode): Int {
    val childPriorities = node.sameRepoChildren.map(::nodePriority)
    val crossRepoPriorities = node.crossRepoGroups.flatMap { group -> group.children.map(::nodePriority) }
    return (listOf(sessionPriority(node.session)) + childPriorities + crossRepoPriorities).minOrNull() ?: 3
}

fun hasActiveBranch(node: WatchSessionNode): Boolean {
    return isActiveSession(node.session) ||
        node.sameRepoChildren.any(::hasActiveBranch) ||
        node.crossRepoGroups.any { group -> group.children.any(::hasActiveBranch) }
}

fun hasIdleBranch(node: WatchSessionNode): Boolean {
    return !isActiveSession(node.session) ||
        node.sameRepoChildren.any(::hasIdleBranch) ||
        node.crossRepoGroups.any { group -> group.children.any(::hasIdleBranch) }
}

private fun sortNodes(nodes: List<WatchSessionNode>): List<WatchSessionNode> {
    return nodes.sortedWith(
        compareBy<WatchSessionNode>({ nodePriority(it) }, { sessionDisplayName(it.session).lowercase() }, { it.session.id })
    )
}

private fun sectionPriority(section: WatchSection): Int {
    return section.roots.map(::nodePriority).minOrNull() ?: 3
}

fun buildSections(sessions: List<ClientSession>): List<WatchSection> {
    val sessionsById = sessions.associateBy { it.id }
    val rootsByRepo = linkedMapOf<String, MutableList<ClientSession>>()
    val sameRepoChildren = linkedMapOf<String, MutableList<ClientSession>>()
    val crossRepoChildren = linkedMapOf<String, LinkedHashMap<String, MutableList<ClientSession>>>()
    val repoKeys = linkedSetOf<String>()

    sessions.forEach { session ->
        val key = repoKey(session.workingDir)
        repoKeys.add(key)
        val parentId = session.parentSessionId?.takeIf { it.isNotBlank() }
        if (parentId == null) {
            rootsByRepo.getOrPut(key) { mutableListOf() }.add(session)
            return@forEach
        }
        val parent = sessionsById[parentId]
        if (parent == null) {
            rootsByRepo.getOrPut(key) { mutableListOf() }.add(session)
            return@forEach
        }
        val parentRepo = repoKey(parent.workingDir)
        if (parentRepo == key) {
            sameRepoChildren.getOrPut(parentId) { mutableListOf() }.add(session)
        } else {
            crossRepoChildren
                .getOrPut(parentId) { linkedMapOf() }
                .getOrPut(key) { mutableListOf() }
                .add(session)
        }
    }

    fun buildNode(session: ClientSession): WatchSessionNode {
        val localChildren = (sameRepoChildren[session.id] ?: emptyList())
            .sortedWith(::sortSessions)
            .map(::buildNode)
        val remoteGroups = (crossRepoChildren[session.id] ?: linkedMapOf()).entries
            .sortedBy { repoLabel(it.key).lowercase() }
            .map { (key, children) ->
                WatchRepoGroup(
                    repoKey = key,
                    repoLabel = repoLabel(key),
                    children = sortNodes(children.sortedWith(::sortSessions).map(::buildNode)),
                )
            }
        return WatchSessionNode(session, sortNodes(localChildren), remoteGroups)
    }

    return repoKeys.sortedBy { repoLabel(it).lowercase() }
        .mapNotNull { key ->
            val roots = sortNodes((rootsByRepo[key] ?: emptyList()).sortedWith(::sortSessions).map(::buildNode))
            if (roots.isEmpty()) null else WatchSection(key, repoLabel(key), roots)
        }
        .sortedWith(compareBy<WatchSection>({ sectionPriority(it) }, { it.repoLabel.lowercase() }, { it.repoKey }))
}

/** The status filter and search box: [query] matches name, id, repo, role, provider, status or alias. */
fun sessionMatches(session: ClientSession, statusFilter: String, query: String): Boolean {
    val normalizedQuery = query.trim().lowercase()
    if (statusFilter != "all" && !matchesStatusFilter(session, statusFilter)) {
        return false
    }
    if (normalizedQuery.isBlank()) {
        return true
    }
    val haystack = buildString {
        append(session.id)
        append(' ')
        append(session.name)
        append(' ')
        append(sessionDisplayName(session))
        append(' ')
        append(session.tmuxSession)
        append(' ')
        append(session.workingDir)
        append(' ')
        append(session.role ?: "")
        append(' ')
        append(session.provider ?: "")
        append(' ')
        append(session.agentStatusText ?: "")
        append(' ')
        append(session.aliases.joinToString(" "))
    }.lowercase()
    return haystack.contains(normalizedQuery)
}

fun filterSections(sections: List<WatchSection>, statusFilter: String, query: String): List<WatchSection> {
    fun matches(session: ClientSession): Boolean = sessionMatches(session, statusFilter, query)

    fun filterNode(node: WatchSessionNode): WatchSessionNode? {
        val sameRepoChildren = node.sameRepoChildren.mapNotNull(::filterNode)
        val crossRepoGroups = node.crossRepoGroups
            .map { group -> group.copy(children = group.children.mapNotNull(::filterNode)) }
            .filter { it.children.isNotEmpty() }

        return if (matches(node.session) || sameRepoChildren.isNotEmpty() || crossRepoGroups.isNotEmpty()) {
            node.copy(sameRepoChildren = sameRepoChildren, crossRepoGroups = crossRepoGroups)
        } else {
            null
        }
    }

    return sections.mapNotNull { section ->
        val roots = section.roots.mapNotNull(::filterNode)
        if (roots.isEmpty()) null else section.copy(roots = roots)
    }
}

fun matchesStatusFilter(session: ClientSession, statusFilter: String): Boolean {
    return when (statusFilter) {
        "all" -> true
        "running" -> isOperationallyActive(session)
        "idle" -> !isOperationallyActive(session) && session.status != "stopped"
        "stopped" -> session.status == "stopped"
        else -> session.status == statusFilter
    }
}

fun parseIso(value: String?): OffsetDateTime? {
    if (value.isNullOrBlank()) {
        return null
    }
    return try {
        OffsetDateTime.parse(value)
    } catch (_: DateTimeParseException) {
        null
    }
}

private fun elapsedLabel(seconds: Long): String {
    return when {
        seconds < 60 -> "${seconds}s"
        seconds < 3600 -> "${seconds / 60}m"
        seconds < 86400 -> "${seconds / 3600}h"
        else -> "${seconds / 86400}d"
    }
}

fun ageFromIso(value: String?): String {
    val parsed = parseIso(value) ?: return "-"
    val seconds = Duration.between(parsed, OffsetDateTime.now(parsed.offset)).seconds.coerceAtLeast(0)
    return elapsedLabel(seconds)
}

/** "started 2h 10m ago · 410 M": a background job's second line (sm#2412). */
fun backgroundJobLine(job: BackgroundJob, now: OffsetDateTime = OffsetDateTime.now()): String {
    val memory = job.memoryBytes?.let { bytes ->
        val mib = bytes / (1024.0 * 1024.0)
        if (mib >= 1024) "%.1f G".format(mib / 1024) else "${mib.toLong()} M"
    }
    return listOfNotNull(factAge(job.startedAt, now)?.let { "started $it ago" }, memory).joinToString(" · ")
}

fun formatAge(lastActivity: String?, activityState: String?): String {
    val parsed = parseIso(lastActivity) ?: return "-"
    val seconds = Duration.between(parsed, OffsetDateTime.now(parsed.offset)).seconds.coerceAtLeast(0)
    return if (activityState == "working" || activityState == "thinking") "${seconds}s" else "${seconds / 60}m"
}

fun formatDateTime(value: String?): String {
    val parsed = parseIso(value) ?: return value ?: "-"
    val local = parsed.toLocalDateTime()
    return "%s %d %02d:%02d".format(local.month.name.lowercase().replaceFirstChar { it.titlecase() }.take(3), local.dayOfMonth, local.hour, local.minute)
}

fun activityLabel(state: String?): String {
    return when (state) {
        // The agent's turn stopped but commands it started are still
        // running — distinct from waiting on a human (sm#2412).
        "waiting" -> "background"
        // Blocked on an Allow prompt only the owner can answer (sm#1743).
        "waiting_permission" -> "approve"
        "waiting_input" -> "waiting"
        null, "" -> "idle"
        else -> state
    }
}

fun lastSummary(session: ClientSession): String {
    return when (session.provider) {
        "codex" -> "n/a (no hooks)"
        "codex-app" -> session.lastActionSummary?.let { summary ->
            session.lastActionAt?.let { "$summary (${ageFromIso(it)})" } ?: summary
        } ?: "-"
        else -> session.lastToolName?.let { tool ->
            session.lastToolCall?.let { "$tool (${ageFromIso(it)})" } ?: tool
        } ?: session.lastToolCall?.let { "tool (${ageFromIso(it)})" } ?: "-"
    }
}

fun statusSummary(session: ClientSession): String? {
    val text = session.agentStatusText?.trim()?.takeIf { it.isNotEmpty() } ?: return null
    val ageSuffix = session.agentStatusAt?.let { " (${ageFromIso(it)})" } ?: ""
    return "$text$ageSuffix"
}

fun parentLabel(session: ClientSession, sessionsById: Map<String, ClientSession>): String {
    val parentId = session.parentSessionId?.takeIf { it.isNotBlank() } ?: return "-"
    val parent = sessionsById[parentId] ?: return parentId
    val name = sessionDisplayName(parent)
    return if (name == parentId) parentId else "$name [$parentId]"
}

fun detailLines(
    session: ClientSession,
    detail: SessionDetail?,
    hasSummary: Boolean,
): List<String> {
    val lines = mutableListOf<String>()
    session.agentStatusText?.let { lines += "status: \"$it\"${session.agentStatusAt?.let { at -> " (${ageFromIso(at)})" } ?: ""}" }
    session.pendingAdoptionProposals.filter { (it.status ?: "pending") == "pending" }.forEach { proposal ->
        val proposerName = proposal.proposerName ?: proposal.proposerSessionId ?: "unknown"
        val proposerId = proposal.proposerSessionId ?: "unknown"
        lines += "adopt: pending from $proposerName [$proposerId]${proposal.createdAt?.let { " (${ageFromIso(it)})" } ?: ""}"
    }
    if (!hasSummary) {
        val actions = detail?.actionLines
            ?.take(5)
            ?.filterNot { it == "-" || it.startsWith("n/a") }
        if (actions == null) {
            lines += "recent activity:"
            lines += "  loading..."
        } else if (actions.isNotEmpty()) {
            lines += "recent activity:"
            lines += actions
        }
        lines += "last 10 tail lines:"
        lines += (detail?.tailLines ?: listOf("  loading..."))
    }
    detail?.lastError?.let { lines += "warning: $it" }
    return lines
}

fun formatContextPercentage(value: Double?): String? {
    val percentage = value?.takeIf { it.isFinite() && it >= 0.0 } ?: return null
    val rounded = kotlin.math.round(percentage * 10.0) / 10.0
    return if (rounded % 1.0 == 0.0) {
        "${rounded.toInt()}%"
    } else {
        "$rounded%"
    }
}

fun isWaitingForResult(session: ClientSession): Boolean =
    session.status != "stopped" && session.activityState == "idle" && !session.obligations?.waitingOn.isNullOrEmpty()

fun waitingSummary(session: ClientSession): String? {
    val waits = session.obligations?.waitingOn.orEmpty()
    if (waits.isEmpty()) return null
    val prefix = if (isWaitingForResult(session)) "Waiting for " else "Pending: "
    return if (waits.size == 1) prefix + waits.first().label + " · " + ageFromIso(waits.first().since)
    else prefix + listOf("queue_job" to "job", "review" to "review", "owner_review" to "owner review", "owner_message" to "message", "agent_wait" to "agent wait").mapNotNull { (kind, label) ->
        val count = waits.count { it.kind == kind }
        if (count == 0) null else "$count $label${if (count == 1) "" else "s"}"
    }.joinToString(" and ")
}

fun jobSummary(job: li.rajeshgo.sm.data.model.SessionJob): String {
    val context = when (job.state) {
        "pending" -> job.holding?.summary ?: when (job.holdingReason) {
            "awaiting_tests" -> "Tests ahead"
            "perf_running" -> "Performance run in progress"
            "perf_cooldown" -> "Performance cooldown"
            "concurrency_cap" -> "Waiting for a free slot"
            else -> job.holdingReason?.replace('_', ' ') ?: "Waiting for scheduler"
        }
        "running" -> job.pid?.takeIf { it > 0 }?.let { "PID $it" } ?: "Running"
        else -> job.exitCode?.let { "Exit $it" } ?: job.state
    }
    return "${job.label} · ${job.state} · $context"
}

fun obligationDetails(session: ClientSession): List<String> = buildList {
    session.jobs.forEach { job ->
        add(jobSummary(job))
        job.holding?.detail?.let { add(it) }
    }
    session.obligations?.waitingOn.orEmpty().forEach {
        add("${it.label} · ${it.state.replace('_', ' ')} · ${ageFromIso(it.since)}")
        it.lastPolledAt?.let { at -> add("Last checked ${ageFromIso(at)} ago") }
        it.lastError?.let { error -> add("Review check: $error") }
    }
    session.obligations?.reviewHistory.orEmpty().forEach {
        add("${it.repo} #${it.prNumber} · ${it.landedCount} reviews landed · ${it.landedRequestedByAgent}/${it.requestedByAgent} requested by this agent landed")
    }
}

fun terminalConnectionLabel(status: String): String = when (status) {
    "attached" -> "Connected"
    "requesting ticket", "authenticating", "connecting" -> "Connecting…"
    "retrying attach", "reconnecting" -> "Reconnecting…"
    "paused" -> "Connection paused"
    "failed", "detached" -> "Connection unavailable"
    else -> status.replaceFirstChar { it.titlecase() }
}

fun terminalStatusAfterServerEvent(current: String, event: String): String =
    if (event in setOf("pong", "resized")) current else event

fun summaryAgeLabel(timestamp: String?, now: OffsetDateTime = OffsetDateTime.now()): String {
    val parsed = parseIso(timestamp) ?: return "Time unavailable"
    val minutes = Duration.between(parsed, now).toMinutes().coerceAtLeast(0)
    return when {
        minutes < 1 -> "Just now"
        minutes < 60 -> "$minutes min${if (minutes == 1L) "" else "s"} ago"
        minutes < 1440 -> "${minutes / 60} hour${if (minutes / 60 == 1L) "" else "s"} ago"
        else -> "${minutes / 1440} day${if (minutes / 1440 == 1L) "" else "s"} ago"
    }
}

/** How the app names the owner until the server says (`owner_name`, sm#1580). */
const val DEFAULT_OWNER_NAME = "Owner"

/**
 * Prefilled message the Follow dialog sends the agent; sm adds the `[sm follow]` marker
 * (sm#1569). [ownerName] is the server's `owner_name` setting (sm#1580).
 */
fun defaultFollowMessage(ownerName: String): String {
    val name = ownerName.trim().ifEmpty { DEFAULT_OWNER_NAME }
    return "$name is following you from the sm app. When your task is done, commit a completion report " +
        "(conclusion first, written for $name), publish it with `sm doc publish <path>`, then run " +
        "`sm task-complete`. Publish before task-complete: the notification links to the newest doc you published."
}

const val NOTIFICATIONS_OFF_MESSAGE = "Notifications off — you'll be emailed instead"

fun isStoppedSession(session: ClientSession): Boolean = session.status == "stopped"

/** Attention sections in the server's order (spec 1782 B), with their headings. */
val ATTENTION_SECTIONS = listOf(
    // An agent that ran `sm blocked` (sm#2494).
    "blocked" to "BLOCKED ON YOU",
    "you" to "NEEDS YOU",
    "finished" to "FINISHED",
    "waiting_long" to "WAITING LONG",
    "moving" to "MOVING",
    "waiting" to "WAITING",
    "idle" to "IDLE",
    "stopped" to "STOPPED",
)

data class AttentionGroup(val section: String, val label: String, val sessions: List<ClientSession>)

/** The server's section; a stopped agent, or one `/watch/state` did not list, falls back without guessing more. */
fun attentionSection(session: ClientSession): String = when {
    session.status == "stopped" -> "stopped"
    else -> session.attention?.section?.takeIf { section -> ATTENTION_SECTIONS.any { it.first == section } } ?: "idle"
}

fun isHiddenShell(session: ClientSession): Boolean = session.kind == "shell" && session.hidden && session.status != "stopped"

/** Live hidden shells matching the list's filter and search, by name (sm#2460). */
fun hiddenShells(sessions: List<ClientSession>, statusFilter: String, query: String): List<ClientSession> =
    sessions.filter { isHiddenShell(it) && sessionMatches(it, statusFilter, query) }.sortedBy { sessionDisplayName(it).lowercase() }

/** Watch by attention: sections in order, each sorted by the server's order key, then name. */
fun attentionGroups(sessions: List<ClientSession>, statusFilter: String, query: String): List<AttentionGroup> {
    val bySection = sessions.filter { sessionMatches(it, statusFilter, query) }.groupBy(::attentionSection)
    return ATTENTION_SECTIONS.mapNotNull { (section, label) ->
        bySection[section]?.sortedWith(
            compareBy<ClientSession>({ it.attention?.orderKey.orEmpty() }, { sessionDisplayName(it).lowercase() }, { it.id }),
        )?.let { AttentionGroup(section, "$label · ${it.size}", it) }
    }
}

/** The ticket the agent holds, as "#1771". */
fun ticketLabel(session: ClientSession): String? =
    (session.obligations?.claims.orEmpty().firstOrNull { it.kind == "ticket" && it.number > 0 } ?: session.lastTicket)?.let { "#${it.number}" }

/** The title of the ticket [ticketLabel] names, shown under the agent's name (sm#1900). */
fun ticketTitle(session: ClientSession): String? =
    (session.obligations?.claims.orEmpty().firstOrNull { it.kind == "ticket" && it.number > 0 } ?: session.lastTicket)?.title?.trim()?.takeIf { it.isNotEmpty() }

/** 1710's age rule: under an hour "{m}m", otherwise "{h}h {m}m". */
fun factAge(since: String?, now: OffsetDateTime = OffsetDateTime.now()): String? {
    val parsed = parseIso(since) ?: return null
    val minutes = Duration.between(parsed, now).toMinutes().coerceAtLeast(0)
    return if (minutes < 60) "${minutes}m" else "${minutes / 60}h ${minutes % 60}m"
}

/** The agent fact: "● Working 1m", "○ Idle 7m" or "■ Stopped". */
fun agentFactText(session: ClientSession, now: OffsetDateTime = OffsetDateTime.now()): String {
    val agent = session.facts?.agent
    val state = if (session.status == "stopped") "stopped" else agent?.state ?: "idle"
    val age = factAge(agent?.since, now)?.let { " $it" }.orEmpty()
    return when (state) {
        "working" -> "● Working$age"
        "stopped" -> "■ Stopped"
        else -> "○ Idle$age"
    }
}

/**
 * Line 2 of a Watch row (spec 1782 J2): "#1771 · ○ Idle 7m · No jobs". A
 * finished agent reads "#1855 · finished 4h 46m", plus its jobs when it has any.
 */
fun rowFactsLine(session: ClientSession, now: OffsetDateTime = OffsetDateTime.now()): String {
    if (session.kind == "shell") return session.facts?.text ?: "last input ${formatAge(session.lastActivity, session.activityState)}"
    val jobs = session.facts?.jobs
    val finished = session.facts?.finished
    val parts = if (attentionSection(session) == "finished" && finished != null) {
        listOfNotNull(
            ticketLabel(session),
            "finished${factAge(finished.at, now)?.let { " $it" }.orEmpty()}",
            jobs?.text?.takeIf { it.isNotBlank() && it != "No jobs" },
        )
    } else {
        listOfNotNull(ticketLabel(session), agentFactText(session, now), jobs?.text?.takeIf { it.isNotBlank() } ?: "No jobs")
    }
    return parts.joinToString(" · ")
}

/** Line 3 when the agent needs the owner: "◆ 7m: 1771 is waiting for… (+1 more)". */
fun youLine(session: ClientSession, now: OffsetDateTime = OffsetDateTime.now()): String? {
    val you = session.facts?.you ?: return null
    val age = factAge(you.since, now)?.let { "$it: " }.orEmpty()
    val more = if (you.more > 0) " (+${you.more} more)" else ""
    val mark = if (you.kind == "blocked") "◆ Blocked · " else "◆ "
    return "$mark$age${you.text.trim()}$more"
}

/** Line 3 for a finished agent the owner has not read: the first line of its last turn message. */
fun finishedLine(session: ClientSession): String? {
    val finished = session.facts?.finished?.takeIf { !it.read } ?: return null
    val text = finished.text?.lineSequence()?.map { it.trim() }?.firstOrNull { it.isNotEmpty() }
    return "✔ ${text ?: "Finishing…"}"
}

internal fun providerTag(provider: String?): String = when (provider) {
    null, "", "claude" -> "CLAUDE"
    "opencode" -> "LOCAL"
    "agy" -> "AGY"
    "codex", "codex-fork", "codex-app" -> "CODEX"
    else -> provider.uppercase()
}
