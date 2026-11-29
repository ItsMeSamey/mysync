package com.smallthingz.centeralsync

import android.os.Bundle
import android.view.View
import android.view.ViewGroup
import android.view.accessibility.AccessibilityNodeInfo
import android.widget.EditText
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
import org.robolectric.annotation.Implementation
import org.robolectric.annotation.Implements
import org.robolectric.annotation.LooperMode
import org.robolectric.shadow.api.Shadow
import org.robolectric.shadows.ShadowViewGroup
import org.robolectric.util.ReflectionHelpers
import org.robolectric.util.ReflectionHelpers.ClassParameter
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

    // Installed only by the reconciliation tests. Keep the framework shadows and real
    // child movement, observing only the particular LinearLayout selected by the test.
    @Implements(ViewGroup::class)
    open class RowMoveShadow : ShadowViewGroup() {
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
    class RowLayoutShadow : RowMoveShadow() {
        // Preserve ShadowLinearLayout's gravity accessor while observing its inherited moves.
        @Implementation
        protected fun getGravity(): Int = ReflectionHelpers.getField(realViewGroup, "mGravity")
    }

    private fun bindTestRows(keys: List<String>) {
        rows.update {
            for (key in keys) {
                if (key == "draft") retain(key) {
                    EditText(context).apply {
                        setSingleLine()
                        setText("Family notes")
                    }
                } else label(key, key)
            }
        }
    }

    private fun rowViews() = (0 until rows.childCount).map(rows::getChildAt)

    private fun retainedRowEditor(): EditText {
        bindTestRows(listOf("first", "draft", "last"))
        val editor = rows.findViewWithTag<EditText>("draft")
        await("Retained editor must attach and lay out before reconciliation") {
            editor.isAttachedToWindow && editor.isLaidOut && !rows.isLayoutRequested && editor.height > 0
        }
        assertTrue(editor.requestFocusFromTouch())
        editor.setSelection(3, 9)
        assertRetainedEditor(editor)
        return editor
    }

    private fun assertRetainedEditor(editor: EditText) {
        assertSame(editor, rows.findViewWithTag<EditText>("draft"))
        assertSame(editor, root.findFocus())
        assertEquals("Family notes", editor.text.toString())
        assertEquals(3, editor.selectionStart)
        assertEquals(9, editor.selectionEnd)
    }

    @Test @Config(sdk = [28, 35], shadows = [RowMoveShadow::class, RowLayoutShadow::class])
    fun insertingEarlyAndMiddleRowsKeepsSurvivorsInPlace() {
        val editor = retainedRowEditor()
        val survivors = rowViews()
        val moves = Shadow.extract<RowMoveShadow>(rows).apply { observing = true }
        // Calibrate the counter on each SDK without changing child order or editing state.
        rows.bringChildToFront(survivors.last())
        assertEquals(listOf(survivors.last()), moves.movedChildren)
        moves.movedChildren.clear()
        val hierarchyChanges = mutableListOf<View>()
        rows.setOnHierarchyChangeListener(object : ViewGroup.OnHierarchyChangeListener {
            override fun onChildViewAdded(parent: View, child: View) {
                if (child in survivors) hierarchyChanges.add(child)
            }
            override fun onChildViewRemoved(parent: View, child: View) {
                if (child in survivors) hierarchyChanges.add(child)
            }
        })

        bindTestRows(listOf("early", "first", "middle", "draft", "last"))
        assertEquals(listOf("text:early", "text:first", "text:middle", "draft", "text:last"), rowViews().map { it.tag })
        assertEquals(survivors, rowViews().filter { it in survivors })
        await("Inserted rows must complete their natural layout") { !rows.isLayoutRequested && rows.isLaidOut }
        assertRetainedEditor(editor)
        assertTrue("Insertion must not remove or reattach a retained row", hierarchyChanges.isEmpty())
        assertEquals("Insertion preserving survivor order must avoid retained-row moves",
            emptyList<View>(), moves.movedChildren.filter { it in survivors })

        moves.movedChildren.clear()
        bindTestRows(listOf("first", "draft", "last"))
        await("Removing the inserted rows must complete layout") { !rows.isLayoutRequested }
        assertEquals(survivors, rowViews())
        assertRetainedEditor(editor)
        assertTrue("Removal must not remove or reattach a surviving row", hierarchyChanges.isEmpty())
        assertTrue("Ordered survivors need no moves after removal", moves.movedChildren.isEmpty())
    }

    @Test @Config(sdk = [28, 35], shadows = [RowMoveShadow::class, RowLayoutShadow::class])
    fun movingFirstRowToEndDoesNotMoveTheRetainedEditorOrFollowingRow() {
        val editor = retainedRowEditor()
        val first = rows.getChildAt(0)
        val last = rows.getChildAt(2)
        val moves = Shadow.extract<RowMoveShadow>(rows).apply { observing = true }
        rows.bringChildToFront(last)
        assertEquals(listOf(last), moves.movedChildren)
        moves.movedChildren.clear()
        val hierarchyChanges = mutableListOf<View>()
        rows.setOnHierarchyChangeListener(object : ViewGroup.OnHierarchyChangeListener {
            override fun onChildViewAdded(parent: View, child: View) { hierarchyChanges.add(child) }
            override fun onChildViewRemoved(parent: View, child: View) { hierarchyChanges.add(child) }
        })

        bindTestRows(listOf("draft", "last", "first"))
        assertEquals(listOf(editor, last, first), rowViews())
        await("The rotated rows must finish natural layout") { !rows.isLayoutRequested && rows.isLaidOut }
        assertRetainedEditor(editor)
        assertTrue("Reordering must keep every surviving row attached", hierarchyChanges.isEmpty())
        assertEquals("Only the displaced first row needs to move", listOf(first), moves.movedChildren)

        moves.movedChildren.clear()
        bindTestRows(listOf("draft", "last", "first"))
        assertEquals(listOf(editor, last, first), rowViews())
        assertTrue("An unchanged order must perform no moves", moves.movedChildren.isEmpty())
        assertRetainedEditor(editor)
    }

    @Test @Config(sdk = [28, 35], shadows = [RowMoveShadow::class, RowLayoutShadow::class])
    fun mixedRowInsertionRemovalAndPermutationKeepsEditor() {
        val editor = retainedRowEditor()
        val first = rows.getChildAt(0)
        val last = rows.getChildAt(2)
        val moves = Shadow.extract<RowMoveShadow>(rows).apply { observing = true }

        bindTestRows(listOf("last", "new", "draft"))
        assertEquals(listOf("text:last", "text:new", "draft"), rowViews().map { it.tag })
        assertSame(last, rows.getChildAt(0))
        assertSame(editor, rows.getChildAt(2))
        assertNull(first.parent)
        assertTrue("A genuine survivor permutation must exercise the real move path",
            moves.movedChildren.any { it === editor || it === last })
        await("The mixed update must finish natural layout") { !rows.isLayoutRequested && rows.isLaidOut }
        assertRetainedEditor(editor)

        val settled = rowViews()
        moves.movedChildren.clear()
        bindTestRows(listOf("last", "new", "draft"))
        assertEquals(settled, rowViews())
        assertTrue("An unchanged order must perform no moves", moves.movedChildren.isEmpty())
        assertRetainedEditor(editor)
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
