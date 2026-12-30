package com.smallthingz.centeral

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.os.Looper
import android.view.View
import android.widget.FrameLayout
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.TextView
import kotlin.math.roundToInt
import org.json.JSONObject
import org.junit.Assert.assertNotSame
import org.junit.Assert.assertSame
import org.robolectric.shadows.ShadowDialog
import smallthingz.ui.components.NativeActionSheet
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
    @Config(sdk = [35], application = android.app.Application::class, qualifiers = "w480dp-h800dp-mdpi")
    @org.robolectric.annotation.LooperMode(org.robolectric.annotation.LooperMode.Mode.PAUSED)
    @org.robolectric.annotation.GraphicsMode(org.robolectric.annotation.GraphicsMode.Mode.NATIVE)
    fun mountedInviteKeepsOnlyTheLiveQrToCodeGap() {
        for (scale in listOf(1f, 2f)) NativeLocalUiFixture(480, 800, scale).use { fixture ->
            fixture.mount(FrameLayout(fixture.activity))
            val identity = Identity(true, "fixture")
            AccountOperationOwner(bootstrap = { error("unexpected bootstrap") }, signedOut = Identity(false),
                dispatch = { it() }).use { owner ->
                MainRootSensitiveDialogs(fixture.activity, fixture.ui, owner, Any(),
                    transferReady = { false }, exportOwnerCurrent = { false }).use { host ->
                    var current: String? = null
                    fun bind(payload: String?) {
                        current = payload
                        host.bind(identity, payload, false, { current == it }, { error("unexpected dismissal") })
                    }
                    fun shown() = ShadowDialog.getShownDialogs().filterIsInstance<NativeActionSheet>().filter { it.isShowing }
                    fun settle(): NativeActionSheet {
                        val sheet = shown().single()
                        val decor = requireNotNull(sheet.window).decorView
                        var previous: android.graphics.Rect? = null
                        var stable = 0
                        repeat(90) {
                            fixture.layout(decor)
                            fixture.advanceFrame()
                            val box = sheet.contentView.nativeLocalBounds()
                            stable = if (!box.isEmpty && box == previous && decor.nativeLocalBounds().contains(box)) stable + 1 else 0
                            if (stable >= 2) return sheet
                            previous = box
                        }
                        error("Invitation did not settle at fontScale=$scale")
                    }
                    fun qr(sheet: NativeActionSheet) = sheet.contentView.nativeLocalDescendants().filterIsInstance<ImageView>()
                        .single { it.contentDescription == "Device invitation QR code" }
                    fun live(sheet: NativeActionSheet, code: String): TextView {
                        val image = qr(sheet)
                        val value = sheet.contentView.nativeLocalDescendants().filterIsInstance<TextView>().single { it.text.toString() == code }
                        val density = image.resources.displayMetrics.density
                        assertEquals(scale, value.resources.configuration.fontScale, 0f)
                        assertSame(image.parent, value.parent)
                        assertTrue(image.isShown && image.drawable != null && value.isShown)
                        val imageVisible = android.graphics.Rect().also { image.getGlobalVisibleRect(it) }
                        val codeVisible = android.graphics.Rect().also { value.getGlobalVisibleRect(it) }
                        assertTrue("fontScale=$scale QR bounds=${image.nativeLocalBounds()} visible=$imageVisible " +
                            "code bounds=${value.nativeLocalBounds()} visible=$codeVisible sheet=${sheet.contentView.nativeLocalBounds()}",
                            image.nativeLocalFullyVisibleIn(sheet.contentView) && value.nativeLocalFullyVisibleIn(sheet.contentView))
                        assertEquals((220f * density).roundToInt(), image.height)
                        assertEquals((12f * density).roundToInt(), value.nativeLocalBounds().top - image.nativeLocalBounds().bottom)
                        return value
                    }
                    fun expired(sheet: NativeActionSheet) {
                        val image = qr(sheet)
                        val body = image.parent as LinearLayout
                        val notice = body.nativeLocalParagraphs().single { it.getText() == "Expired" }
                        assertEquals(View.GONE, image.visibility)
                        assertNull(image.drawable)
                        val value = body.getChildAt(body.indexOfChild(image) + 1) as TextView
                        assertEquals(View.GONE, value.visibility)
                        assertEquals("", value.text.toString())
                        assertTrue(notice.nativeLocalFullyVisibleIn(sheet.contentView) && notice.isShown)
                        assertEquals("no hidden QR margin before Expired", body.paddingTop, notice.top)
                    }
                    fun payload(code: String, end: Long) = JSONObject().put("code", code).put("expires_at", end).toString()
                    val end = System.currentTimeMillis() + 6000
                    val first = payload("TEST-ONE", end)
                    bind(first)
                    val sheet = settle()
                    val image = qr(sheet)
                    val value = live(sheet, "TEST-ONE")
                    bind(first)
                    assertSame(sheet, settle())
                    assertSame(image, qr(sheet))
                    assertSame(value, live(sheet, "TEST-ONE"))
                    val wallBefore = System.currentTimeMillis()
                    val remaining = end - wallBefore
                    assertTrue(remaining > 0)
                    val uptimeBefore = android.os.SystemClock.uptimeMillis()
                    // App and test use real UTC wall time; Robolectric's paused
                    // main-queue clock advances separately. Wait only for this
                    // exact fixture invitation deadline, bounded monotonically.
                    val waitUntil = System.nanoTime() + Duration.ofMillis(remaining + 1500).toNanos()
                    while (System.currentTimeMillis() < end) {
                        assertTrue("fixture UTC did not reach invitation expiry: end=$end now=${System.currentTimeMillis()}",
                            System.nanoTime() < waitUntil)
                        Thread.sleep(minOf(1000L, end - System.currentTimeMillis()).coerceAtLeast(1L))
                    }
                    assertTrue("wall UTC must reach the actual signed deadline", System.currentTimeMillis() >= end)
                    assertEquals("paused queue must not have advanced during real UTC wait",
                        uptimeBefore, android.os.SystemClock.uptimeMillis())
                    shadowOf(Looper.getMainLooper()).idleFor(Duration.ofMillis(remaining + 1))
                    assertEquals("deliver the original due uptime tick", uptimeBefore + remaining + 1,
                        android.os.SystemClock.uptimeMillis())
                    assertTrue(System.currentTimeMillis() >= end)
                    assertSame(sheet, settle())
                    expired(sheet)
                    bind(null)
                    assertTrue(shown().isEmpty())
                    bind(first)
                    val oldPayload = settle()
                    assertNotSame(sheet, oldPayload)
                    expired(oldPayload)
                    bind(null)
                    bind(payload("TEST-TWO", System.currentTimeMillis() + 6000))
                    val next = settle()
                    assertNotSame(image, qr(next))
                    live(next, "TEST-TWO")
                }
            }
        }
    }

    @Test
    @Config(sdk = [35], application = android.app.Application::class, qualifiers = "w480dp-h800dp-mdpi")
    @org.robolectric.annotation.LooperMode(org.robolectric.annotation.LooperMode.Mode.PAUSED)
    @org.robolectric.annotation.GraphicsMode(org.robolectric.annotation.GraphicsMode.Mode.NATIVE)
    fun nominalViewportContainmentDoesNotAcceptAnActuallyClippedChild() {
        NativeLocalUiFixture(480, 800, 1f).use { fixture ->
            val viewport = FrameLayout(fixture.activity)
            val clip = FrameLayout(fixture.activity).apply { clipChildren = true }
            val item = View(fixture.activity)
            viewport.addView(clip, FrameLayout.LayoutParams(100, 100))
            clip.addView(item, FrameLayout.LayoutParams(60, 60).apply { leftMargin = 40; topMargin = 20 })
            fixture.mount(viewport)
            fixture.layout(fixture.activity.window.decorView)
            assertTrue(item.nativeLocalFullyVisibleIn(viewport))
            item.layoutParams = (item.layoutParams as FrameLayout.LayoutParams).apply { leftMargin = 60 }
            fixture.layout(fixture.activity.window.decorView)
            assertTrue(viewport.nativeLocalBounds().contains(item.nativeLocalBounds()))
            assertFalse(item.nativeLocalFullyVisibleIn(viewport))
        }
    }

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
        assertEquals("MySync device invitation", first.description.label.toString())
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
