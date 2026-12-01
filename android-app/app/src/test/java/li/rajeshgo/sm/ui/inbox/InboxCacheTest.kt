package li.rajeshgo.sm.ui.inbox

import li.rajeshgo.sm.data.model.InboxResponse
import li.rajeshgo.sm.data.model.InboxRow
import li.rajeshgo.sm.data.model.InboxWaitingItem
import li.rajeshgo.sm.data.repository.INBOX_CACHE_KEY
import li.rajeshgo.sm.data.repository.ScreenCache
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/** Returning to the Inbox shows its last first page at once and refreshes behind it (spec 1782 J5). */
class InboxCacheTest {
    @After fun clearCache() = ScreenCache.clear()

    @Test
    fun aCachedFirstPageStartsWithItsRowsAndNoSpinner() {
        assertTrue(cachedInboxState().loading)
        assertFalse(cachedInboxState().revalidating)

        val row = InboxRow(threadKey = "agent:a", kind = "agent", title = "sm-1", newestAt = "2026-09-30T19:00:00Z")
        val item = InboxWaitingItem(key = "agent:b", who = "sm-2", kind = "ask")
        ScreenCache.inbox[INBOX_CACHE_KEY] = InboxResponse(waiting = listOf(item), rows = listOf(row), nextBefore = "2026-09-30T19:00:00Z|agent:a")
        val cached = cachedInboxState()
        assertEquals(listOf(row), cached.rows)
        assertEquals(listOf(item), cached.waiting)
        assertEquals("2026-09-30T19:00:00Z|agent:a", cached.nextBefore)
        assertFalse(cached.loading)
        assertTrue(cached.revalidating)
    }
}
