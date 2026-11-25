package dev.veloxdesk.host

import android.accessibilityservice.AccessibilityService
import android.accessibilityservice.GestureDescription
import android.content.Context
import android.content.Intent
import android.graphics.Path
import android.hardware.display.DisplayManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.provider.Settings
import android.util.DisplayMetrics
import android.util.Log
import android.view.Display
import android.view.accessibility.AccessibilityEvent
import android.view.accessibility.AccessibilityNodeInfo

/**
 * Accessibility service enabling remote touch gestures, scrolling, navigation (Back/Home/Recents),
 * and text input when this Android device is hosting a VeloxDesk session.
 *
 * View-only screen sharing works without enabling this service; remote control requires the user
 * to explicitly enable VeloxDesk in Android Accessibility Settings.
 */
class VeloxAccessibilityService : AccessibilityService() {
    private val mainHandler = Handler(Looper.getMainLooper())
    private val mapper = HostInputMapper()
    private val gestureQueue = GestureDispatchQueue(
        executeImmediate = ::executeImmediateAction,
        scheduleWatchdog = { delayMs, action ->
            val runnable = Runnable { action() }
            mainHandler.postDelayed(runnable, delayMs)
            runnable
        },
        cancelWatchdog = { token ->
            (token as? Runnable)?.let { mainHandler.removeCallbacks(it) }
        },
        dispatchGestureAction = ::dispatchGestureAction,
    )

    override fun onServiceConnected() {
        super.onServiceConnected()
        instance = this
        droppedUnboundInputCount.set(0L)
        lastUnboundWarnNs.set(0L)
        HostController.onAccessibilityStateChanged(true)
        Log.i(TAG, "VeloxAccessibilityService connected")
    }

    override fun onAccessibilityEvent(event: AccessibilityEvent?) {
        // We only inject gestures and actions on demand; no passive event collection.
    }

    override fun onInterrupt() {
        try {
            mapper.reset()
            gestureQueue.reset()
        } catch (t: Throwable) {
            Log.e(TAG, "onInterrupt reset error", t)
        }
    }

    override fun onUnbind(intent: Intent?): Boolean {
        if (instance === this) {
            instance = null
        }
        try {
            mapper.reset()
            gestureQueue.reset()
        } catch (t: Throwable) {
            Log.e(TAG, "onUnbind reset error", t)
        }
        HostController.onAccessibilityStateChanged(false)
        Log.i(TAG, "VeloxAccessibilityService disconnected")
        return super.onUnbind(intent)
    }

    override fun onDestroy() {
        if (instance === this) {
            instance = null
        }
        try {
            mapper.reset()
            gestureQueue.reset()
        } catch (t: Throwable) {
            Log.e(TAG, "onDestroy reset error", t)
        }
        HostController.onAccessibilityStateChanged(false)
        super.onDestroy()
    }

    private fun handleRemoteInput(
        kind: Int,
        x: Int,
        y: Int,
        code: Int,
        down: Boolean,
        modifiers: Int,
        dx: Int,
        dy: Int,
        text: String,
        srcWidth: Int,
        srcHeight: Int,
    ) {
        try {
            val (screenW, screenH) = currentPhysicalScreenSize()
            val nowMs = SystemClock.uptimeMillis()
            val actions = mapper.onEvent(
                kind = kind,
                x = x,
                y = y,
                code = code,
                down = down,
                modifiers = modifiers,
                dx = dx,
                dy = dy,
                text = text,
                srcWidth = srcWidth,
                srcHeight = srcHeight,
                screenWidth = screenW,
                screenHeight = screenH,
                nowMs = nowMs,
            )
            for (action in actions) {
                gestureQueue.submit(action, screenW, screenH)
            }
        } catch (t: Throwable) {
            Log.e(TAG, "Remote input error", t)
        }
    }

    private fun dispatchGestureAction(
        action: HostAccessibilityAction,
        onFinished: () -> Unit,
    ): Boolean {
        return try {
            val gesture = when (action) {
                is HostAccessibilityAction.Tap -> {
                    val tx = action.x.coerceAtLeast(0f)
                    val ty = action.y.coerceAtLeast(0f)
                    val path = Path().apply {
                        moveTo(tx, ty)
                        lineTo(tx, ty)
                    }
                    val stroke = GestureDescription.StrokeDescription(
                        path,
                        0L,
                        action.durationMs.coerceAtLeast(1L),
                    )
                    GestureDescription.Builder().addStroke(stroke).build()
                }

                is HostAccessibilityAction.Drag -> {
                    if (action.points.size < 2) return false
                    val path = Path().apply {
                        val first = action.points.first()
                        moveTo(first.x.coerceAtLeast(0f), first.y.coerceAtLeast(0f))
                        for (i in 1 until action.points.size) {
                            val pt = action.points[i]
                            lineTo(pt.x.coerceAtLeast(0f), pt.y.coerceAtLeast(0f))
                        }
                    }
                    val stroke = GestureDescription.StrokeDescription(
                        path,
                        0L,
                        action.durationMs.coerceAtLeast(1L),
                    )
                    GestureDescription.Builder().addStroke(stroke).build()
                }

                is HostAccessibilityAction.Scroll -> {
                    val path = Path().apply {
                        moveTo(action.startX.coerceAtLeast(0f), action.startY.coerceAtLeast(0f))
                        lineTo(action.endX.coerceAtLeast(0f), action.endY.coerceAtLeast(0f))
                    }
                    val stroke = GestureDescription.StrokeDescription(
                        path,
                        0L,
                        action.durationMs.coerceAtLeast(1L),
                    )
                    GestureDescription.Builder().addStroke(stroke).build()
                }

                else -> return false
            }

            val callback = object : GestureResultCallback() {
                override fun onCompleted(gestureDescription: GestureDescription?) {
                    onFinished()
                }

                override fun onCancelled(gestureDescription: GestureDescription?) {
                    onFinished()
                }
            }
            dispatchGesture(gesture, callback, mainHandler)
        } catch (t: Throwable) {
            Log.w(TAG, "Failed dispatching gesture $action: ${t.message}")
            false
        }
    }

    private fun executeImmediateAction(action: HostAccessibilityAction) {
        try {
            when (action) {
                is HostAccessibilityAction.Global -> {
                    val globalCode = when (action.action) {
                        HostGlobalAction.BACK -> GLOBAL_ACTION_BACK
                        HostGlobalAction.HOME -> GLOBAL_ACTION_HOME
                        HostGlobalAction.RECENTS -> GLOBAL_ACTION_RECENTS
                    }
                    performGlobalAction(globalCode)
                }

                is HostAccessibilityAction.InsertText,
                HostAccessibilityAction.Backspace,
                -> applyEditableNodeText(action)

                HostAccessibilityAction.Enter -> applyEditableNodeEnter()
                else -> {}
            }
        } catch (t: Throwable) {
            Log.w(TAG, "Failed executing accessibility action $action: ${t.message}")
        }
    }

    private fun applyEditableNodeText(action: HostAccessibilityAction) {
        val node = findFocus(AccessibilityNodeInfo.FOCUS_INPUT) ?: return
        try {
            if (!node.isEditable) return
            val existing = node.text?.toString() ?: ""
            // Avoid accidentally appending onto placeholder hint text.
            val current = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O && node.isShowingHintText) {
                ""
            } else {
                existing
            }
            val updated = HostInputMapper.applyTextEdit(current, action) ?: return
            val args = Bundle().apply {
                putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, updated)
            }
            node.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args)
        } finally {
            @Suppress("DEPRECATION")
            node.recycle()
        }
    }

    private fun applyEditableNodeEnter() {
        val node = findFocus(AccessibilityNodeInfo.FOCUS_INPUT) ?: return
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                val ok = node.performAction(AccessibilityNodeInfo.AccessibilityAction.ACTION_IME_ENTER.id)
                if (ok) return
            }
            if (node.isEditable) {
                val existing = node.text?.toString() ?: ""
                val current = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O && node.isShowingHintText) {
                    ""
                } else {
                    existing
                }
                val args = Bundle().apply {
                    putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, "$current\n")
                }
                node.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args)
            }
        } finally {
            @Suppress("DEPRECATION")
            node.recycle()
        }
    }

    private fun currentPhysicalScreenSize(): Pair<Int, Int> {
        try {
            val dmService = getSystemService(Context.DISPLAY_SERVICE) as? DisplayManager
            val display = dmService?.getDisplay(Display.DEFAULT_DISPLAY)
            if (display != null) {
                val dm = DisplayMetrics()
                @Suppress("DEPRECATION")
                display.getRealMetrics(dm)
                if (dm.widthPixels > 0 && dm.heightPixels > 0) {
                    return Pair(dm.widthPixels, dm.heightPixels)
                }
                val mode = display.mode
                if (mode != null && mode.physicalWidth > 0 && mode.physicalHeight > 0) {
                    val rot = display.rotation
                    val swapped = rot == android.view.Surface.ROTATION_90 ||
                        rot == android.view.Surface.ROTATION_270
                    val w = if (swapped) mode.physicalHeight else mode.physicalWidth
                    val h = if (swapped) mode.physicalWidth else mode.physicalHeight
                    return Pair(w.coerceAtLeast(1), h.coerceAtLeast(1))
                }
            }
        } catch (t: Throwable) {
            Log.w(TAG, "DisplayManager metrics lookup failed: ${t.message}")
        }
        return try {
            val resDm = resources.displayMetrics
            val w = resDm.widthPixels
            val h = resDm.heightPixels
            if (w > 0 && h > 0) Pair(w, h) else Pair(1080, 1920)
        } catch (_: Throwable) {
            Pair(1080, 1920)
        }
    }

    companion object {
        private const val TAG = "VeloxAccessibility"
        private const val UNBOUND_WARN_INTERVAL_NS = 5_000_000_000L

        @Volatile
        private var instance: VeloxAccessibilityService? = null

        private val lastUnboundWarnNs = java.util.concurrent.atomic.AtomicLong(0L)
        private val droppedUnboundInputCount = java.util.concurrent.atomic.AtomicLong(0L)

        /** True ONLY when Android currently has a live bound [VeloxAccessibilityService] instance. */
        fun isBound(): Boolean = instance != null

        /**
         * True when `Settings.Secure.ENABLED_ACCESSIBILITY_SERVICES` lists [VeloxAccessibilityService],
         * regardless of whether Android has actually bound the service process right now.
         */
        fun isConfiguredInSettings(context: Context): Boolean {
            return try {
                val enabled = Settings.Secure.getString(
                    context.contentResolver,
                    Settings.Secure.ENABLED_ACCESSIBILITY_SERVICES,
                )
                matchesEnabledAccessibilitySetting(
                    rawSetting = enabled,
                    packageName = context.packageName,
                    serviceClassName = VeloxAccessibilityService::class.java.name,
                )
            } catch (_: Throwable) {
                false
            }
        }

        internal fun matchesEnabledAccessibilitySetting(
            rawSetting: String?,
            packageName: String,
            serviceClassName: String,
        ): Boolean {
            if (rawSetting.isNullOrBlank() || packageName.isBlank() || serviceClassName.isBlank()) {
                return false
            }
            return rawSetting.split(':').any { token ->
                val trimmed = token.trim()
                val slash = trimmed.indexOf('/')
                if (slash <= 0 || slash >= trimmed.lastIndex) return@any false
                val pkg = trimmed.substring(0, slash)
                val clsPart = trimmed.substring(slash + 1)
                val resolvedCls = if (clsPart.startsWith('.')) pkg + clsPart else clsPart
                pkg == packageName && resolvedCls == serviceClassName
            }
        }

        /** True ONLY when [instance] is live and bound (`dispatchRemoteInput` can actually inject). */
        fun isEnabled(@Suppress("UNUSED_PARAMETER") context: Context): Boolean = isBound()

        fun openSettings(context: Context) {
            try {
                val intent = Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS).apply {
                    addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                }
                context.startActivity(intent)
            } catch (t: Throwable) {
                Log.w(TAG, "Failed opening accessibility settings: ${t.message}")
            }
        }

        fun resetState() {
            val svc = instance ?: return
            svc.mainHandler.post {
                try {
                    svc.mapper.reset()
                    svc.gestureQueue.reset()
                } catch (t: Throwable) {
                    Log.e(TAG, "Remote input reset error", t)
                }
            }
        }

        fun dispatchRemoteInput(
            kind: Int,
            x: Int,
            y: Int,
            code: Int,
            down: Boolean,
            modifiers: Int,
            dx: Int,
            dy: Int,
            text: String,
            srcWidth: Int,
            srcHeight: Int,
        ) {
            val svc = instance
            if (svc == null) {
                val dropped = droppedUnboundInputCount.incrementAndGet()
                val nowNs = System.nanoTime()
                val prevNs = lastUnboundWarnNs.get()
                if (prevNs == 0L || nowNs - prevNs >= UNBOUND_WARN_INTERVAL_NS) {
                    if (lastUnboundWarnNs.compareAndSet(prevNs, nowNs)) {
                        Log.w(
                            TAG,
                            "Dropping remote input (kind=$kind, totalDropped=$dropped): " +
                                "VeloxAccessibilityService is not bound (instance == null). " +
                                "Toggle VeloxDesk OFF and ON in Android Accessibility Settings.",
                        )
                    }
                }
                return
            }
            svc.mainHandler.post {
                svc.handleRemoteInput(kind, x, y, code, down, modifiers, dx, dy, text, srcWidth, srcHeight)
            }
        }
    }
}
