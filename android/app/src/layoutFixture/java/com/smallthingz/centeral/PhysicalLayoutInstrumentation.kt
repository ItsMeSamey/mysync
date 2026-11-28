package com.smallthingz.centeral

import android.accessibilityservice.AccessibilityServiceInfo
import android.app.Activity
import android.app.Application
import android.app.Instrumentation
import android.app.UiAutomation
import android.content.Context
import android.content.ContextWrapper
import android.content.Intent
import android.content.res.Configuration
import android.graphics.Bitmap
import android.graphics.Rect
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.view.KeyEvent
import android.view.PixelCopy
import android.view.View
import android.view.ViewTreeObserver
import android.view.accessibility.AccessibilityManager
import android.view.accessibility.AccessibilityNodeInfo
import android.view.inspector.WindowInspector
import androidx.annotation.RequiresApi
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.lifecycle.findViewTreeLifecycleOwner
import com.smallthingz.centeral.nativeui.CenteralNativeScroll
import java.io.File
import java.util.concurrent.CompletableFuture
import java.util.concurrent.TimeUnit
import smallthingz.ui.components.NativeActionSheet
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.scroll.NativeVerticalViewport

class PhysicalLayoutInstrumentation : Instrumentation() {
    private lateinit var options: Bundle
    private val activities = mutableListOf<PhysicalLayoutActivity>()
    private val chooserDialogs = linkedSetOf<NativeActionSheet>()

    override fun callActivityOnCreate(activity: Activity, icicle: Bundle?) {
        if (activity is PhysicalLayoutActivity) activities.add(activity)
        super.callActivityOnCreate(activity, icicle)
    }

    override fun onCreate(arguments: Bundle?) {
        super.onCreate(arguments)
        options = requireNotNull(arguments)
        start()
    }

    override fun onStart() {
        val report = Bundle()
        var code = Activity.RESULT_CANCELED
        var qualified = true
        try {
            check(targetContext.packageName == "com.smallthingz.centeral.layoutfixture")
            val arm = requireNotNull(options.getString("arm")).also { require(it == "baseline" || it == "candidate") }
            val page = requireNotNull(options.getString("page")).also {
                require(it in setOf("devices", "internet", "files-notice", "send-paused", "chooser", "shared-browse-reorder"))
            }
            val scale = requireNotNull(options.getString("scale")).toInt().also { require(it in 1..2) }
            val theme = requireNotNull(options.getString("theme")).also { require(it in setOf("light", "dark")) }
            require(page != "files-notice" || scale == 2)
            require(page != "send-paused" || (arm == "candidate" && scale == 2 && theme == "dark"))
            require(page != "chooser" || (arm == "candidate" && scale == 2 && Build.VERSION.SDK_INT >= 29))
            require(page != "shared-browse-reorder" || (arm == "candidate" && scale == 1))
            val prefix = "$arm-$page-$scale-$theme"
            report.putString("case", prefix)
            report.putString("theme", theme)
            PhysicalLayoutActivity.fixtureScale = scale
            val owned = startActivitySync(Intent(targetContext, PhysicalLayoutActivity::class.java)
                .putExtra("page", page)
                .putExtra("theme", theme)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)) as PhysicalLayoutActivity
            if (page == "chooser") {
                report.putAll(checkPhysicalChooser())
            } else {
                check(owned.resources.configuration.fontScale == scale.toFloat())
                try {
                    waitForPhysicalLayout(if (page == "shared-browse-reorder")
                        "focused Browse viewport filling the safe window" else
                        "focused 360 × 640 dp viewport inside the safe window") {
                        val frame = owned.frame
                        val viewport = owned.viewport
                        val safeWindow = frame.physicalVisibleBounds().apply {
                            left += frame.paddingLeft
                            top += frame.paddingTop
                            right -= frame.paddingRight
                            bottom -= frame.paddingBottom
                        }
                        val expectedWidth = if (page == "shared-browse-reorder") safeWindow.width() else owned.physicalDp(360)
                        val expectedHeight = if (page == "shared-browse-reorder") safeWindow.height() else owned.physicalDp(640)
                        owned.hasWindowFocus() && viewport.width == expectedWidth &&
                            viewport.height == expectedHeight && safeWindow.contains(viewport.physicalBounds()) &&
                            viewport.physicalWholeWithin(frame)
                    }
                } catch (failure: Throwable) {
                    if (page == "shared-browse-reorder") {
                        try {
                            report.putAll(physicalMain { sharedBrowseViewportFailure(owned) })
                        } catch (diagnosticFailure: Throwable) {
                            failure.addSuppressed(diagnosticFailure)
                            report.putString("viewport_diag_failure", diagnosticFailure.toString())
                        }
                    }
                    throw failure
                }

                when (page) {
                    "shared-browse-reorder" -> qualified = checkPhysicalSharedBrowse(owned, report)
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
            }
            check(owned.guard.prohibitedWork.get() == 0) { "Synthetic fixture attempted backend work" }
            if (qualified) code = Activity.RESULT_OK
        } catch (failure: Throwable) {
            report.putString("failure", failure.stackTraceToString())
        } finally {
            try {
                waitForPhysicalLayout("all fixture Activities destroyed", timeoutMillis = 5_000) {
                    if (Build.VERSION.SDK_INT >= 29) {
                        activities.filter { it.chooserChrome != null && !it.isDestroyed }.forEach { chooserDialog(it) }
                    }
                    activities.filterNot { it.isDestroyed || it.isFinishing }.forEach { it.finish() }
                    activities.all { it.isDestroyed }
                }
                report.putBoolean("activity_destroyed", true)
                for (owned in physicalMain { activities.toList() }) {
                    check(owned.guard.prohibitedWork.get() == 0) { "Synthetic fixture attempted backend work" }
                    if (owned.chooserChrome != null) {
                        check(physicalMain { owned.chooserClosed && owned.chooserSelections.isEmpty() })
                    }
                    owned.sharedBrowse?.let { workspace ->
                        check(physicalMain { owned.sharedBrowseClosed && !workspace.isAttachedToWindow &&
                            !owned.window.decorView.isAttachedToWindow }) { "Shared browse fixture remained open" }
                        report.putBoolean("shared_browse_closed_and_detached", true)
                    }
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
                physicalMain {
                    check(chooserDialogs.all { !it.isShowing && it.window?.decorView?.isAttachedToWindow == false })
                }
                report.putInt("activities_destroyed", physicalMain { activities.size })
                report.putInt("chooser_dialogs_detached", chooserDialogs.size)
                report.putInt("prohibited_work", 0)
            } catch (failure: Throwable) {
                code = Activity.RESULT_CANCELED
                report.putString("cleanup_failure", failure.stackTraceToString())
            } finally {
                PhysicalLayoutActivity.fixtureScale = 0
            }
            finish(code, report)
        }
    }

    @Suppress("DEPRECATION")
    private fun sharedBrowseViewportFailure(activity: PhysicalLayoutActivity): Bundle = Bundle().apply {
        val decor = activity.window.decorView
        val frame = activity.frame
        val viewport = activity.viewport
        val config = activity.resources.configuration
        val metrics = activity.resources.displayMetrics
        val safe = frame.physicalVisibleBounds().apply {
            left += frame.paddingLeft
            top += frame.paddingTop
            right -= frame.paddingRight
            bottom -= frame.paddingBottom
        }
        val node = decor.createAccessibilityNodeInfo()
        val windowId = try { node.windowId } finally { node.recycle() }
        val windowBounds = if (Build.VERSION.SDK_INT >= 30) activity.windowManager.currentWindowMetrics.bounds.toShortString()
            else "unavailable below API 30"
        putString("viewport_diag_window", "display=${decor.display?.displayId} nativeWindow=$windowId " +
            "activityFocus=${activity.hasWindowFocus()} multiWindow=${activity.isInMultiWindowMode} bounds=$windowBounds " +
            "visibleFrame=${Rect().also(decor::getWindowVisibleDisplayFrame).toShortString()}")
        putString("viewport_diag_config", "dp=${config.screenWidthDp}x${config.screenHeightDp} orientation=${config.orientation} " +
            "densityDpi=${config.densityDpi} density=${metrics.density} fontScale=${config.fontScale} " +
            "metricsPx=${metrics.widthPixels}x${metrics.heightPixels}")
        for ((name, view) in listOf("decor" to decor, "frame" to frame, "viewport" to viewport)) {
            putString("viewport_diag_$name", "size=${view.width}x${view.height} measured=${view.measuredWidth}x${view.measuredHeight} " +
                "bounds=${view.physicalBounds().toShortString()} visible=${view.physicalVisibleBounds().toShortString()} " +
                "lp=${view.layoutParams?.width}x${view.layoutParams?.height} attached=${view.isAttachedToWindow} " +
                "shown=${view.isShown} windowFocus=${view.hasWindowFocus()} layoutRequested=${view.isLayoutRequested}")
        }
        putString("viewport_diag_safe", "bounds=${safe.toShortString()} " +
            "paddingLTRB=${frame.paddingLeft},${frame.paddingTop},${frame.paddingRight},${frame.paddingBottom} " +
            "requiredPx=${safe.width()}x${safe.height()}")
        putBoolean("viewport_diag_focused", activity.hasWindowFocus())
        putBoolean("viewport_diag_width_matches", viewport.width == safe.width())
        putBoolean("viewport_diag_height_matches", viewport.height == safe.height())
        putBoolean("viewport_diag_safe_contains", safe.contains(viewport.physicalBounds()))
        putBoolean("viewport_diag_whole_within", viewport.physicalWholeWithin(frame))
        val insets = ViewCompat.getRootWindowInsets(frame)
        putString("viewport_diag_insets", if (insets == null) "unavailable" else listOf(
            "status" to WindowInsetsCompat.Type.statusBars(), "navigation" to WindowInsetsCompat.Type.navigationBars(),
            "caption" to WindowInsetsCompat.Type.captionBar(), "cutout" to WindowInsetsCompat.Type.displayCutout(),
            "ime" to WindowInsetsCompat.Type.ime(),
        ).joinToString("; ") { (name, type) -> "$name=${insets.getInsets(type)} visible=${insets.isVisible(type)}" })
    }

    @Suppress("DEPRECATION")
    private fun checkPhysicalSharedBrowse(activity: PhysicalLayoutActivity, report: Bundle): Boolean {
        check(activity.application.javaClass == Application::class.java)
        physicalMain {
            report.putFloat("viewport_width_dp", activity.viewport.width / activity.resources.displayMetrics.density)
            report.putFloat("viewport_height_dp", activity.viewport.height / activity.resources.displayMetrics.density)
        }
        val automation = checkNotNull(getUiAutomation(UiAutomation.FLAG_DONT_SUPPRESS_ACCESSIBILITY_SERVICES))
        val previousFlags = automation.serviceInfo.flags
        val accessibility = checkNotNull(activity.getSystemService(AccessibilityManager::class.java))
        var previousExploration: Boolean? = null
        fun unmet(reason: String): Boolean {
            report.putString("qualification", "unmet-prerequisite")
            report.putString("prerequisite", reason)
            physicalMain {
                report.putBoolean("accessibility_enabled", accessibility.isEnabled)
                report.putBoolean("touch_exploration_enabled", accessibility.isTouchExplorationEnabled)
            }
            return false
        }
        report.putInt("accessibility_service_flags_before", previousFlags)
        try {
            if (runCatching {
                    waitForPhysicalLayout("UiAutomation accessibility connection enabled") { accessibility.isEnabled }
                }.isFailure) return unmet("AccessibilityManager did not report accessibility enabled")
            previousExploration = physicalMain { accessibility.isTouchExplorationEnabled }
            report.putBoolean("touch_exploration_before", checkNotNull(previousExploration))
            if (previousExploration == false) {
                val info = automation.serviceInfo
                if (info.capabilities and AccessibilityServiceInfo.CAPABILITY_CAN_REQUEST_TOUCH_EXPLORATION == 0) {
                    return unmet("UiAutomation cannot request touch exploration")
                }
                // UiAutomation's framework service supports this scoped, dynamically configurable flag.
                info.flags = info.flags or AccessibilityServiceInfo.FLAG_REQUEST_TOUCH_EXPLORATION_MODE
                automation.serviceInfo = info
            }
            if (runCatching {
                    waitForPhysicalLayout("real accessibility and touch exploration enabled") {
                        accessibility.isEnabled && accessibility.isTouchExplorationEnabled
                    }
                }.isFailure) return unmet("Touch exploration was not established by the scoped service request")
            report.putBoolean("accessibility_enabled", true)
            report.putBoolean("touch_exploration_enabled", true)
            val input = PhysicalFixtureInputGate(this, activity, options)
            check(input.automation === automation)
            report.putString("input_case", input.inputCase)
            val workspace = physicalMain { checkNotNull(activity.sharedBrowse) }
            val folder = physicalMain { workspace.physicalViews().single { it.tag == "shared:item:folder-1" } }
            val file = physicalMain { workspace.physicalViews().single { it.tag == "shared:item:file-1" } }
            val body = physicalMain { workspace.physicalViews().filterIsInstance<CenteralNativeScroll>().single().viewport }
            val revealActions = physicalMain {
                !listOf(folder, file).all { it.physicalWholeWithin(activity.viewport, touchTarget = true) }
            }
            val settledScrollY = physicalMain {
                if (revealActions) {
                    // ScrollView accessibility paging advances one padded viewport, clamped to its measured range.
                    val pageHeight = body.height - body.paddingTop - body.paddingBottom
                    val range = (body.getChildAt(0).height - pageHeight).coerceAtLeast(0)
                    minOf(body.scrollY + pageHeight, range).also { check(it > body.scrollY) }
                } else body.scrollY
            }
            if (revealActions) {
                chooserAction(input, body, AccessibilityNodeInfo.ACTION_SCROLL_FORWARD, "shared-browse-reveal-actions")
            }
            report.putInt("reveal_scroll_actions", if (revealActions) 1 else 0)
            waitForPhysicalLayout("two unclipped Browse controls in their original visual order") {
                body.scrollY == settledScrollY && !body.isLayoutRequested &&
                    listOf(folder, file).all { it.physicalWholeWithin(activity.viewport, touchTarget = true) } &&
                    folder.physicalBounds().bottom <= file.physicalBounds().top
            }
            physicalMain {
                check(folder.contentDescription.toString() == "Open folder Design notes; item folder-1")
                check(file.contentDescription.toString() == "Save copy of Project notes.txt; item file-1")
                report.putString("browse_order_before", "folder-1,file-1")
            }
            chooserAction(input, folder, AccessibilityNodeInfo.ACTION_FOCUS, "shared-browse-folder-keyboard-focus")
            waitForPhysicalLayout("keyboard focus on the folder independently of the file") { folder.hasFocus() && !file.hasFocus() }
            physicalMain { check(!file.isAccessibilityFocused) }
            chooserAction(input, file, AccessibilityNodeInfo.ACTION_ACCESSIBILITY_FOCUS, "shared-browse-file-accessibility-focus")
            report.putBoolean("accessibility_focus_action_accepted", true)
            waitForPhysicalLayout("actual accessibility focus on the file, keyboard focus on the folder") {
                file.isAccessibilityFocused && !file.hasFocus() && folder.hasFocus()
            }
            val target = physicalMain { file.createAccessibilityNodeInfo() }
            fun assertFocusedTarget() {
                input.checkWindow(target.windowId)
                val root = checkNotNull(automation.rootInActiveWindow)
                try {
                    val focused = checkNotNull(root.findFocus(AccessibilityNodeInfo.FOCUS_ACCESSIBILITY))
                    try {
                        check(focused.refresh() && focused == target && focused.isAccessibilityFocused &&
                            focused.isVisibleToUser && !focused.isFocused)
                        check(Rect().also(focused::getBoundsInScreen) == physicalMain { file.physicalBounds() })
                    } finally { focused.recycle() }
                } finally { root.recycle() }
                physicalMain {
                    check(accessibility.isEnabled && accessibility.isTouchExplorationEnabled)
                    check(file.isAccessibilityFocused && !file.hasFocus() && folder.hasFocus())
                    val current = file.createAccessibilityNodeInfo()
                    try { check(current == target && current.isAccessibilityFocused && !current.isFocused) }
                    finally { current.recycle() }
                    check(activity.guard.prohibitedWork.get() == 0)
                }
            }
            var rebound = false
            var layouts = 0
            var draws = 0
            var detachments = 0
            val attach = object : View.OnAttachStateChangeListener {
                override fun onViewAttachedToWindow(view: View) = Unit
                override fun onViewDetachedFromWindow(view: View) { detachments++ }
            }
            val layout = ViewTreeObserver.OnGlobalLayoutListener { if (rebound) layouts++ }
            val draw = ViewTreeObserver.OnDrawListener { if (rebound && layouts > 0) draws++ }
            val observer = physicalMain { workspace.viewTreeObserver }
            try {
                assertFocusedTarget()
                physicalMain {
                    listOf(folder, file).forEach { it.addOnAttachStateChangeListener(attach) }
                    observer.addOnGlobalLayoutListener(layout)
                    observer.addOnDrawListener(draw)
                    activity.reorderSharedBrowse()
                    rebound = true
                    check(file.isAccessibilityFocused && !file.hasFocus() && folder.hasFocus())
                    check(detachments == 0)
                }
                waitForPhysicalLayout("real post-bind Browse layout and draw") {
                    layouts > 0 && draws > 0 && !workspace.isLayoutRequested &&
                        listOf(folder, file).all { !it.isLayoutRequested }
                }
                physicalMain {
                    check(workspace.physicalViews().single { it.tag == "shared:item:file-1" } === file)
                    check(workspace.physicalViews().single { it.tag == "shared:item:folder-1" } === folder)
                    check(listOf(folder, file).all { it.physicalWholeWithin(activity.viewport, touchTarget = true) })
                    check(file.physicalBounds().bottom <= folder.physicalBounds().top)
                    check(detachments == 0) { "Retained Browse controls detached during reorder" }
                    report.putString("browse_order_after", "file-1,folder-1")
                    report.putInt("retained_control_detachments", detachments)
                    report.putBoolean("post_bind_layout_and_draw", layouts > 0 && draws > 0)
                }
                assertFocusedTarget()
                report.putBoolean("same_accessibility_target_retained", true)
                report.putBoolean("independent_keyboard_focus_retained", true)
            } finally {
                physicalMain {
                    listOf(folder, file).forEach { it.removeOnAttachStateChangeListener(attach) }
                    if (observer.isAlive) {
                        observer.removeOnGlobalLayoutListener(layout)
                        observer.removeOnDrawListener(draw)
                    }
                }
                target.recycle()
            }
        } finally {
            automation.serviceInfo = automation.serviceInfo.apply { flags = previousFlags }
            check(automation.serviceInfo.flags == previousFlags) { "UiAutomation flags were not restored exactly" }
            previousExploration?.let { previous ->
                waitForPhysicalLayout("prior touch-exploration state restored") {
                    accessibility.isEnabled && accessibility.isTouchExplorationEnabled == previous
                }
            }
            report.putBoolean("accessibility_service_flags_restored", true)
            report.putInt("accessibility_service_flags_after", automation.serviceInfo.flags)
        }
        report.putString("qualification", "qualified")
        return true
    }

    private fun currentChooserActivity() = checkNotNull(activities.lastOrNull())

    // The physical chooser case uses public process-window inspection (the qualification phone is API 36).
    @RequiresApi(29)
    private fun chooserDialog(activity: PhysicalLayoutActivity): NativeActionSheet? =
        WindowInspector.getGlobalWindowViews().mapNotNull { decor ->
            val sheet = decor.findViewTreeLifecycleOwner() as? NativeActionSheet ?: return@mapNotNull null
            val owned = generateSequence<Context>(sheet.context) { (it as? ContextWrapper)?.baseContext }
                .any { it === activity }
            if (owned && sheet.isShowing && decor.isAttachedToWindow && sheet.window?.decorView === decor) {
                chooserDialogs.add(sheet)
                sheet
            } else null
        }.singleOrNull()

    private fun chooserButton(root: View, label: String) = root.physicalViews()
        .filterIsInstance<NativeMaterialButtonView>().single { it.label.getText() == label }

    private fun chooserBody(sheet: NativeActionSheet) = checkNotNull(sheet.window).decorView
        .physicalViews().filterIsInstance<NativeVerticalViewport>().single()

    private fun chooserGeometry(activity: PhysicalLayoutActivity): Boolean {
        val frame = activity.frame
        val viewport = activity.viewport
        val safe = frame.physicalVisibleBounds().apply {
            left += frame.paddingLeft
            top += frame.paddingTop
            right -= frame.paddingRight
            bottom -= frame.paddingBottom
        }
        return activity.resources.configuration.orientation == Configuration.ORIENTATION_LANDSCAPE &&
            activity.resources.configuration.fontScale == 2f && viewport.width == activity.physicalDp(360) &&
            viewport.height == frame.height - frame.paddingTop - frame.paddingBottom && viewport.height > 0 &&
            safe.contains(viewport.physicalBounds()) && viewport.physicalWholeWithin(frame)
    }

    @RequiresApi(29)
    private fun awaitChooser(activity: PhysicalLayoutActivity): NativeActionSheet {
        var previous: List<Rect>? = null
        var stable = 0
        var found: NativeActionSheet? = null
        waitForPhysicalLayout("focused chooser with settled body and unclipped Cancel") {
            val sheet = chooserDialog(activity) ?: return@waitForPhysicalLayout false
            val decor = checkNotNull(sheet.window).decorView
            check(decor.physicalViews().any { it.physicalText() == "Choose section" })
            val body = chooserBody(sheet)
            val cancel = chooserButton(decor, "Cancel")
            val bounds = listOf(body.physicalBounds(), cancel.physicalBounds())
            val ready = chooserGeometry(activity) && decor.hasWindowFocus() && sheet.acceptsContentActions &&
                !body.isLayoutRequested && !body.state.isScrollInProgress &&
                body.physicalWholeWithin(decor) && cancel.physicalWholeWithin(decor, touchTarget = true) &&
                cancel.label.physicalTextFits("Cancel")
            stable = if (ready && bounds == previous) stable + 1 else 0
            previous = bounds
            found = sheet
            stable >= 3
        }
        return checkNotNull(found)
    }

    @RequiresApi(29)
    private fun checkChooserState(activity: PhysicalLayoutActivity, sheet: NativeActionSheet, offset: Int) {
        physicalMain {
            check(chooserDialog(activity) === sheet && chooserGeometry(activity))
            val decor = checkNotNull(sheet.window).decorView
            val apps = chooserButton(decor, "Apps")
            val cancel = chooserButton(decor, "Cancel")
            check(decor.findFocus() === apps && !apps.isInTouchMode && !apps.isSelected)
            check(chooserBody(sheet).saveScrollPosition() == offset && offset > 0)
            for (button in listOf(apps, cancel)) {
                check(button.physicalWholeWithin(decor, touchTarget = true))
                check(button.label.physicalTextFits(button.label.getText()))
            }
            check(mobileDestinations.filter { it.primary && chooserButton(decor, it.label).isSelected } ==
                listOf(MobileTab.People))
            check(activity.chooserContent?.physicalText() == "Chosen: People" && activity.chooserSelections.isEmpty())
            check(WindowCompat.getInsetsController(checkNotNull(sheet.window), decor).isAppearanceLightNavigationBars ==
                !activity.chooserDark)
            check(activity.guard.prohibitedWork.get() == 0)
        }
    }

    @Suppress("DEPRECATION")
    private fun chooserAction(input: PhysicalFixtureInputGate, target: View, action: Int, label: String) {
        val expected = physicalMain {
            check(target.hasWindowFocus() && target.physicalWholeWithin(target.rootView, touchTarget = true))
            checkNotNull(target.createAccessibilityNodeInfo())
        }
        val bounds = Rect().also(expected::getBoundsInScreen)
        fun matches(node: AccessibilityNodeInfo): Boolean =
            node.packageName?.toString() == targetContext.packageName && node.windowId == expected.windowId &&
                node.className?.toString() == expected.className?.toString() && node.text?.toString() == expected.text?.toString() &&
                node.contentDescription?.toString() == expected.contentDescription?.toString() && node.isVisibleToUser && node.isEnabled &&
                Rect().also(node::getBoundsInScreen) == bounds && node.actionList.any { it.id == action }
        fun find(node: AccessibilityNodeInfo): AccessibilityNodeInfo? {
            if (matches(node)) return AccessibilityNodeInfo.obtain(node)
            for (index in 0 until node.childCount) {
                val child = node.getChild(index) ?: continue
                try { find(child)?.let { return it } } finally { child.recycle() }
            }
            return null
        }
        try {
            val root = checkNotNull(input.automation.rootInActiveWindow)
            val node = try { checkNotNull(find(root)) { "Accessible target missing for $label" } }
                finally { root.recycle() }
            try {
                val expiry = input.grant(label)
                check(node.refresh() && matches(node))
                input.checkWindow(node.windowId)
                check(SystemClock.elapsedRealtime() < expiry)
                check(node.performAction(action)) { "Chooser declined $label" }
            } finally { node.recycle() }
        } finally { expected.recycle() }
    }

    private fun chooserKey(input: PhysicalFixtureInputGate, code: Int, label: String) {
        val expiry = input.grant(label)
        for (action in listOf(KeyEvent.ACTION_DOWN, KeyEvent.ACTION_UP)) {
            input.checkWindow()
            check(SystemClock.elapsedRealtime() < expiry)
            sendKeySync(KeyEvent(action, code))
        }
    }

    @RequiresApi(29)
    private fun checkPhysicalChooser(): Bundle {
        waitForPhysicalLayout("landscape fixture with a safe 360 dp workspace") {
            val activity = currentChooserActivity()
            activity.hasWindowFocus() && chooserGeometry(activity)
        }
        val original = physicalMain { currentChooserActivity() }
        val viewportSize = physicalMain { original.viewport.width to original.viewport.height }
        check(original.application.javaClass == Application::class.java)
        val input = PhysicalFixtureInputGate(this, original, options,
            currentActivity = ::currentChooserActivity,
            ownedWindow = {
                val activity = currentChooserActivity()
                chooserDialog(activity)?.window ?: activity.window
            })
        val opener = physicalMain { chooserButton(original.viewport, "People · Choose section") }
        chooserAction(input, opener, AccessibilityNodeInfo.ACTION_FOCUS, "chooser-opener-focus")
        chooserKey(input, KeyEvent.KEYCODE_ENTER, "chooser-open-enter")
        val sheet = awaitChooser(original)
        val body = physicalMain { chooserBody(sheet) }
        val apps = physicalMain { chooserButton(checkNotNull(sheet.window).decorView, "Apps") }
        physicalMain {
            check(body.saveScrollPosition() == 0 && body.canScrollVertically(1)) { "Chooser must have real positive overflow" }
        }
        var pages = 0
        do {
            check(++pages <= 5) { "Apps remained clipped after five accepted pages" }
            val before = physicalMain { body.saveScrollPosition() }
            chooserAction(input, body, AccessibilityNodeInfo.ACTION_SCROLL_FORWARD, "chooser-page-forward")
            waitForPhysicalLayout("accepted paging visibly advances the body") { body.saveScrollPosition() > before }
            awaitChooser(original)
        } while (!physicalMain { apps.physicalWholeWithin(body, touchTarget = true) })
        chooserAction(input, apps, AccessibilityNodeInfo.ACTION_FOCUS, "chooser-apps-focus")
        chooserKey(input, KeyEvent.KEYCODE_DPAD_UP, "chooser-previous-choice")
        waitForPhysicalLayout("DPAD moves from Apps to People") {
            checkNotNull(sheet.window).decorView.findFocus() === chooserButton(checkNotNull(sheet.window).decorView, "People")
        }
        chooserKey(input, KeyEvent.KEYCODE_DPAD_DOWN, "chooser-apps-key")
        waitForPhysicalLayout("DPAD returns keyboard focus to Apps") { apps.isFocused && !apps.isInTouchMode }
        awaitChooser(original)
        val offset = physicalMain { body.saveScrollPosition() }
        val initialDark = physicalMain { original.chooserDark }
        checkChooserState(original, sheet, offset)
        physicalMain { original.setChooserDark(!initialDark) }
        awaitChooser(original)
        checkChooserState(original, sheet, offset)

        physicalMain { original.recreate() }
        waitForPhysicalLayout("original Activity and dialog detach during real recreation") {
            original.isDestroyed && !sheet.isShowing && sheet.window?.decorView?.isAttachedToWindow == false &&
                currentChooserActivity() !== original && chooserGeometry(currentChooserActivity())
        }
        val replacement = physicalMain { currentChooserActivity() }
        val restored = awaitChooser(replacement)
        check(restored !== sheet)
        physicalMain {
            check(replacement.chooserDark == !initialDark)
            check((replacement.viewport.width to replacement.viewport.height) == viewportSize)
            check(chooserButton(checkNotNull(restored.window).decorView, "Apps") !== apps)
        }
        checkChooserState(replacement, restored, offset)
        physicalMain { replacement.setChooserDark(initialDark) }
        awaitChooser(replacement)
        checkChooserState(replacement, restored, offset)
        val cancel = physicalMain { chooserButton(checkNotNull(restored.window).decorView, "Cancel") }
        chooserAction(input, cancel, AccessibilityNodeInfo.ACTION_CLICK, "chooser-cancel-click")
        waitForPhysicalLayout("Cancel detaches the dialog and returns focus to the People opener") {
            !restored.isShowing && restored.window?.decorView?.isAttachedToWindow == false && replacement.hasWindowFocus() &&
                chooserButton(replacement.viewport, "People · Choose section").isFocused &&
                replacement.chooserSelections.isEmpty()
        }
        physicalMain { replacement.recreate() }
        var settled = 0
        waitForPhysicalLayout("Cancel stays dismissed after a second Activity recreation") {
            val latest = currentChooserActivity()
            val ready = replacement.isDestroyed && latest !== replacement && latest.hasWindowFocus() &&
                chooserGeometry(latest) && chooserDialog(latest) == null
            settled = if (ready) settled + 1 else 0
            settled >= 3
        }
        return physicalMain {
            val latest = currentChooserActivity()
            check(latest.chooserContent?.physicalText() == "Chosen: People" && latest.chooserDark == initialDark)
            check(chooserButton(latest.viewport, "People · Choose section").physicalWholeWithin(latest.viewport, touchTarget = true))
            check(activities.all { it.guard.prohibitedWork.get() == 0 && it.chooserSelections.isEmpty() })
            check(original.chooserClosed && replacement.chooserClosed)
            Bundle().apply {
                putString("input_case", input.inputCase)
                putString("selected_page", "People")
                putString("pending_keyboard_choice", "Apps")
                putString("scope", "Ordinary keyboard, paging, palette, recreation and Cancel flow")
                putInt("accepted_pages", pages)
                putInt("restored_scroll_px", offset)
                putFloat("viewport_width_dp", latest.viewport.width / latest.resources.displayMetrics.density)
                putFloat("viewport_height_dp", latest.viewport.height / latest.resources.displayMetrics.density)
                putFloat("font_scale", latest.resources.configuration.fontScale)
                putBoolean("light_dark_retained", true)
                putBoolean("cancel_returned_to_opener", true)
                putBoolean("cancel_survived_recreation", true)
                putInt("navigation_callbacks", 0)
            }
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
