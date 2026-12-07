package com.smallthingz.centeral

import android.content.Context
import android.content.pm.ActivityInfo
import android.content.res.Configuration
import android.os.Bundle
import android.view.View
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.widget.FrameLayout
import androidx.activity.ComponentActivity
import androidx.core.view.WindowInsetsCompat
import com.smallthingz.centeral.livefolder.SafCopyColdKind
import com.smallthingz.centeral.livefolder.SafCopyColdReason
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.network.VpnOwner
import com.smallthingz.centeral.network.VpnStatus
import com.smallthingz.centeral.sharedfolders.SharedFoldersColdIssue
import com.smallthingz.centeral.sharedfolders.SharedFoldersColdRecovery
import com.smallthingz.centeral.sharedfolders.SharedFoldersColdRecoveryNotice
import com.smallthingz.centeral.sharedfolders.SharedFolderDirectory
import com.smallthingz.centeral.sharedfolders.SharedFolderEntry
import com.smallthingz.centeral.sharedfolders.SharedFolderExport
import com.smallthingz.centeral.sharedfolders.SharedFolderListing
import com.smallthingz.centeral.sharedfolders.SharedFolderRow
import com.smallthingz.centeral.sharedfolders.SharedFoldersAvailability
import com.smallthingz.centeral.sharedfolders.SharedFoldersCapability
import com.smallthingz.centeral.sharedfolders.SharedFoldersContext
import com.smallthingz.centeral.sharedfolders.SharedFoldersOwner
import com.smallthingz.centeral.sharedfolders.SharedFoldersPage
import com.smallthingz.centeral.sharedfolders.SharedFoldersSnapshot
import com.smallthingz.centeral.sharedfolders.SharedFoldersWorkspaceView
import com.smallthingz.centeral.transfer.FilesTabInputEpoch
import kotlinx.coroutines.flow.MutableStateFlow

class PhysicalLayoutActivity : ComponentActivity() {
    private lateinit var ui: CenteralNativeUi
    internal lateinit var frame: FrameLayout
        private set
    internal lateinit var viewport: FrameLayout
        private set
    internal var overview: PhysicalOverviewFixture? = null
        private set
    internal var pausedTransfers: PhysicalPausedTransfersFixture? = null
        private set
    internal var internet: InternetRoutingModel? = null
        private set
    internal var tunnelWorker: PhysicalFixtureExecutor? = null
        private set
    internal val guard = PhysicalFixtureGuard()
    internal val dns = MutableStateFlow(
        VpnStatus.MeshConnected("mesh-device", mapOf("mesh-device" to "100.90.0.2"), 1280, deviceNames = false),
    )
    private var network: NetworkWorkspace? = null
    internal var chooserChrome: WorkspaceChrome? = null
        private set
    internal var chooserContent: View? = null
        private set
    internal val chooserSelections = mutableListOf<MobileTab>()
    internal var chooserClosed = false
        private set
    internal var chooserDark = false
        private set
    internal var sharedBrowse: SharedFoldersWorkspaceView? = null
        private set
    internal var sharedBrowseClosed = false
        private set
    private var sharedBrowseSnapshot: SharedFoldersSnapshot? = null

    companion object {
        @Volatile internal var fixtureScale = 0
    }

    override fun attachBaseContext(base: Context) {
        require(fixtureScale in 1..2)
        val config = Configuration(base.resources.configuration).apply { fontScale = fixtureScale.toFloat() }
        super.attachBaseContext(base.createConfigurationContext(config))
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val dark = if (savedInstanceState?.containsKey("fixture.dark") == true) {
            savedInstanceState.getBoolean("fixture.dark")
        } else {
            when (intent.getStringExtra("theme")) {
                "light" -> false
                "dark" -> true
                else -> error("Missing fixture theme")
            }
        }
        ui = CenteralNativeUi(this, dark)
        chooserDark = dark
        val chooserPage = intent.getStringExtra("page") == "chooser"
        val sharedBrowsePage = intent.getStringExtra("page") == "shared-browse-reorder"
        if (chooserPage) requestedOrientation = ActivityInfo.SCREEN_ORIENTATION_LANDSCAPE
        frame = FrameLayout(this)
        viewport = FrameLayout(this)
        frame.addView(viewport, FrameLayout.LayoutParams(if (sharedBrowsePage) MATCH_PARENT else physicalDp(360),
            if (chooserPage || sharedBrowsePage) MATCH_PARENT else physicalDp(640)))
        val page = when (intent.getStringExtra("page")) {
            "chooser" -> WorkspaceChrome(ui, { chooserSelections.add(it) }).also { chrome ->
                chooserChrome = chrome
                val content = ui.text("Chosen: People")
                chooserContent = content
                chrome.page.addView(content)
                chrome.bind(MobileTab.People, "", null)
                chrome.showFeedback(false)
                chrome.restoreChooser(savedInstanceState?.getBundle("fixture.chooser"))
            }
            "devices" -> PhysicalOverviewFixture(this, ui, guard).also { overview = it }.view
            "internet" -> internetFixture()
            "send-paused" -> PhysicalPausedTransfersFixture(ui, guard).also { pausedTransfers = it }.view
            "shared-browse-reorder" -> sharedBrowseFixture()
            "files-notice" -> {
                val notice = SharedFoldersColdRecovery(false,
                    listOf(SharedFoldersColdIssue(SafCopyColdKind.Copy, SafCopyColdReason.Unsettled, 1)))
                ui.column(SharedFoldersColdRecoveryNotice(ui, notice, prominent = false).view).apply {
                    val inset = physicalDp(16)
                    setPadding(inset, inset, inset, inset)
                }
            }
            else -> error("Missing fixture page")
        }
        viewport.addView(page, FrameLayout.LayoutParams(MATCH_PARENT, MATCH_PARENT))
        setContentView(frame)
        ui.bindWindow(frame) { insets ->
            val safe = insets.getInsets(WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout())
            frame.setPadding(safe.left, safe.top, safe.right, safe.bottom)
        }
    }

    internal fun setChooserDark(dark: Boolean) {
        check(chooserChrome != null)
        chooserDark = dark
        ui.setDark(dark)
    }

    private fun sharedBrowseFixture(): SharedFoldersWorkspaceView {
        check(fixtureScale == 1)
        val owner = SharedFoldersOwner("a".repeat(64), 8, "b".repeat(64),
            "fixture-provider", "centeral", "fixture-runtime")
        val export = SharedFolderExport("c".repeat(64), "d".repeat(64), "centeral",
            "reference-1", 3, "fixture-resource")
        val share = SharedFolderRow(export, "Reference documents", "Mira's laptop",
            "Reference documents", browseAllowed = true)
        val browse = SharedFoldersPage.Browse(share, SharedFolderDirectory("root", "Reference documents"), null,
            SharedFolderListing.Ready(listOf(
                SharedFolderEntry("folder-1", "Design notes", true),
                SharedFolderEntry("file-1", "Project notes.txt", false, 512))))
        val snapshot = SharedFoldersSnapshot(SharedFoldersContext(owner, 9), owner, browse,
            SharedFoldersAvailability.Ready, setOf(SharedFoldersCapability.Browse, SharedFoldersCapability.SaveCopy))
        sharedBrowseSnapshot = snapshot
        return SharedFoldersWorkspaceView(ui, snapshot, FilesTabInputEpoch(),
            onIntent = { guard.blocked("shared browse intent ${it.javaClass.simpleName}") }).also {
            sharedBrowse = it
        }
    }

    internal fun reorderSharedBrowse() {
        val snapshot = checkNotNull(sharedBrowseSnapshot)
        val browse = snapshot.page as SharedFoldersPage.Browse
        val entries = (browse.entries as SharedFolderListing.Ready<SharedFolderEntry>).entries
        check(entries.map { it.handle } == listOf("folder-1", "file-1"))
        val reordered = snapshot.copy(page = browse.copy(entries = SharedFolderListing.Ready(entries.reversed())))
        checkNotNull(sharedBrowse).bind(reordered) { guard.blocked("shared browse intent ${it.javaClass.simpleName}") }
        sharedBrowseSnapshot = reordered
    }

    override fun onSaveInstanceState(outState: Bundle) {
        chooserChrome?.let { chrome ->
            outState.putBundle("fixture.chooser", chrome.saveChooser())
            outState.putBoolean("fixture.dark", chooserDark)
        }
        super.onSaveInstanceState(outState)
    }

    private fun internetFixture(): NetworkWorkspace {
        val owner = VpnOwner("a".repeat(64), 1, "fixture-provider")
        val binding = BuiltInTunnelBinding(owner.account, owner.accountGeneration)
        val model = InternetRoutingModel(
            application,
            object : InternetDeviceReader {
                override fun load(binding: BuiltInTunnelBinding) = InternetChoices(owner, emptyList())
                override fun revalidate(start: InternetStart) = guard.blocked("internet revalidation")
            },
            start = { _, _ -> guard.blocked("internet start") },
            pendingCleanup = { false },
            stopRequest = { guard.blocked("internet stop") },
        )
        internet = model
        viewModelStore.put("internet", model)
        val worker = PhysicalFixtureExecutor(guard, "tunnel control work")
        tunnelWorker = worker
        val tunnels = BuiltInTunnelModel(
            application, BuildConfig.BUILTIN_TUNNELS_APP_ID,
            BuiltInTunnelRequest { _, _ -> guard.blocked("tunnel request") }, worker,
        )
        viewModelStore.put("tunnels", tunnels)
        model.selectInternet(true)
        return NetworkWorkspace(ui, tunnels, model, { guard.blocked("devices navigation") },
            { guard.blocked("people navigation") }, vpnStatus = dns).also {
            network = it
            it.bind(binding, enabled = false)
        }
    }

    override fun onDestroy() {
        try {
            chooserChrome?.close()
            chooserClosed = chooserChrome != null
            sharedBrowse?.close()
            sharedBrowseClosed = sharedBrowse != null
            overview?.close()
            network?.close()
            pausedTransfers?.close()
        } finally {
            try {
                if (::ui.isInitialized) ui.close()
            } finally {
                super.onDestroy()
            }
        }
    }
}
