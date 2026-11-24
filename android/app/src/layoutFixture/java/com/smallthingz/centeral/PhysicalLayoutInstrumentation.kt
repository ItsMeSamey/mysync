package com.smallthingz.centeral

import android.app.Activity
import android.app.Instrumentation
import android.content.Intent
import android.graphics.Bitmap
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.view.PixelCopy
import android.view.View
import android.view.ViewGroup
import androidx.compose.ui.platform.ViewRootForTest
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.SemanticsActions
import androidx.compose.ui.semantics.SemanticsNode
import androidx.compose.ui.semantics.SemanticsProperties
import androidx.compose.ui.semantics.getOrNull
import androidx.compose.ui.text.TextLayoutResult
import java.io.File
import java.util.concurrent.CompletableFuture
import java.util.concurrent.TimeUnit

class PhysicalLayoutInstrumentation : Instrumentation() {
    private lateinit var options: Bundle
    override fun onCreate(arguments: Bundle?) { super.onCreate(arguments); options = requireNotNull(arguments); start() }
    override fun onStart() {
        val report = Bundle()
        var code = Activity.RESULT_CANCELED
        var activity: PhysicalLayoutActivity? = null
        try {
            check(targetContext.packageName == "com.smallthingz.centeral.layoutfixture")
            val arm = options.getString("arm").also { require(it == "baseline" || it == "candidate") }
            val page = options.getString("page").also { require(it in setOf("devices", "internet", "files-notice")) }
            val scale = options.getString("scale")!!.toInt().also { require(it in 1..2) }
            val theme = requireNotNull(options.getString("theme")).also { require(it in setOf("light", "dark")) }
            require(page != "files-notice" || scale == 2)
            report.putString("theme", theme)
            PhysicalLayoutActivity.fixtureScale = scale
            val owned = startActivitySync(Intent(targetContext, PhysicalLayoutActivity::class.java).putExtra("page", page).putExtra("theme", theme)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)) as PhysicalLayoutActivity
            activity = owned
            check(owned.resources.configuration.fontScale == scale.toFloat())
            val prefix = "$arm-$page-$scale-$theme"
            if (page == "devices") {
                report.putAll(checkPhysicalOverview(owned, arm == "candidate") { phase ->
                    require(phase in setOf("overview-collapsed", "overview-expanded", "overview-hostname-revealed"))
                    capture(owned, "$prefix-$phase.png")
                })
            } else if (page == "files-notice") {
                val oldCopy = "Shared-folder copies need attention"
                val scopedCopy = "Shared folders · New copies paused"
                val expected = if (arm == "candidate") scopedCopy else oldCopy
                checkText(owned, expected, if (arm == "candidate") oldCopy else scopedCopy)
                checkText(owned, "View recovery details", "Shared-folder copy records")
                checkText(owned, "View recovery details", "Shared folders status")
                report.putAll(checkFilesNotice(owned, expected))
                capture(owned, "$prefix-notice.png")
            } else {
                val unchanged = "Only the selected device host routes use Centeral. Internet routing and DNS are unchanged."
                val installed = "Selected device routes and device-name DNS are active. Other DNS uses Android’s resolver on the current network. Internet routing is unchanged."
                checkText(owned, unchanged, installed)
                capture(owned, "$prefix-off.png")
                onMain { owned.dns.value = (owned.dns.value as com.smallthingz.centeral.network.VpnStatus.MeshConnected).copy(deviceNames = true) }
                if (arm == "candidate") checkText(owned, installed, unchanged) else checkText(owned, unchanged, installed)
                capture(owned, "$prefix-on.png")
            }
            report.putString("case", prefix)
            code = Activity.RESULT_OK
        } catch (failure: Throwable) { report.putString("failure", failure.stackTraceToString()) }
        finally {
            try {
                activity?.let { owned ->
                    onMain { owned.finish() }
                    val until = SystemClock.elapsedRealtime() + 5_000
                    while (!onMain { owned.isDestroyed } && SystemClock.elapsedRealtime() < until) SystemClock.sleep(32)
                    check(onMain { owned.isDestroyed }) { "Fixture Activity destruction unconfirmed" }
                    report.putBoolean("activity_destroyed", true)
                    check(owned.tunnelWorker.awaitTermination(5, TimeUnit.SECONDS)) { "Fixture tunnel worker closure unconfirmed" }
                    report.putBoolean("tunnel_executor_terminated", true)
                    check(owned.internet.awaitControlClosure(5_000)) { "Internet control worker closure unconfirmed" }
                    report.putBoolean("internet_control_closed", true)
                }
            } catch (failure: Throwable) { code = Activity.RESULT_CANCELED; report.putString("cleanup_failure", failure.stackTraceToString()) }
            finish(code, report)
        }
    }

    private fun <T> onMain(action: () -> T): T {
        var result: Result<T>? = null
        runOnMainSync { result = runCatching(action) }
        return checkNotNull(result).getOrThrow()
    }

    private fun checkText(a: PhysicalLayoutActivity, expected: String, absent: String) {
        val until = SystemClock.elapsedRealtime() + 10_000
        do {
            var ok = false
            onMain {
                val nodes = mutableListOf<SemanticsNode>()
                fun visitNode(n: SemanticsNode) { nodes.add(n); n.children.forEach(::visitNode) }
                fun visit(v: View) {
                    if (v is ViewRootForTest) visitNode(v.semanticsOwner.unmergedRootSemanticsNode)
                    if (v is ViewGroup) repeat(v.childCount) { visit(v.getChildAt(it)) }
                }
                visit(a.window.decorView)
                fun matches(n: SemanticsNode, text: String) = n.config.contains(SemanticsProperties.Text) && n.config[SemanticsProperties.Text].any { it.text == text }
                val node = nodes.singleOrNull { matches(it, expected) }
                if (a.hasWindowFocus() && node != null && nodes.none { matches(it, absent) } && node.config.contains(SemanticsActions.GetTextLayoutResult)) {
                    val layouts = mutableListOf<TextLayoutResult>()
                    node.config[SemanticsActions.GetTextLayoutResult].action?.invoke(layouts)
                    ok = layouts.singleOrNull()?.let { layout ->
                        layout.layoutInput.text.text == expected && layout.lineCount > 0 &&
                            layout.getLineEnd(layout.lineCount - 1) == expected.length &&
                            node.boundsInRoot.height + 1 >= node.size.height && node.boundsInRoot.width + 1 >= node.size.width &&
                            (0 until layout.lineCount).all { line -> !layout.isLineEllipsized(line) &&
                                layout.getLineLeft(line) >= -.5f && layout.getLineRight(line) <= node.size.width + .5f &&
                                layout.getLineTop(line) >= -.5f && layout.getLineBottom(line) <= node.size.height + .5f }
                    } == true
                }
            }
            if (ok) return
            SystemClock.sleep(32)
        } while (SystemClock.elapsedRealtime() < until)
        error("Expected fully rendered status: $expected")
    }

    private fun checkFilesNotice(a: PhysicalLayoutActivity, title: String): Bundle = onMain {
        check(a.hasWindowFocus())
        val roots = mutableListOf<ViewRootForTest>()
        fun visitView(view: View) {
            if (view is ViewRootForTest) roots.add(view)
            if (view is ViewGroup) repeat(view.childCount) { visitView(view.getChildAt(it)) }
        }
        visitView(a.window.decorView)
        val root = roots.single()
        fun tree(node: SemanticsNode): Sequence<SemanticsNode> = sequence {
            yield(node)
            node.children.forEach { yieldAll(tree(it)) }
        }
        val action = tree(root.semanticsOwner.rootSemanticsNode).single { node ->
            node.config.contains(SemanticsActions.OnClick) &&
                node.config.getOrNull(SemanticsProperties.Role) == Role.Button &&
                node.config.getOrNull(SemanticsProperties.Text)?.map { it.text } == listOf(title, "View recovery details")
        }
        check(!action.config.contains(SemanticsProperties.Disabled))
        val effective = action.touchBoundsInRoot
        val bounds = action.boundsInRoot
        val size = action.size
        val density = a.resources.displayMetrics.density
        check(effective.width + .5f >= 48 * density && effective.height + .5f >= 48 * density)
        check(effective.left >= -.5f && effective.top >= -.5f && effective.right <= root.view.width + .5f &&
            effective.bottom <= root.view.height + .5f && bounds.width + .5f >= size.width && bounds.height + .5f >= size.height) {
            "Recovery notice or its active touch target is clipped"
        }
        Bundle().apply {
            putString("notice_title", title)
            putFloat("notice_width_dp", bounds.width / density)
            putFloat("notice_height_dp", bounds.height / density)
            putFloat("action_width_dp", effective.width / density)
            putFloat("action_height_dp", effective.height / density)
            putFloat("font_scale", a.resources.configuration.fontScale)
        }
    }

    private fun capture(a: PhysicalLayoutActivity, basename: String) {
        val completion = CompletableFuture<Int>()
        val image = onMain {
            check(a.hasWindowFocus())
            val view = a.window.decorView
            Bitmap.createBitmap(view.width, view.height, Bitmap.Config.ARGB_8888)
        }
        var submitted = false
        try {
            onMain {
                check(a.hasWindowFocus())
                PixelCopy.request(a.window, image, { completion.complete(it) }, Handler(Looper.getMainLooper()))
            }
            submitted = true
            check(completion.get(5, TimeUnit.SECONDS) == PixelCopy.SUCCESS)
            val file = File(targetContext.filesDir, basename)
            check(file.createNewFile())
            file.outputStream().use { check(image.compress(Bitmap.CompressFormat.PNG, 100, it)) }
        } finally {
            // A timed-out request can still own the destination until its callback.
            if (submitted) completion.thenRun { image.recycle() } else image.recycle()
        }
    }
}
