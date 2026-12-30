// SPDX-License-Identifier: MIT
package com.smallthingz.mysync.client

import org.json.JSONArray
import org.json.JSONObject
import org.json.JSONTokener
import java.io.DataInputStream
import java.io.DataOutputStream
import java.io.IOException

// Actual common native typed folder frames (mode8 request, mode9 host).
// Metadata/raw bounds agree with native service wire.rs; native validates all
// original account/peer/host grants independently.
internal const val FOLDER_BLOCK=262_144
internal const val FOLDER_METADATA=600_000
internal const val FOLDER_THUMB=96*1024
internal const val FOLDER_MODE_REQUEST=8
internal const val FOLDER_MODE_HOST=9
private val PEER=Regex("[a-f0-9]{64}_[a-f0-9]{64}")
private val HANDLE=Regex("[A-Za-z0-9_-]{1,128}")
internal fun linkedId(value:String,identity:Identity,item:Boolean=false):String {
    val prefix=value.substringBefore('.')
    require(PEER.matches(prefix) && prefix.startsWith(identity.account+"_"))
    if(prefix==value)require(!item)
    else require(HANDLE.matches(value.substringAfter('.')))
    return value
}
internal fun folderName(name:String):String {
    textBytes(name,255)
    require(name.isNotEmpty() && name !in setOf(".","..") && '/' !in name && '\\' !in name)
    return name
}
internal fun folderMime(mime:String):String {
    require(mime.length in 3..255 && mime.count { it=='/' }==1 &&
        mime.substringBefore('/').isNotEmpty() && mime.substringAfter('/').isNotEmpty() &&
        mime.all { it.code in 33..126 })
    return mime
}
internal fun folderRange(offset:Long,length:Int) {
    require(length in 1..FOLDER_BLOCK && offset>=0 && offset<=Long.MAX_VALUE-length)
}
internal fun jsonKeys(value:JSONObject,vararg fields:String)=value.keys().asSequence().toSet()==fields.toSet()
internal fun jsonNumber(value:JSONObject,key:String):Long =
    (value.get(key) as? Number)?.let {
        if(it !is Byte && it !is Short && it !is Int && it !is Long)throw IOException("Folder numeric receipt")
        it.toLong()
    } ?: throw IOException("Folder numeric receipt")
internal fun jsonString(value:JSONObject,key:String):String =
    value.get(key) as? String ?: throw IOException("Folder text receipt")
internal fun jsonBoolean(value:JSONObject,key:String):Boolean =
    value.get(key) as? Boolean ?: throw IOException("Folder boolean receipt")
internal data class FolderFrame(val meta:JSONObject,val raw:ByteArray)
/** Android-only local mode9 claim correlation from the original
 * authenticated MySync bound-service demand. No peer or grant data. */
internal fun folderHostClaim(token:String):JSONObject {
    require(token.length==32&&token.all{it in '0'..'9'||it in 'a'..'f'})
    return JSONObject().put("kind","claim").put("token",token)
}
internal fun writeFolderFrame(output:DataOutputStream,metadata:JSONObject,raw:ByteArray=ByteArray(0)) {
    val bytes=metadata.toString().toByteArray(Charsets.UTF_8)
    require(bytes.size in 1..FOLDER_METADATA && raw.size<=FOLDER_BLOCK)
    output.writeInt(bytes.size);output.write(bytes);output.writeInt(raw.size);output.write(raw)
    output.flush()
}
internal fun readFolderFrame(input:DataInputStream):FolderFrame {
    val size=input.readInt()
    if(size !in 1..FOLDER_METADATA)throw IOException("Folder metadata bound")
    val text=Charsets.UTF_8.newDecoder().decode(java.nio.ByteBuffer.wrap(ByteArray(size).also(input::readFully))).toString()
    val parser=JSONTokener(text)
    val value=parser.nextValue() as? JSONObject ?: throw IOException("Folder frame metadata")
    if(parser.nextClean()!='\u0000')throw IOException("Folder trailing metadata")
    val raw=input.readInt()
    if(raw !in 0..FOLDER_BLOCK)throw IOException("Folder payload bound")
    return FolderFrame(value,ByteArray(raw).also(input::readFully))
}
internal data class FolderFailure(val uncertain:Boolean,val message:String)
internal fun failure(frame:FolderFrame):FolderFailure? {
    val meta=frame.meta
    if(meta.opt("kind")!="error")return null
    if(!jsonKeys(meta,"kind","state","error") || frame.raw.isNotEmpty())throw IOException("Folder failure receipt")
    val message=jsonString(meta,"error")
    if(message.isBlank()||message.length>512||message.any(Char::isISOControl))throw IOException("Folder failure text")
    val uncertain=when(jsonString(meta,"state")){
        "refused"->false;"unknown"->true;else->throw IOException("Folder failure state")
    }
    return FolderFailure(uncertain,message)
}

/** Detached typed operation descriptor for requester; no raw app identifier,
 * local filesystem path or caller-selected peer secret is accepted. */
internal class FolderQuery(val op:String,val metadata:JSONObject,val raw:ByteArray=ByteArray(0))
internal fun folderQuery(identity:Identity,op:String,id:String?=null,offset:Long=0,length:Int=0,
    name:String?=null,mime:String?=null,parent:String?=null,version:String?=null,size:Long=0,
    raw:ByteArray=ByteArray(0)):FolderQuery {
    val q=JSONObject().put("op",op)
    if(op!="roots")q.put("id",linkedId(requireNotNull(id),identity,op!="list"&&op!="stat"))
    when(op) {
        "roots","list","stat","delete","trash","restore","mount","unmount" -> Unit
        "read" -> {folderRange(offset,length);q.put("offset",offset).put("length",length)}
        "create" -> q.put("name",folderName(requireNotNull(name))).put("mime",folderMime(requireNotNull(mime)))
        "rename" -> {
            q.put("name",folderName(requireNotNull(name)))
            if(parent!=null) {
                linkedId(parent,identity,true)
                require(parent.substringBefore('.')==id!!.substringBefore('.'))
                q.put("parent",parent)
            }
        }
        "truncate" -> {require(size>=0);q.put("size",size)}
        "write" -> {folderRange(offset,raw.size);q.put("offset",offset)}
        "thumbnail" -> {require(canonical(requireNotNull(version)));q.put("edge",128).put("version",version)}
        "digest" -> {require(canonical(requireNotNull(version))&&size in 0..256L*1024*1024);q.put("version",version).put("size",size)}
        else -> error("Unknown typed folder operation")
    }
    require(op=="write"||raw.isEmpty())
    return FolderQuery(op,q,raw)
}
private fun row(value:Any,expected:Identity,prefix:String?,id:String?=null):JSONObject {
    val result=value as? JSONObject ?: throw IOException("Folder row receipt")
    val actual=jsonString(result,"id")
    linkedId(actual,expected)
    if(id!=null && actual!=id)throw IOException("Folder receipt changed identity")
    if(prefix!=null && actual.substringBefore('.')!=prefix)throw IOException("Folder receipt changed peer")
    val label=jsonString(result,"name")
    if(PEER.matches(actual))textBytes(label,255) else folderName(label)
    folderMime(jsonString(result,"mime"))
    jsonBoolean(result,"writable")
    for(key in listOf("thumbnailVersion","digestVersion"))
        if(result.has(key)&&!canonical(jsonString(result,key)))throw IOException("Folder version receipt")
    if(result.has("size")&&jsonNumber(result,"size")<0)throw IOException("Folder size receipt")
    return result
}
internal fun folderReceipt(frame:FolderFrame,query:FolderQuery,expected:Identity):FolderOutcome {
    failure(frame)?.let { return FolderOutcome.Failed(it.uncertain,it.message) }
    val meta=frame.meta
    if(meta.opt("kind")!="result"||!jsonKeys(meta,"kind","result"))throw IOException("Folder result envelope")
    val result=meta.get("result")
    val id=query.metadata.optString("id")
    val prefix=id.substringBefore('.')
    if(query.op!="read"&&query.op!="thumbnail"&&frame.raw.isNotEmpty())throw IOException("Unexpected folder bytes")
    return when(query.op) {
        "roots","list" -> {
            val rows=result as? JSONArray ?: throw IOException("Folder listing receipt")
            if(rows.length()>1024)throw IOException("Folder listing bound")
            val seen=hashSetOf<String>()
            for(i in 0 until rows.length()){
                val entry=row(rows.get(i),expected,prefix.takeIf{query.op=="list"})
                val key=entry.getString("id")
                if(!seen.add(key)||query.op=="roots"&&!PEER.matches(key)||query.op=="list"&&key==prefix)
                    throw IOException("Invalid folder listing identity")
            }
            FolderOutcome.Rows(rows)
        }
        "stat","create","rename" -> FolderOutcome.Entry(row(result,expected,prefix,id.takeIf{query.op=="stat"}))
        "read" -> {
            val r=result as? JSONObject ?: throw IOException("Read receipt")
            if(!jsonKeys(r,"length")||jsonNumber(r,"length")!=frame.raw.size.toLong()||
                frame.raw.size>query.metadata.getInt("length"))throw IOException("Read receipt length")
            FolderOutcome.Bytes(frame.raw)
        }
        "thumbnail" -> {
            val r=result as? JSONObject ?: throw IOException("Thumbnail receipt")
            val version=query.metadata.getString("version")
            if(!jsonKeys(r,"version","length")||jsonString(r,"version")!=version||
                jsonNumber(r,"length")!=frame.raw.size.toLong()||frame.raw.size !in 33..FOLDER_THUMB)
                throw IOException("Thumbnail receipt length/version")
            val header=java.nio.ByteBuffer.wrap(frame.raw)
            if(!frame.raw.copyOfRange(0,8).contentEquals(byteArrayOf(0x89.toByte(),80,78,71,13,10,26,10))||
                header.getInt(8)!=13||header.getInt(12)!=0x49484452||
                header.getInt(16) !in 1..128||header.getInt(20) !in 1..128)throw IOException("Thumbnail receipt dimensions")
            FolderOutcome.Thumbnail(version,frame.raw)
        }
        "write" -> {
            val r=result as? JSONObject ?: throw IOException("Write receipt")
            if(!jsonKeys(r,"written")||jsonNumber(r,"written")!=query.raw.size.toLong())throw IOException("Write receipt length")
            FolderOutcome.Written(query.raw.size)
        }
        "delete","trash","restore","truncate" -> {
            val r=result as? JSONObject ?: throw IOException("Folder mutation receipt")
            if(!jsonKeys(r,"ok")||!jsonBoolean(r,"ok"))throw IOException("Folder mutation receipt")
            FolderOutcome.Applied
        }
        "mount","unmount" -> {
            val r=result as? JSONObject ?: throw IOException("Partition receipt")
            if(!jsonKeys(r,"ok","id")||!jsonBoolean(r,"ok")||linkedId(jsonString(r,"id"),expected,true).substringBefore('.')!=prefix)
                throw IOException("Partition receipt identity")
            FolderOutcome.Partition(jsonString(r,"id"))
        }
        "digest" -> {
            val r=result as? JSONObject ?: throw IOException("Digest receipt")
            if(!jsonKeys(r,"id","size","version","sha256")||jsonString(r,"id")!=id||
                jsonNumber(r,"size")!=query.metadata.getLong("size")||jsonString(r,"version")!=query.metadata.getString("version")||
                !canonical(jsonString(r,"sha256")))throw IOException("Digest receipt binding")
            FolderOutcome.Digest(jsonString(r,"sha256"))
        }
        else -> throw IOException("Unknown folder receipt")
    }
}

/** Strict retained host request; original peer framing was already validated
 * natively. Local API still checks exact operation shape before host I/O. */
internal fun hostRequest(frame:FolderFrame,last:Long):FolderHostRequest {
    val meta=frame.meta
    if(meta.opt("kind")!="request"||!jsonKeys(meta,"kind","request_id","operation"))throw IOException("Invalid folder host request")
    val id=jsonNumber(meta,"request_id")
    if(id!=Math.addExact(last,1))throw IOException("Folder host request sequence")
    val op=meta.getJSONObject("operation")
    val kind=jsonString(op,"op")
    if(kind!="roots"&&!HANDLE.matches(jsonString(op,"id")))throw IOException("Invalid host folder handle")
    if(kind!="write"&&frame.raw.isNotEmpty())throw IOException("Unexpected host raw payload")
    val valid=when(kind) {
        "roots"->jsonKeys(op,"op")
        "list","stat","delete","trash","restore","mount","unmount"->jsonKeys(op,"op","id")
        "read"->jsonKeys(op,"op","id","offset","length").also{
            if(it){val length=jsonNumber(op,"length");require(length in 1..FOLDER_BLOCK.toLong());folderRange(jsonNumber(op,"offset"),length.toInt())}
        }
        "write"->jsonKeys(op,"op","id","offset").also{if(it)folderRange(jsonNumber(op,"offset"),frame.raw.size)}
        "create"->jsonKeys(op,"op","id","name","mime").also{if(it){folderName(jsonString(op,"name"));folderMime(jsonString(op,"mime"))}}
        "rename"->(jsonKeys(op,"op","id","name")||jsonKeys(op,"op","id","name","parent")).also{
            if(it){folderName(jsonString(op,"name"));if(op.has("parent"))require(HANDLE.matches(jsonString(op,"parent")))}
        }
        "truncate"->jsonKeys(op,"op","id","size").also{if(it)require(jsonNumber(op,"size")>=0)}
        "thumbnail"->jsonKeys(op,"op","id","edge","version").also{if(it)require(jsonNumber(op,"edge")==128L&&canonical(jsonString(op,"version")))}
        "digest"->jsonKeys(op,"op","id","size","version").also{if(it)require(jsonNumber(op,"size") in 0..256L*1024*1024&&canonical(jsonString(op,"version")))}
        else->false
    }
    if(!valid)throw IOException("Invalid host folder operation")
    return FolderHostRequest(id,op.toString(),frame.raw)
}
internal fun hostSettlement(frame:FolderFrame,id:Long):FolderHostSettlement {
    val meta=frame.meta
    if(frame.raw.isNotEmpty()||meta.opt("kind")!="settled"||jsonNumber(meta,"request_id")!=id)
        throw IOException("Folder host settlement identity")
    return when(jsonString(meta,"state")){
        "sent"->{if(!jsonKeys(meta,"kind","request_id","state"))throw IOException("Folder host settlement");FolderHostSettlement.Sent}
        "unknown"->{
            if(!jsonKeys(meta,"kind","request_id","state","error"))throw IOException("Folder host unknown settlement")
            val message=jsonString(meta,"error")
            if(message.isBlank()||message.length>512||message.any(Char::isISOControl))throw IOException("Folder settlement text")
            FolderHostSettlement.Unknown(message)
        }
        else->throw IOException("Folder host settlement state")
    }
}
