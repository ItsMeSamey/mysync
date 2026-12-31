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
    private val file = File(app.cacheDir, "sample").apply { writeText("example") }
    private var supported=false
    private var modified=1000L
    private val provider = object : ContentProvider() {
        override fun onCreate() = true
        override fun getType(u:Uri) = null
        override fun delete(u:Uri,s:String?,a:Array<out String>?) = 0
        override fun insert(u:Uri,v:ContentValues?) = null
        override fun update(u:Uri,v:ContentValues?,s:String?,a:Array<out String>?) = 0
        override fun query(u:Uri,p:Array<out String>?,s:String?,a:Array<out String>?,o:String?) =
            MatrixCursor(p!!).apply {
                require(Docs.getTreeDocumentId(u)=="root")
                if (u.lastPathSegment=="root") addRow(arrayOf<Any?>("root","Shared",Doc.MIME_TYPE_DIR,null,Doc.FLAG_DIR_SUPPORTS_CREATE,null))
                else addRow(arrayOf<Any?>("note","Note","text/plain",7,Doc.FLAG_SUPPORTS_WRITE or (if(supported)Doc.FLAG_SUPPORTS_THUMBNAIL else 0),modified))
            }
        override fun openFile(u: Uri, mode:String):ParcelFileDescriptor {
            require(Docs.getTreeDocumentId(u)=="root" && Docs.getDocumentId(u)=="note")
            return ParcelFileDescriptor.open(file,ParcelFileDescriptor.parseMode(mode))
        }
    }

    @Test fun privateRoundTrip() {
        val shares = Shares(app, account)
        fun roots() = shares.answer(JSONObject().put("op","roots")) as JSONArray
        shares.diagnostic("start")
        val id = roots().getJSONObject(0).getString("id") + "_file"
        val write = JSONObject().put("op","write").put("id",id).put("offset",0)
            .put("hex","DC-write-test".toByteArray().toHexString())
        assertThrows(IllegalArgumentException::class.java) { Shares(app,"b".repeat(64)).answer(write) }
        assertThrows(IllegalArgumentException::class.java) { shares.answer(write.put("offset",4096)) }
        shares.answer(write.put("offset",0))
        assertEquals("verified", shares.diagnostic("finish"))
        assertEquals("trash", roots().getJSONObject(0).getString("id"))
    }

    @Test fun legacyHandleResolvesBeforeRelistingAndRemovalOnlyClearsItsRoot() {
        provider.attachInfo(app, ProviderInfo().apply { authority = "local.fixture" })
        ShadowContentResolver.registerProviderInternal("local.fixture", provider)
        val shares = Shares(app, account)
        shares.add(local)
        val root = shares.local().getJSONObject(0).getString("id")
        val suffix = "7bRlYkKR5AU8bF6kt-syDex3PhClfSa5Xc8FZPjjEPg" // SHA-256 of "note"
        val id = "${root}_$suffix"
        app.openOrCreateDatabase("folder-ids.db", Context.MODE_PRIVATE, null).use { db ->
            db.execSQL("CREATE TABLE ids (root TEXT, handle TEXT PRIMARY KEY, doc TEXT NOT NULL, parent TEXT)")
            db.execSQL("INSERT INTO ids VALUES(?,?,'note','root'),('other',?,'note',NULL)", arrayOf(root, id, "other_$suffix"))
            db.version = 2
        }
        val stat = shares.answer(JSONObject().put("op", "stat").put("id", id)) as JSONObject
        assertEquals(id, stat.getString("id"))
        shares.remove(root)
        app.openOrCreateDatabase("folder-ids.db", Context.MODE_PRIVATE, null).use { db ->
            assertEquals(3, db.version)
            db.rawQuery("SELECT root,suffix FROM ids", null).use {
                assertTrue(it.moveToFirst())
                assertEquals("other", it.getString(0))
                assertEquals(suffix, it.getString(1))
                assertFalse(it.moveToNext())
            }
        }
    }

    @Test fun listingKeepsUnchangedMappingsAndRepairsMissingParents() {
        provider.attachInfo(app, ProviderInfo().apply { authority = "local.fixture" })
        ShadowContentResolver.registerProviderInternal("local.fixture", provider)
        val shares = Shares(app, account)
        shares.add(local)
        val root = (shares.answer(JSONObject().put("op", "roots")) as JSONArray).getJSONObject(0).getString("id")
        fun listFiles() = shares.answer(JSONObject().put("op", "list").put("id", root))
        listFiles()
        app.openOrCreateDatabase("folder-ids.db", Context.MODE_PRIVATE, null).use { db ->
            db.execSQL("CREATE TRIGGER no_insert AFTER INSERT ON ids BEGIN SELECT RAISE(ABORT,'replacement'); END")
            db.execSQL("CREATE TRIGGER no_update AFTER UPDATE ON ids BEGIN SELECT RAISE(ABORT,'rewrite'); END")
            listFiles()
            db.execSQL("DROP TRIGGER no_update")
            db.execSQL("DROP TRIGGER no_insert")
            db.execSQL("UPDATE ids SET parent=NULL")
            listFiles()
            assertEquals("root", db.compileStatement("SELECT parent FROM ids").use { it.simpleQueryForString() })
        }
    }

    @Test fun thumbnailMetadataReadOnlyAndStaleReceipt() {
        provider.attachInfo(app,ProviderInfo().apply { authority="local.fixture" })
        ShadowContentResolver.registerProviderInternal("local.fixture",provider)
        val shares=Shares(app,account)
        shares.add(local)
        val root=(shares.answer(JSONObject().put("op","roots")) as JSONArray).getJSONObject(0).getString("id")
        fun row()=(shares.answer(JSONObject().put("op","list").put("id",root)) as JSONArray).getJSONObject(0)
        assertFalse(row().has("thumbnailVersion"))
        supported=true
        val item=row();val version=item.getString("thumbnailVersion")
        assertTrue(version.matches(Regex("[a-f0-9]{64}")))
        assertFalse(item.getBoolean("writable"))
        modified++
        val request=JSONObject().put("op","thumbnail").put("id",item.getString("id"))
            .put("edge",128).put("version",version)
        assertThrows(IllegalArgumentException::class.java) { shares.answer(request) }
        assertNotEquals(version,row().getString("thumbnailVersion"))
        assertThrows(IllegalArgumentException::class.java) { thumbnailRequest(request.put("edge",129)) }
        shares.remove(root)
        assertThrows(IllegalArgumentException::class.java) { shares.answer(request.put("edge",128)) }
    }

    @Test fun canonicalThumbnailRemovesEncoderMetadataAndRejectsCorruption() {
        // 1x1 RGB PNG; valid CRCs. Ancillary data emulates stock encoder
        // profile/density additions, never a user's image or metadata.
        val original=java.util.Base64.getDecoder().decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC")
        fun chunk(tag:String,data:ByteArray):ByteArray {
            val type=tag.toByteArray(Charsets.US_ASCII)
            val crc=java.util.zip.CRC32().apply { update(type);update(data) }
            return java.nio.ByteBuffer.allocate(data.size+12).putInt(data.size).put(type).put(data).putInt(crc.value.toInt()).array()
        }
        val withMetadata=original.copyOfRange(0,33)+chunk("iCCP",byteArrayOf(1,2,3,4))+
            chunk("tEXt","fixture only".toByteArray())+original.copyOfRange(33,original.size)
        assertArrayEquals(original,canonicalThumbnailPng(withMetadata))
        assertThrows(ThumbnailFault::class.java) { canonicalThumbnailPng(withMetadata.clone().also { it[45]=(it[45].toInt() xor 1).toByte() }) }
        assertThrows(ThumbnailFault::class.java) { canonicalThumbnailPng(original.copyOfRange(0,33)+chunk("ABCD",byteArrayOf(1))+original.copyOfRange(33,original.size)) }
        assertThrows(ThumbnailFault::class.java) { canonicalThumbnailPng(original+byteArrayOf(0)) }
        assertEquals("thumbnail_host_png",thumbnailError(ThumbnailFault(ThumbnailStage.Png)).getString("error"))
        assertEquals("thumbnail_host_admission",thumbnailError(IllegalArgumentException("private path never echoed")).getString("error"))
    }

    @Test fun thumbnailSocketConnectsBeforeApplyingTimeout() {
        // Android's actual LocalSocket creates the descriptor lazily.
        // No connection or native fd is created by this failing old order.
        val unconnected=android.net.LocalSocket()
        assertNull(unconnected.fileDescriptor)
        assertThrows(java.io.IOException::class.java) { unconnected.soTimeout=3000 }
        assertNull(unconnected.fileDescriptor)

        val events=mutableListOf<String>()
        val synthetic=object:android.net.LocalSocket() {
            override fun connect(endpoint:android.net.LocalSocketAddress) {
                assertTrue(events.isEmpty())
                events.add("connect")
            }
            override fun setSoTimeout(timeout:Int) {
                assertEquals(listOf("connect"),events)
                assertEquals(3000,timeout)
                events.add("timeout")
            }
        }
        connectThumbnailListener(synthetic,android.net.LocalSocketAddress("synthetic-thumbnail-order",
            android.net.LocalSocketAddress.Namespace.ABSTRACT))
        assertEquals(listOf("connect","timeout"),events)
    }

    @Test fun localScope() {
        provider.attachInfo(app,ProviderInfo().apply { authority="local.fixture" })
        ShadowContentResolver.registerProviderInternal("local.fixture",provider)
        val shares=Shares(app,account)
        shares.add(local)
        val roots=shares.answer(JSONObject().put("op","roots")) as JSONArray
        assertEquals(2,roots.length())
        val root=roots.getJSONObject(0).getString("id")
        val children=shares.answer(JSONObject().put("op","list").put("id",root)) as JSONArray
        val id=children.getJSONObject(0).getString("id")
        assertFalse(id.contains("note"))
        val read=JSONObject().put("op","read").put("id",id).put("offset",1).put("length",4)
        assertEquals("78616d70",(Shares(app,account).answer(read) as JSONObject).getString("hex"))
        assertThrows(IllegalArgumentException::class.java) { Shares(app,"b".repeat(64)).answer(read) }
        assertThrows(IllegalArgumentException::class.java) { shares.answer(JSONObject().put("op","stat").put("id","content://other/secret")) }
        val write = JSONObject().put("op","write").put("id",id).put("offset",2).put("hex","4142")
        assertThrows(IllegalArgumentException::class.java) { shares.answer(write) }
        shares.add(local, true)
        assertThrows(IllegalArgumentException::class.java) { shares.answer(read) }
        val folder = (shares.answer(JSONObject().put("op","roots")) as JSONArray).getJSONObject(0)
        assertTrue(folder.getBoolean("writable"))
        assertFalse(folder.getBoolean("delete"))
        val editable = folder.getString("id")
        assertThrows(IllegalArgumentException::class.java) { shares.answer(JSONObject().put("op","delete").put("id",editable)) }
        val note = (shares.answer(JSONObject().put("op","list").put("id",editable)) as JSONArray).getJSONObject(0)
        write.put("id", note.getString("id"))
        assertEquals(2, (shares.answer(write) as JSONObject).getInt("written"))
        assertEquals("exABple", file.readText())
        shares.add(local)
        assertThrows(IllegalArgumentException::class.java) { shares.answer(write) }
        shares.remove(shares.local().getJSONObject(0).getString("id"))
        assertEquals(0, shares.local().length())
        assertThrows(IllegalArgumentException::class.java) { shares.answer(read) }
    }
}
