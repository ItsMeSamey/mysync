package com.smallthingz.centeral

import android.app.Instrumentation
import android.graphics.Rect
import android.os.Bundle
import android.os.SystemClock
import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.accessibility.AccessibilityNodeInfo
import androidx.core.view.ViewCompat
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.transfer.FileTransfersPanelController
import com.smallthingz.centeral.transfer.TransferOffer
import com.smallthingz.centeral.transfer.TransferOwner
import com.smallthingz.centeral.transfer.TransferPhase
import com.smallthingz.centeral.transfer.TransferRecipient
import com.smallthingz.centeral.transfer.TransferRecipientLabel
import com.smallthingz.centeral.transfer.TransferSnapshot
import com.smallthingz.centeral.transfer.TransferView
import kotlin.math.abs
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.text.view.ParagraphView

/** The ordinary Send presentation with immutable synthetic rows and no transfer worker. */
internal class PhysicalPausedTransfersFixture(
    private val ui: CenteralNativeUi,
    guard: PhysicalFixtureGuard,
) : AutoCloseable {
    val firstId = "12345678" + "2".repeat(24)
    val secondId = "12345678" + "1".repeat(24)
    val filename = "Research notes and extension settings for the entire shared project archive.txt"
    private val peer = TransferRecipient("2".repeat(64), "3".repeat(64))
    private val panel = FileTransfersPanelController(ui)
    val resumes = mutableListOf<String>()
    var closed = false
        private set
    val view = ui.scroll(ui.column(panel.view).apply {
        val inset = ui.context.physicalDp(16)
        setPadding(inset, inset, inset, inset)
    })

    init {
        val rows = listOf(secondId, firstId).map { id ->
            TransferView(id, incoming = false, offer = TransferOffer(id, filename, 2048, "b".repeat(64)),
                recipient = peer, phase = TransferPhase.ReadyToResume, transferredBytes = 0, error = null,
                destinationUri = null, sessionCleanupPending = false, canResolve = false, historicalReceipt = false)
        }
        val recipient = TransferRecipientLabel(peer, "Research team", "Studio laptop")
        panel.render(
            TransferSnapshot(TransferOwner("1".repeat(64), 1, "physical-transfer-fixture"),
                rows, error = null, retiring = false, canStartTransfer = true),
            recipients = listOf(recipient),
            loadingRecipients = false,
            onRefreshRecipients = { guard.blocked("refresh recipients") },
            onOpenDevices = { guard.blocked("open Devices") },
            onOpenPeople = { guard.blocked("open People") },
            onSelectFile = { guard.blocked("open file picker") },
            onChooseDestination = { guard.blocked("choose file destination") },
            onAcceptSavedDestination = { guard.blocked("acknowledge saved file") },
            onDecline = { guard.blocked("decline transfer") },
            onCancel = { guard.blocked("cancel transfer") },
            onResume = { id -> resumes.add(id) },
            onResolve = { guard.blocked("resolve transfer") },
            onCloseSession = { guard.blocked("close transfer session") },
            receiptPeers = listOf(recipient),
        )
    }

    override fun close() {
        if (closed) return
        try {
            panel.close()
        } finally {
            ui.release(view)
        }
        closed = true
    }
}

internal fun Instrumentation.checkPhysicalPausedTransfers(
    activity: PhysicalLayoutActivity,
    input: PhysicalFixtureInputGate,
    capture: () -> Unit,
): Bundle {
    val fixture = checkNotNull(activity.pausedTransfers)
    val viewport = fixture.view.viewport
    val first = fixture.firstId
    val second = fixture.secondId
    val firstResume = "Resume transfer $first"
    val secondResume = "Resume transfer $second"
    val secondDetails = "Identity details for transfer $second"
    val secondCollapse = "Hide identity for transfer $second"
    fun text(label: String) = viewport.physicalViews().filterIsInstance<ParagraphView>()
        .singleOrNull { it.getText() == label }
    fun action(label: String) = viewport.physicalViews().filterIsInstance<NativeMaterialButtonView>()
        .singleOrNull { it.contentDescription?.toString() == label }

    waitForPhysicalLayout("two paused transfers with exact references") {
        val firstReference = text("Transfer $first")
        val secondReference = text("Transfer $second")
        firstReference != null && secondReference != null &&
            firstReference.physicalTextFits("Transfer $first") && secondReference.physicalTextFits("Transfer $second") &&
            firstReference.physicalBounds().top < secondReference.physicalBounds().top &&
            viewport.physicalViews().count { it.physicalText() == fixture.filename } == 2 &&
            viewport.physicalViews().count { it.physicalText() == "Ready to resume" } == 2 &&
            action(firstResume) != null && action(secondResume) != null
    }

    val physicalViewport = physicalMain { viewport.physicalVisibleBounds() }
    fun revealCard(id: String): Int {
        repeat(6) {
            val direction = physicalMain {
                check(activity.hasWindowFocus())
                val window = viewport.physicalVisibleBounds()
                check(window == physicalViewport) { "Scrolling moved the physical transfer viewport" }
                val reference = checkNotNull(text("Transfer $id"))
                val details = checkNotNull(action("Identity details for transfer $id"))
                val resume = checkNotNull(action("Resume transfer $id"))
                if (reference.physicalWholeWithin(viewport) && details.physicalWholeWithin(viewport, touchTarget = true) &&
                    resume.physicalWholeWithin(viewport, touchTarget = true)) return@physicalMain null
                val rows = reference.physicalBounds().apply {
                    union(details.physicalBounds())
                    union(resume.physicalBounds())
                }
                check(rows.left >= window.left && rows.right <= window.right && rows.height() <= window.height()) {
                    "Transfer reference and actions cannot fit: $rows in $window"
                }
                (rows.centerY() - window.centerY()).also { delta ->
                    check(delta != 0) { "Transfer reference or action clipped inside $window: $rows" }
                }
            }
            if (direction == null) return physicalMain { viewport.scrollY }
            swipePausedTransfers(activity, physicalViewport, direction, input)
            waitForIdleSync()
        }
        error("Reference and actions for $id did not become fully visible after six swipes")
    }

    fun systemResume(label: String, activate: Boolean) {
        val deadline = SystemClock.uptimeMillis() + 4_000
        do {
            val bounds = physicalMain {
                check(activity.hasWindowFocus())
                val view = checkNotNull(action(label))
                check(view.physicalWholeWithin(viewport, touchTarget = true))
                view.physicalBounds()
            }
            if (findPausedResumeAction(label, bounds, activate, input)) return
            SystemClock.sleep(32)
        } while (SystemClock.uptimeMillis() < deadline)
        error("Android accessibility did not expose $label at its visible bounds")
    }

    val firstScroll = revealCard(first)
    systemResume(firstResume, activate = false)
    val secondScroll = revealCard(second)
    check(secondScroll > firstScroll) { "A native swipe must scroll from the first to the second paused transfer" }
    physicalMain {
        val reference = checkNotNull(text("Transfer $second"))
        check(reference.physicalTextFits("Transfer $second"))
        check(checkNotNull(reference.currentParagraph).lineCount >= 2) { "The full reference should wrap in the compact viewport" }
        check(viewport.physicalViews().none { it.physicalText() == "Transfer 12345678…" })
        check(viewport.physicalViews().any { it.physicalText() == "To Studio laptop · 333333333333" })
        check(fixture.resumes.isEmpty())
    }
    systemResume(secondResume, activate = false)
    capture()

    val focused = physicalMain {
        check(activity.hasWindowFocus())
        checkNotNull(action(secondDetails)).also { check(it.requestFocusFromTouch()) }
    }
    waitForPhysicalLayout("focused identity button for the second transfer") { focused.isFocused }
    fun press(key: Int) {
        val expiry = input.grant("key-$key")
        check(physicalMain { activity.hasWindowFocus() && focused.isFocused })
        check(SystemClock.elapsedRealtime() < expiry)
        sendKeyDownUpSync(key)
    }
    press(KeyEvent.KEYCODE_ENTER)
    waitForPhysicalLayout("second transfer identity expands on the same focused control") {
        action(secondCollapse) === focused && focused.isFocused &&
            ViewCompat.getStateDescription(focused)?.toString() == "Expanded" &&
            text("Transfer reference\n$second")?.physicalTextFits("Transfer reference\n$second") == true &&
            text("Transfer reference\n$first") == null
    }
    press(KeyEvent.KEYCODE_ENTER)
    waitForPhysicalLayout("collapsing the second transfer keeps its complete focused target visible") {
        action(secondDetails) === focused && focused.isFocused &&
            ViewCompat.getStateDescription(focused)?.toString() == "Collapsed" &&
            focused.physicalWholeWithin(viewport, touchTarget = true) && text("Transfer reference\n$second") == null
    }
    press(KeyEvent.KEYCODE_TAB)
    waitForPhysicalLayout("Tab focuses the second transfer's Resume target") {
        action(secondResume)?.let { it.isFocused && it.physicalWholeWithin(viewport, touchTarget = true) } == true
    }
    systemResume(secondResume, activate = true)
    waitForIdleSync()
    return physicalMain {
        check(fixture.resumes == listOf(second)) { "Wrong synthetic resume callbacks: ${fixture.resumes}" }
        Bundle().apply {
            putString("paused_first_reference", first)
            putString("paused_second_reference", second)
            putString("paused_resume_callback", second)
            putInt("paused_callback_count", fixture.resumes.size)
            putInt("paused_first_scroll_px", firstScroll)
            putInt("paused_second_scroll_px", secondScroll)
            putFloat("font_scale", activity.resources.configuration.fontScale)
            putBoolean("paused_disclosure_retained_focus", true)
        }
    }
}

private fun Instrumentation.swipePausedTransfers(
    activity: PhysicalLayoutActivity,
    visible: Rect,
    direction: Int,
    input: PhysicalFixtureInputGate,
) {
    check(physicalMain { activity.hasWindowFocus() })
    val midpoint = visible.centerY().toFloat()
    val distance = abs(direction).coerceIn(activity.physicalDp(72), visible.height() / 2)
    val from = midpoint + (if (direction > 0) distance else -distance) / 2f
    val to = 2f * midpoint - from
    val finger = MotionEvent.PointerProperties().apply { id = 0; toolType = MotionEvent.TOOL_TYPE_FINGER }
    val coords = MotionEvent.PointerCoords().apply {
        // Start in the owned content padding so the swipe cannot press a row action.
        x = (visible.left + activity.physicalDp(8)).toFloat()
        pressure = 1f
        size = 1f
    }
    val expiry = input.grant(if (direction > 0) "swipe-up" else "swipe-down")
    // Allow time for the existing seven moves and hold before starting a gesture.
    check(expiry - SystemClock.elapsedRealtime() >= 500)
    val downTime = SystemClock.uptimeMillis()
    fun send(action: Int, y: Float) {
        check(physicalMain { activity.hasWindowFocus() })
        check(SystemClock.elapsedRealtime() < expiry)
        coords.y = y
        val event = MotionEvent.obtain(downTime, SystemClock.uptimeMillis(), action, 1,
            arrayOf(finger), arrayOf(coords), 0, 0, 1f, 1f, 0, 0, InputDevice.SOURCE_TOUCHSCREEN, 0)
        try { sendPointerSync(event) } finally { event.recycle() }
    }
    var last = from
    send(MotionEvent.ACTION_DOWN, last)
    var released = false
    try {
        repeat(7) { index ->
            SystemClock.sleep(35)
            last = from + (to - from) * (index + 1) / 7f
            send(MotionEvent.ACTION_MOVE, last)
        }
        // Hold before release to avoid a fling overshooting a compact card.
        SystemClock.sleep(120)
        send(MotionEvent.ACTION_UP, last)
        released = true
    } finally {
        if (!released && physicalMain { activity.hasWindowFocus() } && SystemClock.elapsedRealtime() < expiry) {
            send(MotionEvent.ACTION_CANCEL, last)
        }
    }
}

@Suppress("DEPRECATION")
private fun Instrumentation.findPausedResumeAction(
    label: String,
    bounds: Rect,
    activate: Boolean,
    input: PhysicalFixtureInputGate,
): Boolean {
    val root = input.automation.rootInActiveWindow ?: return false
    fun matches(node: AccessibilityNodeInfo) =
        node.packageName?.toString() == targetContext.packageName && node.contentDescription?.toString() == label &&
            node.className == "android.widget.Button" && node.isVisibleToUser &&
            node.isEnabled && node.isClickable &&
            node.actionList.any { it.id == AccessibilityNodeInfo.ACTION_CLICK } &&
            Rect().also(node::getBoundsInScreen) == bounds
    fun visit(node: AccessibilityNodeInfo): Boolean {
        if (matches(node)) {
            if (activate) {
                val expiry = input.grant("resume-click")
                check(node.refresh() && matches(node))
                input.checkWindow(node.windowId)
                check(SystemClock.elapsedRealtime() < expiry)
                check(node.performAction(AccessibilityNodeInfo.ACTION_CLICK))
            }
            return true
        }
        for (index in 0 until node.childCount) {
            val child = node.getChild(index) ?: continue
            try {
                if (visit(child)) return true
            } finally {
                child.recycle()
            }
        }
        return false
    }
    try {
        return root.packageName?.toString() == targetContext.packageName && visit(root)
    } finally {
        root.recycle()
    }
}
