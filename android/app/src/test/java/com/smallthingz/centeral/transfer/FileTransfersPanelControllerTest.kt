package com.smallthingz.centeral.transfer

import android.app.Application
import android.graphics.Rect
import android.os.Bundle
import android.os.Looper
import android.view.View
import android.view.ViewGroup
import android.widget.LinearLayout
import android.widget.ScrollView
import androidx.activity.ComponentActivity
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import org.robolectric.annotation.LooperMode
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.text.view.ParagraphView

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, qualifiers = "w400dp-h700dp-mdpi")
@GraphicsMode(GraphicsMode.Mode.NATIVE)
@LooperMode(LooperMode.Mode.PAUSED)
class FileTransfersPanelControllerTest {
    private val owner = TransferOwner("a".repeat(64), 7L, "provider")
    private val peer = TransferRecipient("b".repeat(64), "c".repeat(64))
    private val entry = TransferView(
        id = "session", incoming = false, offer = null, recipient = peer,
        phase = TransferPhase.ReadyToResume, transferredBytes = 0, error = null,
        destinationUri = null, sessionCleanupPending = false, canResolve = false, historicalReceipt = false,
    )

    private inner class Fixture : AutoCloseable {
        val activityController = Robolectric.buildActivity(ComponentActivity::class.java).create()
        val activity = activityController.get()
        val ui = CenteralNativeUi(activity, false)
        val viewport = ScrollView(activity)
        val content = LinearLayout(activity).apply { orientation = LinearLayout.VERTICAL }
        var panel = FileTransfersPanelController(ui)
        val shown = mutableListOf<SubmittedSharedTransfer>()

        init {
            content.addView(panel.view)
            // Leave room to scroll even the last header one pixel past the top.
            content.addView(View(activity), -1, 1000)
            viewport.addView(content)
            activity.setContentView(viewport)
            activityController.start().resume().visible().windowFocusChanged(true)
            draw()
        }

        fun render(current: TransferOwner, submitted: SubmittedSharedTransfer? = null) {
            panel.render(
                snapshot = TransferSnapshot(current, listOf(entry), null, false, canStartTransfer = true),
                recipients = emptyList(), receiptPeers = emptyList(), loadingRecipients = false,
                onRefreshRecipients = {}, onOpenDevices = {}, onOpenPeople = {}, onSelectFile = {},
                onChooseDestination = {}, onAcceptSavedDestination = {}, onDecline = {},
                onCancel = {}, onResume = {}, onResolve = {}, onCloseSession = {},
                submittedTransfer = submitted, onSubmittedTransferShown = { shown.add(it) },
            )
        }

        fun restore(saved: Bundle) {
            content.removeView(panel.view)
            panel.close()
            panel = FileTransfersPanelController(ui, saved)
            content.addView(panel.view, 0)
        }

        fun draw() {
            shadowOf(Looper.getMainLooper()).idle()
            viewport.viewTreeObserver.dispatchOnPreDraw()
        }

        override fun close() {
            panel.close()
            ui.close()
            activityController.pause().stop().destroy()
        }
    }

    private fun View.tree(): Sequence<View> = sequence {
        yield(this@tree)
        if (this@tree is ViewGroup) for (i in 0 until childCount) yieldAll(getChildAt(i).tree())
    }

    @Test fun acknowledgesOnlyTheFullyVisibleHeaderForTheCurrentOwner() = Fixture().use { f ->
        val original = SubmittedSharedTransfer(owner, peer, entry.id)
        val replacement = original.copy(owner = owner.copy(accountGeneration = owner.accountGeneration + 1))
        f.content.visibility = View.INVISIBLE
        f.render(owner, original)
        f.draw()
        assertTrue(f.shown.isEmpty())

        val title = f.panel.view.tree().filterIsInstance<ParagraphView>().single { it.getText() == "Selected file" }
        val header = title.parent as View
        val bounds = Rect(0, 0, header.width, header.height)
        f.content.offsetDescendantRectToMyCoords(header, bounds)
        assertTrue(bounds.height() > 1)
        f.viewport.scrollTo(0, bounds.top + 1)
        f.content.visibility = View.VISIBLE
        f.draw()
        val clipped = Rect()
        assertTrue(header.getLocalVisibleRect(clipped))
        assertEquals(1, clipped.top)
        assertTrue(f.shown.isEmpty())

        f.viewport.scrollTo(0, bounds.top)
        f.draw()
        assertEquals(listOf(original), f.shown)

        f.content.visibility = View.INVISIBLE
        f.render(owner, original)
        f.render(replacement.owner, original)
        f.content.visibility = View.VISIBLE
        f.draw()
        assertEquals(listOf(original), f.shown)

        f.render(replacement.owner, replacement)
        f.draw()
        assertEquals(listOf(original, replacement), f.shown)
    }

    @Test fun restoresOpenHistoryIdentityOnlyForItsOriginalProviderGeneration() = Fixture().use { f ->
        fun hasIdentity() = f.panel.view.tree().filterIsInstance<ParagraphView>().any {
            it.getText() == "Account\n${peer.accountId}\nDevice\n${peer.deviceId}"
        }

        f.render(owner)
        f.draw()
        assertFalse(hasIdentity())
        val details = f.panel.view.tree().filterIsInstance<NativeMaterialButtonView>()
            .single { it.label.getText() == "Identity details" }
        assertTrue(details.performClick())
        assertTrue(hasIdentity())
        val saved = f.panel.save()

        f.restore(saved)
        f.render(owner)
        f.draw()
        assertTrue(hasIdentity())

        f.restore(saved)
        f.render(owner.copy(providerGeneration = "new-provider"))
        f.draw()
        assertFalse(hasIdentity())
    }
}
