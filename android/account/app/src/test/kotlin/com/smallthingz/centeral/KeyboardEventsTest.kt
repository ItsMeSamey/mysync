package com.smallthingz.centeral

import android.content.Context
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk=[35])
class KeyboardEventsTest {
    @Test fun protectedAndScoped() {
        val app:Context=RuntimeEnvironment.getApplication()
        val authority=app.packageName+".keyboard"
        val info=requireNotNull(app.packageManager.resolveContentProvider(authority,0))
        assertEquals(app.packageName+".permission.KEYBOARD_EVENTS",info.readPermission)
        assertEquals(info.readPermission,info.writePermission)
        assertFalse(info.grantUriPermissions)
        val provider=Robolectric.buildContentProvider(KeyboardEvents::class.java).create().get()
        for(op in listOf("wake","open","send_message"))
            assertThrows(SecurityException::class.java){provider.call(op,null,null)}
    }
}
