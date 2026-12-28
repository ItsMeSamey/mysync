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
class SharesDigestTest {
    private val version="a".repeat(64)
    private val request get()=JSONObject().put("op","digest").put("id","file").put("size",0).put("version",version)
    private val receipt get()=JSONObject().put("id","file").put("size",0).put("version",version).put("sha256","b".repeat(64))

    @Test fun receiptIsTypedBoundedAndExact() {
        assertEquals(0L,digestRequestSize(request))
        assertEquals(256L*1024*1024,digestRequestSize(request.put("size",256L*1024*1024)))
        for (bad in listOf(-1,256L*1024*1024+1,"0",0.5,JSONObject.NULL))
            assertThrows(IllegalArgumentException::class.java) { digestRequestSize(request.put("size",bad)) }
        assertThrows(IllegalArgumentException::class.java) { digestRequestSize(request.put("version","bad")) }
        val exact=receipt;assertSame(exact,checkedDigestReceipt(request,exact))
        for ((field,value) in listOf("id" to "other","size" to 1,"size" to "0","version" to "c".repeat(64),
            "sha256" to "bad","extra" to true))
            assertThrows(Exception::class.java) { checkedDigestReceipt(request,receipt.put(field,value)) }
    }

    @Test fun safDoesNotAdvertiseOrAcceptDigest() {
        val app=RuntimeEnvironment.getApplication()
        val tree=Uri.parse("content://digest.fixture/tree/root")
        val file=File(app.cacheDir,"digest-saf-fixture").apply { writeText("example") }
        val provider=object:ContentProvider() {
            override fun onCreate()=true
            override fun getType(u:Uri)=null
            override fun delete(u:Uri,s:String?,a:Array<out String>?)=0
            override fun insert(u:Uri,v:ContentValues?)=null
            override fun update(u:Uri,v:ContentValues?,s:String?,a:Array<out String>?)=0
            override fun query(u:Uri,p:Array<out String>?,s:String?,a:Array<out String>?,o:String?)=
                MatrixCursor(p!!).apply {
                    require(Docs.getTreeDocumentId(u)=="root")
                    if(u.lastPathSegment=="root")addRow(arrayOf<Any?>("root","Shared",Doc.MIME_TYPE_DIR,null,Doc.FLAG_DIR_SUPPORTS_CREATE,null))
                    else addRow(arrayOf<Any?>("note","Note","text/plain",7,Doc.FLAG_SUPPORTS_WRITE,1000L))
                }
            override fun openFile(u:Uri,mode:String):ParcelFileDescriptor=
                ParcelFileDescriptor.open(file,ParcelFileDescriptor.parseMode(mode))
        }
        provider.attachInfo(app,ProviderInfo().apply { authority="digest.fixture" })
        ShadowContentResolver.registerProviderInternal("digest.fixture",provider)
        val shares=Shares(app,"d".repeat(64))
        shares.add(tree,true)
        val root=(shares.answer(JSONObject().put("op","roots")) as JSONArray).getJSONObject(0).getString("id")
        val item=(shares.answer(JSONObject().put("op","list").put("id",root)) as JSONArray).getJSONObject(0)
        assertFalse(item.has("digestVersion"))
        val id=item.getString("id")
        assertFalse((shares.answer(JSONObject().put("op","stat").put("id",id)) as JSONObject).has("digestVersion"))
        assertThrows(IllegalArgumentException::class.java) { shares.answer(request.put("id",id).put("size",7)) }
        assertEquals("example",file.readText())
    }
}
