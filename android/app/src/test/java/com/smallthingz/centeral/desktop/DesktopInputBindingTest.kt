package com.smallthingz.centeral.desktop

import android.content.Context
import android.view.InputDevice
import android.view.MotionEvent
import android.view.SurfaceView
import android.view.inputmethod.EditorInfo
import android.widget.FrameLayout
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class DesktopInputBindingTest {
    private class TrackingParent(context: Context) : FrameLayout(context) {
        var disallowed = false
        override fun requestDisallowInterceptTouchEvent(disallowIntercept: Boolean) {
            disallowed = disallowIntercept
            super.requestDisallowInterceptTouchEvent(disallowIntercept)
        }
    }

    private class Fixture {
        val context = RuntimeEnvironment.getApplication()
        val parent = TrackingParent(context)
        val view = SurfaceView(context)
        val owner = DesktopStreamOwner("account", 1, "desktop", 2)
        val events = mutableListOf<DesktopInputEvent>()
        var rejectedEvent: DesktopInputEvent? = null
        var transportFailures = 0
        val input = DesktopRemoteInput(owner, DesktopInputSink { _, event ->
            if (event == rejectedEvent) {
                rejectedEvent = null
                false
            } else {
                events.add(event)
                true
            }
        }, {}, { transportFailures++ })
        var touchMode = DesktopTouchMode.LeftClick
        val binding: DesktopInputBinding
        init {
            parent.addView(view, FrameLayout.LayoutParams(1000, 1000))
            parent.layout(0, 0, 1000, 1000)
            view.layout(0, 0, 1000, 1000)
            input.updateContext(owner, true, true)
            input.setFocused(true)
            check(input.resume(owner))
            binding = DesktopInputBinding(view, input, touchMode = { touchMode }) { 1000 to 500 }
        }
        fun touch(action: Int, x: Float, y: Float): Boolean {
            val event = MotionEvent.obtain(1L, 2L, action, x, y, 0)
            return try { view.dispatchTouchEvent(event) } finally { event.recycle() }
        }
        fun twoPointers(action: Int): Boolean {
            val properties = Array(2) { id -> MotionEvent.PointerProperties().apply {
                this.id = id
                toolType = MotionEvent.TOOL_TYPE_FINGER
            } }
            val coordinates = Array(2) { id -> MotionEvent.PointerCoords().apply {
                x = 500f + id * 50f
                y = 500f
                pressure = 1f
                size = 1f
            } }
            val event = MotionEvent.obtain(1L, 2L, action, 2, properties, coordinates,
                0, 0, 1f, 1f, 0, 0, InputDevice.SOURCE_TOUCHSCREEN, 0)
            return try { view.dispatchTouchEvent(event) } finally { event.recycle() }
        }
    }

    @Test fun admittedDragOwnsInterceptionAndReleasesOutsideImage() {
        val f = Fixture()
        try {
            assertTrue(f.touch(MotionEvent.ACTION_DOWN, 500f, 500f))
            assertTrue(f.parent.disallowed)
            assertTrue(f.touch(MotionEvent.ACTION_MOVE, 10f, 10f))
            assertTrue(f.touch(MotionEvent.ACTION_UP, 10f, 10f))
            assertFalse(f.parent.disallowed)
            assertEquals(
                listOf(
                    DesktopInputEvent.PointerButton(DesktopPointerButton.Left, DesktopInputEdge.Pressed),
                    DesktopInputEvent.PointerButton(DesktopPointerButton.Left, DesktopInputEdge.Released),
                ),
                f.events.filterIsInstance<DesktopInputEvent.PointerButton>(),
            )
        } finally { f.binding.close() }
    }

    @Test fun contextPauseClearsGestureEvenWithoutViewFocusCallback() {
        val f = Fixture()
        try {
            f.touch(MotionEvent.ACTION_DOWN, 500f, 500f)
            assertTrue(f.parent.disallowed)
            f.input.updateContext(f.owner, false, true)
            assertFalse(f.parent.disallowed)
            assertFalse(f.input.isActive())
            assertEquals(1, f.events.count { it == DesktopInputEvent.ReleaseAll })
        } finally { f.binding.close() }
    }

    @Test fun cancelReleasesAndRequiresExplicitResume() {
        val f = Fixture()
        try {
            f.touch(MotionEvent.ACTION_DOWN, 500f, 500f)
            assertTrue(f.touch(MotionEvent.ACTION_CANCEL, 500f, 500f))
            assertFalse(f.parent.disallowed)
            assertFalse(f.input.isActive())
            assertEquals(1, f.events.count { it == DesktopInputEvent.ReleaseAll })
            f.input.setFocused(true)
            assertFalse(f.input.isActive())
        } finally { f.binding.close() }
    }

    @Test fun mouseHoverKeepsImeDraftLocalUntilActualPointerPress() {
        val view = object : DesktopInputSurfaceView(RuntimeEnvironment.getApplication()) {
            override fun hasFocus() = true
            override fun hasWindowFocus() = true
        }
        view.layout(0, 0, 1000, 1000)
        val owner = DesktopStreamOwner("account", 1, "desktop", 2)
        val observed = mutableListOf<DesktopInputEvent>()
        val input = DesktopRemoteInput(owner, object : DesktopInputSink {
            override fun trySend(owner: DesktopStreamOwner, event: DesktopInputEvent): Boolean {
                observed.add(event)
                return true
            }
            override fun trySendBatch(owner: DesktopStreamOwner, events: List<DesktopInputEvent>): Boolean {
                observed.addAll(events)
                return true
            }
        }, {}, {})
        input.updateCapabilities(true, true)
        input.updateContext(owner, true, true)
        input.setFocused(true)
        assertTrue(input.resume(owner))
        view.bindInput(input)
        val binding = DesktopInputBinding(view, input) { 1000 to 500 }
        val connection = view.onCreateInputConnection(EditorInfo())!!
        try {
            assertTrue(connection.setComposingText("unfinished", 1))
            for (action in listOf(MotionEvent.ACTION_HOVER_MOVE, MotionEvent.ACTION_SCROLL)) {
                val motion = MotionEvent.obtain(1L, 2L, action, 500f, 500f, 0)
                motion.source = InputDevice.SOURCE_MOUSE
                try { assertTrue(view.dispatchGenericMotionEvent(motion)) } finally { motion.recycle() }
            }
            assertTrue(observed.none { it is DesktopInputEvent.CommittedText })
            val press = MotionEvent.obtain(1L, 3L, MotionEvent.ACTION_DOWN, 500f, 500f, 0)
            try { assertTrue(view.dispatchTouchEvent(press)) } finally { press.recycle() }
            val committed = observed.indexOf(DesktopInputEvent.CommittedText("unfinished"))
            val pressed = observed.indexOf(DesktopInputEvent.PointerButton(DesktopPointerButton.Left, DesktopInputEdge.Pressed))
            assertTrue(committed >= 0 && pressed > committed)
            assertEquals(1, observed.count { it is DesktopInputEvent.CommittedText })
        } finally {
            connection.closeConnection()
            binding.close()
            view.bindInput(null)
        }
    }
    @Test fun rightTouchCapturesModeAndReleasesOutsideImage() {
        val f = Fixture()
        try {
            f.touchMode = DesktopTouchMode.RightClick
            assertTrue(f.touch(MotionEvent.ACTION_DOWN, 500f, 500f))
            assertTrue(f.parent.disallowed)
            f.touchMode = DesktopTouchMode.LeftClick
            assertTrue(f.touch(MotionEvent.ACTION_UP, 10f, 10f))
            assertFalse(f.parent.disallowed)
            assertEquals(listOf(
                DesktopInputEvent.PointerButton(DesktopPointerButton.Right, DesktopInputEdge.Pressed),
                DesktopInputEvent.PointerButton(DesktopPointerButton.Right, DesktopInputEdge.Released),
            ), f.events.filterIsInstance<DesktopInputEvent.PointerButton>())
            assertEquals(listOf(DesktopInputEvent.PointerMove(32800, 32833)),
                f.events.filterIsInstance<DesktopInputEvent.PointerMove>())
        } finally { f.binding.close() }
    }

    @Test fun scrollTouchAnchorsOnceAndAccumulatesDensityIndependentDragWithoutButtons() {
        val f = Fixture()
        try {
            f.touchMode = DesktopTouchMode.Scroll
            val step = 48f * f.view.resources.displayMetrics.density
            assertTrue(f.touch(MotionEvent.ACTION_DOWN, 500f, 500f))
            f.touchMode = DesktopTouchMode.LeftClick
            assertTrue(f.touch(MotionEvent.ACTION_MOVE, 500f + step / 2, 500f - step / 2))
            assertTrue(f.events.none { it is DesktopInputEvent.Scroll })
            assertTrue(f.touch(MotionEvent.ACTION_MOVE, 500f + step, 500f - step))
            assertEquals(listOf(
                DesktopInputEvent.Scroll(DesktopScrollAxis.Horizontal, -1),
                DesktopInputEvent.Scroll(DesktopScrollAxis.Vertical, 1),
            ), f.events.filterIsInstance<DesktopInputEvent.Scroll>())
            assertTrue(f.touch(MotionEvent.ACTION_UP, 500f + step, 500f - step))
            assertFalse(f.parent.disallowed)
            assertEquals(1, f.events.count { it is DesktopInputEvent.PointerMove })
            assertTrue(f.events.none { it is DesktopInputEvent.PointerButton })
        } finally { f.binding.close() }
    }

    @Test fun rightTouchCancelAndFocusLossReleaseAndBlockFurtherEvents() {
        for (cancel in listOf(true, false)) {
            val f = Fixture()
            try {
                f.touchMode = DesktopTouchMode.RightClick
                assertTrue(f.touch(MotionEvent.ACTION_DOWN, 500f, 500f))
                if (cancel) assertTrue(f.touch(MotionEvent.ACTION_CANCEL, 500f, 500f))
                else f.view.onFocusChangeListener!!.onFocusChange(f.view, false)
                assertFalse(f.input.isActive())
                assertFalse(f.parent.disallowed)
                assertEquals(1, f.events.count { it == DesktopInputEvent.ReleaseAll })
                val stopped = f.events.toList()
                f.touch(MotionEvent.ACTION_MOVE, 550f, 500f)
                f.touch(MotionEvent.ACTION_UP, 550f, 500f)
                f.touch(MotionEvent.ACTION_DOWN, 500f, 500f)
                assertEquals(stopped, f.events)
            } finally { f.binding.close() }
        }
    }

    @Test fun scrollPauseClearsFractionalMotionAndRequiresExplicitResume() {
        val f = Fixture()
        try {
            f.touchMode = DesktopTouchMode.Scroll
            val step = 48f * f.view.resources.displayMetrics.density
            f.touch(MotionEvent.ACTION_DOWN, 500f, 500f)
            f.touch(MotionEvent.ACTION_MOVE, 500f, 500f - step / 2)
            f.input.setFocused(false)
            assertFalse(f.parent.disallowed)
            assertEquals(1, f.events.count { it == DesktopInputEvent.ReleaseAll })
            val stopped = f.events.toList()
            f.touch(MotionEvent.ACTION_MOVE, 500f, 500f - step)
            assertEquals(stopped, f.events)
            f.input.setFocused(true)
            assertFalse(f.input.isActive())
            assertTrue(f.input.resume(f.owner))
            f.touch(MotionEvent.ACTION_DOWN, 500f, 500f)
            f.touch(MotionEvent.ACTION_MOVE, 500f, 500f - step / 2)
            assertTrue(f.events.none { it is DesktopInputEvent.Scroll })
            assertTrue(f.events.none { it is DesktopInputEvent.PointerButton })
        } finally { f.binding.close() }
    }

    @Test fun touchModesNeverSendWithoutPermissionOrInLetterbox() {
        for (mode in DesktopTouchMode.entries) {
            val f = Fixture()
            try {
                f.touchMode = mode
                val before = f.events.toList()
                f.touch(MotionEvent.ACTION_DOWN, 10f, 10f)
                f.touch(MotionEvent.ACTION_MOVE, 20f, 20f)
                f.touch(MotionEvent.ACTION_UP, 20f, 20f)
                assertEquals(before, f.events)
                assertFalse(f.parent.disallowed)
                f.input.updateContext(f.owner, true, false)
                val paused = f.events.toList()
                f.touch(MotionEvent.ACTION_DOWN, 500f, 500f)
                f.touch(MotionEvent.ACTION_MOVE, 550f, 450f)
                f.touch(MotionEvent.ACTION_UP, 550f, 450f)
                assertEquals(paused, f.events)
                assertFalse(f.parent.disallowed)
            } finally { f.binding.close() }
        }
    }

    @Test fun scrollTouchKeepsImeDraftLocalUntilRightPress() {
        val view = object : DesktopInputSurfaceView(RuntimeEnvironment.getApplication()) {
            override fun hasFocus() = true
            override fun hasWindowFocus() = true
        }
        view.layout(0, 0, 1000, 1000)
        val owner = DesktopStreamOwner("account", 1, "desktop", 2)
        val observed = mutableListOf<DesktopInputEvent>()
        val input = DesktopRemoteInput(owner, object : DesktopInputSink {
            override fun trySend(owner: DesktopStreamOwner, event: DesktopInputEvent): Boolean {
                observed.add(event)
                return true
            }
            override fun trySendBatch(owner: DesktopStreamOwner, events: List<DesktopInputEvent>): Boolean {
                observed.addAll(events)
                return true
            }
        }, {}, {})
        input.updateCapabilities(true, true)
        input.updateContext(owner, true, true)
        input.setFocused(true)
        assertTrue(input.resume(owner))
        view.bindInput(input)
        var mode = DesktopTouchMode.Scroll
        val binding = DesktopInputBinding(view, input, touchMode = { mode }) { 1000 to 500 }
        val connection = view.onCreateInputConnection(EditorInfo())!!
        try {
            assertTrue(connection.setComposingText("unfinished", 1))
            for ((action, y) in listOf(MotionEvent.ACTION_DOWN to 500f,
                MotionEvent.ACTION_MOVE to 450f, MotionEvent.ACTION_UP to 450f)) {
                val motion = MotionEvent.obtain(1L, 2L, action, 500f, y, 0)
                try { assertTrue(view.dispatchTouchEvent(motion)) } finally { motion.recycle() }
            }
            assertTrue(observed.none { it is DesktopInputEvent.CommittedText })
            assertTrue(observed.none { it is DesktopInputEvent.PointerButton })
            mode = DesktopTouchMode.RightClick
            val press = MotionEvent.obtain(1L, 3L, MotionEvent.ACTION_DOWN, 500f, 500f, 0)
            try { assertTrue(view.dispatchTouchEvent(press)) } finally { press.recycle() }
            val committed = observed.indexOf(DesktopInputEvent.CommittedText("unfinished"))
            val pressed = observed.indexOf(DesktopInputEvent.PointerButton(DesktopPointerButton.Right, DesktopInputEdge.Pressed))
            assertTrue(committed >= 0 && pressed > committed)
            assertEquals(1, observed.count { it is DesktopInputEvent.CommittedText })
        } finally {
            connection.closeConnection()
            binding.close()
            view.bindInput(null)
        }
    }
    @Test fun extraPointerCannotReleaseOrChangeCapturedRightButton() {
        val f = Fixture()
        try {
            f.touchMode = DesktopTouchMode.RightClick
            assertTrue(f.touch(MotionEvent.ACTION_DOWN, 500f, 500f))
            assertTrue(f.twoPointers(MotionEvent.ACTION_POINTER_DOWN or
                (1 shl MotionEvent.ACTION_POINTER_INDEX_SHIFT)))
            f.touchMode = DesktopTouchMode.Scroll
            assertTrue(f.twoPointers(MotionEvent.ACTION_POINTER_UP or
                (1 shl MotionEvent.ACTION_POINTER_INDEX_SHIFT)))
            assertTrue(f.parent.disallowed)
            assertEquals(listOf(
                DesktopInputEvent.PointerButton(DesktopPointerButton.Right, DesktopInputEdge.Pressed),
            ), f.events.filterIsInstance<DesktopInputEvent.PointerButton>())
            assertTrue(f.touch(MotionEvent.ACTION_UP, 500f, 500f))
            assertEquals(listOf(
                DesktopInputEvent.PointerButton(DesktopPointerButton.Right, DesktopInputEdge.Pressed),
                DesktopInputEvent.PointerButton(DesktopPointerButton.Right, DesktopInputEdge.Released),
            ), f.events.filterIsInstance<DesktopInputEvent.PointerButton>())
            assertTrue(f.events.none { it is DesktopInputEvent.Scroll })
            assertFalse(f.parent.disallowed)
        } finally { f.binding.close() }
    }

    @Test fun failedRightPressOrScrollDeliveryRetiresControlAndReleasesOnce() {
        for (mode in listOf(DesktopTouchMode.RightClick, DesktopTouchMode.Scroll)) {
            val f = Fixture()
            try {
                f.touchMode = mode
                f.rejectedEvent = if (mode == DesktopTouchMode.RightClick)
                    DesktopInputEvent.PointerButton(DesktopPointerButton.Right, DesktopInputEdge.Pressed)
                    else DesktopInputEvent.Scroll(DesktopScrollAxis.Vertical, 1)
                f.touch(MotionEvent.ACTION_DOWN, 500f, 500f)
                if (mode == DesktopTouchMode.Scroll) {
                    val step = 48f * f.view.resources.displayMetrics.density
                    f.touch(MotionEvent.ACTION_MOVE, 500f, 500f - step)
                }
                assertNull(f.rejectedEvent)
                assertEquals(1, f.transportFailures)
                assertFalse(f.input.isActive())
                assertFalse(f.parent.disallowed)
                assertEquals(1, f.events.count { it == DesktopInputEvent.ReleaseAll })
                val retired = f.events.toList()
                f.touch(MotionEvent.ACTION_UP, 500f, 450f)
                f.touch(MotionEvent.ACTION_DOWN, 500f, 500f)
                f.touch(MotionEvent.ACTION_MOVE, 550f, 450f)
                assertEquals(retired, f.events)
                assertFalse(f.input.resume(f.owner))
            } finally { f.binding.close() }
        }
    }

}
