package com.smallthingz.centeral

import android.accessibilityservice.AccessibilityServiceInfo
import android.app.Instrumentation
import android.app.UiAutomation
import android.content.Context
import android.content.ContextWrapper
import android.os.Bundle
import android.os.SystemClock
import android.view.Window
import android.view.accessibility.AccessibilityWindowInfo
import java.io.File
import java.util.UUID

/** One request and one short-lived grant per user action, on the instrumentation thread. */
@Suppress("DEPRECATION")
internal class PhysicalFixtureInputGate(
    private val instrumentation: Instrumentation,
    private val activity: PhysicalLayoutActivity,
    options: Bundle,
    private val currentActivity: () -> PhysicalLayoutActivity = { activity },
    private val ownedWindow: (() -> Window)? = null,
) {
    val inputCase = requireNotNull(options.getString("input_case")).also {
        require(it.matches(Regex("[a-f0-9]{32}")))
    }
    private val deadline = requireNotNull(options.getString("input_deadline_elapsed_ms")).toLong()
    private val directory = File(activity.filesDir, "input-$inputCase")
    val automation = checkNotNull(instrumentation.getUiAutomation(UiAutomation.FLAG_DONT_SUPPRESS_ACCESSIBILITY_SERVICES))
    private var number = 0
    private var grantedWindowId: Int? = null

    init {
        require(deadline - SystemClock.elapsedRealtime() in 1L..120_000L)
        check(directory.mkdir()) { "Input case already exists or cannot be created" }
        automation.serviceInfo = automation.serviceInfo.apply {
            flags = flags or AccessibilityServiceInfo.FLAG_RETRIEVE_INTERACTIVE_WINDOWS
        }
    }

    private fun focusedWindow(): Int {
        val ownedId = instrumentation.physicalMain {
            val current = currentActivity()
            val window = ownedWindow?.invoke() ?: current.window
            check(current.packageName == "com.smallthingz.centeral.layoutfixture" &&
                current.componentName.className == PhysicalLayoutActivity::class.java.name &&
                !current.isFinishing && !current.isDestroyed && window.decorView.isAttachedToWindow &&
                window.decorView.hasWindowFocus())
            check(generateSequence<Context>(window.context) { (it as? ContextWrapper)?.baseContext }
                .any { it === current }) { "Input window belongs to a different Activity" }
            val decor = window.decorView.createAccessibilityNodeInfo()
            try { decor.windowId } finally { decor.recycle() }
        }
        val root = checkNotNull(automation.rootInActiveWindow)
        try {
            val window = checkNotNull(root.window)
            try {
                check(root.packageName?.toString() == activity.packageName &&
                    ownedId >= 0 && root.windowId == ownedId && window.id == ownedId &&
                    window.type == AccessibilityWindowInfo.TYPE_APPLICATION && window.isActive && window.isFocused)
                return ownedId
            } finally { window.recycle() }
        } finally { root.recycle() }
    }

    private val windowId by lazy { focusedWindow() }

    fun grant(action: String): Long {
        val original = if (ownedWindow == null) windowId else focusedWindow()
        check(focusedWindow() == original && SystemClock.elapsedRealtime() < deadline)
        number++
        val request = "$inputCase:$number:${UUID.randomUUID()}:$action:$original"
        val tmp = File(directory, "request-$number.tmp")
        tmp.writeText(request)
        check(tmp.renameTo(File(directory, "request-$number")))
        val response = File(directory, "grant-$number")
        val until = minOf(deadline, SystemClock.elapsedRealtime() + 10_000L)
        while (!response.exists()) {
            check(SystemClock.elapsedRealtime() < until) { "Missing grant for $action" }
            SystemClock.sleep(25)
        }
        val parts = response.readText().split('|')
        check(parts.size == 2 && parts[0] == request && response.delete())
        val expiry = parts[1].toLong()
        check(focusedWindow() == original)
        val now = SystemClock.elapsedRealtime()
        check(now < until && expiry <= deadline && expiry - now in 1L..3_000L)
        grantedWindowId = original
        return expiry
    }

    fun checkWindow(expected: Int = checkNotNull(grantedWindowId)) =
        check(expected == (if (ownedWindow == null) windowId else grantedWindowId) && focusedWindow() == expected)
}
