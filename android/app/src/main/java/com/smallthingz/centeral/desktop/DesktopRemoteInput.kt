package com.smallthingz.centeral.desktop

import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.SurfaceView
import android.view.View
import org.json.JSONObject
import kotlin.math.min
import kotlin.math.roundToInt

internal enum class DesktopPointerButton { Left, Right, Middle }
internal enum class DesktopInputEdge { Pressed, Released }
internal enum class DesktopScrollAxis { Vertical, Horizontal }
internal enum class DesktopTouchMode { LeftClick, RightClick, Scroll }

internal sealed interface DesktopInputEvent {
    data class PointerMove(val x: Int, val y: Int) : DesktopInputEvent
    data class PointerButton(val button: DesktopPointerButton, val state: DesktopInputEdge) : DesktopInputEvent
    data class Key(val code: Int, val state: DesktopInputEdge) : DesktopInputEvent
    data class KeyRepeat(val code: Int) : DesktopInputEvent
    data class CommittedText(val text: String) : DesktopInputEvent
    /** Positive steps mean down or right; negative steps mean up or left. */
    data class Scroll(val axis: DesktopScrollAxis, val steps: Int) : DesktopInputEvent
    data object ReleaseAll : DesktopInputEvent
    data object Resume : DesktopInputEvent
    data object Heartbeat : DesktopInputEvent
}

internal fun DesktopInputEvent.toWireJson(): JSONObject = JSONObject().also { json ->
    when (this) {
        is DesktopInputEvent.PointerMove -> {
            require(x in 0..65535 && y in 0..65535)
            json.put("type", "pointer_move").put("x", x).put("y", y)
        }
        is DesktopInputEvent.PointerButton -> json.put("type", "pointer_button")
            .put("button", button.name.lowercase()).put("state", state.name.lowercase())
        is DesktopInputEvent.Key -> {
            require(code in 1..255)
            json.put("type", "key").put("code", code).put("state", state.name.lowercase())
        }
        is DesktopInputEvent.KeyRepeat -> {
            require(code in 1..255)
            json.put("type", "key_repeat").put("code", code)
        }
        is DesktopInputEvent.CommittedText -> {
            require(validDesktopTextPacket(text))
            json.put("type", "committed_text").put("text", text)
        }
        is DesktopInputEvent.Scroll -> {
            require(steps in -8..8 && steps != 0)
            json.put("type", "scroll").put("axis", axis.name.lowercase()).put("steps", steps)
        }
        DesktopInputEvent.ReleaseAll -> json.put("type", "release_all")
        DesktopInputEvent.Resume -> json.put("type", "resume")
        DesktopInputEvent.Heartbeat -> json.put("type", "heartbeat")
    }
}

/**
 * The transport binds account/stream/generation and assigns sequence numbers after
 * adjacent pointer coalescing. False means not queued. It must use a bounded,
 * ordered channel; key/button/release events cannot be silently discarded.
 */
internal fun interface DesktopInputSink {
    fun trySend(owner: DesktopStreamOwner, event: DesktopInputEvent): Boolean

    /** Reserve the whole batch before enqueueing any event; never partially accept text. */
    fun trySendBatch(owner: DesktopStreamOwner, events: List<DesktopInputEvent>): Boolean =
        events.size == 1 && trySend(owner, events.single())
}

internal data class DesktopControlStatus(val active: Boolean, val reason: String, val requested: Boolean = active)

internal data class DesktopContentRect(val left: Float, val top: Float, val width: Float, val height: Float) {
    fun normalize(x: Float, y: Float): DesktopInputEvent.PointerMove? {
        if (!x.isFinite() || !y.isFinite() || !left.isFinite() || !top.isFinite() ||
            !width.isFinite() || !height.isFinite() || width < 1f || height < 1f ||
            x < left || y < top || x >= left + width || y >= top + height
        ) return null
        return DesktopInputEvent.PointerMove(
            (((x - left) / (width - 1f).coerceAtLeast(1f)).coerceIn(0f, 1f) * 65535f).roundToInt(),
            (((y - top) / (height - 1f).coerceAtLeast(1f)).coerceIn(0f, 1f) * 65535f).roundToInt(),
        )
    }

    companion object {
        fun fit(viewWidth: Int, viewHeight: Int, videoWidth: Int, videoHeight: Int): DesktopContentRect? {
            if (viewWidth <= 0 || viewHeight <= 0 || videoWidth <= 0 || videoHeight <= 0) return null
            val scale = min(viewWidth.toDouble() / videoWidth, viewHeight.toDouble() / videoHeight)
            val width = (videoWidth * scale).toFloat()
            val height = (videoHeight * scale).toFloat()
            return DesktopContentRect((viewWidth - width) / 2f, (viewHeight - height) / 2f, width, height)
        }
    }
}

/** One UI-thread-confined control attempt; an account change or failed send retires it. */
internal class DesktopRemoteInput(
    val owner: DesktopStreamOwner,
    private val sink: DesktopInputSink,
    private val onStatus: (DesktopControlStatus) -> Unit,
    private val onTransportFailure: () -> Unit,
    private val requireRemoteAcknowledgement: Boolean = false,
) {
    private var visible = false
    private var focused = false
    private var permitted = false
    private var contextBlockReason: String? = null
    private var closed = false
    private var active = false
    private var pending = false
    private var committedTextSupported = false
    private var keyRepeatSupported = false
    private val heldKeys = mutableSetOf<Int>()
    private val heldButtons = mutableSetOf<DesktopPointerButton>()
    private val pauseListeners = mutableSetOf<() -> Unit>()
    private var verticalRemainder = 0.0
    private var horizontalRemainder = 0.0

    fun isActive(): Boolean = active

    val canCommitText: Boolean get() = active && committedTextSupported

    fun updateCapabilities(committedText: Boolean, keyRepeat: Boolean) {
        if (committedTextSupported == committedText && keyRepeatSupported == keyRepeat) return
        committedTextSupported = committedText
        keyRepeatSupported = keyRepeat
        if (active || pending) pause("Control capabilities changed; resume to continue")
    }

    fun observePaused(listener: () -> Unit): AutoCloseable {
        pauseListeners.add(listener)
        if (!active) listener()
        return AutoCloseable { pauseListeners.remove(listener) }
    }

    fun updateContext(
        currentOwner: DesktopStreamOwner,
        visible: Boolean,
        permissionGranted: Boolean,
        unavailableReason: String = "Control permission unavailable",
    ) {
        if (currentOwner != owner) {
            close("Account or desktop session changed")
            return
        }
        this.visible = visible
        permitted = permissionGranted
        val blocked = when {
            !visible -> "Control paused in background"
            !permitted -> unavailableReason
            else -> null
        }
        val contextChanged = blocked != contextBlockReason
        contextBlockReason = blocked
        // An unchanged unavailable context must not erase a more specific pause
        // (for example focus loss) on every status refresh. Admission stays shut.
        if (blocked != null && (contextChanged || active || pending)) pause(blocked)
    }

    fun setFocused(focused: Boolean) {
        this.focused = focused
        if (!focused) pause("Control paused when focus moved")
    }

    fun resume(expectedOwner: DesktopStreamOwner): Boolean {
        if (closed || expectedOwner != owner || !visible || !focused || !permitted) return false
        if (active || pending) return true
        if (!deliver(DesktopInputEvent.Resume)) return false
        if (requireRemoteAcknowledgement) {
            pending = true
            onStatus(DesktopControlStatus(false, "Requesting keyboard and mouse control", requested = true))
            return true
        }
        active = true
        onStatus(DesktopControlStatus(true, "Keyboard and mouse active; Ctrl+Alt+Esc pauses control"))
        return true
    }

    fun acknowledgeResume(expectedOwner: DesktopStreamOwner): Boolean {
        if (closed || expectedOwner != owner || !pending || !visible || !focused || !permitted) return false
        pending = false
        active = true
        onStatus(DesktopControlStatus(true, "Keyboard and mouse active; Ctrl+Alt+Esc pauses control"))
        return true
    }

    fun pause(reason: String = "Control paused") {
        val wasRequested = active || pending
        active = false
        pending = false
        clearHeld()
        notifyPaused()
        if (wasRequested && !deliver(DesktopInputEvent.ReleaseAll)) return
        onStatus(DesktopControlStatus(false, reason))
    }

    fun close(reason: String = "Desktop closed") {
        if (closed) return
        pause(reason)
        closed = true
    }

    /** The controller must already own native pause/stop and retain its join obligation. */
    fun retireAfterTransportStop(reason: String) {
        if (closed) return
        active = false
        pending = false
        closed = true
        clearHeld()
        notifyPaused()
        onStatus(DesktopControlStatus(false, reason))
    }

    fun pointer(point: DesktopInputEvent.PointerMove): Boolean =
        active && point.x in 0..65535 && point.y in 0..65535 && deliver(point)

    fun button(button: DesktopPointerButton, pressed: Boolean): Boolean {
        if (!active) return false
        if (pressed == (button in heldButtons)) return true
        if (!deliver(DesktopInputEvent.PointerButton(button, edge(pressed)))) return false
        if (pressed) heldButtons.add(button) else heldButtons.remove(button)
        return true
    }

    fun key(androidKeyCode: Int, down: Boolean, repeatCount: Int = 0, cancelled: Boolean = false): Boolean {
        val code = androidKeyToEvdev(androidKeyCode) ?: return false
        if (!active) return false
        if (cancelled) {
            pause("Control paused after a canceled key")
            return true
        }
        if (down && repeatCount != 0) {
            return if (keyRepeatSupported && code in heldKeys) deliver(DesktopInputEvent.KeyRepeat(code)) else true
        }
        if (down && code in heldKeys) return true
        if (!down && code !in heldKeys) return true
        if (!deliver(DesktopInputEvent.Key(code, edge(down)))) return false
        if (down) heldKeys.add(code) else heldKeys.remove(code)
        return true
    }

    fun commitText(text: String): Boolean {
        if (!canCommitText) return false
        if (heldKeys.isNotEmpty()) {
            onStatus(DesktopControlStatus(true, "Release physical keys before entering text with the keyboard"))
            return false
        }
        val events = desktopTextEvents(text) ?: return false
        if (events.isEmpty()) return true
        if (events.any { it is DesktopInputEvent.Key && it.code in heldKeys }) return false
        return deliverBatch(events)
    }

    fun tapKey(androidKeyCode: Int): Boolean {
        val code = androidKeyToEvdev(androidKeyCode) ?: return false
        if (!active || code in heldKeys) return false
        return deliverBatch(listOf(
            DesktopInputEvent.Key(code, DesktopInputEdge.Pressed),
            DesktopInputEvent.Key(code, DesktopInputEdge.Released),
        ))
    }

    fun deleteAtCursor(before: Int, after: Int): Boolean {
        if (!canCommitText || before !in 0..16 || after !in 0..16 || before + after > 16) return false
        if ((before != 0 && 14 in heldKeys) || (after != 0 && 111 in heldKeys)) return false
        val events = buildList {
            repeat(before) {
                add(DesktopInputEvent.Key(14, DesktopInputEdge.Pressed))
                add(DesktopInputEvent.Key(14, DesktopInputEdge.Released))
            }
            repeat(after) {
                add(DesktopInputEvent.Key(111, DesktopInputEdge.Pressed))
                add(DesktopInputEvent.Key(111, DesktopInputEdge.Released))
            }
        }
        return events.isEmpty() || deliverBatch(events)
    }

    fun scroll(horizontal: Double, vertical: Double): Boolean {
        if (!active || !horizontal.isFinite() || !vertical.isFinite()) return false
        horizontalRemainder = (horizontalRemainder + horizontal.coerceIn(-8.0, 8.0)).coerceIn(-8.0, 8.0)
        verticalRemainder = (verticalRemainder + vertical.coerceIn(-8.0, 8.0)).coerceIn(-8.0, 8.0)
        val dx = horizontalRemainder.toInt()
        val dy = verticalRemainder.toInt()
        if (dx != 0) {
            if (!deliver(DesktopInputEvent.Scroll(DesktopScrollAxis.Horizontal, dx))) return false
            horizontalRemainder -= dx
        }
        if (dy != 0) {
            if (!deliver(DesktopInputEvent.Scroll(DesktopScrollAxis.Vertical, dy))) return false
            verticalRemainder -= dy
        }
        return true
    }

    private fun deliver(event: DesktopInputEvent): Boolean {
        if (closed) return false
        if (runCatching { sink.trySend(owner, event) }.getOrDefault(false)) return true
        deliveryFailed(event == DesktopInputEvent.ReleaseAll)
        return false
    }

    private fun deliverBatch(events: List<DesktopInputEvent>): Boolean {
        if (closed) return false
        if (runCatching { sink.trySendBatch(owner, events) }.getOrDefault(false)) return true
        deliveryFailed(false)
        return false
    }

    private fun deliveryFailed(releaseAlreadyAttempted: Boolean) {
        active = false
        pending = false
        closed = true
        clearHeld()
        notifyPaused()
        if (!releaseAlreadyAttempted) {
            runCatching { sink.trySend(owner, DesktopInputEvent.ReleaseAll) }
        }
        onStatus(DesktopControlStatus(false, "Control stopped because delivery failed"))
        // The owner closes the transport; the host releases held input on closure.
        onTransportFailure()
    }

    private fun clearHeld() {
        heldKeys.clear()
        heldButtons.clear()
        verticalRemainder = 0.0
        horizontalRemainder = 0.0
    }

    private fun notifyPaused() {
        pauseListeners.toList().forEach { listener -> runCatching { listener() } }
    }

    private fun edge(pressed: Boolean) = if (pressed) DesktopInputEdge.Pressed else DesktopInputEdge.Released
}

/** Physical key positions in the host layout; arbitrary IME text is intentionally separate. */
internal fun androidKeyToEvdev(key: Int): Int? {
    if (key in KeyEvent.KEYCODE_A..KeyEvent.KEYCODE_Z) {
        return intArrayOf(30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17, 45, 21, 44)[key - KeyEvent.KEYCODE_A]
    }
    if (key in KeyEvent.KEYCODE_0..KeyEvent.KEYCODE_9) {
        return intArrayOf(11, 2, 3, 4, 5, 6, 7, 8, 9, 10)[key - KeyEvent.KEYCODE_0]
    }
    if (key in KeyEvent.KEYCODE_F1..KeyEvent.KEYCODE_F12) {
        return intArrayOf(59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 87, 88)[key - KeyEvent.KEYCODE_F1]
    }
    if (key in KeyEvent.KEYCODE_NUMPAD_0..KeyEvent.KEYCODE_NUMPAD_9) {
        return intArrayOf(82, 79, 80, 81, 75, 76, 77, 71, 72, 73)[key - KeyEvent.KEYCODE_NUMPAD_0]
    }
    return when (key) {
        KeyEvent.KEYCODE_ESCAPE -> 1
        KeyEvent.KEYCODE_MINUS -> 12
        KeyEvent.KEYCODE_EQUALS -> 13
        KeyEvent.KEYCODE_DEL -> 14
        KeyEvent.KEYCODE_TAB -> 15
        KeyEvent.KEYCODE_LEFT_BRACKET -> 26
        KeyEvent.KEYCODE_RIGHT_BRACKET -> 27
        KeyEvent.KEYCODE_ENTER -> 28
        KeyEvent.KEYCODE_CTRL_LEFT -> 29
        KeyEvent.KEYCODE_SEMICOLON -> 39
        KeyEvent.KEYCODE_APOSTROPHE -> 40
        KeyEvent.KEYCODE_GRAVE -> 41
        KeyEvent.KEYCODE_SHIFT_LEFT -> 42
        KeyEvent.KEYCODE_BACKSLASH -> 43
        KeyEvent.KEYCODE_COMMA -> 51
        KeyEvent.KEYCODE_PERIOD -> 52
        KeyEvent.KEYCODE_SLASH -> 53
        KeyEvent.KEYCODE_SHIFT_RIGHT -> 54
        KeyEvent.KEYCODE_NUMPAD_MULTIPLY -> 55
        KeyEvent.KEYCODE_ALT_LEFT -> 56
        KeyEvent.KEYCODE_SPACE -> 57
        KeyEvent.KEYCODE_CAPS_LOCK -> 58
        KeyEvent.KEYCODE_NUM_LOCK -> 69
        KeyEvent.KEYCODE_SCROLL_LOCK -> 70
        KeyEvent.KEYCODE_NUMPAD_SUBTRACT -> 74
        KeyEvent.KEYCODE_NUMPAD_ADD -> 78
        KeyEvent.KEYCODE_NUMPAD_DOT -> 83
        KeyEvent.KEYCODE_NUMPAD_ENTER -> 96
        KeyEvent.KEYCODE_CTRL_RIGHT -> 97
        KeyEvent.KEYCODE_NUMPAD_DIVIDE -> 98
        KeyEvent.KEYCODE_SYSRQ -> 99
        KeyEvent.KEYCODE_ALT_RIGHT -> 100
        KeyEvent.KEYCODE_MOVE_HOME -> 102
        KeyEvent.KEYCODE_DPAD_UP -> 103
        KeyEvent.KEYCODE_PAGE_UP -> 104
        KeyEvent.KEYCODE_DPAD_LEFT -> 105
        KeyEvent.KEYCODE_DPAD_RIGHT -> 106
        KeyEvent.KEYCODE_MOVE_END -> 107
        KeyEvent.KEYCODE_DPAD_DOWN -> 108
        KeyEvent.KEYCODE_PAGE_DOWN -> 109
        KeyEvent.KEYCODE_INSERT -> 110
        KeyEvent.KEYCODE_FORWARD_DEL -> 111
        KeyEvent.KEYCODE_NUMPAD_EQUALS -> 117
        KeyEvent.KEYCODE_BREAK -> 119
        KeyEvent.KEYCODE_NUMPAD_COMMA -> 121
        KeyEvent.KEYCODE_META_LEFT -> 125
        KeyEvent.KEYCODE_META_RIGHT -> 126
        else -> null
    }
}

/** Installs listeners only on the dedicated viewer SurfaceView; owns no Surface. */
internal class DesktopInputBinding(
    private val view: SurfaceView,
    private val input: DesktopRemoteInput,
    private val touchMode: () -> DesktopTouchMode = { DesktopTouchMode.LeftClick },
    private val videoSize: () -> Pair<Int, Int>,
) : AutoCloseable {
    private var touchPointer = -1
    private var gestureMode = DesktopTouchMode.LeftClick
    private var lastTouchX = 0f
    private var lastTouchY = 0f
    private var closed = false
    private val pauseSubscription = input.observePaused { resetGesture() }
    private val attachListener = object : View.OnAttachStateChangeListener {
        override fun onViewAttachedToWindow(view: View) = Unit
        override fun onViewDetachedFromWindow(view: View) { pause("Control paused when desktop view detached") }
    }

    init {
        view.isFocusable = true
        view.isFocusableInTouchMode = true
        view.onFocusChangeListener = View.OnFocusChangeListener { _, focused -> input.setFocused(focused) }
        view.setOnKeyListener { _, keyCode, event ->
            if (event.action == KeyEvent.ACTION_DOWN && keyCode == KeyEvent.KEYCODE_ESCAPE &&
                event.isCtrlPressed && event.isAltPressed
            ) {
                input.pause("Control paused with Ctrl+Alt+Esc")
                view.clearFocus()
                true
            } else if (event.action == KeyEvent.ACTION_DOWN || event.action == KeyEvent.ACTION_UP) {
                (view as? DesktopInputSurfaceView)?.routeComposingKey(event)
                    ?: input.key(keyCode, event.action == KeyEvent.ACTION_DOWN, event.repeatCount, event.isCanceled)
            } else false
        }
        view.setOnTouchListener { _, event -> touch(event) }
        view.setOnGenericMotionListener { _, event -> genericMotion(event) }
        view.addOnAttachStateChangeListener(attachListener)
    }

    /** Called only by the user's explicit Resume action, never by route creation. */
    fun resume(): Boolean {
        if (closed || !view.isAttachedToWindow || !view.isShown) return false
        val focused = view.hasFocus() || view.requestFocus()
        input.setFocused(focused)
        return focused && input.resume(input.owner)
    }

    fun pause(reason: String = "Control paused") {
        input.pause(reason)
        view.clearFocus()
    }

    private fun resetGesture() {
        touchPointer = -1
        gestureMode = DesktopTouchMode.LeftClick
        lastTouchX = 0f
        lastTouchY = 0f
        view.parent?.requestDisallowInterceptTouchEvent(false)
    }

    private fun point(event: MotionEvent, index: Int = 0): DesktopInputEvent.PointerMove? {
        if (index !in 0 until event.pointerCount) return null
        val (width, height) = videoSize()
        return DesktopContentRect.fit(view.width, view.height, width, height)?.normalize(event.getX(index), event.getY(index))
    }

    private fun touch(event: MotionEvent): Boolean {
        if (closed || !input.isActive()) return false
        if (event.actionMasked == MotionEvent.ACTION_CANCEL) {
            pause("Control paused after a canceled gesture")
            return true
        }
        if (event.isFromSource(InputDevice.SOURCE_MOUSE)) {
            if (event.actionMasked !in listOf(MotionEvent.ACTION_DOWN, MotionEvent.ACTION_UP, MotionEvent.ACTION_MOVE)) return false
            val position = point(event)
            if (position == null && event.actionMasked == MotionEvent.ACTION_DOWN) return false
            if (event.actionMasked == MotionEvent.ACTION_DOWN &&
                (view as? DesktopInputSurfaceView)?.finishPendingComposition() == false
            ) return false
            position?.let { if (!input.pointer(it)) return false }
            return when (event.actionMasked) {
                MotionEvent.ACTION_DOWN -> mouseButtons(event.buttonState, allowPress = true).also {
                    if (it) view.parent?.requestDisallowInterceptTouchEvent(true)
                }
                MotionEvent.ACTION_UP -> mouseButtons(event.buttonState, allowPress = false).also {
                    view.parent?.requestDisallowInterceptTouchEvent(false)
                    if (it) view.performClick()
                }
                MotionEvent.ACTION_MOVE -> mouseButtons(event.buttonState, allowPress = false)
                else -> false
            }
        }
        return when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                val position = point(event) ?: return false
                val mode = touchMode()
                if (mode != DesktopTouchMode.Scroll &&
                    (view as? DesktopInputSurfaceView)?.finishPendingComposition() == false
                ) return false
                gestureMode = mode
                touchPointer = event.getPointerId(0)
                lastTouchX = event.x
                lastTouchY = event.y
                val admitted = input.pointer(position) && when (mode) {
                    DesktopTouchMode.LeftClick -> input.button(DesktopPointerButton.Left, true)
                    DesktopTouchMode.RightClick -> input.button(DesktopPointerButton.Right, true)
                    DesktopTouchMode.Scroll -> true
                }
                admitted.also {
                    if (it) view.parent?.requestDisallowInterceptTouchEvent(true) else resetGesture()
                }
            }
            MotionEvent.ACTION_MOVE -> {
                if (touchPointer == -1) return false
                val index = event.findPointerIndex(touchPointer)
                if (index < 0) {
                    pause("Control paused after a lost pointer")
                } else if (gestureMode == DesktopTouchMode.Scroll) {
                    val x = event.getX(index)
                    val y = event.getY(index)
                    if (point(event, index) != null) {
                        // A drag moves the content with the finger; one wheel step is 48dp.
                        val pixelsPerStep = 48.0 * view.resources.displayMetrics.density
                        input.scroll((lastTouchX - x) / pixelsPerStep, (lastTouchY - y) / pixelsPerStep)
                    }
                    lastTouchX = x
                    lastTouchY = y
                } else {
                    point(event, index)?.let { input.pointer(it) }
                }
                true
            }
            MotionEvent.ACTION_UP, MotionEvent.ACTION_POINTER_UP -> {
                if (event.getPointerId(event.actionIndex) != touchPointer) return true
                if (gestureMode != DesktopTouchMode.Scroll) {
                    point(event, event.actionIndex)?.let { input.pointer(it) }
                    val button = if (gestureMode == DesktopTouchMode.RightClick) DesktopPointerButton.Right
                        else DesktopPointerButton.Left
                    input.button(button, false)
                    view.performClick()
                }
                resetGesture()
                true
            }
            MotionEvent.ACTION_POINTER_DOWN -> touchPointer != -1
            else -> false
        }
    }

    private fun mouseButtons(buttonState: Int, allowPress: Boolean): Boolean {
        for ((mask, button) in listOf(
            MotionEvent.BUTTON_PRIMARY to DesktopPointerButton.Left,
            MotionEvent.BUTTON_SECONDARY to DesktopPointerButton.Right,
            MotionEvent.BUTTON_TERTIARY to DesktopPointerButton.Middle,
        )) {
            val pressed = buttonState and mask != 0
            if ((allowPress || !pressed) && !input.button(button, pressed)) return false
        }
        return true
    }

    private fun genericMotion(event: MotionEvent): Boolean {
        if (closed || !input.isActive() || !event.isFromSource(InputDevice.SOURCE_MOUSE)) return false
        if (event.actionMasked !in listOf(MotionEvent.ACTION_HOVER_MOVE, MotionEvent.ACTION_MOVE,
                MotionEvent.ACTION_BUTTON_PRESS, MotionEvent.ACTION_BUTTON_RELEASE, MotionEvent.ACTION_SCROLL)
        ) return false
        if ((event.actionMasked == MotionEvent.ACTION_BUTTON_PRESS || event.actionMasked == MotionEvent.ACTION_BUTTON_RELEASE) &&
            event.actionButton !in listOf(MotionEvent.BUTTON_PRIMARY, MotionEvent.BUTTON_SECONDARY, MotionEvent.BUTTON_TERTIARY)
        ) return false
        val position = point(event)
        // A release remains necessary after the pointer leaves the fitted image.
        if (position == null && event.actionMasked != MotionEvent.ACTION_BUTTON_RELEASE) return false
        if (event.actionMasked == MotionEvent.ACTION_BUTTON_PRESS &&
            (view as? DesktopInputSurfaceView)?.finishPendingComposition() == false
        ) return false
        if (position != null && !input.pointer(position)) return false
        return when (event.actionMasked) {
            MotionEvent.ACTION_HOVER_MOVE, MotionEvent.ACTION_MOVE -> true
            MotionEvent.ACTION_BUTTON_PRESS, MotionEvent.ACTION_BUTTON_RELEASE -> {
                val button = when (event.actionButton) {
                    MotionEvent.BUTTON_PRIMARY -> DesktopPointerButton.Left
                    MotionEvent.BUTTON_SECONDARY -> DesktopPointerButton.Right
                    MotionEvent.BUTTON_TERTIARY -> DesktopPointerButton.Middle
                    else -> return false
                }
                input.button(button, event.actionMasked == MotionEvent.ACTION_BUTTON_PRESS)
            }
            MotionEvent.ACTION_SCROLL -> input.scroll(
                event.getAxisValue(MotionEvent.AXIS_HSCROLL).toDouble(),
                -event.getAxisValue(MotionEvent.AXIS_VSCROLL).toDouble(),
            )
            else -> false
        }
    }

    override fun close() {
        if (closed) return
        closed = true
        pause("Desktop view closed")
        pauseSubscription.close()
        view.setOnTouchListener(null)
        view.setOnGenericMotionListener(null)
        view.setOnKeyListener(null)
        view.onFocusChangeListener = null
        view.removeOnAttachStateChangeListener(attachListener)
    }
}
