package com.smallthingz.centeral.transfer

import android.app.Application
import android.app.Dialog
import android.net.Uri
import android.os.Bundle
import android.os.Looper
import android.view.View
import android.view.ViewGroup
import android.widget.FrameLayout
import androidx.activity.ComponentActivity
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import androidx.lifecycle.Lifecycle
import java.util.concurrent.TimeUnit
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import org.robolectric.annotation.LooperMode
import org.robolectric.shadows.ShadowDialog
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.text.view.ParagraphView

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
@LooperMode(LooperMode.Mode.PAUSED)
class NativeSharedFileReviewHostTest {
    @get:Rule val transferRuntime = IdleTransferRuntimeRule()

    private val account = "a".repeat(64)
    private val first = SharedFileSource(Uri.parse("content://owned.share.fixture/item"))
    private val second = SharedFileSource(Uri.parse("content://owned.share.fixture/second"))

    private inner class Fixture : AutoCloseable {
        val controller = Robolectric.buildActivity(ComponentActivity::class.java).create()
        val activity = controller.get()
        val inbox = SharedFileInbox()
        lateinit var shared: SharedFileActivity
        lateinit var nativeUi: CenteralNativeUi
        private val root = FrameLayout(activity)
        lateinit var host: NativeSharedFileReviewHost
        var openedSend = 0

        fun start() {
            shared = SharedFileActivity.attach(activity, null, inbox = inbox)
            nativeUi = CenteralNativeUi(activity, false)
            host = NativeSharedFileReviewHost(nativeUi, shared)
            root.addView(host.view)
            activity.setContentView(root)
            nativeUi.bindWindow(root)
            controller.start().resume().visible()
            val decor = activity.window.decorView
            for (frame in 0 until 120) {
                if (decor.isAttachedToWindow && decor.parent != null && root.isAttachedToWindow) break
                shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
            }
            check(decor.isAttachedToWindow && decor.parent != null && root.isAttachedToWindow) {
                "Share review activity failed to attach before keyboard focus"
            }
            controller.windowFocusChanged(true)
        }

        fun bind(visible: Boolean = true, accountId: String? = account, generation: Long = 7L) {
            host.bind(visible, accountId, generation, true, { it }, { it.deviceId }, { openedSend++ })
            idle()
        }

        fun restore(saved: Bundle, initialAccount: String? = account) {
            host.close()
            root.removeView(host.view)
            host = NativeSharedFileReviewHost(nativeUi, shared, saved)
            root.addView(host.view)
            bind(accountId = initialAccount)
        }

        fun slot() = inbox.snapshot(shared.owner).slot

        override fun close() {
            var failure: Throwable? = null
            fun release(block: () -> Unit) {
                try { block() } catch (next: Throwable) {
                    failure?.addSuppressed(next) ?: run { failure = next }
                }
            }
            if (::host.isInitialized) release { host.close() }
            if (::nativeUi.isInitialized) release { nativeUi.close() }
            release { activity.finish() }
            if (::shared.isInitialized) {
                release { shared.finish() }
                release { shared.destroy() }
            }
            if (activity.lifecycle.currentState == Lifecycle.State.RESUMED) release { controller.pause() }
            if (activity.lifecycle.currentState.isAtLeast(Lifecycle.State.STARTED)) release { controller.stop() }
            release { controller.destroy() }
            failure?.let { throw it }
        }
    }

    private fun withFixture(test: (Fixture) -> Unit) = Fixture().use {
        it.start()
        test(it)
    }

    private fun idle() = shadowOf(Looper.getMainLooper()).idle()

    private fun View.tree(): Sequence<View> = sequence {
        yield(this@tree)
        val group = this@tree as? ViewGroup ?: return@sequence
        for (i in 0 until group.childCount) yieldAll(group.getChildAt(i).tree())
    }

    private fun View.hasText(value: String) =
        tree().filterIsInstance<ParagraphView>().any { it.getText() == value }

    private fun View.button(label: String) =
        tree().filterIsInstance<NativeMaterialButtonView>().single { it.label.getText() == label }

    private fun click(view: View) {
        assertTrue(view.isEnabled)
        assertTrue(view.performClick())
        idle()
    }

    private fun showingDialog(): Dialog? = ShadowDialog.getLatestDialog()?.takeIf { it.isShowing }

    @Test fun hiddenReviewClosesSilentlyAndLoggedOutDismissTargetsTheWaitingBatch() = withFixture { f ->
        val id = f.inbox.receiveMultiple(f.shared.owner, listOf(first, second), null)
        f.bind()
        click(f.host.view.button("Review file"))
        val sheet = requireNotNull(showingDialog())
        assertFalse(requireNotNull(sheet.window).decorView.button("Send").isEnabled)

        f.bind(visible = false)
        assertFalse(sheet.isShowing)
        assertFalse(f.host.onBack())
        assertEquals(View.GONE, f.host.view.visibility)
        assertEquals(id, f.slot()?.id)
        assertEquals(SharedFilePhase.Pending, f.slot()?.phase)

        f.bind(accountId = null)
        assertNull(showingDialog())
        assertTrue(f.host.view.hasText("Shared files are waiting. Sign in to review them and choose a recipient."))
        click(f.host.view.button("Dismiss"))
        assertNull(f.slot())
        assertEquals(View.GONE, f.host.view.visibility)
        assertEquals(0, f.openedSend)
    }

    @Test fun restoredOpenReviewBelongsOnlyToTheOriginalClaim() = withFixture { f ->
        val original = f.inbox.receive(f.shared.owner, first, null)
        f.bind()
        click(f.host.view.button("Review file"))
        val originalSheet = requireNotNull(showingDialog())
        val saved = Bundle().also(f.host::save)

        f.restore(saved, initialAccount = null)
        assertNull(showingDialog())
        assertTrue(f.host.view.hasText("A file is waiting. Sign in to review it and choose a recipient."))
        val duringBootstrap = Bundle().also(f.host::save)
        f.restore(duringBootstrap, initialAccount = null)
        f.bind(accountId = null, generation = 0L)
        assertNull(showingDialog())
        f.bind()
        val restoredSheet = requireNotNull(showingDialog())
        assertNotSame(originalSheet, restoredSheet)
        assertFalse(originalSheet.isShowing)
        assertEquals(original, f.slot()?.id)
        val cancel = requireNotNull(restoredSheet.window).decorView.button("Cancel")
        click(cancel)
        assertFalse(restoredSheet.isShowing)
        assertNull(f.slot())

        val replacement = f.inbox.receive(f.shared.owner, second, null)
        assertNotEquals(original, replacement)
        f.restore(saved, initialAccount = null)
        f.bind()
        assertNull(showingDialog())
        assertFalse(f.host.onBack())
        assertTrue(f.host.view.button("Review file").isEnabled)
        assertEquals(replacement, f.slot()?.id)
        assertEquals(listOf(second), f.slot()?.sources)
        assertNull(f.slot()?.recipient)
        assertEquals(0, f.openedSend)
    }

    @Test fun differentAuthenticatedOwnerConsumesPendingRestoreWithoutReopening() = withFixture { f ->
        val claim = f.inbox.receive(f.shared.owner, first, null)
        f.bind()
        click(f.host.view.button("Review file"))
        val saved = Bundle().also(f.host::save)
        for ((id, generation) in listOf(account to 8L, "b".repeat(64) to 7L)) {
            f.restore(saved, initialAccount = null)
            f.bind(accountId = id, generation = generation)
            assertNull(showingDialog())
            f.bind()
            assertNull(showingDialog())
            assertEquals(claim, f.slot()?.id)
            assertNull(f.slot()?.recipient)
        }
    }
}
