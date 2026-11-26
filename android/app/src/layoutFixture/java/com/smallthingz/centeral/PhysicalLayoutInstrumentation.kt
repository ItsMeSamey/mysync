package com.smallthingz.centeral

import android.app.Activity
import android.app.Instrumentation
import android.content.Intent
import android.graphics.Bitmap
import android.graphics.Rect
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.view.PixelCopy
import android.view.accessibility.AccessibilityNodeInfo
import java.io.File
import java.util.concurrent.CompletableFuture
import java.util.concurrent.TimeUnit
import smallthingz.ui.components.NativeMaterialButtonView

class PhysicalLayoutInstrumentation : Instrumentation() {
    private lateinit var options: Bundle

    override fun onCreate(arguments: Bundle?) {
        super.onCreate(arguments)
        options = requireNotNull(arguments)
        start()
    }

    override fun onStart() {
        val report = Bundle()
        var code = Activity.RESULT_CANCELED
        var activity: PhysicalLayoutActivity? = null
        try {
            check(targetContext.packageName == "com.smallthingz.centeral.layoutfixture")
            val arm = requireNotNull(options.getString("arm")).also { require(it == "baseline" || it == "candidate") }
            val page = requireNotNull(options.getString("page")).also { require(it in setOf("devices", "internet", "files-notice", "send-paused")) }
            val scale = requireNotNull(options.getString("scale")).toInt().also { require(it in 1..2) }
            val theme = requireNotNull(options.getString("theme")).also { require(it in setOf("light", "dark")) }
            require(page != "files-notice" || scale == 2)
            require(page != "send-paused" || (arm == "candidate" && scale == 2 && theme == "dark"))
            val prefix = "$arm-$page-$scale-$theme"
            report.putString("case", prefix)
            report.putString("theme", theme)
            PhysicalLayoutActivity.fixtureScale = scale
            val owned = startActivitySync(Intent(targetContext, PhysicalLayoutActivity::class.java)
                .putExtra("page", page)
                .putExtra("theme", theme)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)) as PhysicalLayoutActivity
            activity = owned
            check(owned.resources.configuration.fontScale == scale.toFloat())
            waitForPhysicalLayout("focused 360 × 640 dp viewport inside the safe window") {
                val frame = owned.frame
                val viewport = owned.viewport
                val safeWindow = frame.physicalVisibleBounds().apply {
                    left += frame.paddingLeft
                    top += frame.paddingTop
                    right -= frame.paddingRight
                    bottom -= frame.paddingBottom
                }
                owned.hasWindowFocus() && viewport.width == owned.physicalDp(360) &&
                    viewport.height == owned.physicalDp(640) && safeWindow.contains(viewport.physicalBounds()) &&
                    viewport.physicalWholeWithin(frame)
            }

            when (page) {
                "devices" -> report.putAll(checkPhysicalOverview(owned, arm == "candidate") { phase ->
                    require(phase in setOf("overview-collapsed", "overview-expanded", "overview-hostname-revealed"))
                    capture(owned, "$prefix-$phase.png")
                })
                "files-notice" -> {
                    val oldTitle = "Shared-folder copies need attention"
                    val scopedTitle = "Shared folders · New copies paused"
                    val expected = if (arm == "candidate") scopedTitle else oldTitle
                    val absent = if (arm == "candidate") oldTitle else scopedTitle
                    report.putAll(checkFilesNotice(owned, expected, absent))
                    capture(owned, "$prefix-notice.png")
                }
                "send-paused" -> {
                    val input = PhysicalFixtureInputGate(this, owned, options)
                    report.putString("input_case", input.inputCase)
                    report.putAll(checkPhysicalPausedTransfers(owned, input) {
                        capture(owned, "$prefix-${input.inputCase}-visible.png")
                    })
                }
                "internet" -> {
                    val unchanged = "Only the selected device host routes use Centeral. Internet routing and DNS are unchanged."
                    val installed = "Selected device routes and device-name DNS are active. Other DNS uses Android’s resolver on the current network. Internet routing is unchanged."
                    checkText(owned, unchanged, installed)
                    capture(owned, "$prefix-off.png")
                    physicalMain { owned.dns.value = owned.dns.value.copy(deviceNames = true) }
                    if (arm == "candidate") checkText(owned, installed, unchanged) else checkText(owned, unchanged, installed)
                    capture(owned, "$prefix-on.png")
                }
            }
            check(owned.guard.prohibitedWork.get() == 0) { "Synthetic fixture attempted backend work" }
            code = Activity.RESULT_OK
        } catch (failure: Throwable) {
            report.putString("failure", failure.stackTraceToString())
        } finally {
            try {
                activity?.let { owned ->
                    physicalMain { owned.finish() }
                    waitForPhysicalLayout("fixture Activity destruction", timeoutMillis = 5_000) { owned.isDestroyed }
                    report.putBoolean("activity_destroyed", true)
                    owned.pausedTransfers?.let { fixture ->
                        check(physicalMain { fixture.closed }) { "Paused transfers fixture remained open" }
                        report.putBoolean("paused_transfers_closed", true)
                    }
                    owned.overview?.worker?.let { worker ->
                        check(worker.awaitTermination(5, TimeUnit.SECONDS)) { "Fixture overview worker closure unconfirmed" }
                        report.putBoolean("overview_executor_terminated", true)
                    }
                    owned.tunnelWorker?.let { worker ->
                        check(worker.awaitTermination(5, TimeUnit.SECONDS)) { "Fixture tunnel worker closure unconfirmed" }
                        report.putBoolean("tunnel_executor_terminated", true)
                    }
                    owned.internet?.let { internet ->
                        check(internet.awaitControlClosure(5_000)) { "Internet control worker closure unconfirmed" }
                        report.putBoolean("internet_control_closed", true)
                    }
                }
            } catch (failure: Throwable) {
                code = Activity.RESULT_CANCELED
                report.putString("cleanup_failure", failure.stackTraceToString())
            } finally {
                PhysicalLayoutActivity.fixtureScale = 0
            }
            finish(code, report)
        }
    }

    private fun checkText(activity: PhysicalLayoutActivity, expected: String, absent: String) {
        waitForPhysicalLayout("fully rendered status: $expected", timeoutMillis = 10_000) {
            val views = activity.viewport.physicalViews().toList()
            val view = views.singleOrNull { it.physicalText() == expected }
            activity.hasWindowFocus() && view != null && views.none { it.physicalText() == absent } &&
                view.physicalWholeWithin(activity.viewport) && view.physicalTextFits(expected)
        }
    }

    private fun checkFilesNotice(activity: PhysicalLayoutActivity, title: String, absent: String): Bundle {
        val label = "$title\nView recovery details"
        fun action() = activity.viewport.physicalViews().filterIsInstance<NativeMaterialButtonView>()
            .singleOrNull { it.label.getText() == label }
        waitForPhysicalLayout("fully rendered recovery notice: $title", timeoutMillis = 10_000) {
            val button = action()
            activity.hasWindowFocus() && button != null && button.physicalWholeWithin(activity.viewport, touchTarget = true) &&
                button.label.physicalWholeWithin(activity.viewport) && button.label.physicalTextFits(label)
        }
        return physicalMain {
            val button = checkNotNull(action())
            val unexpected = setOf(absent, "Shared-folder copy records", "Shared folders status")
            check(activity.viewport.physicalViews().none { view ->
                view.physicalText()?.lineSequence()?.any { it in unexpected } == true
            })
            val node = checkNotNull(button.createAccessibilityNodeInfo())
            val target = Rect()
            try {
                node.getBoundsInScreen(target)
                check(node.className == "android.widget.Button" && node.isEnabled && node.isClickable && node.isVisibleToUser)
                check(node.actionList.any { it.id == AccessibilityNodeInfo.ACTION_CLICK })
                check(listOf(node.text, node.contentDescription).any { it?.toString() == label })
                check(target == button.physicalBounds() && activity.viewport.physicalVisibleBounds().contains(target)) {
                    "Recovery notice or its accessible touch target is clipped: $target, ${button.physicalBounds()}"
                }
            } finally {
                @Suppress("DEPRECATION")
                node.recycle()
            }
            val density = activity.resources.displayMetrics.density
            Bundle().apply {
                putString("notice_title", title)
                putFloat("notice_width_dp", button.width / density)
                putFloat("notice_height_dp", button.height / density)
                putFloat("action_width_dp", target.width() / density)
                putFloat("action_height_dp", target.height() / density)
                putFloat("font_scale", activity.resources.configuration.fontScale)
            }
        }
    }

    private fun capture(activity: PhysicalLayoutActivity, basename: String) {
        val completion = CompletableFuture<Int>()
        val image = physicalMain {
            check(activity.hasWindowFocus())
            val decor = activity.window.decorView
            Bitmap.createBitmap(decor.width, decor.height, Bitmap.Config.ARGB_8888)
        }
        var submitted = false
        try {
            physicalMain {
                check(activity.hasWindowFocus())
                PixelCopy.request(activity.window, image, { completion.complete(it) }, Handler(Looper.getMainLooper()))
            }
            submitted = true
            check(completion.get(5, TimeUnit.SECONDS) == PixelCopy.SUCCESS)
            val file = File(targetContext.filesDir, basename)
            check(file.createNewFile()) { "Capture already exists: $basename" }
            file.outputStream().use { check(image.compress(Bitmap.CompressFormat.PNG, 100, it)) }
        } finally {
            // A timed-out request can still own the bitmap until its callback.
            if (submitted) completion.thenRun { image.recycle() } else image.recycle()
        }
    }
}
