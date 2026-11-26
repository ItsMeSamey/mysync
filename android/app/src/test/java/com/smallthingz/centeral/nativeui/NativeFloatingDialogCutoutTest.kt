package com.smallthingz.centeral.nativeui

import android.app.Application
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Rect
import android.os.Build
import android.os.Looper
import android.view.View
import android.view.WindowManager.LayoutParams
import android.widget.TextView
import androidx.activity.ComponentActivity
import java.time.Duration
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.LooperMode
import org.robolectric.shadows.ShadowChoreographer
import smallthingz.ui.components.NativeFloatingDialog
import smallthingz.ui.components.NativeFloatingDialogContent

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [28, 35], manifest = Config.NONE, application = Application::class)
@LooperMode(LooperMode.Mode.PAUSED)
class NativeFloatingDialogCutoutTest {
    @Test
    fun shownDialogUsesSupportedCutoutModeAndDismisses() {
        val interval = Duration.ofMillis(16)
        val main = shadowOf(Looper.getMainLooper())
        fun awaitFrame(message: String, ready: () -> Boolean) {
            repeat(120) {
                main.idleFor(interval)
                if (ready()) return
            }
            throw AssertionError(message)
        }

        val paused = ShadowChoreographer.isPaused()
        val delay = ShadowChoreographer.getFrameDelay()
        // Robolectric's window session reads this flag when each window is added.
        val visibleKey = "robolectric.areWindowsMarkedVisible"
        val previousVisibility = System.setProperty(visibleKey, "true")
        try {
            ShadowChoreographer.setPaused(true)
            ShadowChoreographer.setFrameDelay(interval)
            Robolectric.buildActivity(ComponentActivity::class.java).use { controller ->
                val activity = controller.create().get()
                val anchor = View(activity)
                activity.setContentView(anchor)
                controller.start().resume().visible()
                awaitFrame("Activity anchor did not receive a visible layout") {
                    anchor.isAttachedToWindow && anchor.windowVisibility == View.VISIBLE &&
                        anchor.width > 0 && anchor.height > 0
                }

                var bodyDrawn = false
                var dismissals = 0
                lateinit var body: TextView
                lateinit var dialog: NativeFloatingDialog
                dialog = NativeFloatingDialog(anchor, activity.resources.displayMetrics.density, onDismiss = {
                    dismissals++
                    dialog.dismiss()
                }) { context, _, _ ->
                    body = object : TextView(context) {
                        override fun onDraw(canvas: Canvas) {
                            super.onDraw(canvas)
                            bodyDrawn = true
                        }
                    }.apply { text = "Account details" }
                    NativeFloatingDialogContent(body, bindWindowAccessibility = {}, dispose = {})
                }
                try {
                    dialog.show()
                    val decor = requireNotNull(dialog.window).decorView
                    awaitFrame("Floating dialog body did not finish its visible entry") {
                        decor.isAttachedToWindow && body.isShown && body.windowVisibility == View.VISIBLE &&
                            body.isLaidOut && body.alpha == 1f && body.translationY == 0f &&
                            body.getGlobalVisibleRect(Rect())
                    }
                    assertTrue(dialog.isShowing)
                    assertSame(decor, body.rootView)
                    assertEquals("Account details", requireNotNull(body.layout).text.toString())
                    val frame = Bitmap.createBitmap(decor.width, decor.height, Bitmap.Config.ARGB_8888)
                    try {
                        bodyDrawn = false
                        decor.draw(Canvas(frame))
                        assertTrue("Attached window draws the dialog text", bodyDrawn)
                    } finally {
                        frame.recycle()
                    }
                    val expected = if (Build.VERSION.SDK_INT == 28) {
                        LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES
                    } else {
                        LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_ALWAYS
                    }
                    assertEquals(expected, (decor.layoutParams as LayoutParams).layoutInDisplayCutoutMode)

                    assertEquals(0, dismissals)
                    dialog.requestDismiss()
                    awaitFrame("Floating dialog did not detach after dismissal") { !decor.isAttachedToWindow }
                    assertFalse(body.isAttachedToWindow)
                    assertFalse(dialog.isShowing)
                    assertEquals(1, dismissals)
                } finally {
                    dialog.dismiss()
                }
            }
        } finally {
            ShadowChoreographer.setFrameDelay(delay)
            ShadowChoreographer.setPaused(paused)
            if (previousVisibility == null) System.clearProperty(visibleKey)
            else System.setProperty(visibleKey, previousVisibility)
        }
    }
}
