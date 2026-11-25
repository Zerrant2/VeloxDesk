package dev.veloxdesk.host

import kotlin.math.abs
import kotlin.math.max

/**
 * Serializes Android [android.accessibilityservice.AccessibilityService.dispatchGesture] calls on
 * the main thread so overlapping taps, drags, and wheel scrolls never cancel an in-flight gesture.
 *
 * Non-gesture actions ([HostAccessibilityAction.Global], [HostAccessibilityAction.InsertText],
 * [HostAccessibilityAction.Backspace], [HostAccessibilityAction.Enter]) bypass the gesture queue
 * and execute immediately.
 */
class GestureDispatchQueue(
    private val maxQueueSize: Int = DEFAULT_MAX_QUEUE_SIZE,
    private val watchdogMarginMs: Long = DEFAULT_WATCHDOG_MARGIN_MS,
    private val executeImmediate: (HostAccessibilityAction) -> Unit,
    private val scheduleWatchdog: (delayMs: Long, action: () -> Unit) -> Any,
    private val cancelWatchdog: (token: Any) -> Unit,
    private val dispatchGestureAction: (
        action: HostAccessibilityAction,
        onFinished: () -> Unit,
    ) -> Boolean,
) {
    private val queue = ArrayDeque<HostAccessibilityAction>()
    private var inFlightId: Long = 0L
    private var nextGestureId: Long = 1L
    private var activeWatchdogToken: Any? = null

    val isGestureInFlight: Boolean
        get() = inFlightId != 0L

    val queuedCount: Int
        get() = queue.size

    fun submit(
        action: HostAccessibilityAction,
        screenWidth: Int = Int.MAX_VALUE,
        screenHeight: Int = Int.MAX_VALUE,
    ) {
        if (!isGesture(action)) {
            executeImmediate(action)
            return
        }
        if (action is HostAccessibilityAction.Drag && action.points.size < 2) {
            return
        }

        if (inFlightId != 0L) {
            enqueueGesture(action, screenWidth, screenHeight)
            return
        }

        queue.addLast(action)
        drainNext()
    }

    fun reset() {
        activeWatchdogToken?.let { cancelWatchdog(it) }
        activeWatchdogToken = null
        inFlightId = 0L
        queue.clear()
    }

    private fun enqueueGesture(
        action: HostAccessibilityAction,
        screenWidth: Int,
        screenHeight: Int,
    ) {
        val tail = queue.lastOrNull()
        if (tail is HostAccessibilityAction.Scroll && action is HostAccessibilityAction.Scroll) {
            queue[queue.lastIndex] = coalesceScroll(tail, action, screenWidth, screenHeight)
            return
        }
        if (queue.size >= maxQueueSize) {
            queue.removeFirst()
        }
        queue.addLast(action)
    }

    private fun drainNext() {
        while (inFlightId == 0L && queue.isNotEmpty()) {
            val next = queue.removeFirst()
            val gestureId = nextGestureId++
            inFlightId = gestureId

            val durationMs = gestureDurationMs(next)
            val watchdog = scheduleWatchdog(durationMs + watchdogMarginMs) {
                onGestureSettled(gestureId)
            }
            activeWatchdogToken = watchdog

            val accepted = try {
                dispatchGestureAction(next) {
                    onGestureSettled(gestureId)
                }
            } catch (_: Throwable) {
                false
            }

            if (!accepted && inFlightId == gestureId) {
                activeWatchdogToken?.let { cancelWatchdog(it) }
                activeWatchdogToken = null
                inFlightId = 0L
            }
        }
    }

    private fun onGestureSettled(gestureId: Long) {
        if (inFlightId != gestureId) return
        activeWatchdogToken?.let { cancelWatchdog(it) }
        activeWatchdogToken = null
        inFlightId = 0L
        drainNext()
    }

    companion object {
        const val DEFAULT_MAX_QUEUE_SIZE = 8
        const val DEFAULT_WATCHDOG_MARGIN_MS = 300L

        fun isGesture(action: HostAccessibilityAction): Boolean = when (action) {
            is HostAccessibilityAction.Tap,
            is HostAccessibilityAction.Drag,
            is HostAccessibilityAction.Scroll,
            -> true
            is HostAccessibilityAction.Global,
            is HostAccessibilityAction.InsertText,
            HostAccessibilityAction.Backspace,
            HostAccessibilityAction.Enter,
            -> false
        }

        fun gestureDurationMs(action: HostAccessibilityAction): Long = when (action) {
            is HostAccessibilityAction.Tap -> action.durationMs.coerceAtLeast(1L)
            is HostAccessibilityAction.Drag -> action.durationMs.coerceAtLeast(1L)
            is HostAccessibilityAction.Scroll -> action.durationMs.coerceAtLeast(1L)
            else -> 0L
        }

        internal fun coalesceScroll(
            prev: HostAccessibilityAction.Scroll,
            next: HostAccessibilityAction.Scroll,
            screenWidth: Int,
            screenHeight: Int,
        ): HostAccessibilityAction.Scroll {
            val prevDx = prev.endX - prev.startX
            val prevDy = prev.endY - prev.startY
            val nextDx = next.endX - next.startX
            val nextDy = next.endY - next.startY

            // If scroll axis or direction reversed, prefer the latest scroll immediately.
            val sameDirection = (prevDx * nextDx >= 0f) && (prevDy * nextDy >= 0f)
            if (!sameDirection) {
                return next
            }

            val maxX = (screenWidth - 1).coerceAtLeast(1).toFloat()
            val maxY = (screenHeight - 1).coerceAtLeast(1).toFloat()
            val midX = ((next.startX + next.endX) * 0.5f).coerceIn(0f, maxX)
            val midY = ((next.startY + next.endY) * 0.5f).coerceIn(0f, maxY)

            val maxSpanX = max(abs(prevDx), abs(nextDx)) * 2.5f
            val maxSpanY = max(abs(prevDy), abs(nextDy)) * 2.5f
            val combinedDx = (prevDx + nextDx).coerceIn(-maxSpanX, maxSpanX)
            val combinedDy = (prevDy + nextDy).coerceIn(-maxSpanY, maxSpanY)

            val startX = (midX - combinedDx * 0.5f).coerceIn(0f, maxX)
            val endX = (midX + combinedDx * 0.5f).coerceIn(0f, maxX)
            val startY = (midY - combinedDy * 0.5f).coerceIn(0f, maxY)
            val endY = (midY + combinedDy * 0.5f).coerceIn(0f, maxY)
            val duration = max(prev.durationMs, next.durationMs)

            return if (abs(endX - startX) < 4f && abs(endY - startY) < 4f) {
                next
            } else {
                HostAccessibilityAction.Scroll(startX, startY, endX, endY, duration)
            }
        }
    }
}
