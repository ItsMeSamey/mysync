package com.smallthingz.centeral.nativeui

import android.app.Application
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Rect
import android.graphics.drawable.ColorDrawable
import android.graphics.drawable.Drawable
import android.graphics.drawable.GradientDrawable
import android.graphics.drawable.InsetDrawable
import android.os.Looper
import android.os.SystemClock
import android.text.Editable
import android.text.SpannableStringBuilder
import android.view.InputDevice
import android.view.MotionEvent
import android.view.View
import android.view.ViewGroup
import android.widget.FrameLayout
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import androidx.activity.ComponentActivity
import androidx.core.graphics.ColorUtils
import androidx.core.view.WindowCompat
import androidx.core.view.descendants
import com.smallthingz.centeral.MainPageRows
import com.smallthingz.centeral.MainRootPeople
import java.time.Duration
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.Job
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNotSame
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.android.controller.ActivityController
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import org.robolectric.annotation.Implementation
import org.robolectric.annotation.Implements
import org.robolectric.annotation.LooperMode
import org.robolectric.shadow.api.Shadow
import org.robolectric.shadows.ShadowChoreographer
import org.robolectric.shadows.ShadowViewGroup
import org.robolectric.util.ReflectionHelpers
import org.robolectric.util.ReflectionHelpers.ClassParameter
import smallthingz.ui.components.NativeStatusBarProtection
import smallthingz.ui.components.NativeBoundedDialogContentLayout
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.controls.textSurfaceForeground
import smallthingz.ui.controls.textSurfaceRange
import smallthingz.ui.text.view.ParagraphView

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], manifest = Config.NONE, application = Application::class)
class CenteralNativeUiTest {
    // Count calls on the selected column while keeping Android's actual child movement.
    @Implements(ViewGroup::class)
    open class PageRowMoveShadow : ShadowViewGroup() {
        var observing = false
        val movedChildren = mutableListOf<View>()

        @Implementation
        protected fun bringChildToFront(child: View) {
            if (observing) movedChildren.add(child)
            Shadow.directlyOn<Unit, ViewGroup>(realViewGroup, ViewGroup::class.java, "bringChildToFront",
                ClassParameter.from(View::class.java, child))
        }
    }

    @Implements(LinearLayout::class)
    class PageRowLayoutShadow : PageRowMoveShadow() {
        @Implementation
        protected fun getGravity(): Int = ReflectionHelpers.getField(realViewGroup, "mGravity")
    }

    private inner class PageRowsFixture(
        val controller: ActivityController<ComponentActivity>, val ui: CenteralNativeUi,
        val grouped: Boolean, foreignChild: Boolean,
    ) {
        val foreign = TextView(ui.context).apply { text = "Caller-owned row" }
        private val outer = MainPageRows(ui, ui.column().apply {
            if (foreignChild) addView(foreign, LinearLayout.LayoutParams(-1, -2).apply { topMargin = 13 })
        })
        val root get() = outer.column
        lateinit var column: LinearLayout
        lateinit var editor: EditText
        lateinit var moves: PageRowMoveShadow
        val hierarchyChanges = mutableListOf<View>()
        private lateinit var editable: android.text.Editable

        fun render(keys: List<String>) {
            val content: MainPageRows.() -> Unit = {
                this@PageRowsFixture.column = column
                keys.forEach { key ->
                    widget(key) {
                        if (key == "editor") EditText(ui.context).apply {
                            setSingleLine()
                            setText("Family notes")
                        } else TextView(ui.context).apply { text = key }
                    }
                }
            }
            if (grouped) outer.render { group("group", content) } else outer.render(content)
        }

        fun children() = (0 until column.childCount).map(column::getChildAt)

        fun layout() {
            shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
            val decor = controller.get().window.decorView
            decor.measure(View.MeasureSpec.makeMeasureSpec(360, View.MeasureSpec.EXACTLY),
                View.MeasureSpec.makeMeasureSpec(640, View.MeasureSpec.EXACTLY))
            decor.layout(0, 0, 360, 640)
            decor.viewTreeObserver.dispatchOnPreDraw()
            assertTrue(column.isAttachedToWindow && column.width > 0 && column.height > 0)
        }

        fun attach() {
            render(listOf("first", "editor", "last"))
            controller.get().setContentView(root)
            val previous = System.setProperty("robolectric.areWindowsMarkedVisible", "true")
            try { controller.start().postCreate(null).resume().visible() } finally {
                if (previous == null) System.clearProperty("robolectric.areWindowsMarkedVisible")
                else System.setProperty("robolectric.areWindowsMarkedVisible", previous)
            }
            awaitAttachment(root, attached = true)
            controller.windowFocusChanged(true)
            layout()
            editor = children().filterIsInstance<EditText>().single()
            assertTrue(editor.requestFocusFromTouch())
            editor.setSelection(3, 9)
            editable = editor.text
            layout()
            assertEditor()
            moves = Shadow.extract<PageRowMoveShadow>(column).apply { observing = true }
            val last = children().last()
            column.bringChildToFront(last)
            assertEquals(listOf(last), moves.movedChildren)
            moves.movedChildren.clear()
            column.setOnHierarchyChangeListener(object : ViewGroup.OnHierarchyChangeListener {
                override fun onChildViewAdded(parent: View, child: View) { hierarchyChanges.add(child) }
                override fun onChildViewRemoved(parent: View, child: View) { hierarchyChanges.add(child) }
            })
        }

        fun assertEditor() {
            assertTrue(editor.isAttachedToWindow && editor.hasWindowFocus())
            assertSame(editor, root.findFocus())
            assertSame(editable, editor.text)
            assertEquals("Family notes", editor.text.toString())
            assertEquals(3, editor.selectionStart)
            assertEquals(9, editor.selectionEnd)
        }

        fun assertOrder(expected: List<View>, tracked: List<View> = expected) {
            assertEquals(expected, children())
            val gap = if (grouped) 4 else 8 // These fixtures use mdpi.
            tracked.forEachIndexed { index, view ->
                assertEquals(if (index == 0) 0 else gap, (view.layoutParams as LinearLayout.LayoutParams).topMargin)
            }
            layout()
            assertEditor()
        }

        fun assertUnchanged(keys: List<String>, expected: List<View>) {
            moves.movedChildren.clear()
            hierarchyChanges.clear()
            layout()
            render(keys)
            assertTrue(moves.movedChildren.isEmpty())
            assertTrue(hierarchyChanges.isEmpty())
            assertFalse("Equal rows and margins must not request layout", column.isLayoutRequested)
            assertOrder(expected)
        }
    }

    private fun withPageRows(grouped: Boolean = false, foreignChild: Boolean = false, run: PageRowsFixture.() -> Unit) {
        val previousPause = ShadowChoreographer.isPaused()
        val previousDelay = ShadowChoreographer.getFrameDelay()
        try {
            ShadowChoreographer.setPaused(true)
            ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
            Robolectric.buildActivity(ComponentActivity::class.java).use { controller ->
                controller.create()
                CenteralNativeUi(controller.get(), false).use { ui ->
                    PageRowsFixture(controller, ui, grouped, foreignChild).apply { attach(); run() }
                }
            }
        } finally {
            ShadowChoreographer.setFrameDelay(previousDelay)
            ShadowChoreographer.setPaused(previousPause)
        }
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w360dp-h640dp-mdpi", shadows = [PageRowMoveShadow::class, PageRowLayoutShadow::class])
    @LooperMode(LooperMode.Mode.PAUSED)
    @GraphicsMode(GraphicsMode.Mode.NATIVE)
    fun pageRowsRotationMovesOnlyTheDisplacedRow() = withPageRows {
        val first = children().first()
        val last = children().last()
        render(listOf("editor", "last", "first"))
        val expected = listOf(editor, last, first)
        assertOrder(expected)
        assertTrue(hierarchyChanges.isEmpty())
        assertEquals("Only the displaced first row needs to move", listOf(first), moves.movedChildren)
        assertUnchanged(listOf("editor", "last", "first"), expected)
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w360dp-h640dp-mdpi", shadows = [PageRowMoveShadow::class, PageRowLayoutShadow::class])
    @LooperMode(LooperMode.Mode.PAUSED)
    @GraphicsMode(GraphicsMode.Mode.NATIVE)
    fun pageRowsInsertionAndRemovalKeepSurvivorsAndMargins() = withPageRows {
        val survivors = children()
        render(listOf("early", "first", "middle", "editor", "last"))
        val expanded = children()
        assertEquals("early", (expanded[0] as TextView).text.toString())
        assertEquals("middle", (expanded[2] as TextView).text.toString())
        assertEquals(survivors, expanded.filter { it in survivors })
        assertOrder(listOf(expanded[0], survivors[0], expanded[2], editor, survivors[2]))
        assertTrue(hierarchyChanges.none { it in survivors })
        assertTrue(moves.movedChildren.isEmpty())
        render(listOf("first", "editor", "last"))
        assertOrder(survivors)
        assertTrue(hierarchyChanges.none { it in survivors })
        assertTrue(moves.movedChildren.isEmpty())
        assertUnchanged(listOf("first", "editor", "last"), survivors)
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w360dp-h640dp-mdpi", shadows = [PageRowMoveShadow::class, PageRowLayoutShadow::class])
    @LooperMode(LooperMode.Mode.PAUSED)
    @GraphicsMode(GraphicsMode.Mode.NATIVE)
    fun pageRowsMixedChangesKeepTheEditorAndRequestedOrder() = withPageRows {
        val first = children().first()
        val last = children().last()
        render(listOf("last", "new", "editor"))
        assertEquals("new", (children()[1] as TextView).text.toString())
        val expected = listOf(last, children()[1], editor)
        assertOrder(expected)
        assertNull(first.parent)
        assertTrue(hierarchyChanges.none { it === editor || it === last })
        assertTrue(moves.movedChildren.isNotEmpty())
        assertUnchanged(listOf("last", "new", "editor"), expected)
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w360dp-h640dp-mdpi", shadows = [PageRowMoveShadow::class, PageRowLayoutShadow::class])
    @LooperMode(LooperMode.Mode.PAUSED)
    @GraphicsMode(GraphicsMode.Mode.NATIVE)
    fun pageRowsDuplicateKeysKeepDistinctOccurrencesInsideGroup() = withPageRows(grouped = true) {
        val group = root.getChildAt(0)
        render(listOf("same", "editor", "same"))
        val first = children().first()
        val second = children().last()
        assertNotSame(first, second)
        assertOrder(listOf(first, editor, second))
        hierarchyChanges.clear()
        render(listOf("editor", "same", "same"))
        assertSame(group, root.getChildAt(0))
        assertOrder(listOf(editor, first, second))
        assertTrue(hierarchyChanges.isEmpty())
        render(listOf("same", "editor"))
        assertOrder(listOf(first, editor))
        assertNull(second.parent)
        render(listOf("same", "editor", "same"))
        val replacement = children().last()
        assertNotSame(first, replacement)
        assertNotSame(second, replacement)
        assertOrder(listOf(first, editor, replacement))
        assertUnchanged(listOf("same", "editor", "same"), listOf(first, editor, replacement))
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w360dp-h640dp-mdpi", shadows = [PageRowMoveShadow::class, PageRowLayoutShadow::class])
    @LooperMode(LooperMode.Mode.PAUSED)
    @GraphicsMode(GraphicsMode.Mode.NATIVE)
    fun pageRowsCallerOwnedChildrenKeepExistingReconciliation() {
        for (interleaved in listOf(false, true)) withPageRows(foreignChild = true) {
            val first = children()[0]
            val last = children()[2]
            if (interleaved) {
                column.removeView(foreign)
                column.addView(foreign, 2)
            }
            hierarchyChanges.clear()
            render(listOf("editor", "last", "first"))
            val tracked = listOf(editor, last, first)
            assertOrder(listOf(foreign) + tracked, tracked)
            assertEquals(13, (foreign.layoutParams as LinearLayout.LayoutParams).topMargin)
            assertTrue(hierarchyChanges.isEmpty())
            assertEquals("Foreign children retain the old exact-position move path", tracked, moves.movedChildren)
        }
    }

    @Test
    @Config(qualifiers = "mdpi")
    @GraphicsMode(GraphicsMode.Mode.NATIVE)
    fun sharedButtonsHaveFullNativeTargetsAndGrowForWrappedLabels() {
        val previousPause = ShadowChoreographer.isPaused()
        val previousDelay = ShadowChoreographer.getFrameDelay()
        try {
            // Let virtual time advance between reposted indication frames.
            ShadowChoreographer.setPaused(true)
            ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
            checkSharedButtonTargets()
        } finally {
            try {
                ShadowChoreographer.setFrameDelay(previousDelay)
            } finally {
                ShadowChoreographer.setPaused(previousPause)
            }
        }
    }

    private fun checkSharedButtonTargets() {
        val controller = Robolectric.buildActivity(ComponentActivity::class.java).create()
        val activity = controller.get()
        val ui = CenteralNativeUi(activity, dark = false)
        try {
            var outlinedClicks = 0
            val buttons = CenteralButtonTier.entries.map { tier ->
                ui.button("Send files", tier = tier) {
                    if (tier == CenteralButtonTier.OUTLINED) outlinedClicks++
                }
            }
            val wrapped = ui.button("Send files to the selected device after reviewing the recipient",
                tier = CenteralButtonTier.OUTLINED) {}
            val root = ui.column(*(buttons + wrapped).toTypedArray())
            val width = ui.dp(136f)
            val host = FrameLayout(activity).apply {
                addView(root, FrameLayout.LayoutParams(width, ViewGroup.LayoutParams.WRAP_CONTENT))
            }
            activity.setContentView(host)
            // Robolectric 4.15.1's legacy window session omits ADD_FLAG_APP_VISIBLE by default.
            val visibilityProperty = "robolectric.areWindowsMarkedVisible"
            val previousVisibility = System.setProperty(visibilityProperty, "true")
            try {
                controller.start().resume().visible()
            } finally {
                if (previousVisibility == null) System.clearProperty(visibilityProperty)
                else System.setProperty(visibilityProperty, previousVisibility)
            }
            awaitAttachment(root, attached = true)
            for (frame in 0 until 60) {
                if (root.windowVisibility == View.VISIBLE) break
                shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
            }
            assertEquals("Mounted Activity window visibility", View.VISIBLE, root.windowVisibility)

            // The accessibility delegate clips against the entire visible Activity window.
            val decor = activity.window.decorView
            val display = activity.resources.displayMetrics
            decor.measure(View.MeasureSpec.makeMeasureSpec(display.widthPixels, View.MeasureSpec.EXACTLY),
                View.MeasureSpec.makeMeasureSpec(display.heightPixels, View.MeasureSpec.EXACTLY))
            decor.layout(0, 0, display.widthPixels, display.heightPixels)
            decor.viewTreeObserver.dispatchOnPreDraw()
            assertEquals(width, root.width)
            val minimum = ui.dp(48f)
            for ((tier, button) in CenteralButtonTier.entries.zip(buttons)) {
                val hit = Rect().also(button::getHitRect)
                val node = checkNotNull(button.createAccessibilityNodeInfo()) {
                    val visible = Rect()
                    val globallyVisible = button.getGlobalVisibleRect(visible)
                    "$tier accessibility node missing: shown=${button.isShown}, " +
                        "windowVisibility=${button.windowVisibility}, hit=$hit, " +
                        "globallyVisible=$globallyVisible, visibleBounds=$visible"
                }
                val accessible = Rect().also(node::getBoundsInScreen)
                assertTrue("$tier hit bounds $hit", hit.width() >= minimum && hit.height() >= minimum)
                assertTrue("$tier accessibility bounds $accessible",
                    accessible.width() >= minimum && accessible.height() >= minimum)
            }

            val outlined = buttons[CenteralButtonTier.OUTLINED.ordinal]
            val shortLines = checkNotNull(outlined.label.currentParagraph).lineCount
            val wrappedLines = checkNotNull(wrapped.label.currentParagraph).lineCount
            assertEquals("Short action label line count", 1, shortLines)
            assertTrue("Long action label line count $wrappedLines", wrappedLines > shortLines)
            assertTrue("Wrapped label height ${wrapped.label.height}, short label ${outlined.label.height}",
                wrapped.label.height > outlined.label.height)
            assertTrue("Wrapped action height ${wrapped.height}, short action ${outlined.height}",
                wrapped.height > outlined.height)
            assertTrue(wrapped.height > minimum)
            assertEquals(wrapped.intrinsicHeight(wrapped.width), wrapped.height)
            val downTime = SystemClock.uptimeMillis()
            for (action in listOf(MotionEvent.ACTION_DOWN, MotionEvent.ACTION_UP)) {
                val finger = MotionEvent.PointerProperties().apply {
                    id = 0
                    toolType = MotionEvent.TOOL_TYPE_FINGER
                }
                val point = MotionEvent.PointerCoords().apply {
                    x = outlined.left + outlined.width / 2f
                    y = (outlined.top + ui.dp(44f)).toFloat()
                    pressure = 1f
                    size = 1f
                }
                val event = MotionEvent.obtain(downTime, downTime, action, 1, arrayOf(finger), arrayOf(point),
                    0, 0, 1f, 1f, 0, 0, InputDevice.SOURCE_TOUCHSCREEN, 0)
                try {
                    assertTrue(root.dispatchTouchEvent(event))
                } finally {
                    event.recycle()
                }
            }
            shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
            assertEquals(1, outlinedClicks)
        } finally {
            controller.pause().stop().destroy()
        }
    }

    @Test
    @Config(qualifiers = "mdpi")
    @GraphicsMode(GraphicsMode.Mode.NATIVE)
    fun outlinedButtonRebindSkipsUnchangedStrokeAndKeepsActionsCurrent() {
        val previousPause = ShadowChoreographer.isPaused()
        val previousDelay = ShadowChoreographer.getFrameDelay()
        val controller = Robolectric.buildActivity(ComponentActivity::class.java).create()
        val activity = controller.get()
        val ui = CenteralNativeUi(activity, dark = false)
        try {
            ShadowChoreographer.setPaused(true)
            ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
            val clicks = mutableListOf<Int>()
            val button = ui.button("Open folder", tier = CenteralButtonTier.OUTLINED) { clicks += -1 }
            val root = ui.column(button)
            activity.setContentView(root)
            val visibilityProperty = "robolectric.areWindowsMarkedVisible"
            val previousVisibility = System.setProperty(visibilityProperty, "true")
            try {
                controller.start().resume().visible()
            } finally {
                if (previousVisibility == null) System.clearProperty(visibilityProperty)
                else System.setProperty(visibilityProperty, previousVisibility)
            }
            awaitAttachment(root, attached = true)
            for (frame in 0 until 60) {
                if (root.windowVisibility == View.VISIBLE) break
                shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
            }
            assertEquals(View.VISIBLE, root.windowVisibility)
            root.measure(View.MeasureSpec.makeMeasureSpec(320, View.MeasureSpec.EXACTLY),
                View.MeasureSpec.makeMeasureSpec(96, View.MeasureSpec.EXACTLY))
            root.layout(0, 0, 320, 96)
            val outline = button.background as GradientDrawable
            outline.setBounds(0, 0, button.width, button.height)
            val originalCallback = checkNotNull(outline.callback)
            var invalidations = 0
            val countingCallback = object : Drawable.Callback {
                override fun invalidateDrawable(who: Drawable) {
                    assertSame(outline, who)
                    invalidations++
                    originalCallback.invalidateDrawable(who)
                }
                override fun scheduleDrawable(who: Drawable, what: Runnable, at: Long) =
                    originalCallback.scheduleDrawable(who, what, at)
                override fun unscheduleDrawable(who: Drawable, what: Runnable) =
                    originalCallback.unscheduleDrawable(who, what)
            }
            val bitmap = Bitmap.createBitmap(button.width, button.height, Bitmap.Config.ARGB_8888)
            val canvas = Canvas(bitmap)
            fun assertStroke(color: Int) {
                bitmap.eraseColor(Color.TRANSPARENT)
                outline.draw(canvas)
                assertEquals("Actual border color", color, bitmap.getPixel(0, bitmap.height / 2))
                assertEquals("The border remains one pixel wide at mdpi",
                    Color.TRANSPARENT, bitmap.getPixel(1, bitmap.height / 2))
            }
            outline.callback = countingCallback
            try {
                assertStroke(ui.environment.palette.outline)
                invalidations = 0
                repeat(3) { revision ->
                    ui.bindButton(button, "Open folder") { clicks += revision }
                }
                assertEquals("Equal rebinds must not invalidate the outline", 0, invalidations)
                assertTrue(button.performClick())
                assertEquals(listOf(2), clicks)

                invalidations = 0
                ui.bindButton(button, "Choose folder") { clicks += 3 }
                assertEquals(0, invalidations)
                assertEquals("Choose folder", button.label.getText())
                assertTrue(button.performClick())
                assertEquals(listOf(2, 3), clicks)

                invalidations = 0
                ui.bindButton(button, "Choose folder", enabled = false) { clicks += 4 }
                assertTrue("Disabling updates the border", invalidations > 0)
                assertStroke(ui.environment.palette.outlineVariant)
                assertFalse(button.performClick())
                assertEquals(listOf(2, 3), clicks)
                invalidations = 0
                ui.bindButton(button, "Choose folder", enabled = false) { clicks += 5 }
                assertEquals("An equal disabled rebind is also unchanged", 0, invalidations)

                val lightOutline = ui.environment.palette.outlineVariant
                invalidations = 0
                ui.setDark(true)
                assertNotEquals(lightOutline, ui.environment.palette.outlineVariant)
                assertTrue("Theme changes update the border", invalidations > 0)
                assertStroke(ui.environment.palette.outlineVariant)
                invalidations = 0
                ui.bindButton(button, "Choose folder", enabled = false) { clicks += 6 }
                assertEquals("The new theme's equal stroke is retained", 0, invalidations)

                invalidations = 0
                ui.bindButton(button, "Choose folder") { clicks += 7 }
                assertTrue("Re-enabling updates the border", invalidations > 0)
                assertStroke(ui.environment.palette.outline)
                assertTrue(button.performClick())
                assertEquals(listOf(2, 3, 7), clicks)
                // Drawable keeps its callback weakly; retain the counting delegate through the assertions.
                assertSame(countingCallback, outline.callback)
            } finally {
                outline.callback = originalCallback
                bitmap.recycle()
            }
        } finally {
            try {
                controller.pause().stop().destroy()
            } finally {
                try {
                    ShadowChoreographer.setFrameDelay(previousDelay)
                } finally {
                    ShadowChoreographer.setPaused(previousPause)
                }
            }
        }
    }

    @Test
    fun lightAndDarkEditorInkContrastWhileRetainingTheSelection() {
        val controller = Robolectric.buildActivity(ComponentActivity::class.java).setup()
        val ui = CenteralNativeUi(controller.get(), dark = false)
        try {
            val changes = mutableListOf<String>()
            val field = ui.field("Name", "Draft", changes::add)
            val editor = field.editor
            assertTrue(changes.isEmpty())
            editor.setSelection(1, 4)
            val firstEnvironment = ui.environment
            val firstResolver = firstEnvironment.sharedFontResolver
            val draft = editor.text
            val lightInk = editor.currentTextColor
            assertTrue(ColorUtils.calculateContrast(lightInk, firstEnvironment.palette.background) >= 4.5)

            ui.setDark(true)
            ui.bindField(field, "Draft", changes::add)

            assertNotSame(firstEnvironment, ui.environment)
            assertNotEquals(firstEnvironment.palette.background, ui.environment.palette.background)
            assertNotEquals(lightInk, editor.currentTextColor)
            assertTrue(ColorUtils.calculateContrast(editor.currentTextColor, ui.environment.palette.background) >= 4.5)
            assertSame(firstResolver, ui.environment.sharedFontResolver)
            assertSame(editor, field.editor)
            assertSame(draft, editor.text)
            assertEquals(1, editor.selectionStart)
            assertEquals(4, editor.selectionEnd)
            assertEquals("Draft", editor.text.toString())
            assertTrue(changes.isEmpty())

            editor.text.append(" edit")
            assertEquals(listOf("Draft edit"), changes)
            ui.bindField(field, "Server value", changes::add)
            assertEquals("Server value", editor.text.toString())
            assertEquals(listOf("Draft edit"), changes)
        } finally {
            controller.pause().stop().destroy()
        }
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w360dp-h640dp-mdpi")
    @LooperMode(LooperMode.Mode.PAUSED)
    @GraphicsMode(GraphicsMode.Mode.NATIVE)
    fun unchangedFieldBindAvoidsStringConversionAndKeepsCurrentCallback() {
        class CountingEditable(source: CharSequence) : SpannableStringBuilder(source) {
            var conversions = 0

            override fun toString(): String {
                conversions++
                return super.toString()
            }
        }

        val previousPause = ShadowChoreographer.isPaused()
        val previousDelay = ShadowChoreographer.getFrameDelay()
        try {
            ShadowChoreographer.setPaused(true)
            ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
            Robolectric.buildActivity(ComponentActivity::class.java).use { controller ->
                controller.create()
                val activity = controller.get()
                CenteralNativeUi(activity, dark = false).use { ui ->
                    val originalChanges = mutableListOf<String>()
                    val latestChanges = mutableListOf<String>()
                    val changedValueChanges = mutableListOf<String>()
                    val value = "Family notes"
                    val field = ui.field("Name", value, originalChanges::add)
                    val editor = field.editor
                    editor.setEditableFactory(object : Editable.Factory() {
                        override fun newEditable(source: CharSequence): Editable = CountingEditable(source)
                    })
                    val root = ui.column(field)
                    activity.setContentView(root)
                    val previous = System.setProperty("robolectric.areWindowsMarkedVisible", "true")
                    try { controller.start().postCreate(null).resume().visible() } finally {
                        if (previous == null) System.clearProperty("robolectric.areWindowsMarkedVisible")
                        else System.setProperty("robolectric.areWindowsMarkedVisible", previous)
                    }
                    awaitAttachment(root, attached = true)
                    controller.windowFocusChanged(true)
                    assertTrue(editor.requestFocusFromTouch())
                    editor.setSelection(3, 9)
                    shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
                    val decor = activity.window.decorView
                    decor.measure(View.MeasureSpec.makeMeasureSpec(360, View.MeasureSpec.EXACTLY),
                        View.MeasureSpec.makeMeasureSpec(640, View.MeasureSpec.EXACTLY))
                    decor.layout(0, 0, 360, 640)
                    decor.viewTreeObserver.dispatchOnPreDraw()
                    assertTrue(editor.isAttachedToWindow && editor.hasWindowFocus())
                    assertSame(editor, root.findFocus())
                    assertEquals(3, editor.selectionStart)
                    assertEquals(9, editor.selectionEnd)

                    val editable = editor.text as CountingEditable
                    val beforeCalibration = editable.conversions
                    assertEquals(value, editable.toString())
                    assertEquals("The installed Editable counts a real conversion",
                        beforeCalibration + 1, editable.conversions)
                    // Factory installation may notify TextWatchers; it is fixture setup.
                    originalChanges.clear()
                    // Measure only the synchronous bind, before assertions or later framework work.
                    editable.conversions = 0
                    ui.bindField(field, value, latestChanges::add)
                    val bindConversions = editable.conversions
                    assertEquals("An unchanged bind must not materialize the Editable", 0, bindConversions)

                    assertSame(editor, field.editor)
                    assertSame(editable, editor.text)
                    assertEquals(value, editor.text.toString())
                    assertTrue(editor.isAttachedToWindow && editor.hasWindowFocus())
                    assertSame(editor, root.findFocus())
                    assertEquals(3, editor.selectionStart)
                    assertEquals(9, editor.selectionEnd)
                    assertTrue(originalChanges.isEmpty())
                    assertTrue(latestChanges.isEmpty())

                    editor.text.append(" edited")
                    assertTrue(originalChanges.isEmpty())
                    assertEquals(listOf("Family notes edited"), latestChanges)

                    ui.bindField(field, "Updated draft", changedValueChanges::add)
                    assertEquals("Updated draft", editor.text.toString())
                    assertSame(editor, field.editor)
                    assertSame(editor, root.findFocus())
                    assertTrue(originalChanges.isEmpty())
                    assertEquals(listOf("Family notes edited"), latestChanges)
                    assertTrue("Changed owner values must update silently", changedValueChanges.isEmpty())
                    editor.text.append("!")
                    assertEquals(listOf("Updated draft!"), changedValueChanges)
                    assertEquals(listOf("Family notes edited"), latestChanges)
                }
            }
        } finally {
            ShadowChoreographer.setFrameDelay(previousDelay)
            ShadowChoreographer.setPaused(previousPause)
        }
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w480dp-h1000dp-mdpi")
    @LooperMode(LooperMode.Mode.PAUSED)
    @GraphicsMode(GraphicsMode.Mode.NATIVE)
    fun peopleGroupCountReadsDoNotGrowWithPeopleAndKeepRetainedCounts() {
        class CountingMembers : JSONArray() {
            var reads = 0
            override fun optJSONObject(index: Int): JSONObject? {
                reads++
                return super.optJSONObject(index)
            }
        }
        fun member(key: Any) = JSONObject().put("public_key", key)
        val alpha = member("alpha")
        val members = listOf(
            CountingMembers().apply { put(alpha); put(member("alpha")); put(JSONObject()) },
            CountingMembers().apply { put(member("alpha")); put(member("")); put(member("Case")) },
            CountingMembers().apply { put(member("beta")); put(member(7)) },
            CountingMembers().apply { put("not an object"); put(JSONObject.NULL); put(JSONArray()) },
        )
        val groups = JSONArray().apply {
            members.forEachIndexed { index, entries ->
                put(JSONObject().put("id", if (index < 2) "repeated" else "group-$index")
                    .put("name", "Group $index").put("members", entries))
            }
        }
        val keys = listOf("alpha", "beta", "zero", "", null, "ALPHA", "Case", "7")
        fun snapshot(count: Int) = JSONObject().put("local_public_key", "local").put("groups", groups)
            .put("people", JSONArray().apply {
                repeat(count) { index ->
                    put(JSONObject().put("display_name", "Person $index").put("status", "offline").apply {
                        (if (index < keys.size) keys[index] else "extra-$index")?.let { put("public_key", it) }
                    })
                }
            }).put("connection_requests", JSONArray().put(JSONObject()
                .put("id", "display-only-request").put("public_key", "pending").put("incoming", true)))
        val previousPause = ShadowChoreographer.isPaused()
        val previousDelay = ShadowChoreographer.getFrameDelay()
        try {
            ShadowChoreographer.setPaused(true)
            ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
            Robolectric.buildActivity(ComponentActivity::class.java).use { controller ->
                controller.create()
                val activity = controller.get()
                CenteralNativeUi(activity, dark = false).use { ui ->
                    MainRootPeople(activity, ui).use { people ->
                        fun bind(count: Int) = people.bind(snapshot(count), "local", 1L, 1L, null,
                            onPermissionChange = { error("Unexpected mutation") },
                            onCreateGroup = { error("Unexpected create") },
                            onRefresh = { error("Unexpected refresh callback") },
                            mutationsEnabled = false, responsesEnabled = false, connectionReviewOpen = false,
                            onConnect = { error("Unexpected connect") },
                            onRespond = { _, _ -> error("Unexpected response") },
                            onDisconnect = { error("Unexpected disconnect") },
                            onCancelRequest = { _, _ -> error("Unexpected cancel request") },
                            onDeleteGroup = { error("Unexpected delete") })
                        val root = people.view as ViewGroup
                        fun row(index: Int) = root.descendants.single { it.contentDescription == "View Person $index" }
                        fun assertCounts(expected: List<Int>) {
                            expected.forEachIndexed { index, count ->
                                val card = row(index) as ViewGroup
                                assertTrue(card.isAttachedToWindow && card.isShown)
                                val label = if (count == 1) "1 configured group" else "$count configured groups"
                                assertEquals(label, card.descendants.filterIsInstance<ParagraphView>()
                                    .single { it.getText().endsWith("configured group") || it.getText().endsWith("configured groups") }.getText())
                            }
                        }
                        fun measuredBind(count: Int): Int {
                            members.forEach { it.reads = 0 }
                            bind(count)
                            // Snapshot the synchronous bind only, before assertions or queued framework work.
                            return members.sumOf { it.reads }
                        }
                        bind(8)
                        activity.setContentView(ScrollView(ui.context).apply { addView(root) })
                        val previous = System.setProperty("robolectric.areWindowsMarkedVisible", "true")
                        try { controller.start().postCreate(null).resume().visible() } finally {
                            if (previous == null) System.clearProperty("robolectric.areWindowsMarkedVisible")
                            else System.setProperty("robolectric.areWindowsMarkedVisible", previous)
                        }
                        awaitAttachment(root, attached = true)
                        controller.windowFocusChanged(true)
                        shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
                        val decor = activity.window.decorView
                        decor.measure(View.MeasureSpec.makeMeasureSpec(480, View.MeasureSpec.EXACTLY),
                            View.MeasureSpec.makeMeasureSpec(1000, View.MeasureSpec.EXACTLY))
                        decor.layout(0, 0, 480, 1000)
                        decor.viewTreeObserver.dispatchOnPreDraw()
                        val beforeCalibration = members[0].reads
                        assertSame(alpha, members[0].optJSONObject(0))
                        assertEquals("The real array read must be counted", beforeCalibration + 1, members[0].reads)
                        val eightReads = measuredBind(8)
                        val retained = (0 until 8).map(::row)
                        val expected = listOf(2, 1, 0, 2, 2, 0, 1, 1)
                        assertCounts(expected)
                        val sixteenReads = measuredBind(16)
                        assertCounts(expected + List(8) { 0 })
                        retained.forEachIndexed { index, view -> assertSame(view, row(index)) }
                        val disclosure = root.descendants.filterIsInstance<NativeMaterialButtonView>()
                            .single { it.label.getText() == "Hide identity" }
                        assertTrue(disclosure.performClick())
                        assertEquals("Identity details", disclosure.label.getText())
                        assertCounts(expected + List(8) { 0 })
                        retained.forEachIndexed { index, view -> assertSame(view, row(index)) }

                        // The same input arrays now carry a new snapshot's membership values.
                        members[0].put(0, member("beta"))
                        members[0].put(1, member("zero"))
                        bind(16)
                        assertCounts(listOf(1, 2, 1, 2, 2, 0, 1, 1) + List(8) { 0 })
                        retained.forEachIndexed { index, view -> assertSame(view, row(index)) }
                        assertTrue("Existing group rendering still reads member objects", eightReads > 0)
                        assertEquals("Doubling people must not repeat traversal of the fixed group member arrays",
                            eightReads, sixteenReads)
                    }
                }
            }
        } finally {
            ShadowChoreographer.setFrameDelay(previousDelay)
            ShadowChoreographer.setPaused(previousPause)
        }
    }

    @Test
    fun retiringARouteRemovesItsFieldListenerAndPaletteObserver() {
        val controller = Robolectric.buildActivity(ComponentActivity::class.java).setup()
        val ui = CenteralNativeUi(controller.get(), dark = false)
        try {
            val changes = mutableListOf<String>()
            val field = ui.field("Name", "Draft", changes::add)
            val subtree = ui.column(ui.group(field))
            var updates = 0
            val observer = ui.observePalette { updates++ }

            ui.setDark(true)
            ui.setDark(true)
            assertEquals(1, updates)
            observer.close()
            ui.release(subtree)
            ui.release(subtree)
            ui.setDark(false)
            field.editor.text.append(" retired")

            assertEquals(1, updates)
            assertTrue(changes.isEmpty())
        } finally {
            controller.pause().stop().destroy()
        }
        assertTrue(ui.scope.coroutineContext[Job]!!.isCancelled)
        ui.close()
    }

    @Test
    fun navigationIconsFollowPaletteWhileStatusProtectionStaysFixed() {
        val controller = Robolectric.buildActivity(ComponentActivity::class.java).setup()
        val activity = controller.get()
        val ui = CenteralNativeUi(activity, dark = false)
        try {
            val original = ColorDrawable(Color.BLUE)
            val root = ui.column().apply { foreground = original }
            activity.setContentView(root)
            ui.bindWindow(root)
            val protection = root.foreground as NativeStatusBarProtection
            val icons = WindowCompat.getInsetsController(activity.window, root)
            assertFalse(protection.darkIcons)
            assertFalse(icons.isAppearanceLightStatusBars)
            assertTrue(icons.isAppearanceLightNavigationBars)

            ui.setDark(true)

            assertSame(protection, root.foreground)
            assertFalse(icons.isAppearanceLightStatusBars)
            assertFalse(icons.isAppearanceLightNavigationBars)
            ui.close()
            assertSame(original, root.foreground)
        } finally {
            controller.pause().stop().destroy()
        }
    }

    @Test
    @Config(sdk = [28, 35])
    fun explicitFocusRectangleStillRevealsAnOffscreenControl() {
        val controller = Robolectric.buildActivity(ComponentActivity::class.java).setup()
        val ui = CenteralNativeUi(controller.get(), dark = false)
        try {
            val target = View(ui.context).apply { minimumHeight = 48 }
            val content = ui.column(
                View(ui.context).apply { minimumHeight = 600 }, target,
                View(ui.context).apply { minimumHeight = 500 },
            )
            val scroll = ui.scroll(content)
            scroll.measure(View.MeasureSpec.makeMeasureSpec(320, View.MeasureSpec.EXACTLY),
                View.MeasureSpec.makeMeasureSpec(220, View.MeasureSpec.EXACTLY))
            scroll.layout(0, 0, 320, 220)
            val viewport = scroll.viewport
            assertTrue(target.top > viewport.height)
            // Older frameworks do not expose the source-aware overload. Invoke the
            // app's implementation to check loading and explicit-caller fallback.
            val request = viewport.javaClass.getMethod("requestChildRectangleOnScreen",
                View::class.java, Rect::class.java, Boolean::class.javaPrimitiveType,
                Int::class.javaPrimitiveType).apply { isAccessible = true }
            val bounds = Rect(target.left, target.top, target.right, target.bottom)
            assertEquals(true, request.invoke(viewport, content, bounds, true,
                View.RECTANGLE_ON_SCREEN_REQUEST_SOURCE_INPUT_FOCUS))
            assertTrue(target.top >= viewport.scrollY)
            assertTrue(target.bottom <= viewport.scrollY + viewport.height)
            ui.release(scroll)
        } finally {
            ui.close()
            controller.pause().stop().destroy()
        }
    }

    @Test
    fun scrollRetainsItsFocusViewportAndReleasesItsThemedIndicator() {
        val controller = Robolectric.buildActivity(ComponentActivity::class.java).setup()
        val ui = CenteralNativeUi(controller.get(), dark = false)
        try {
            val before = View(ui.context).apply { minimumHeight = 600 }
            val after = View(ui.context).apply { minimumHeight = 500 }
            val target = ui.button("Focus target") {}
            val content = ui.column(before, target, after)
            val scroll = ui.scroll(content, initialScrollPosition = 180)
            val viewport = scroll.viewport
            val stockScroll = ScrollView(ui.context)
            val style = ui.environment.appearance.scrollIndicator
            val gutter = style.contentGutterPx(viewport.resources.displayMetrics.density)
            assertEquals(stockScroll.paddingRight + gutter, viewport.paddingRight)
            assertEquals(View.SCROLLBAR_POSITION_RIGHT, viewport.verticalScrollbarPosition)
            assertFalse(viewport.isScrollbarFadingEnabled)
            val thumb = viewport.verticalScrollbarThumbDrawable as InsetDrawable
            fun thumbColor(): Int = (thumb.drawable as GradientDrawable).color!!.defaultColor
            fun expectedThumbColor(): Int = ui.environment.palette.let {
                textSurfaceForeground(textSurfaceRange(it.background), it.pageControls.muted)
            }
            val lightThumb = thumbColor()
            assertEquals(expectedThumbColor(), lightThumb)
            assertEquals(180, scroll.saveScrollPosition())
            scroll.measure(View.MeasureSpec.makeMeasureSpec(320, View.MeasureSpec.EXACTLY),
                View.MeasureSpec.makeMeasureSpec(220, View.MeasureSpec.EXACTLY))
            scroll.layout(0, 0, 320, 220)

            assertEquals(180, viewport.scrollY)
            scroll.scrollToPosition(270)
            ui.setDark(true)

            assertEquals(270, scroll.saveScrollPosition())
            assertSame(content, viewport.getChildAt(0))
            assertSame(thumb, viewport.verticalScrollbarThumbDrawable)
            assertEquals(expectedThumbColor(), thumbColor())
            assertNotEquals(lightThumb, thumbColor())
            assertTrue(target.requestRectangleOnScreen(Rect(0, 0, target.width, target.height), true))
            assertTrue(target.bottom <= viewport.height + viewport.scrollY)

            ui.release(scroll)
            ui.setDark(false)
            assertEquals(stockScroll.paddingRight, viewport.paddingRight)
            assertEquals(stockScroll.scrollBarStyle, viewport.scrollBarStyle)
            assertEquals(stockScroll.verticalScrollbarPosition, viewport.verticalScrollbarPosition)
            assertEquals(stockScroll.isScrollbarFadingEnabled, viewport.isScrollbarFadingEnabled)
        } finally {
            controller.pause().stop().destroy()
        }
    }

    @Test
    fun relabelingRetainsTheBodyAndParentTeardownSilentlyRetiresNestedReview() {
        val controller = Robolectric.buildActivity(ComponentActivity::class.java).setup()
        val activity = controller.get()
        val ui = CenteralNativeUi(activity, dark = false)
        try {
            val root = ui.column()
            activity.setContentView(root)
            ui.bindWindow(root)
            val editor = ui.field("Name", "Draft") {}
            var dismissals = 0
            val parent = ui.dialog("Details", onDismiss = { dismissals++ }) { body.addView(editor) }
            awaitAttachment(parent.body, attached = true)
            parent.setTitle("Updated details")
            assertSame(editor, parent.body.getChildAt(0))
            val review = ui.dialog("Review", onDismiss = { dismissals++ }, anchor = parent.body) {
                body.addView(ui.text("Review the draft"))
            }
            awaitAttachment(review.body, attached = true)
            assertNotSame(parent.body.rootView, review.body.rootView)
            assertEquals(1, review.body.childCount)

            parent.close()
            assertEquals(0, parent.body.childCount)
            assertEquals(0, review.body.childCount)
            assertEquals(0, dismissals)
            awaitAttachment(parent.body, attached = false)
            awaitAttachment(review.body, attached = false)
            review.close()
            assertEquals(0, dismissals)
        } finally {
            controller.pause().stop().destroy()
        }
    }

    @Test
    fun pinnedHeaderAndFooterStayOutsideTheBodyViewportWhileDismissalIsBlocked() {
        val controller = Robolectric.buildActivity(ComponentActivity::class.java).setup()
        val activity = controller.get()
        val ui = CenteralNativeUi(activity, dark = false)
        try {
            val root = ui.column()
            activity.setContentView(root)
            ui.bindWindow(root)
            var dismissals = 0
            val sheet = ui.dialog("Review", onDismiss = { dismissals++ }, pinHeader = true) {
                header.addView(ui.text("App attribution"))
                header.addView(ui.text("2 outgoing items"))
                body.addView(View(ui.context).apply { minimumHeight = 1_000 })
                actions.addView(ui.button("Continue") {})
            }
            val layout = sheet.header.parent as NativeBoundedDialogContentLayout
            val bodyViewport = sheet.body.parent as ScrollView
            val footerViewport = sheet.actions.parent as ScrollView
            assertSame(layout, bodyViewport.parent)
            assertSame(layout, footerViewport.parent)
            layout.measure(View.MeasureSpec.makeMeasureSpec(400, View.MeasureSpec.EXACTLY),
                View.MeasureSpec.makeMeasureSpec(300, View.MeasureSpec.AT_MOST))
            layout.layout(0, 0, layout.measuredWidth, layout.measuredHeight)
            assertTrue(sheet.header.height > 0)
            assertTrue(bodyViewport.height > 0)
            assertTrue(footerViewport.height > 0)
            assertTrue(sheet.header.bottom <= bodyViewport.top)
            assertEquals(bodyViewport.bottom, footerViewport.top)
            val headerTop = sheet.header.top
            val footerTop = footerViewport.top
            bodyViewport.scrollTo(0, 100)

            sheet.setDismissalAllowed(false)
            sheet.requestDismiss()
            sheet.setTitle("Review updated")
            ui.setDark(true)

            assertEquals(100, bodyViewport.scrollY)
            assertEquals(headerTop, sheet.header.top)
            assertEquals(footerTop, footerViewport.top)
            assertEquals(2, sheet.header.childCount)
            assertEquals(0, dismissals)
            sheet.close()
            assertEquals(0, sheet.header.childCount)
            assertEquals(0, dismissals)
        } finally {
            controller.pause().stop().destroy()
        }
    }

    private fun awaitAttachment(view: View, attached: Boolean) {
        val mainLooper = shadowOf(Looper.getMainLooper())
        repeat(60) {
            if (view.isAttachedToWindow == attached) return
            mainLooper.idleFor(16, TimeUnit.MILLISECONDS)
        }
        assertEquals("Dialog body window attachment", attached, view.isAttachedToWindow)
    }
}
