package dev.veloxdesk.host

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class GestureDispatchQueueTest {

    private class FakeHarness {
        val immediateExecuted = mutableListOf<HostAccessibilityAction>()
        val dispatchedGestures = mutableListOf<Pair<HostAccessibilityAction, () -> Unit>>()
        val scheduledWatchdogs = mutableListOf<ScheduledWatchdog>()
        var dispatchResultSelector: (HostAccessibilityAction) -> Boolean = { true }
        private var nextWatchdogId = 1

        data class ScheduledWatchdog(
            val id: Int,
            val delayMs: Long,
            val fire: () -> Unit,
            var cancelled: Boolean = false,
        )

        val queue = GestureDispatchQueue(
            executeImmediate = { immediateExecuted.add(it) },
            scheduleWatchdog = { delayMs, action ->
                val item = ScheduledWatchdog(nextWatchdogId++, delayMs, action)
                scheduledWatchdogs.add(item)
                item
            },
            cancelWatchdog = { token ->
                (token as? ScheduledWatchdog)?.cancelled = true
            },
            dispatchGestureAction = { action, onFinished ->
                val accepted = dispatchResultSelector(action)
                if (accepted) {
                    dispatchedGestures.add(action to onFinished)
                }
                accepted
            },
        )
    }

    @Test
    fun serializesOverlappingGesturesWhileAllowingImmediateActionsThrough() {
        val h = FakeHarness()
        val tap1 = HostAccessibilityAction.Tap(100f, 200f, 50L)
        val tap2 = HostAccessibilityAction.Tap(300f, 400f, 50L)
        val drag = HostAccessibilityAction.Drag(
            listOf(ScreenPoint(10f, 20f), ScreenPoint(80f, 120f)),
            120L,
        )

        h.queue.submit(tap1, 1080, 1920)
        assertEquals(1, h.dispatchedGestures.size)
        assertEquals(tap1, h.dispatchedGestures[0].first)
        assertTrue(h.queue.isGestureInFlight)
        assertEquals(0, h.queue.queuedCount)

        // Enqueue while tap1 is still in flight
        h.queue.submit(tap2, 1080, 1920)
        h.queue.submit(drag, 1080, 1920)
        assertEquals(1, h.dispatchedGestures.size)
        assertEquals(2, h.queue.queuedCount)

        // Global & text actions bypass the gesture queue immediately
        h.queue.submit(HostAccessibilityAction.Global(HostGlobalAction.BACK), 1080, 1920)
        h.queue.submit(HostAccessibilityAction.InsertText("abc"), 1080, 1920)
        assertEquals(
            listOf(
                HostAccessibilityAction.Global(HostGlobalAction.BACK),
                HostAccessibilityAction.InsertText("abc"),
            ),
            h.immediateExecuted,
        )

        // Complete tap1 -> tap2 dispatches immediately and tap1 watchdog is cancelled
        h.dispatchedGestures[0].second.invoke()
        assertTrue(h.scheduledWatchdogs[0].cancelled)
        assertEquals(2, h.dispatchedGestures.size)
        assertEquals(tap2, h.dispatchedGestures[1].first)
        assertEquals(1, h.queue.queuedCount)

        // Complete tap2 -> drag dispatches immediately
        h.dispatchedGestures[1].second.invoke()
        assertEquals(3, h.dispatchedGestures.size)
        assertEquals(drag, h.dispatchedGestures[2].first)
        assertEquals(0, h.queue.queuedCount)

        // Complete drag -> queue idle
        h.dispatchedGestures[2].second.invoke()
        assertFalse(h.queue.isGestureInFlight)
    }

    @Test
    fun coalescesConsecutiveTailScrollGesturesAndBoundsQueueSize() {
        val h = FakeHarness()
        val firstTap = HostAccessibilityAction.Tap(500f, 500f, 50L)
        h.queue.submit(firstTap, 1080, 1920)

        // Submit 3 consecutive downward-swipe scrolls while firstTap is in flight
        val s1 = HostAccessibilityAction.Scroll(540f, 800f, 540f, 1100f, 160L)
        val s2 = HostAccessibilityAction.Scroll(540f, 800f, 540f, 1100f, 160L)
        val s3 = HostAccessibilityAction.Scroll(540f, 800f, 540f, 1100f, 160L)
        h.queue.submit(s1, 1080, 1920)
        h.queue.submit(s2, 1080, 1920)
        h.queue.submit(s3, 1080, 1920)

        // All 3 consecutive scrolls coalesce into a single tail entry!
        assertEquals(1, h.queue.queuedCount)

        // Finish firstTap -> coalesced scroll dispatches with combined displacement > 300px
        h.dispatchedGestures[0].second.invoke()
        assertEquals(2, h.dispatchedGestures.size)
        val coalesced = h.dispatchedGestures[1].first as HostAccessibilityAction.Scroll
        assertTrue("expected larger swipe span, got $coalesced", coalesced.endY - coalesced.startY > 500f)
        assertTrue(coalesced.startY >= 0f && coalesced.endY <= 1919f)

        // Flood 12 taps while coalesced scroll is in flight -> capped at maxQueueSize (8)
        for (i in 1..12) {
            h.queue.submit(HostAccessibilityAction.Tap(i * 10f, 100f, 50L), 1080, 1920)
        }
        assertEquals(GestureDispatchQueue.DEFAULT_MAX_QUEUE_SIZE, h.queue.queuedCount)
    }

    @Test
    fun recoversWhenDispatchGestureReturnsFalseOrWatchdogExpiresAndResetsCleanly() {
        val h = FakeHarness()
        val badTap = HostAccessibilityAction.Tap(10f, 10f, 50L)
        val goodTap = HostAccessibilityAction.Tap(200f, 300f, 60L)
        val stuckTap = HostAccessibilityAction.Tap(400f, 500f, 50L)
        val afterWatchdogTap = HostAccessibilityAction.Tap(600f, 700f, 50L)

        // Simulate first gesture rejected by framework (`dispatchGesture == false`) while queued
        h.queue.submit(goodTap, 1080, 1920)
        h.dispatchResultSelector = { it != badTap }
        h.queue.submit(badTap, 1080, 1920)
        h.queue.submit(stuckTap, 1080, 1920)

        // Completing goodTap tries badTap (returns false) and immediately drains stuckTap!
        h.dispatchedGestures[0].second.invoke()
        assertEquals(2, h.dispatchedGestures.size)
        assertEquals(stuckTap, h.dispatchedGestures[1].first)
        assertTrue(h.queue.isGestureInFlight)

        // Enqueue another tap while stuckTap never invokes GestureResultCallback
        h.queue.submit(afterWatchdogTap, 1080, 1920)
        val stuckWatchdog = h.scheduledWatchdogs.last { !it.cancelled }
        assertEquals(50L + GestureDispatchQueue.DEFAULT_WATCHDOG_MARGIN_MS, stuckWatchdog.delayMs)

        // Firing watchdog unblocks the queue and dispatches afterWatchdogTap
        stuckWatchdog.fire.invoke()
        assertEquals(3, h.dispatchedGestures.size)
        assertEquals(afterWatchdogTap, h.dispatchedGestures[2].first)

        // Reset clears in-flight state, cancels active watchdog, and drops queued items
        h.queue.submit(HostAccessibilityAction.Tap(50f, 50f, 50L), 1080, 1920)
        h.queue.reset()
        assertFalse(h.queue.isGestureInFlight)
        assertEquals(0, h.queue.queuedCount)
        assertTrue(h.scheduledWatchdogs.last().cancelled)
    }
}
