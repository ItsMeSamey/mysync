package com.smallthingz.centeral

import android.app.Activity
import android.app.Application
import android.app.Instrumentation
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
import android.view.accessibility.AccessibilityNodeInfo
import android.view.inspector.WindowInspector
import androidx.annotation.RequiresApi
import androidx.core.view.WindowCompat
import androidx.lifecycle.findViewTreeLifecycleOwner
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
        try {
            check(targetContext.packageName == "com.smallthingz.centeral.layoutfixture")
            val arm = requireNotNull(options.getString("arm")).also { require(it == "baseline" || it == "candidate") }
            val page = requireNotNull(options.getString("page")).also {
                require(it in setOf("devices", "apps", "chooser"))
            }
            val scale = requireNotNull(options.getString("scale")).toInt().also { require(it in 1..2) }
            val theme = requireNotNull(options.getString("theme")).also { require(it in setOf("light", "dark")) }
            require(page != "chooser" || (arm == "candidate" && scale == 2 && Build.VERSION.SDK_INT >= 29))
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
                waitForPhysicalLayout("dashboard in safe viewport") {
                        val frame = owned.frame
                        val viewport = owned.viewport
                        val safeWindow = frame.physicalVisibleBounds().apply {
                            left += frame.paddingLeft
                            top += frame.paddingTop
                            right -= frame.paddingRight
                            bottom -= frame.paddingBottom
                        }
                        val expectedWidth = owned.physicalDp(360)
                        val expectedHeight = owned.physicalDp(640)
                        owned.hasWindowFocus() && viewport.width == expectedWidth &&
                            viewport.height == expectedHeight && safeWindow.contains(viewport.physicalBounds()) &&
                            viewport.physicalWholeWithin(frame)
                    }
                physicalMain {
                    val nodes = owned.viewport.physicalViews().toList()
                    val labels = if (page == "devices") listOf("Phone", "Desktop", "Invite device") else listOf("Keyboard", "example.keyboard")
                    for (label in labels + "Remove") check(nodes.single { it.physicalText() == label }.physicalTextFits(label))
                    check(nodes.count { it is NativeMaterialButtonView && it.label.getText() == "Remove" } == 1)
                }
                capture(owned, "$prefix.png")
            }
            check(owned.guard.prohibitedWork.get() == 0) { "Synthetic fixture attempted backend work" }
            code = Activity.RESULT_OK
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
            check(chooserBody(sheet).saveScrollPosition() == offset)
            for (button in listOf(apps, cancel)) {
                check(button.physicalWholeWithin(decor, touchTarget = true))
                check(button.label.physicalTextFits(button.label.getText()))
            }
            check(mobileDestinations.filter { it.primary && chooserButton(decor, it.label).isSelected } ==
                listOf(MobileTab.Overview))
            check(activity.chooserContent?.physicalText() == "Chosen: Devices" && activity.chooserSelections.isEmpty())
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
        val opener = physicalMain { chooserButton(original.viewport, "Devices · Choose section") }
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
        waitForPhysicalLayout("DPAD moves from Apps to Devices") {
            checkNotNull(sheet.window).decorView.findFocus() === chooserButton(checkNotNull(sheet.window).decorView, "Devices")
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
        waitForPhysicalLayout("Cancel detaches the dialog and returns focus to the Devices opener") {
            !restored.isShowing && restored.window?.decorView?.isAttachedToWindow == false && replacement.hasWindowFocus() &&
                chooserButton(replacement.viewport, "Devices · Choose section").isFocused &&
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
            check(latest.chooserContent?.physicalText() == "Chosen: Devices" && latest.chooserDark == initialDark)
            check(chooserButton(latest.viewport, "Devices · Choose section").physicalWholeWithin(latest.viewport, touchTarget = true))
            check(activities.all { it.guard.prohibitedWork.get() == 0 && it.chooserSelections.isEmpty() })
            check(original.chooserClosed && replacement.chooserClosed)
            Bundle().apply {
                putString("input_case", input.inputCase)
                putString("selected_page", "Devices")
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
