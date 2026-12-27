package com.smallthingz.centeral

import android.graphics.Bitmap
import android.graphics.Canvas
import android.view.View
import android.view.WindowManager
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import java.io.File

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], qualifiers = "w390dp-h720dp-mdpi")
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class AccountViewsTest {
    @Test fun pairingScreens() {
        val app = org.robolectric.RuntimeEnvironment.getApplication()
        val dir = File(app.filesDir, "config/centeral").apply { mkdirs() }
        File(dir, "account.json").writeText("{}")
        app.rememberSync(false)
        Robolectric.buildActivity(MainActivity::class.java).setup().use { screen ->
            screen.windowFocusChanged(true)
            app.rememberSync(true)
            val activity = screen.get()
            val root = activity.findViewById<View>(android.R.id.content)
            fun open(method: String, arg: JSONObject? = null) {
                val call = MainActivity::class.java.declaredMethods.single { it.name == method }
                call.isAccessible = true
                if (arg != null) call.invoke(activity,arg) else call.invoke(activity)
            }
            fun check(name: String, secure: Boolean = false) {
                val flags = activity.window.attributes.flags
                assertEquals(secure, flags and WindowManager.LayoutParams.FLAG_SECURE != 0)
                val w = 390
                val h = 720
                root.measure(View.MeasureSpec.makeMeasureSpec(w,View.MeasureSpec.EXACTLY),
                    View.MeasureSpec.makeMeasureSpec(h,View.MeasureSpec.EXACTLY))
                root.layout(0,0,w,h)
                val bitmap = Bitmap.createBitmap(w,h,Bitmap.Config.ARGB_8888)
                root.draw(Canvas(bitmap))
                System.getenv("CENTERAL_RENDER_DIR")?.let { dir ->
                    File(dir, "$name.png").outputStream().use { bitmap.compress(Bitmap.CompressFormat.PNG,100,it) }
                }
                bitmap.recycle()
            }
            val state = JSONObject("""{"account":"1111111111111111111111111111111111111111111111111111111111111111",
                "devices":[{"name":"Pixel","platform":"Android","id":"one","local":true},
                {"name":"Workstation","platform":"Linux","id":"two","local":false}],
                "pairing":true,"requests":[{"name":"Laptop","platform":"Linux","id":"three","short":"abc123"}]}""")
            open("show",JSONObject())
            check("welcome")
            open("join")
            check("join",true)
            open("invite",JSONObject().put("code","CNT-1234-5678-9ABC-DEF0-4321").put("expires_ms",System.currentTimeMillis()+299000))
            check("invite",true)
            open("show",state)
            check("devices")
            open("settings",state)
            check("settings")
        }
    }
}
