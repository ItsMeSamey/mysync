package com.smallthingz.centeral

import android.content.Intent
import android.os.Looper
import org.robolectric.util.ReflectionHelpers
import android.view.View
import android.view.ViewGroup
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.shadows.ShadowDialog
import smallthingz.ui.components.NativeMaterialButtonView

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class ApprovalTest {
    // Model the dialog window focus event the Android window manager sends.
    private fun focusedDialog() = requireNotNull(ShadowDialog.getLatestDialog()).apply {
        shadowOf(Looper.getMainLooper()).idle()
        val decor = window!!.decorView
        val info = ReflectionHelpers.getField<Any>(decor, "mAttachInfo")
        ReflectionHelpers.setField(info, "mHasWindowFocus", true)
        onWindowFocusChanged(true)
    }

    private fun button(view: View, label: String): NativeMaterialButtonView? {
        if (view is NativeMaterialButtonView && view.label.getText() == label) return view
        if (view is ViewGroup) for (index in 0 until view.childCount)
            button(view.getChildAt(index), label)?.let { return it }
        return null
    }

    @Test fun chooserUsesSharedActionsAndRequestsOnlySelectedMode() {
        for (edit in listOf(false, true)) {
            val screen = Robolectric.buildActivity(ChooseFolder::class.java, Intent().putExtra("account", ACCOUNT).putExtra("writable", edit))
            val host = shadowOf(screen.get())
            host.setCallingPackage(APP)
            FolderGrants(screen.get()).allow(installFolderClient(), ACCOUNT, true)
            screen.setup()
            try {
                val dialog = focusedDialog()
                val allow = requireNotNull(button(dialog.window!!.decorView, "Choose folder"))
                assertTrue(allow.performClick())
                assertFalse(dialog.isShowing)
                val picker = host.nextStartedActivityForResult.intent
                assertEquals(Intent.ACTION_OPEN_DOCUMENT_TREE, picker.action)
                assertEquals(edit, picker.flags and Intent.FLAG_GRANT_WRITE_URI_PERMISSION != 0)
            } finally { screen.pause().stop().destroy() }
        }
    }

    @Test fun cancelDoesNotGrantOrLaunch() {
        val screen = Robolectric.buildActivity(ChooseFolder::class.java, Intent().putExtra("account", ACCOUNT))
        val host = shadowOf(screen.get())
        host.setCallingPackage(APP)
        FolderGrants(screen.get()).allow(installFolderClient(), ACCOUNT, true)
        screen.setup()
        try {
            val dialog = focusedDialog()
            assertTrue(requireNotNull(button(dialog.window!!.decorView, "Cancel")).performClick())
            assertTrue(screen.get().isFinishing)
            assertNull(host.nextStartedActivityForResult)
        } finally { screen.pause().stop().destroy() }
    }
}
