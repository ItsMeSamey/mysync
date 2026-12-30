package com.smallthingz.centeral

import android.content.Context
import android.content.res.Configuration
import android.os.Bundle
import android.view.View
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.widget.FrameLayout
import androidx.activity.ComponentActivity
import androidx.core.view.WindowInsetsCompat
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import org.json.JSONObject
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.atomic.AtomicInteger

internal class PhysicalFixtureGuard {
    val prohibitedWork = AtomicInteger()

    fun blocked(action: String): Nothing {
        prohibitedWork.incrementAndGet()
        throw RejectedExecutionException("Fixture does not execute $action")
    }
}

class PhysicalLayoutActivity : ComponentActivity() {
    private lateinit var ui: CenteralNativeUi
    internal lateinit var frame: FrameLayout
        private set
    internal lateinit var viewport: FrameLayout
        private set
    internal val guard = PhysicalFixtureGuard()
    private var dashboardChrome: WorkspaceChrome? = null
    private var dashboard: MainRootOverview? = null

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
        val dark = when (intent.getStringExtra("theme")) {
            "light" -> false
            "dark" -> true
            else -> error("Missing fixture theme")
        }
        ui = CenteralNativeUi(this, dark)
        frame = FrameLayout(this)
        viewport = FrameLayout(this)
        frame.addView(viewport, FrameLayout.LayoutParams(physicalDp(360), physicalDp(640)))
        val page = when (intent.getStringExtra("page")) {
            "dashboard" -> {
                val overview = MainRootOverview(ui).also { dashboard = it }
                val snapshot = JSONObject("""{"devices":[
                    {"name":"Phone","id":"phone","platform":"android","current":true},
                    {"name":"Desktop","id":"desktop","platform":"linux"}],
                    "apps":[{"id":"example.keyboard","display_name":"Keyboard"}],
                    "personal_apps":[{"id":"example.keyboard","display_name":"Keyboard",
                        "resources":[{"display_name":"Settings","kind":"key_value"}]}]}""")
                overview.bind(snapshot, snapshot.appInventoryPresentation(), DeviceLiveStatusState(), true, true, { guard.blocked("invite") },
                    { guard.blocked("remove device") }, { _, _ -> guard.blocked("respond") },
                    { guard.blocked("remove app") })
                WorkspaceChrome(ui) { guard.blocked("navigate") }.also { chrome ->
                    dashboardChrome = chrome
                    chrome.page.addView(ui.scroll(overview.view))
                    chrome.bind(MobileTab.Overview, null)
                    chrome.showFeedback(false)
                }
            }
            "devices" -> {
                val snapshot = JSONObject("""{"devices":[
                    {"name":"Phone","id":"phone","platform":"android","current":true},
                    {"name":"Desktop","id":"desktop","platform":"linux"}]}""")
                val devices = MainRootDevices(ui)
                devices.bind(snapshot, DeviceLiveStatusState(), true, { guard.blocked("invite") },
                    { guard.blocked("remove") }, { _, _ -> guard.blocked("respond") })
                ui.scroll(devices.view)
            }
            "apps" -> {
                val apps = MainRootSavedApps(ui)
                apps.bind(JSONObject("""{"apps":[{"id":"example.keyboard","display_name":"Keyboard"}],
                    "personal_apps":[{"id":"example.keyboard","display_name":"Keyboard",
                        "resources":[{"display_name":"Settings","kind":"key_value"}]}]}""").appInventoryPresentation(),
                    true) { guard.blocked("remove") }
                ui.scroll(apps.view)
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

    override fun onDestroy() {
        try {
            dashboardChrome?.close()
            dashboard?.close()
        } finally {
            try {
                if (::ui.isInitialized) ui.close()
            } finally {
                super.onDestroy()
            }
        }
    }
}
