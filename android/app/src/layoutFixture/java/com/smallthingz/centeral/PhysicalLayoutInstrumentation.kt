package com.smallthingz.centeral

import android.app.Activity
import android.app.Instrumentation
import android.content.Intent
import android.graphics.Bitmap
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.view.PixelCopy
import java.io.File
import java.util.concurrent.CompletableFuture
import java.util.concurrent.TimeUnit
import smallthingz.ui.components.NativeMaterialButtonView

class PhysicalLayoutInstrumentation : Instrumentation() {
    private lateinit var options: Bundle
    private val activities = mutableListOf<PhysicalLayoutActivity>()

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
                require(it in setOf("devices", "apps", "dashboard"))
            }
            val scale = requireNotNull(options.getString("scale")).toInt().also { require(it in 1..2) }
            val theme = requireNotNull(options.getString("theme")).also { require(it in setOf("light", "dark")) }
            val prefix = "$arm-$page-$scale-$theme"
            report.putString("case", prefix)
            report.putString("theme", theme)
            PhysicalLayoutActivity.fixtureScale = scale
            val owned = startActivitySync(Intent(targetContext, PhysicalLayoutActivity::class.java)
                .putExtra("page", page)
                .putExtra("theme", theme)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)) as PhysicalLayoutActivity
            run {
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
                    val labels = when (page) {
                        "devices" -> listOf("Phone", "Desktop", "Invite device")
                        "apps" -> listOf("Keyboard", "1 item")
                        else -> listOf("MySync", "Devices", "Apps", "Phone", "Desktop", "Invite device", "Keyboard", "1 item")
                    }
                    for (label in labels) check(nodes.single { it.physicalText() == label }.physicalTextFits(label))
                    val destructive = nodes.filterIsInstance<NativeMaterialButtonView>()
                        .filter { it.label.getText() in listOf("Remove", "Delete data") }
                    check(destructive.size == if (page == "dashboard") 2 else 1)
                    check(destructive.all { it.label.physicalTextFits(it.label.getText()) })
                    if (page == "dashboard") {
                        check(nodes.none { it.physicalText()?.contains("Choose section") == true })
                        check(nodes.count { it is smallthingz.ui.reverb.ReverbTitledTopBarLayout && it.isShown } == 1)
                    }
                }
                capture(owned, "$prefix.png")
                if (page == "dashboard") {
                    val scroll = physicalMain {
                        owned.viewport.physicalViews()
                            .filterIsInstance<android.widget.ScrollView>()
                            .single { it.isShown }
                    }
                    physicalMain { scroll.scrollTo(0, scroll.getChildAt(0).height) }
                    waitForPhysicalLayout("registered app visible after scrolling shared dashboard") {
                        owned.viewport.physicalViews().single { it.physicalText() == "Keyboard" }
                            .physicalWholeWithin(owned.viewport)
                    }
                    capture(owned, "$prefix-apps.png")
                }
            }
            check(owned.guard.prohibitedWork.get() == 0) { "Synthetic fixture attempted backend work" }
            code = Activity.RESULT_OK
        } catch (failure: Throwable) {
            report.putString("failure", failure.stackTraceToString())
        } finally {
            try {
                waitForPhysicalLayout("all fixture Activities destroyed", timeoutMillis = 5_000) {
                    activities.filterNot { it.isDestroyed || it.isFinishing }.forEach { it.finish() }
                    activities.all { it.isDestroyed }
                }
                report.putBoolean("activity_destroyed", true)
                for (owned in physicalMain { activities.toList() }) {
                    check(owned.guard.prohibitedWork.get() == 0) { "Synthetic fixture attempted backend work" }
                }
                report.putInt("activities_destroyed", physicalMain { activities.size })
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
