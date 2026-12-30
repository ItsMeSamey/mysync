// SPDX-License-Identifier: MIT
package com.smallthingz.mysync.client

import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import java.io.*
import java.nio.ByteBuffer

class FolderWireTest {
    private val identity=Identity("a".repeat(64),"b".repeat(64),"c".repeat(64))
    private val peer=identity.account+"_"+"d".repeat(64)
    private val id="$peer.item"
    private fun frame(meta:String,bytes:ByteArray=ByteArray(0))=FolderFrame(JSONObject(meta),bytes)
    private fun result(value:Any,bytes:ByteArray=ByteArray(0))=FolderFrame(JSONObject().put("kind","result").put("result",value),bytes)
    private fun row(id:String,name:String="file",mime:String="text/plain")=JSONObject().put("id",id).put("name",name).put("mime",mime).put("writable",false)
    @Test fun exactRawFrameLengthsAndNoHex(){
        val bytes=byteArrayOf(0,-1,42)
        val query=folderQuery(identity,"write",id,offset=4,raw=bytes)
        assertTrue(jsonKeys(query.metadata,"op","id","offset"))
        val buffer=ByteArrayOutputStream()
        writeFolderFrame(DataOutputStream(buffer),query.metadata,query.raw)
        val raw=buffer.toByteArray()
        val length=ByteBuffer.wrap(raw).getInt()
        assertEquals(bytes.size,ByteBuffer.wrap(raw).getInt(4+length))
        val decoded=readFolderFrame(DataInputStream(ByteArrayInputStream(raw)))
        assertEquals(id,decoded.meta.getString("id"));assertArrayEquals(bytes,decoded.raw)
    }
    @Test fun wrongRoutesAndBoundsNeverProduceARequest(){
        for(value in listOf("content://some/private","../path", "e".repeat(64)+"_"+"d".repeat(64)+".item",peer))
            assertThrows(IllegalArgumentException::class.java){folderQuery(identity,"delete",value)}
        assertThrows(IllegalArgumentException::class.java){folderQuery(identity,"read",id,Long.MAX_VALUE,2)}
        assertThrows(IllegalArgumentException::class.java){folderQuery(identity,"write",id,raw=ByteArray(FOLDER_BLOCK+1))}
        assertThrows(IllegalArgumentException::class.java){folderQuery(identity,"rename",id,name="other",parent=identity.account+"_"+"f".repeat(64)+".dir")}
        assertThrows(IllegalArgumentException::class.java){folderQuery(identity,"create",id,name="bad/name",mime="text/plain")}
        assertThrows(IllegalArgumentException::class.java){folderQuery(identity,"thumbnail",id,version="0")}
    }
    @Test fun exactListingScopeAndOriginalStat(){
        val query=folderQuery(identity,"list",peer)
        val deviceRows=JSONArray().put(row(peer,"Phone/Tablet","vnd.android.document/directory"))
        assertEquals(deviceRows,(folderReceipt(result(deviceRows),folderQuery(identity,"roots"),identity) as FolderOutcome.Rows).rows)
        val rows=JSONArray().put(row(id," ")).put(row("$peer.other"," "))
        assertEquals(rows,(folderReceipt(result(rows),query,identity) as FolderOutcome.Rows).rows)
        assertThrows(IOException::class.java){folderReceipt(result(JSONArray().put(row(id)).put(row(id))),query,identity)}
        assertThrows(IOException::class.java){folderReceipt(result(JSONArray().put(row(identity.account+"_"+"e".repeat(64)+".item"))),query,identity)}
        assertThrows(IOException::class.java){folderReceipt(result(row("$peer.other")),folderQuery(identity,"stat",id),identity)}
    }
    @Test fun bytesAndMutationReceiptNeverConflateFailureOrPartial(){
        val query=folderQuery(identity,"read",id,0,4)
        assertArrayEquals(byteArrayOf(),(folderReceipt(result(JSONObject().put("length",0)),query,identity) as FolderOutcome.Bytes).bytes)
        assertArrayEquals(byteArrayOf(1,2),(folderReceipt(result(JSONObject().put("length",2),byteArrayOf(1,2)),query,identity) as FolderOutcome.Bytes).bytes)
        assertThrows(IOException::class.java){folderReceipt(result(JSONObject().put("length",3),byteArrayOf(1,2)),query,identity)}
        val write=folderQuery(identity,"write",id,raw=byteArrayOf(1,2))
        assertThrows(IOException::class.java){folderReceipt(result(JSONObject().put("written",1)),write,identity)}
        val error=folderReceipt(frame("""{"kind":"error","state":"unknown","error":"Original host effect uncertain"}"""),write,identity) as FolderOutcome.Failed
        assertTrue(error.uncertain)
        assertEquals(FolderOutcome.Written(2),folderReceipt(result(JSONObject().put("written",2)),write,identity))
        val refused=folderReceipt(frame("""{"kind":"error","state":"refused","error":"thumbnail_host_busy"}"""),query,identity) as FolderOutcome.Failed
        assertFalse(refused.uncertain);assertEquals("thumbnail_host_busy",refused.message)
    }
    @Test fun strictMetadataAndRawLengths(){
        fun bytes(meta:String,size:Int,raw:ByteArray=ByteArray(0))=
            ByteArrayOutputStream().also { b ->DataOutputStream(b).use{it.writeInt(meta.toByteArray().size);it.write(meta.toByteArray());it.writeInt(size);it.write(raw)}}.toByteArray()
        for(raw in listOf(bytes("""{"kind":"result"}""",FOLDER_BLOCK+1),bytes("""{"kind":"result"} junk""",0),
            bytes("""{"kind":"result"}""",4,byteArrayOf(1))))
            assertThrows(IOException::class.java){readFolderFrame(DataInputStream(ByteArrayInputStream(raw)))}
    }
    @Test fun originalAndroidHostDemandOnlyClaimFrame(){
        val token="c".repeat(32)
        val buffer=ByteArrayOutputStream()
        writeFolderFrame(DataOutputStream(buffer),folderHostClaim(token))
        val framed=readFolderFrame(DataInputStream(ByteArrayInputStream(buffer.toByteArray())))
        assertTrue(jsonKeys(framed.meta,"kind","token"))
        assertEquals("claim",framed.meta.getString("kind"))
        assertEquals(token,framed.meta.getString("token"));assertTrue(framed.raw.isEmpty())
        for(bad in listOf("",token.uppercase(),token+"0",token.replace('c','g')))
            assertThrows(IllegalArgumentException::class.java){folderHostClaim(bad)}
    }
    @Test fun hostOriginalSequenceAndRawPayload(){
        val request=frame("""{"kind":"request","request_id":1,"operation":{"op":"write","id":"abc","offset":7}}""",byteArrayOf(2,3))
        val accepted=hostRequest(request,0)
        assertEquals(1L,accepted.id);assertArrayEquals(byteArrayOf(2,3),accepted.raw)
        assertThrows(IOException::class.java){hostRequest(request,1)}
        assertThrows(IOException::class.java){hostRequest(frame("""{"kind":"request","request_id":1,"operation":{"op":"write","id":"abc","offset":7,"hex":"0203"}}""",byteArrayOf(2,3)),0)}
        assertThrows(IOException::class.java){hostRequest(frame("""{"kind":"request","request_id":1,"operation":{"op":"list","id":"abc"}}""",byteArrayOf(2)),0)}
        assertEquals(FolderHostSettlement.Sent,hostSettlement(frame("""{"kind":"settled","request_id":1,"state":"sent"}"""),1))
        assertEquals(FolderHostSettlement.Unknown("Original route closed"),hostSettlement(frame("""{"kind":"settled","request_id":1,"state":"unknown","error":"Original route closed"}"""),1))
        assertThrows(IOException::class.java){hostSettlement(frame("""{"kind":"settled","request_id":2,"state":"sent"}"""),1)}
    }
    @Test fun thumbnailVersionAndDimensions(){
        val png=java.util.Base64.getDecoder().decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC")
        val version="f".repeat(64)
        val query=folderQuery(identity,"thumbnail",id,version=version)
        val meta=JSONObject().put("version",version).put("length",png.size)
        assertArrayEquals(png,(folderReceipt(result(meta,png),query,identity) as FolderOutcome.Thumbnail).bytes)
        val bad=png.clone();ByteBuffer.wrap(bad).putInt(16,129)
        assertThrows(IOException::class.java){folderReceipt(result(meta,bad),query,identity)}
        assertThrows(IOException::class.java){folderReceipt(result(JSONObject().put("version","a".repeat(64)).put("length",png.size),png),query,identity)}
    }
}
