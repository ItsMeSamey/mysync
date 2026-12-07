package com.smallthingz.centeral

import android.app.Application
import android.graphics.Rect
import android.os.Looper
import android.os.SystemClock
import android.os.ParcelFileDescriptor
import android.view.View
import android.view.ViewGroup
import android.view.accessibility.AccessibilityNodeInfo
import android.widget.ScrollView
import android.widget.TextView
import androidx.activity.ComponentActivity
import androidx.lifecycle.ViewModelStore
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.network.*
import java.time.Duration
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import org.robolectric.annotation.LooperMode
import org.robolectric.shadows.ShadowChoreographer
import smallthingz.ui.components.NativeButtonTouchTarget
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.text.view.ParagraphView

/** Production failure reporter, retained owner completion and native controls.
 * The pipe substitutes only descriptor ownership: no VpnService, consent, Provider or routes start.
 */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, manifest = Config.NONE, qualifiers = "w480dp-h1200dp-mdpi")
@LooperMode(LooperMode.Mode.PAUSED)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class VpnFailurePresentationTest {
    @Test fun networkNegotiationFailureBeforeInterfaceOffersNewReviewWithoutBlockedClaim() = startupFailure(false)
    @Test fun dnsApprovalFailureBeforeInterfaceOffersNewReviewWithoutBlockedClaim() = startupFailure(true)

    private fun startupFailure(awaitingDns: Boolean) = fixture(
        if (awaitingDns) InternetHostAvailability.Accepting else InternetHostAvailability.Unknown
    ) { f ->
        if (awaitingDns) VpnRun.update(f.slot, VpnStatus.AwaitingDnsApproval("dns-token", listOf("192.0.2.53"), "exit-device"))
        // Simulate a failure at the selected pre-interface phase through the same reporter as runOwned's catch.
        f.slot.recordExitConnectionFailure()
        f.finishWorker()
        f.slot.sessionClosed = true // no SDK session was opened by this fixture
        VpnRun.joined(f.slot, f.worker)
        assertTrue(f.slot.noDescriptors())
        assertTrue(VpnRun.status.value is VpnStatus.Failed)
        f.show()
        f.frame { f.has(START_FAILURE) && !f.model.state.value.loading }
        assertTrue(f.has("Connection unavailable"))
        val ipv6Hint = "While connected, IPv6 is blocked unless you require it and the exit device offers it. Always-on and lockdown are unavailable."
        assertTrue(f.has(ipv6Hint))
        assertFalse(f.texts().any { it != ipv6Hint && it.contains("blocked", ignoreCase = true) })
        f.assertNoAction("Stop"); f.assertNoAction("Retry connection"); f.assertNoAction("Retry cleanup")
        f.capture(if (awaitingDns) "startup-dns" else "startup-network")
        f.chooseForNewReview()
        f.capture(if (awaitingDns) "selected-sharing-on" else "selected-status-unknown")
        // The real completion released admission; this is reservation only, never a service start.
        val replacement = VpnRun.reserve(f.application, f.owner, f.exit) { true }
        VpnRun.cancelUnstarted(replacement, "Test reservation retired")
    }

    @Test fun retainedInterfaceShowsStopAndRetryThenJoinedStopRemovesBlockedGuidance() = fixture { f ->
        val pipe = ParcelFileDescriptor.createPipe()
        f.pipeWriter = pipe[1]
        f.slot.installTun(pipe[0])
        VpnRun.update(f.slot, VpnStatus.Connected("exit-device", 1280))
        f.slot.recordExitConnectionFailure()
        assertTrue(VpnRun.status.value is VpnStatus.Suspended)
        f.show()
        // The first status frame can precede the asynchronous device load.
        f.frame {
            f.has("Connection interrupted — traffic blocked") && !f.model.state.value.loading &&
                f.has("Choose device") && f.has("Review connection")
        }
        f.assertAction("Stop"); f.assertAction("Retry connection")
        f.capture("retained-interface")
        assertFalse(f.action("Choose device").isEnabled)
        assertFalse(f.action("Review connection").isEnabled)
        try {
            VpnRun.reserve(f.application, f.owner, f.exit) { true }
            fail("Retained interface must keep admission owned")
        } catch (_: IllegalStateException) { }
        f.click("Stop") // actual UI -> model.stop -> VpnRun.stopActive closes only the owned pipe descriptor
        f.frame { f.has("Cleanup needs attention") }
        assertTrue(f.slot.disabled.get()); assertTrue(f.slot.noDescriptors())
        assertTrue(VpnRun.status.value is VpnStatus.CleanupPending)
        f.assertAction("Retry cleanup")
        assertFalse(f.action("Review connection").isEnabled)
        try {
            VpnRun.reserve(f.application, f.owner, f.exit) { true }
            fail("Stop must retain admission until the original worker joins")
        } catch (_: IllegalStateException) { }
        f.finishWorker(); f.slot.sessionClosed = true
        VpnRun.joined(f.slot, f.worker)
        f.frame {
            f.has("The exit connection was interrupted.") && !f.model.state.value.loading &&
                !f.model.state.value.pendingCleanup &&
                listOf("Stop", "Retry connection", "Retry cleanup").none(f::hasAction)
        }
        assertTrue(VpnRun.status.value is VpnStatus.Failed)
        assertTrue(f.has("Connection unavailable"))
        assertFalse(f.texts().any { it.contains("Traffic remains blocked") || it.contains("stays blocked") || it.contains("traffic blocked") })
        f.assertNoAction("Stop"); f.assertNoAction("Retry connection"); f.assertNoAction("Retry cleanup")
        f.capture("after-stop-joined")
        f.chooseForNewReview()
        f.capture("selected-not-accepting")
    }

    private fun fixture(availability: InternetHostAvailability = InternetHostAvailability.NotAccepting, body: (Fixture) -> Unit) {
        val f = Fixture(availability)
        var primary: Throwable? = null
        try { f.initialize(); body(f) } catch (failure: Throwable) { primary = failure; throw failure }
        finally {
            try { f.close() } catch (failure: Throwable) { primary?.addSuppressed(failure) ?: throw failure }
        }
    }

    private class Fixture(private val availability: InternetHostAvailability) : AutoCloseable {
        val application: Application = RuntimeEnvironment.getApplication()
        val owner = VpnOwner("a".repeat(64), 1, "fixture-provider")
        val exit = VpnExit("b".repeat(64), "exit-device", VpnAccess.INTERNET_ONLY)
        private val binding = BuiltInTunnelBinding(owner.account, owner.accountGeneration)
        private val device = InternetDevice(exit.account, exit.device, "Test Linux", "Test account")
        private var reservedSlot: VpnSlot? = null
        val slot: VpnSlot get() = checkNotNull(reservedSlot)
        private val releaseWorker = CountDownLatch(1)
        val worker = Thread({ releaseWorker.await() }, "VpnFeedbackOwnedFixture")
        var pipeWriter: ParcelFileDescriptor? = null
        private val store = ViewModelStore()
        private var tunnelExecutor: java.util.concurrent.ExecutorService? = null
        lateinit var model: InternetRoutingModel
            private set
        private lateinit var tunnels: BuiltInTunnelModel
        private lateinit var controller: org.robolectric.android.controller.ActivityController<ComponentActivity>
        private var host: NetworkWorkspace? = null
        private var ui: CenteralNativeUi? = null
        private val wasPaused = ShadowChoreographer.isPaused()
        private val frameDelay = ShadowChoreographer.getFrameDelay()
        // Acquisition happens only after fixture() installs its finally block.
        fun initialize() {
            val executor = Executors.newSingleThreadExecutor().also { tunnelExecutor = it }
            model = InternetRoutingModel(application, object : InternetDeviceReader {
                override fun load(binding: BuiltInTunnelBinding) = InternetChoices(owner, listOf(device))
                override fun revalidate(start: InternetStart) { error("No new VPN request is permitted by this fixture") }
                override fun observeHost(choices: InternetChoices, device: InternetDevice): InternetHostObservation {
                    val now = SystemClock.elapsedRealtime()
                    return InternetHostObservation(choices.owner, device, "1", availability, now, now + 2_000)
                }
            }, start = { _, _ -> error("No service start is permitted by this fixture") },
                pendingCleanup = { VpnRun.status.value is VpnStatus.CleanupPending })
                .also { store.put("internet", it) }
            tunnels = BuiltInTunnelModel(application, "com.smallthingz.centeral.tunnels.qa",
                BuiltInTunnelRequest { _, _ -> error("Tunnels are not selected") }, executor)
                .also { store.put("tunnels", it) }
            controller = Robolectric.buildActivity(ComponentActivity::class.java)
            reservedSlot = VpnRun.reserve(application, owner, exit) { true }
            slot.worker = worker; worker.start()
            model.bind(binding); model.selectInternet(true)
        }
        fun finishWorker() { releaseWorker.countDown(); worker.join(5_000); assertFalse(worker.isAlive) }
        fun show() {
            ShadowChoreographer.setPaused(true); ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
            controller.setup().visible()
            val activity = controller.get()
            val presentation = CenteralNativeUi(activity, dark = false).also { ui = it }
            val root = NetworkWorkspace(presentation, tunnels, model, {}, {}).also { host = it }
            root.bind(binding, enabled = true)
            activity.setContentView(root)
            presentation.bindWindow(root)
        }
        private fun views(): List<View> = buildList {
            fun visit(view: View) {
                if (view.visibility != View.VISIBLE) return
                add(view)
                if (view is ViewGroup) repeat(view.childCount) { visit(view.getChildAt(it)) }
            }
            host?.let(::visit)
        }
        private fun label(view: View): String? = when (view) {
            is ParagraphView -> view.getText()
            is TextView -> view.text?.toString()
            is NativeMaterialButtonView -> view.label.getText()
            else -> null
        }
        fun texts() = views().mapNotNull(::label)
        fun has(value: String) = views().any { label(it) == value }
        fun action(value: String) = views().single { it.isClickable && label(it) == value }
        fun assertAction(value: String) {
            val view = action(value)
            assertTrue(view.isEnabled)
            assertTrue(view.createAccessibilityNodeInfo()?.actionList?.any { it.id == AccessibilityNodeInfo.ACTION_CLICK } == true)
        }
        fun hasAction(value: String) = views().any { it.isClickable && label(it) == value }
        fun assertNoAction(value: String) { assertFalse(hasAction(value)) }
        fun click(value: String) {
            assertAction(value)
            assertTrue(action(value).performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null))
        }
        private fun windowBounds(view: View): Rect {
            val location = IntArray(2)
            view.getLocationInWindow(location)
            return Rect(location[0], location[1], location[0] + view.width, location[1] + view.height)
        }
        fun chooseForNewReview() {
            frame { has("Choose device") && !model.state.value.loading }
            click("Choose device")
            frame { has("Review connection") && action("Review connection").isEnabled }
            frame { has(availability.label) }
            assertAction("Review connection") // actual selected-device path, not an added redundant Retry
            assertNull(model.state.value.consent)
            val selectedChip = action("Selected")
            val choiceInfo = checkNotNull(selectedChip.createAccessibilityNodeInfo())
            assertTrue(choiceInfo.isSelected)
            assertEquals("Selected device ${device.name}, ${device.accountName}, device ${device.device}",
                choiceInfo.contentDescription?.toString())
            assertAction("Selected")
            for (view in listOf(views().single { label(it) == availability.label }, selectedChip, action("Review connection"))) {
                val viewport = generateSequence(view.parent as? View) { it.parent as? View }
                    .filterIsInstance<ScrollView>().first()
                val visibleBounds = windowBounds(viewport).apply { intersect(0, 0, 480, 1200) }
                val bounds = windowBounds(view)
                assertTrue("Selected status and Review must be fully visible: $bounds in $visibleBounds",
                    bounds.width() > 0 && bounds.height() > 0 && visibleBounds.contains(bounds))
                if (view.isClickable) {
                    val target = view.parent as? NativeButtonTouchTarget ?: view
                    val touch = windowBounds(target)
                    assertTrue("Manual Review needs a complete 48dp touch target: $touch",
                        touch.width() >= 48 && touch.height() >= 48 && visibleBounds.contains(touch))
                }
            }
        }
        fun capture(name: String) {
            val directory = System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() } ?: return
            val view = controller.get().window.decorView
            assertEquals(480, view.width); assertEquals(1200, view.height)
            val bitmap = android.graphics.Bitmap.createBitmap(480, 1200, android.graphics.Bitmap.Config.ARGB_8888)
            try {
                view.draw(android.graphics.Canvas(bitmap))
                val root = java.io.File(directory).toPath()
                check(java.nio.file.Files.isDirectory(root))
                java.nio.file.Files.newOutputStream(root.resolve("vpn-$name-480x1200.png"),
                    java.nio.file.StandardOpenOption.CREATE_NEW, java.nio.file.StandardOpenOption.WRITE).use {
                    check(bitmap.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it))
                }
            } finally { bitmap.recycle() }
        }
        fun frame(ready: () -> Boolean) {
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
            do {
                shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
                val decor = controller.get().window.decorView
                decor.forceLayout()
                decor.measure(View.MeasureSpec.makeMeasureSpec(480, View.MeasureSpec.EXACTLY), View.MeasureSpec.makeMeasureSpec(1200, View.MeasureSpec.EXACTLY))
                decor.layout(0, 0, 480, 1200)
                if (ready()) return
                Thread.sleep(2)
            } while (System.nanoTime() < deadline)
            throw AssertionError("VPN presentation did not settle: ${texts()}")
        }
        override fun close() {
            var failure: Throwable? = null
            for (close in listOf<() -> Unit>(
                { if (reservedSlot != null) VpnRun.stopActive("Fixture cleanup") },
                { finishWorker() },
                { reservedSlot?.let { it.closeTuns(); it.sessionClosed = true; VpnRun.joined(it, worker) } },
                { pipeWriter?.close() }, { store.clear() },
                { if (::model.isInitialized) assertTrue(model.awaitControlClosure(10_000)) },
                { tunnelExecutor?.let { it.shutdown(); assertTrue(it.awaitTermination(10, TimeUnit.SECONDS)) } },
                { host?.close() }, { ui?.close() },
                { if (::controller.isInitialized) controller.close() },
                { ShadowChoreographer.setFrameDelay(frameDelay); ShadowChoreographer.setPaused(wasPaused) },
            )) try { close() } catch (problem: Throwable) { if (failure == null) failure = problem else failure!!.addSuppressed(problem) }
            failure?.let { throw it }
        }
    }
    companion object {
        private const val START_FAILURE = "Centeral could not start Internet routing. Review the selected device and permissions, then request access again."
    }
}
