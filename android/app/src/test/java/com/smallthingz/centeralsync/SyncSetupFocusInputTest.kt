package com.smallthingz.centeralsync

import android.os.Bundle
import android.view.View
import android.view.accessibility.AccessibilityNodeInfo
import android.widget.LinearLayout
import androidx.activity.ComponentActivity
import androidx.core.view.AccessibilityDelegateCompat
import androidx.core.view.ViewCompat
import androidx.core.view.accessibility.AccessibilityNodeInfoCompat
import com.smallthingz.centeralsync.ui.theme.SyncTheme
import org.junit.After
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.android.controller.ActivityController
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import org.robolectric.annotation.LooperMode
import smallthingz.ui.components.NativeMaterialButtonView

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [28, 35], qualifiers = "w360dp-h640dp-mdpi")
@GraphicsMode(GraphicsMode.Mode.NATIVE)
@LooperMode(LooperMode.Mode.PAUSED)
class SyncSetupFocusInputTest : NativeSyncFrameTest() {
    private lateinit var host: ActivityController<ComponentActivity>
    private lateinit var root: LinearLayout
    private lateinit var rows: SyncRows
    private lateinit var button: NativeMaterialButtonView
    private var clicks = 0
    private var accepted = 0
    private val observer = SyncSetupFocusInput { accepted++ }

    @Before fun open() {
        host = Robolectric.buildActivity(ComponentActivity::class.java).create()
        val activity = host.get()
        rows = SyncRows(SyncTheme(activity))
        rows.update {
            button = action("details", "Folder details") { clicks++ } as NativeMaterialButtonView
        }
        root = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            isFocusableInTouchMode = true
            addView(rows)
        }
        activity.setContentView(root)
        host.start().postCreate(null).resume().visible().focusAttachedWindow()
        await("Pinned button did not attach and lay out") {
            root.hasWindowFocus() && button.isAttachedToWindow && button.isLaidOut &&
                button.width > 0 && button.height > 0
        }
        focusOutsideButton()
        assertEquals(View.IMPORTANT_FOR_ACCESSIBILITY_AUTO, rows.importantForAccessibility)
    }

    @After fun close() {
        observer.clear()
        if (::rows.isInitialized) rows.close()
        if (::host.isInitialized) host.pause().stop().destroy()
    }

    private fun focusOutsideButton() {
        assertTrue(root.requestFocusFromTouch())
        assertFalse(button.hasFocus())
    }

    private data class Node(
        val role: String?, val description: String?, val enabled: Boolean, val clickable: Boolean,
        val focusable: Boolean, val actions: List<Pair<Int, String?>>, val children: Int,
    )

    private fun node(view: View): Node {
        val info = requireNotNull(view.createAccessibilityNodeInfo())
        try {
            return Node(info.className?.toString(), info.contentDescription?.toString(), info.isEnabled,
                info.isClickable, info.isFocusable,
                info.actionList.map { it.id to it.label?.toString() }.sortedBy { it.first }, info.childCount)
        } finally {
            info.recycle()
        }
    }

    private fun semantics(): Pair<Node, List<Node>> {
        val children = arrayListOf<View>()
        button.addChildrenForAccessibility(children)
        return node(button) to children.map(::node)
    }

    private fun actionResults(): List<Boolean> {
        focusOutsideButton()
        val result = mutableListOf<Boolean>()
        result += button.performAccessibilityAction(AccessibilityNodeInfo.ACTION_FOCUS, null)
        assertTrue("Accepted pinned ACTION_FOCUS must actually focus the button", button.hasFocus())
        result += button.performAccessibilityAction(AccessibilityNodeInfo.ACTION_SELECT, null)
        assertFalse(button.isSelected)
        val previousClicks = clicks
        result += button.performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null)
        assertEquals(previousClicks + 1, clicks)
        button.isEnabled = false
        try {
            result += button.performAccessibilityAction(AccessibilityNodeInfo.ACTION_FOCUS, null)
            result += button.performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null)
            assertEquals(previousClicks + 1, clicks)
        } finally {
            button.isEnabled = true
        }
        focusOutsideButton()
        return result
    }

    @Test fun observerPreservesPinnedButtonSemanticsAndAcceptedResults() {
        val expected = semantics()
        assertEquals("android.widget.Button", expected.first.role)
        assertEquals("Folder details", expected.first.description)
        assertTrue("Standalone button must not expose layout or role children", expected.second.isEmpty())
        assertTrue(expected.first.actions.any { it.first == AccessibilityNodeInfo.ACTION_CLICK })
        assertTrue(expected.first.actions.any { it.first == AccessibilityNodeInfo.ACTION_FOCUS })
        val results = actionResults()
        assertEquals(listOf(true, false, true, false, false), results)
        assertEquals(expected, semantics())

        observer.bind(rows)
        assertEquals(View.IMPORTANT_FOR_ACCESSIBILITY_AUTO, rows.importantForAccessibility)
        assertEquals(expected, semantics())
        assertEquals(results, actionResults())
        assertEquals("Only accepted focus and click may notify the observer", 2, accepted)
        assertEquals(expected, semantics())

        observer.clear()
        assertEquals(View.IMPORTANT_FOR_ACCESSIBILITY_AUTO, rows.importantForAccessibility)
        assertEquals(expected, semantics())
        assertEquals(results, actionResults())
        assertEquals("Cleared observer must not receive actions", 2, accepted)
        assertEquals(3, clicks)
    }

    @Test fun installAndClearPreserveCurrentAccessibilityImportance() {
        val values = listOf(View.IMPORTANT_FOR_ACCESSIBILITY_AUTO, View.IMPORTANT_FOR_ACCESSIBILITY_YES,
            View.IMPORTANT_FOR_ACCESSIBILITY_NO, View.IMPORTANT_FOR_ACCESSIBILITY_NO_HIDE_DESCENDANTS)
        for ((index, initial) in values.withIndex()) {
            rows.importantForAccessibility = initial
            observer.bind(rows)
            assertEquals("Installing must preserve the current importance", initial, rows.importantForAccessibility)
            val changed = values[(index + 1) % values.size]
            rows.importantForAccessibility = changed
            observer.clear()
            assertEquals("Clearing must preserve a legitimate intervening value", changed, rows.importantForAccessibility)
        }
    }

    @Test fun clearAndRebindPreserveReplacementDelegates() {
        var replacementClicks = 0
        fun replacement(description: String) = object : AccessibilityDelegateCompat() {
            override fun onInitializeAccessibilityNodeInfo(host: View, info: AccessibilityNodeInfoCompat) {
                super.onInitializeAccessibilityNodeInfo(host, info)
                info.contentDescription = description
            }
            override fun performAccessibilityAction(host: View, action: Int, args: Bundle?): Boolean {
                if (action != AccessibilityNodeInfo.ACTION_CLICK) return false
                replacementClicks++
                return true
            }
        }

        observer.bind(rows)
        val first = replacement("First replacement")
        ViewCompat.setAccessibilityDelegate(button, first)
        button.importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
        observer.clear()
        assertSame(first, ViewCompat.getAccessibilityDelegate(button))
        assertEquals(View.IMPORTANT_FOR_ACCESSIBILITY_NO, button.importantForAccessibility)
        assertEquals("First replacement", node(button).description)
        assertTrue(button.performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null))

        observer.bind(rows)
        val second = replacement("Second replacement")
        ViewCompat.setAccessibilityDelegate(button, second)
        button.importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_AUTO
        observer.bind(rows) // Rebind must capture the new owner's delegate, not restore the old one.
        assertEquals(View.IMPORTANT_FOR_ACCESSIBILITY_AUTO, button.importantForAccessibility)
        assertEquals("Second replacement", node(button).description)
        observer.clear()
        assertSame(second, ViewCompat.getAccessibilityDelegate(button))
        assertEquals(View.IMPORTANT_FOR_ACCESSIBILITY_AUTO, button.importantForAccessibility)
        assertTrue(button.performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null))
        assertEquals(2, replacementClicks)
        assertEquals(0, accepted)
        assertEquals(0, clicks)
    }
}
