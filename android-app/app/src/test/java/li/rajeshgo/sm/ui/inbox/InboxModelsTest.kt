package li.rajeshgo.sm.ui.inbox

import java.time.LocalDate
import java.time.ZoneId
import java.util.Locale
import kotlinx.serialization.json.Json
import li.rajeshgo.sm.data.model.InboxResponse
import li.rajeshgo.sm.data.model.InboxRow
import li.rajeshgo.sm.data.model.InboxWaitingItem
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** The phone Inbox (sm#2700 D): Waiting on you, then history by day. */
class InboxModelsTest {
    private val json = Json { ignoreUnknownKeys = true }

    @Test fun parsesTheLayoutTwoResponse() {
        val response = json.decodeFromString(
            InboxResponse.serializer(),
            """{"waiting":[
                 {"key":"agent:5f2a91c0","who":"sm-2711","kind":"blocked","what":"Log in to the registry","at":"2026-11-30T18:35:00Z",
                  "tone":"red","open":"/inbox?open=thread:5f2a91c0","thread_key":null,"session_id":"5f2a91c0","clear":"answered"},
                 {"key":"row:ticket:acme/shop-app#412","who":"shop-412","kind":"ask","what":"Retry three times or once?","at":"2026-11-30T18:48:00Z",
                  "tone":"magenta","open":"/inbox?open=work:ticket%3Aacme%2Fshop-app%23412","thread_key":"ticket:acme/shop-app#412","session_id":"a1","clear":"done"}],
               "rows":[{"thread_key":"doc:abc12345","kind":"doc","title":"Queue memo","repo":"widgets","newest_at":"2026-11-30T10:02:00Z",
                 "agents":["eng-agent"],"unread":true,"waiting_tone":null,"doc_url":"/docs/widgets/memo.md"}],
               "next_before":"2026-11-30T10:02:00Z|doc:abc12345","needs_you_count":2,"blocked_count":1,"has_new":true}""",
        )
        assertEquals(2, response.waiting.size)
        assertEquals("red", response.waiting[0].tone)
        assertEquals("answered", response.waiting[0].clear)
        assertNull(response.waiting[0].threadKey)
        assertEquals("2026-11-30T10:02:00Z|doc:abc12345", response.nextBefore)
        val row = response.rows.single()
        assertTrue(row.unread)
        assertNull(row.waitingTone)
        assertEquals("eng-agent · widgets", inboxRowDetail(row))

        InboxBadge.update(response)
        assertEquals(2, InboxBadge.waiting)
        assertTrue(InboxBadge.red)
        InboxBadge.update(response.waiting.drop(1))
        assertEquals(1, InboxBadge.waiting)
        assertFalse(InboxBadge.red)
    }

    @Test fun waitingItemsOpenWhereTheBadgeMenuOpensThem() {
        val item = InboxWaitingItem(who = "shop-412", sessionId = "a1")
        assertEquals(
            WaitingOpen.Thread(ThreadTarget("ticket:acme/shop-app#412", "a1", "shop-412")),
            waitingOpen(item.copy(open = "/inbox?open=work:ticket%3Aacme%2Fshop-app%23412")),
        )
        assertEquals(WaitingOpen.Thread(ThreadTarget(null, "5f2a91c0", "shop-412")), waitingOpen(item.copy(open = "/inbox?open=thread:5f2a91c0")))
        assertEquals(WaitingOpen.Terminal("5f2a91c0"), waitingOpen(item.copy(open = "/terminal/5f2a91c0")))
        assertEquals(WaitingOpen.Board, waitingOpen(item.copy(open = "/board?lane=sm-2700#ticket-2838", sessionId = null)))
        assertEquals(WaitingOpen.Page("/docs/x/y.md"), waitingOpen(item.copy(open = "/docs/x/y.md", sessionId = null)))
    }

    @Test fun aThreadShowsItsOwnWaitingItems() {
        val waiting = listOf(
            InboxWaitingItem(key = "a", threadKey = "ticket:o/r#1", sessionId = "s1"),
            InboxWaitingItem(key = "b", threadKey = null, sessionId = "s2"),
            InboxWaitingItem(key = "c", threadKey = "ticket:o/r#3", sessionId = "s2"),
        )
        assertEquals(listOf("a"), waitingItemsFor(waiting, "ticket:o/r#1", "s1").map { it.key })
        assertEquals(listOf("b"), waitingItemsFor(waiting, null, "s2").map { it.key })
        assertEquals(emptyList<String>(), waitingItemsFor(waiting, "ticket:o/r#9", null).map { it.key })
    }

    @Test fun historyLeavesOutWaitingThreadsUnlessSearching() {
        val rows = listOf(InboxRow(threadKey = "ticket:o/r#1"), InboxRow(threadKey = "ticket:o/r#2"))
        val waiting = listOf(InboxWaitingItem(key = "x", threadKey = "ticket:o/r#1"))
        assertEquals(listOf("ticket:o/r#2"), inboxHistory(rows, waiting, searching = false).map { it.threadKey })
        assertEquals(rows, inboxHistory(rows, waiting, searching = true))
    }

    @Test fun aRefreshedFirstPageKeepsOlderPagesWithoutGapsOrRepeats() {
        fun row(key: String, at: String) = InboxRow(threadKey = key, newestAt = at)
        val loaded = listOf(row("c", "2026-11-30T10:00:00Z"), row("b", "2026-11-29T10:00:00Z"), row("a", "2026-11-28T10:00:00Z"))
        // "a" moved to the top; the page ends at "c", so "b" is kept from the older page and "a" is not repeated.
        val page = InboxResponse(rows = listOf(row("a", "2026-12-01T09:00:00Z"), row("c", "2026-11-30T10:00:00Z")), nextBefore = "2026-11-30T10:00:00Z|c")
        val (rows, next) = mergeInboxFirstPage(page, loaded, "2026-11-28T10:00:00Z|a")
        assertEquals(listOf("a", "c", "b"), rows.map { it.threadKey })
        assertEquals("2026-11-28T10:00:00Z|a", next)
        // Nothing older loaded: the page's own cursor.
        assertEquals(page.nextBefore, mergeInboxFirstPage(page, page.rows, null).second)
        // The whole history fits the page: no cursor, nothing kept.
        val all = InboxResponse(rows = loaded)
        assertEquals(loaded to null, mergeInboxFirstPage(all, loaded, "x"))
        assertEquals(listOf("c", "b", "a", "z"), appendInboxPage(loaded, listOf(row("a", "2026-11-28T10:00:00Z"), row("z", "2026-11-01T10:00:00Z"))).map { it.threadKey })
    }

    @Test fun historyHeadingsAreDays() {
        val zone = ZoneId.of("America/Los_Angeles")
        val today = LocalDate.of(2026, 12, 1)
        val label = { iso: String -> inboxDayLabel(iso, today, zone, Locale.US) }
        assertEquals("Today", label("2026-12-01T20:00:00Z"))
        // 7 a.m. UTC on Dec 1 is 11 p.m. on Nov 30 in Pacific time.
        assertEquals("Yesterday", label("2026-12-01T07:00:00Z"))
        assertEquals("Friday", label("2026-11-27T20:00:00Z"))
        assertEquals("Nov 20", label("2026-11-20T20:00:00Z"))
        assertEquals("Nov 2025", label("2025-11-20T20:00:00Z"))
        assertEquals("Earlier", label("not a time"))
        val rows = listOf(
            InboxRow(threadKey = "a", newestAt = "2026-12-01T20:00:00Z"),
            InboxRow(threadKey = "b", newestAt = "2026-12-01T19:00:00Z"),
            InboxRow(threadKey = "c", newestAt = "2026-11-20T20:00:00Z"),
        )
        assertEquals(listOf("Today" to listOf("a", "b"), "Nov 20" to listOf("c")), inboxByDay(rows, today, zone).map { (day, r) -> day to r.map { it.threadKey } })
    }

    @Test fun waitingKindsReadAsTheBadgeMenuWritesThem() {
        assertEquals("asks you", waitingKindLabel("ask"))
        assertEquals("Allow prompt", waitingKindLabel("prompt"))
        assertEquals("auto-start failed", waitingKindLabel("auto_start_failed"))
        assertEquals("something_new", waitingKindLabel("something_new"))
    }

    @Test fun previewsDropMarkdownMarks() {
        assertEquals("Merged PR #12 and closed it", plainPreview("**Merged** PR `#12` and __closed__ it"))
        assertEquals("Locked case 27, version 1 and closed #2847", plainPreview("Locked [case 27, version 1](https://fr.example/d/27) and closed [#2847](https://github.com/o/r/issues/2847)"))
        // A preview cut mid-address still reads as its label.
        assertEquals("Closed #2847", plainPreview("Closed [#2847](https://github.com/o/r/iss"))
    }
}
