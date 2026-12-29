package com.smallthingz.centeral.livefolder

import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk=[35],manifest=Config.NONE)
class SafLiveFolderWireTest {
    @Test fun listPageCursorSurvivesActualPumpAndNativeBeginCodec() {
        val first=SafLiveFolderOperation.ListDirectory("root")
        val continued=first.copy(cursor="opaque-next")
        assertTrue(SafLiveFolderWire.listRequest(first).isNull("cursor"))
        assertEquals(first,SafLiveFolderWire.decode(SafLiveFolderWire.listRequest(first)))
        assertEquals(continued,SafLiveFolderWire.decode(SafLiveFolderWire.listRequest(continued)))
        assertThrows(IllegalArgumentException::class.java) {
            SafLiveFolderWire.decode(SafLiveFolderWire.listRequest(first).put("cursor","bad/cursor"))
        }
        assertThrows(IllegalArgumentException::class.java) {
            SafLiveFolderWire.decode(SafLiveFolderWire.listRequest(first).put("extra",1))
        }
    }

    @Test fun listResultCursorIsExactAndTerminalPageUsesNull() {
        val item=SafLiveFolderEntry("opaque-entry","one",false,2L,null)
        fun encode(value: SafLiveFolderResult.Directory)=SafLiveFolderWire.listResult(value) { entry ->
            JSONObject().put("handle",entry.handle).put("name",entry.name).put("directory",entry.directory).put("size",entry.size)
        }
        val point=encode(SafLiveFolderResult.Directory(listOf(item),"opaque-next"))
        assertEquals("entries",point.getString("kind"))
        assertEquals("opaque-next",point.getString("next_cursor"))
        assertEquals("opaque-entry",point.getJSONArray("entries").getJSONObject(0).getString("handle"))
        assertTrue(encode(SafLiveFolderResult.Directory(emptyList())).isNull("next_cursor"))
    }

    @Test fun loadingIsTransientUnavailableNotAnEmptyDirectoryOrIoError() {
        val pending=SafLiveFolderWire.failure(SafLiveFolderProblem.DirectoryPending)
        assertEquals("failed",pending.getString("kind"))
        assertEquals("unavailable",pending.getString("code"))
        assertEquals("io",SafLiveFolderWire.failure(SafLiveFolderProblem.IncompleteDirectory).getString("code"))
    }
}
