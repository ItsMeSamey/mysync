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
    internal var chooserChrome: WorkspaceChrome? = null
        private set
    internal var chooserContent: View? = null
        private set
    internal val chooserSelections = mutableListOf<MobileTab>()
    internal var chooserClosed = false
        private set
    internal var chooserDark = false
        private set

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
        if (chooserPage) requestedOrientation = ActivityInfo.SCREEN_ORIENTATION_LANDSCAPE
        frame = FrameLayout(this)
        viewport = FrameLayout(this)
        frame.addView(viewport, FrameLayout.LayoutParams(physicalDp(360),
            if (chooserPage) MATCH_PARENT else physicalDp(640)))
        val page = when (intent.getStringExtra("page")) {
            "chooser" -> WorkspaceChrome(ui, { chooserSelections.add(it) }).also { chrome ->
                chooserChrome = chrome
                val content = ui.text("Chosen: Devices")
                chooserContent = content
                chrome.page.addView(content)
                chrome.bind(MobileTab.Overview, "", null)
                chrome.showFeedback(false)
                chrome.restoreChooser(savedInstanceState?.getBundle("fixture.chooser"))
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
                apps.bind(JSONObject("""{"apps":[{"id":"example.keyboard","display_name":"Keyboard"}]}"""),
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

    internal fun setChooserDark(dark: Boolean) {
        check(chooserChrome != null)
        chooserDark = dark
        ui.setDark(dark)
    }

    override fun onSaveInstanceState(outState: Bundle) {
        chooserChrome?.let { chrome ->
            outState.putBundle("fixture.chooser", chrome.saveChooser())
            outState.putBoolean("fixture.dark", chooserDark)
        }
        super.onSaveInstanceState(outState)
    }

    override fun onDestroy() {
        try {
            chooserChrome?.close()
            chooserClosed = chooserChrome != null
        } finally {
            try {
                if (::ui.isInitialized) ui.close()
            } finally {
                super.onDestroy()
            }
        }
    }
}
