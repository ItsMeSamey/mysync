package com.smallthingz.centeral

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.os.Looper
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import java.time.Duration

@RunWith(RobolectricTestRunner::class)
class DeviceInviteClipboardTest {
    private val context: Context
        get() = RuntimeEnvironment.getApplication()

    private val clipboard: ClipboardManager
        get() = context.getSystemService(ClipboardManager::class.java)

    @Test
    @Config(sdk = [29, 35])
    fun invitationCopyChecksExpiryAndOwnershipThenExpiresOnlyTheLatestSensitiveCopy() {
        val payload = "synthetic invitation payload"
        val expiresAt = System.currentTimeMillis() + 900_000L
        val looper = shadowOf(Looper.getMainLooper())
        var current = true
        val copy = { copyDeviceInvite(context, payload, expiresAt, isCurrent = { current }) }

        clipboard.setPrimaryClip(ClipData.newPlainText("Existing clipboard", "preserved synthetic text"))
        assertFalse(copyDeviceInvite(context, payload, expiresAt, isCurrent = { current }, now = expiresAt))
        assertFalse(copyDeviceInvite(context, payload, expiresAt, isCurrent = { current }, now = expiresAt + 1L))
        assertEquals("preserved synthetic text", clipboard.primaryClip?.getItemAt(0)?.text.toString())
        assertEquals("Existing clipboard", clipboard.primaryClip?.description?.label.toString())

        assertTrue(copy())
        val first = requireNotNull(clipboard.primaryClip)
        assertEquals(payload, first.getItemAt(0).text.toString())
        assertEquals("Centeral device invitation", first.description.label.toString())
        assertTrue(first.description.extras?.getBoolean("android.content.extra.IS_SENSITIVE") == true)

        looper.idleFor(Duration.ofSeconds(30))
        assertTrue(copy())
        looper.idleFor(Duration.ofSeconds(30))
        assertEquals(payload, clipboard.primaryClip?.getItemAt(0)?.text.toString())
        looper.idleFor(Duration.ofSeconds(30))
        assertNull(clipboard.primaryClip)

        assertTrue(copy())
        // Identical text from a different owner must also survive our delayed cleanup.
        clipboard.setPrimaryClip(ClipData.newPlainText("Another app", payload))
        looper.idleFor(Duration.ofSeconds(60))
        assertEquals(payload, clipboard.primaryClip?.getItemAt(0)?.text.toString())
        assertEquals("Another app", clipboard.primaryClip?.description?.label.toString())

        // A callback captured while the invitation was current must recheck at dispatch.
        current = false
        assertFalse(copy())
        assertEquals(payload, clipboard.primaryClip?.getItemAt(0)?.text.toString())
        assertEquals("Another app", clipboard.primaryClip?.description?.label.toString())
    }

    @Test
    @Config(sdk = [28])
    fun legacyAndroidRejectsInvitationCopyWithoutChangingTheClipboard() {
        clipboard.setPrimaryClip(ClipData.newPlainText("Existing clipboard", "preserved synthetic text"))
        assertFalse(
            copyDeviceInvite(context, "synthetic invitation", System.currentTimeMillis() + 900_000L, isCurrent = { true }),
        )
        assertEquals("preserved synthetic text", clipboard.primaryClip?.getItemAt(0)?.text.toString())
        assertEquals("Existing clipboard", clipboard.primaryClip?.description?.label.toString())
    }
}
