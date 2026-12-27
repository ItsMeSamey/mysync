package com.smallthingz.centeral

import android.content.*
import android.content.pm.ProviderInfo
import android.database.MatrixCursor
import android.net.Uri
import android.os.ParcelFileDescriptor
import android.provider.DocumentsContract as Docs
import android.provider.DocumentsContract.Document as Doc
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import org.robolectric.shadows.ShadowContentResolver
import org.json.*
import java.io.File

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class SharesTest {
    private val app = RuntimeEnvironment.getApplication()
    private val local = Uri.parse("content://local.fixture/tree/root")
    private val account = "a".repeat(64)
    private val provider = object : ContentProvider() {
        override fun onCreate() = true
        override fun getType(u:Uri) = null
        override fun delete(u:Uri,s:String?,a:Array<out String>?) = 0
        override fun insert(u:Uri,v:ContentValues?) = null
        override fun update(u:Uri,v:ContentValues?,s:String?,a:Array<out String>?) = 0
        override fun query(u:Uri,p:Array<out String>?,s:String?,a:Array<out String>?,o:String?) =
            MatrixCursor(p!!).apply {
                require(Docs.getTreeDocumentId(u)=="root")
                if (u.lastPathSegment=="root") addRow(arrayOf<Any?>("root","Shared",Doc.MIME_TYPE_DIR,null))
                else addRow(arrayOf<Any?>("note","Note","text/plain",7))
            }
        override fun openFile(u: Uri, mode:String):ParcelFileDescriptor {
            require(mode=="r" && Docs.getTreeDocumentId(u)=="root" && Docs.getDocumentId(u)=="note")
            val file=File(app.cacheDir,"sample")
            file.writeText("example")
            return ParcelFileDescriptor.open(file,ParcelFileDescriptor.MODE_READ_ONLY)
        }
    }

    @Test fun localScope() {
        provider.attachInfo(app,ProviderInfo().apply { authority="local.fixture" })
        ShadowContentResolver.registerProviderInternal("local.fixture",provider)
        val shares=Shares(app,account)
        shares.add(local)
        val roots=shares.answer(JSONObject().put("op","roots")) as JSONArray
        assertEquals(1,roots.length())
        val root=roots.getJSONObject(0).getString("id")
        val children=shares.answer(JSONObject().put("op","list").put("id",root)) as JSONArray
        val id=children.getJSONObject(0).getString("id")
        assertFalse(id.contains("note"))
        val read=JSONObject().put("op","read").put("id",id).put("offset",1).put("length",4)
        assertEquals("78616d70",(Shares(app,account).answer(read) as JSONObject).getString("hex"))
        assertThrows(IllegalArgumentException::class.java) { Shares(app,"b".repeat(64)).answer(read) }
        assertThrows(IllegalArgumentException::class.java) { shares.answer(JSONObject().put("op","stat").put("id","content://other/secret")) }
        shares.remove(root)
        assertThrows(IllegalArgumentException::class.java) { shares.answer(read) }
    }
}
