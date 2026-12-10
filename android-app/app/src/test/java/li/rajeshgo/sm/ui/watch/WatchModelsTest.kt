package li.rajeshgo.sm.ui.watch

import li.rajeshgo.sm.data.model.BackgroundJob
import li.rajeshgo.sm.data.model.ClientSession
import li.rajeshgo.sm.data.model.SessionDetail
import li.rajeshgo.sm.data.model.WhatRequestRecord
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class WatchModelsTest {
    @Test fun configuredAgentTypesMatchAllThreeLaunchFieldsExactly() {
        val settings = kotlinx.serialization.json.Json.parseToJsonElement("""{"new_agent":{"agent_types":[
            {"name":"Fast","provider":"codex-fork","model":"gpt-6-sol","effort":"medium"},
            {"name":"Deep","provider":"claude","model":"fable","effort":"max"},
            {"name":"Defaults","provider":"claude","model":null,"effort":null}]}}""") as kotlinx.serialization.json.JsonObject
        val types = agentTypeChoices(settings)
        assertEquals(listOf("Fast", "Deep", "Defaults"), types.map { it.name })
        assertEquals("Fast", matchAgentType(types, "codex-fork", "gpt-6-sol", "medium")?.name)
        val duplicate = types.first().copy(name = "Also fast")
        assertEquals("Also fast", matchAgentType(types + duplicate, "codex-fork", "gpt-6-sol", "medium", "Also fast")?.name)
        assertEquals("Fast", matchAgentType(types + duplicate, "codex-fork", "gpt-6-sol", "medium", "Removed")?.name)
        assertEquals(null, matchAgentType(types, "codex", "gpt-6-sol", "medium"))
        assertEquals(null, matchAgentType(types, "codex-fork", "gpt-6-astra", "medium"))
        assertEquals(null, matchAgentType(types, "codex-fork", "gpt-6-sol", "high"))
        assertEquals("Defaults", matchAgentType(types, "claude", null, null)?.name)
        assertTrue(agentTypeChoices(kotlinx.serialization.json.JsonObject(emptyMap())).isEmpty())
    }

    @Test fun releasedTicketRemainsVisibleButCurrentClaimWins() {
        val previous = li.rajeshgo.sm.data.model.SessionClaim(kind = "ticket", number = 1928, title = "App fixes", state = "closed")
        val finished = session(status = "idle", activityState = "idle").copy(lastTicket = previous)
        assertEquals("App fixes", ticketTitle(finished))
        assertEquals("#1928", ticketLabel(finished))
        val current = previous.copy(number = 1930, title = "Next task", state = "open")
        val resumed = finished.copy(obligations = li.rajeshgo.sm.data.model.SessionObligations(sessionId = finished.id, claims = listOf(current)))
        assertEquals("Next task", ticketTitle(resumed))
        assertEquals("#1930", ticketLabel(resumed))
    }

    @Test
    fun cloningIsAvailableOnlyForProvidersTheServerCanLaunch() {
        for (provider in listOf("claude", "codex", "codex-fork", "agy")) assertTrue(supportsSessionCloning(provider))
        for (provider in listOf("codex-app", "shell", "unknown", "", null)) assertFalse(supportsSessionCloning(provider))
    }

    @Test
    fun agyProviderTagLabelTintEffortsAndQuickStartDeduplication() {
        assertEquals("AGY", providerTag("agy"))
        assertEquals("Agy", li.rajeshgo.sm.ui.links.providerLabel("agy"))
        assertEquals(li.rajeshgo.sm.ui.theme.Emerald, providerTint("agy"))
        assertEquals(listOf("low", "medium", "high", "xhigh", "max"), startEfforts("agy"))
        val withoutAgy = listOf(AgentTypeChoice("Mid", "claude", "opus[1m]", "high"))
        assertFalse(hasCustomAgyAgentType(withoutAgy))
        val withAgy = withoutAgy + AgentTypeChoice("Agy Custom", "agy", "gemini-4-neon-xhigh", "xhigh")
        assertTrue(hasCustomAgyAgentType(withAgy))
    }

    @Test
    fun remoteControlSupportsClaudeAndAntigravityLinksOnly() {
        val claude = session(status = "running", activityState = "working").copy(
            provider = "claude",
            remoteControl = li.rajeshgo.sm.data.model.RemoteControlLink(
                provider = "claude",
                url = "https://claude.ai/code/session_01Abc",
            ),
        )
        assertEquals("https://claude.ai/code/session_01Abc", remoteControlUrl(claude))
        assertEquals("Open in Claude", remoteControlLabel(claude))

        val agy = session(status = "running", activityState = "working").copy(
            provider = "agy",
            remoteControl = li.rajeshgo.sm.data.model.RemoteControlLink(
                provider = "agy",
                url = "https://antigravity.google.com/r/inst-1-v2?p=c%2Fconv-1",
            ),
        )
        assertEquals("https://antigravity.google.com/r/inst-1-v2?p=c%2Fconv-1", remoteControlUrl(agy))
        assertEquals("Open in Antigravity", remoteControlLabel(agy))

        val untrusted = agy.copy(
            remoteControl = li.rajeshgo.sm.data.model.RemoteControlLink(
                provider = "agy",
                url = "https://evil.example/r/inst-1-v2",
            ),
        )
        assertEquals(null, remoteControlUrl(untrusted))
    }

    @Test fun summaryAgeSeparatesMinutesHoursAndDays() {
        val now = java.time.OffsetDateTime.parse("2026-09-12T12:00:00Z")
        assertEquals("Just now", summaryAgeLabel(now.minusSeconds(15).toString(), now))
        assertEquals("5 mins ago", summaryAgeLabel(now.minusMinutes(5).toString(), now))
        assertEquals("2 hours ago", summaryAgeLabel(now.minusHours(2).toString(), now))
        assertEquals("3 days ago", summaryAgeLabel(now.minusDays(3).toString(), now))
        assertEquals("Time unavailable", summaryAgeLabel(null, now))
    }

    @Test
    fun resizeAndHeartbeatAcknowledgementsKeepTheComposerConnected() {
        assertEquals("attached", terminalStatusAfterServerEvent("attached", "resized"))
        assertEquals("attached", terminalStatusAfterServerEvent("attached", "pong"))
        assertEquals("attached", terminalStatusAfterServerEvent("authenticating", "attached"))
    }

    @Test
    fun creationSerializesTheChosenDefaultEffort() {
        val request = sessionTemplate(null)
        val encoded = kotlinx.serialization.json.Json.encodeToString(li.rajeshgo.sm.data.model.CreateSessionRequest.serializer(), request)
        assertTrue(encoded.contains("\"reasoning_effort\":\"high\""))
    }

    @Test
    fun clonePreservesLaunchSettingsWithoutCopyingIdentityOrPrompt() {
        val source = session(status = "idle", activityState = "idle").copy(provider = "codex-fork", model = "gpt-6", reasoningEffort = "medium", workingDir = "/work/repo")
        val template = sessionTemplate(source)
        assertEquals("codex-fork", template.provider)
        assertEquals("gpt-6", template.model)
        assertEquals("medium", template.reasoningEffort)
        assertEquals("/work/repo", template.workingDir)
        assertEquals(null, template.name)
        assertEquals(null, template.initialMessage)
        assertEquals("high", sessionTemplate(null).reasoningEffort)
        assertTrue(sessionTemplate(null).workingDir.endsWith("/fractal-algo-rust"))
    }

    @Test
    fun outstandingResultDoesNotMislabelWorkingOrStoppedAgents() {
        val obligation = li.rajeshgo.sm.data.model.SessionObligations("a", waitingOn = listOf(li.rajeshgo.sm.data.model.WaitingObligation(kind = "review", label = "Review #42")))
        val waiting = session(status = "idle", activityState = "idle").copy(obligations = obligation)
        assertTrue(isWaitingForResult(waiting))
        assertEquals("waiting for result", projectedStatusLabel(waiting))
        assertFalse(isWaitingForResult(waiting.copy(activityState = "working")))
        assertFalse(isWaitingForResult(waiting.copy(status = "stopped")))
        assertTrue(waitingSummary(waiting)!!.startsWith("Waiting for Review #42"))
        assertTrue(waitingSummary(waiting.copy(activityState = "working"))!!.startsWith("Pending:"))
    }

    @Test
    fun ownerReviewWaitsAreCountedByName() {
        val waits = listOf(
            li.rajeshgo.sm.data.model.WaitingObligation(kind = "queue_job", label = "Tests"),
            li.rajeshgo.sm.data.model.WaitingObligation(kind = "owner_review", label = "Owner review · Memo"),
        )
        val waiting = session(status = "idle", activityState = "idle")
            .copy(obligations = li.rajeshgo.sm.data.model.SessionObligations("a", waitingOn = waits))
        assertEquals("Waiting for 1 job and 1 owner review", waitingSummary(waiting))
    }

    @Test
    fun schedulerReasonAndRunningPidAreKeptOnTheirJobs() {
        val pending = li.rajeshgo.sm.data.model.SessionJob("j", label = "Tests", state = "pending", holdingReason = "concurrency_cap", pid = 42)
        assertTrue(jobSummary(pending).contains("free slot"))
        assertFalse(jobSummary(pending).contains("PID"))
        assertTrue(jobSummary(pending.copy(state = "running")).contains("PID 42"))
    }

    @Test
    fun retireSessionCopyUsesRetireLanguage() {
        assertEquals("Retire", RETIRE_SESSION_ACTION_LABEL)
        assertEquals("Sign in to retire sessions", SIGN_IN_TO_RETIRE_SESSIONS_MESSAGE)
        assertFalse(RETIRE_SESSION_ACTION_LABEL.contains("kill", ignoreCase = true))
        assertFalse(SIGN_IN_TO_RETIRE_SESSIONS_MESSAGE.contains("kill", ignoreCase = true))
    }

    @Test
    fun projectedStatusTreatsWorkingIdleSessionAsActive() {
        val session = session(status = "idle", activityState = "working")

        assertTrue(isOperationallyActive(session))
        assertTrue(isActiveSession(session))
        assertEquals("working", projectedStatusLabel(session))
        assertEquals(SessionVisualState.Active, sessionVisualState(session))
    }

    @Test
    fun backgroundWaitIsLabelledDistinctlyFromWaitingOnAHuman() {
        assertEquals("background", activityLabel("waiting"))
        assertEquals("waiting", activityLabel("waiting_input"))
        assertEquals("approve", activityLabel("waiting_permission"))
    }

    @Test
    fun backgroundWaitCountsAsOperationallyActive() {
        val session = session(status = "idle", activityState = "waiting")

        assertTrue(isOperationallyActive(session))
        assertEquals("background", projectedStatusLabel(session))
        assertEquals(SessionVisualState.Active, sessionVisualState(session))
    }

    @Test
    fun allOperationalActivityStatesUseActiveVisualTreatment() {
        listOf("working", "thinking", "waiting", "waiting_input", "waiting_permission")
            .forEach { activity ->
                val session = session(status = "running", activityState = activity)

                assertTrue(activity, isOperationallyActive(session))
                assertEquals(activity, SessionVisualState.Active, sessionVisualState(session))
            }
    }

    @Test
    fun runningFilterIncludesOperationallyActiveIdleSession() {
        val session = session(status = "idle", activityState = "working")
        val sections = buildSections(listOf(session))

        val runningSections = filterSections(sections, statusFilter = "running", query = "")
        val idleSections = filterSections(sections, statusFilter = "idle", query = "")

        assertEquals(listOf(session.id), runningSections.flatMap { it.roots }.map { it.session.id })
        assertTrue(idleSections.isEmpty())
    }

    @Test
    fun idleSessionStillProjectsAsIdle() {
        val session = session(status = "idle", activityState = "idle")

        assertFalse(isOperationallyActive(session))
        assertFalse(isActiveSession(session))
        assertEquals("idle", projectedStatusLabel(session))
        assertEquals(SessionVisualState.Inactive, sessionVisualState(session))
    }

    @Test
    fun runningSessionWithIdleActivityProjectsAsIdle() {
        val session = session(status = "running", activityState = "idle")
        val sections = buildSections(listOf(session))

        assertFalse(isOperationallyActive(session))
        assertFalse(isActiveSession(session))
        assertEquals("idle", projectedStatusLabel(session))
        assertEquals(SessionVisualState.Inactive, sessionVisualState(session))

        val runningSections = filterSections(sections, statusFilter = "running", query = "")
        val idleSections = filterSections(sections, statusFilter = "idle", query = "")

        assertTrue(runningSections.isEmpty())
        assertEquals(listOf(session.id), idleSections.flatMap { it.roots }.map { it.session.id })
    }

    @Test
    fun stoppedStatusWinsOverWorkingActivityVisualTreatment() {
        val session = session(status = "stopped", activityState = "working")

        assertEquals(SessionVisualState.Stopped, sessionVisualState(session))
    }

    @Test
    fun whatUiStateTracksTerminalServerRecord() {
        val initial = WhatUiState(
            targetSessionId = "sess-1",
            targetName = "agent",
            status = "pending",
            activeMode = WhatRequestMode.Full,
        )
        val completed = initial.withRecord(
            WhatRequestRecord(
                requestId = "btw-1",
                targetSessionId = "sess-1",
                targetProvider = "codex-fork",
                status = "completed",
                createdAt = "2026-07-29T00:00:00Z",
                finishedAt = "2026-07-29T00:00:02Z",
                result = "Current summary",
            )
        )

        assertTrue(completed.isTerminal())
        assertEquals("Current summary", completed.entries.single().markdown)
        assertFalse(completed.entries.single().isUpdate)
        assertEquals("btw-1", completed.requestId)
    }

    @Test
    fun whatUpdateAppendsChronologicallyAndPersists() {
        val existing = WhatUiState(
            targetSessionId = "sess-1",
            targetName = "agent",
            entries = listOf(
                WhatSummaryEntry("btw-1", "# Initial\n\n- Built API", "2026-07-29T00:00:00Z", false)
            ),
            status = "running",
            activeMode = WhatRequestMode.Update,
        )
        val updated = existing.withRecord(
            WhatRequestRecord(
                requestId = "btw-2",
                targetSessionId = "sess-1",
                targetProvider = "codex-fork",
                status = "completed",
                createdAt = "2026-07-29T00:10:00Z",
                finishedAt = "2026-07-29T00:10:02Z",
                result = "## Changed\n\n- Added tests",
            )
        )
        val restored = updated.toPersisted().toUiState()

        assertEquals(listOf("btw-1", "btw-2"), updated.entries.map { it.requestId })
        assertTrue(updated.entries.last().isUpdate)
        assertEquals(updated.entries, restored.entries)
        assertEquals("completed", restored.status)
    }

    @Test
    fun successfulRegenerationReplacesHistoryButFailureKeepsIt() {
        val existingEntry = WhatSummaryEntry(
            requestId = "btw-1",
            markdown = "# Existing",
            createdAt = "2026-07-29T00:00:00Z",
            isUpdate = false,
        )
        val regenerating = WhatUiState(
            targetSessionId = "sess-1",
            targetName = "agent",
            entries = listOf(existingEntry),
            status = "running",
            activeMode = WhatRequestMode.Full,
        )

        val failed = regenerating.withRecord(
            WhatRequestRecord(
                requestId = "btw-2",
                targetSessionId = "sess-1",
                targetProvider = "claude",
                status = "failed",
                createdAt = "2026-07-29T00:10:00Z",
                error = "unavailable",
            )
        )
        val completed = regenerating.withRecord(
            WhatRequestRecord(
                requestId = "btw-3",
                targetSessionId = "sess-1",
                targetProvider = "claude",
                status = "completed",
                createdAt = "2026-07-29T00:11:00Z",
                finishedAt = "2026-07-29T00:11:03Z",
                result = "# Fresh",
            )
        )

        assertEquals(listOf(existingEntry), failed.entries)
        assertEquals(listOf("# Fresh"), completed.entries.map { it.markdown })
    }

    @Test
    fun updatePromptIsSingleLineAndWithinServerByteLimit() {
        val prompt = buildWhatUpdatePrompt(
            listOf(
                WhatSummaryEntry(
                    requestId = "btw-1",
                    markdown = "# Summary\n\n" + "🌐 changed `code`\n".repeat(2_000),
                    createdAt = "2026-07-29T00:00:00Z",
                    isUpdate = false,
                ),
                WhatSummaryEntry(
                    requestId = "btw-2",
                    markdown = "## LATEST CHANGE\n\n- Kept the newest update",
                    createdAt = "2026-07-29T00:10:00Z",
                    isUpdate = true,
                ),
            )
        )

        assertTrue(prompt.startsWith("Summarize only what has changed"))
        assertFalse(prompt.contains('\n'))
        assertTrue(prompt.toByteArray().size <= 4 * 1024)
        assertTrue(prompt.contains("LATEST CHANGE"))
    }

    @Test
    fun compactDetailOmitsLowValueMetadataAndReplacesTailWhenSummaryExists() {
        val session = session(status = "running", activityState = "working")
        val detail = SessionDetail(
            actionLines = listOf("exec", "read"),
            tailLines = listOf("clean tail"),
        )

        val fallback = detailLines(session, detail, hasSummary = false)
        val summarized = detailLines(session, detail, hasSummary = true)

        assertTrue(fallback.contains("last 10 tail lines:"))
        assertTrue(fallback.contains("clean tail"))
        assertFalse(summarized.any { it.contains("tail lines") || it.contains("clean tail") })
        assertFalse((fallback + summarized).any {
            it.startsWith("tmux:") ||
                it.startsWith("git remote:") ||
                it.startsWith("aliases:") ||
                it.startsWith("current task:")
        })
    }

    @Test
    fun contextPercentageUsesCompactSmContextFormatting() {
        assertEquals("43%", formatContextPercentage(43.0))
        assertEquals("75.2%", formatContextPercentage(75.237))
        assertEquals(null, formatContextPercentage(null))
    }

    private fun session(
        id: String = "sess-1",
        status: String,
        activityState: String,
    ): ClientSession {
        return ClientSession(
            id = id,
            name = "maintainer",
            workingDir = "/tmp/project",
            status = status,
            createdAt = "2026-04-15T10:00:00Z",
            lastActivity = "2026-04-15T10:05:00Z",
            tmuxSession = "codex-$id",
            provider = "codex",
            activityState = activityState,
        )
    }
    @Test
    fun backgroundJobsSayHowLongAndHowBig() {
        val now = java.time.OffsetDateTime.parse("2026-10-19T16:20:00Z")
        val dev = BackgroundJob(pid = 1, command = "npm run dev", startedAt = "2026-10-19T14:10:00Z", memoryBytes = 410L * 1024 * 1024)
        assertEquals("started 2h 10m ago · 410 M", backgroundJobLine(dev, now))
        val big = dev.copy(startedAt = "2026-10-19T16:19:00Z", memoryBytes = 3L * 1024 * 1024 * 1024 / 2)
        assertEquals("started 1m ago · 1.5 G", backgroundJobLine(big, now))
        assertEquals("", backgroundJobLine(BackgroundJob(command = "x"), now))
    }
}
