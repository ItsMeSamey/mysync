package com.smallthingz.centeral

import android.content.Context
import android.content.res.Configuration
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.material3.Surface
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.ui.Modifier
import androidx.compose.ui.input.InputMode
import androidx.compose.ui.input.InputModeManager
import androidx.compose.ui.platform.LocalInputModeManager
import androidx.compose.ui.unit.dp
import com.smallthingz.centeral.livefolder.SafCopyColdKind
import com.smallthingz.centeral.livefolder.SafCopyColdReason
import com.smallthingz.centeral.network.VpnOwner
import com.smallthingz.centeral.network.VpnStatus
import com.smallthingz.centeral.sharedfolders.SharedFoldersColdIssue
import com.smallthingz.centeral.sharedfolders.SharedFoldersColdRecovery
import com.smallthingz.centeral.sharedfolders.SharedFoldersColdRecoveryNotice
import kotlinx.coroutines.flow.MutableStateFlow

// Own only the synthetic Devices scene's Compose input mode. The Android window keeps its actual mode.
private object FixtureKeyboardMode : InputModeManager {
    override val inputMode = InputMode.Keyboard
    override fun requestInputMode(inputMode: InputMode) = inputMode == InputMode.Keyboard
}

class PhysicalLayoutActivity : ComponentActivity() {
    internal lateinit var internet: InternetRoutingModel
        private set
    internal val tunnelWorker = java.util.concurrent.Executors.newSingleThreadExecutor()
    internal val dns = MutableStateFlow<VpnStatus>(VpnStatus.MeshConnected("mesh-device", mapOf("mesh-device" to "100.90.0.2"), 1280, deviceNames = false))
    companion object { @Volatile internal var fixtureScale = 0 }
    override fun attachBaseContext(base: Context) {
        require(fixtureScale in 1..2)
        val config = Configuration(base.resources.configuration).apply { fontScale = fixtureScale.toFloat() }
        super.attachBaseContext(base.createConfigurationContext(config))
    }
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val page = intent.getStringExtra("page")
        require(page in setOf("devices", "internet", "files-notice"))
        val theme = when (intent.getStringExtra("theme")) {
            "light" -> ThemeMode.Light
            "dark" -> ThemeMode.Dark
            else -> error("Missing fixture theme")
        }
        val owner = VpnOwner("a".repeat(64), 1, "fixture-provider")
        val binding = BuiltInTunnelBinding(owner.account, owner.accountGeneration)
        internet = InternetRoutingModel(application, object : InternetDeviceReader {
            override fun load(binding: BuiltInTunnelBinding) = InternetChoices(owner, emptyList())
            override fun revalidate(start: InternetStart) = error("Unexpected VPN request")
        }, start = { _, _ -> error("Unexpected VPN start") }, pendingCleanup = { false }, stopRequest = { error("Unexpected VPN stop") })
        // The logical tunnel ID is fixed by the client contract. Its journal stays in this fixture app.
        val tunnels = BuiltInTunnelModel(application, BuildConfig.BUILTIN_TUNNELS_APP_ID,
            BuiltInTunnelRequest { _, _ -> error("Unexpected tunnel request") }, tunnelWorker)
        viewModelStore.put("internet", internet)
        viewModelStore.put("tunnels", tunnels)
        internet.selectInternet(true)
        val savedCopyNotice = SharedFoldersColdRecovery(false,
            listOf(SharedFoldersColdIssue(SafCopyColdKind.Copy, SafCopyColdReason.Unsettled, 1)))
        setContent { CenteralTheme(theme) { BoxWithConstraints(Modifier.fillMaxSize()) {
            check(maxWidth >= 360.dp && maxHeight >= 640.dp) { "Physical window too small for matched viewport" }
            Surface(Modifier.size(360.dp, 640.dp)) {
                when (page) {
                    "devices" -> CompositionLocalProvider(LocalInputModeManager provides FixtureKeyboardMode) { PhysicalOverview() }
                    "internet" -> NetworkWorkspace(tunnels, internet, binding, false, {}, {}, vpnStatus = dns)
                    "files-notice" -> Column(Modifier.fillMaxSize().padding(16.dp)) {
                        SharedFoldersColdRecoveryNotice(savedCopyNotice, prominent = false)
                    }
                }
            }
        } } }
    }
}
