// SPDX-License-Identifier: MIT
package com.smallthingz.mysync.client

import android.content.Context
import org.json.JSONArray
import org.json.JSONObject
import java.io.Closeable
import java.io.IOException
import java.util.concurrent.atomic.AtomicReference

/** Provider-normalized original results; a sent mutation with no positive
 * receipt is never treated as applied. No client retry. */
sealed interface FolderOutcome {
    data class Rows(val rows:JSONArray):FolderOutcome
    data class Entry(val row:JSONObject):FolderOutcome
    data class Bytes(val bytes:ByteArray):FolderOutcome
    data class Thumbnail(val version:String,val bytes:ByteArray):FolderOutcome
    data class Written(val count:Int):FolderOutcome
    data object Applied:FolderOutcome
    data class Partition(val id:String):FolderOutcome
    data class Digest(val sha256:String):FolderOutcome
    data class Failed(val uncertain:Boolean,val message:String):FolderOutcome
}

/** Actual installed-service broad folder requester. Retain Identity for the
 * original inspected account/device/epoch; no old authority/CLI fallback. */
class LinkedFolderClient(context:Context,val identity:Identity,private val trust:ProviderTrust) {
    private val app=context.applicationContext
    private fun run(q:FolderQuery,timeout:Long):Call<FolderOutcome> = submit(timeout){pending->
        socket(app,trust,pending){io->
            val confirmed=confirmResourceMode(io.input,io.output,identity,FOLDER_MODE_REQUEST,pending::effect)
            if(confirmed !is Result.Ok)return@socket confirmed.map{error("Unreachable confirmation")}
            writeFolderFrame(io.output,q.metadata,q.raw)
            io.shutdownWrite()
            val result=folderReceipt(readFolderFrame(io.input),q,identity)
            if(io.input.read()!=-1)throw IOException("Trailing folder response")
            Result.Ok(result)
        }
    }
    fun roots(timeoutMillis:Long=20_000)=run(folderQuery(identity,"roots"),timeoutMillis)
    fun list(id:String,timeoutMillis:Long=20_000)=run(folderQuery(identity,"list",id),timeoutMillis)
    fun stat(id:String,timeoutMillis:Long=20_000)=run(folderQuery(identity,"stat",id),timeoutMillis)
    fun read(id:String,offset:Long,length:Int,timeoutMillis:Long=20_000)=run(folderQuery(identity,"read",id,offset,length),timeoutMillis)
    fun thumbnail(id:String,version:String,timeoutMillis:Long=20_000)=run(folderQuery(identity,"thumbnail",id,version=version),timeoutMillis)
    fun create(id:String,name:String,mime:String,timeoutMillis:Long=20_000)=run(folderQuery(identity,"create",id,name=name,mime=mime),timeoutMillis)
    fun rename(id:String,name:String,parent:String?=null,timeoutMillis:Long=20_000)=run(folderQuery(identity,"rename",id,name=name,parent=parent),timeoutMillis)
    fun truncate(id:String,size:Long,timeoutMillis:Long=20_000)=run(folderQuery(identity,"truncate",id,size=size),timeoutMillis)
    /** Callers retain [bytes] unchanged until completion. Raw block travels once. */
    fun write(id:String,offset:Long,bytes:ByteArray,timeoutMillis:Long=20_000)=run(folderQuery(identity,"write",id,offset=offset,raw=bytes),timeoutMillis)
    fun delete(id:String,timeoutMillis:Long=20_000)=run(folderQuery(identity,"delete",id),timeoutMillis)
    fun trash(id:String,timeoutMillis:Long=20_000)=run(folderQuery(identity,"trash",id),timeoutMillis)
    fun restore(id:String,timeoutMillis:Long=20_000)=run(folderQuery(identity,"restore",id),timeoutMillis)
    fun mount(id:String,timeoutMillis:Long=20_000)=run(folderQuery(identity,"mount",id),timeoutMillis)
    fun unmount(id:String,timeoutMillis:Long=20_000)=run(folderQuery(identity,"unmount",id),timeoutMillis)
    fun digest(id:String,size:Long,version:String,timeoutMillis:Long=20_000)=run(folderQuery(identity,"digest",id,size=size,version=version),timeoutMillis)
}

sealed interface FolderHostOpen {
    data class Opened(val session:LinkedFolderHostSession):FolderHostOpen
    data class Failed(val message:String,val uncertain:Boolean):FolderHostOpen
}
/** Original native selected operation, not a generic filesystem authority.
 * Host must separately validate its current explicit grant and opaque handle.
 * Each issued object belongs to its exact session and can settle only once. */
class FolderHostRequest internal constructor(val id:Long,private val command:String,val raw:ByteArray) {
    fun operation():JSONObject=JSONObject(command)
}
sealed interface FolderHostEvent {
    data class Request(val request:FolderHostRequest):FolderHostEvent
    data class Retired(val reason:String):FolderHostEvent
}
sealed interface FolderHostSettlement {
    data object Sent:FolderHostSettlement
    data class Unknown(val reason:String):FolderHostSettlement
}

/** Retained native mode9. One actual descriptor and one original host request
 * at a time; idle next() has no polling timer, cancel closes original FD.
 * Host I/O occurs outside the SDK, under the host application's real grants. */
class LinkedFolderHostSession private constructor(val identity:Identity,private val retained:RetainedResourceSession):Closeable {
    private val original=AtomicReference<FolderHostRequest?>(null)
    private var last=0L
    companion object {
        @JvmStatic fun open(context:Context,trust:ProviderTrust,expected:Identity,demandToken:String,
            timeoutMillis:Long=15_000):Call<FolderHostOpen> {
            val claim=folderHostClaim(demandToken)
            return openRetained<FolderFailure?,FolderHostOpen>(context,trust,timeoutMillis,{io,pending->
                val confirmed=confirmResourceMode(io.input,io.output,expected,FOLDER_MODE_HOST,pending::effect)
                if(confirmed !is Result.Ok) confirmed.map{error("Unreachable host confirmation")}
                else {
                    writeFolderFrame(io.output,claim)
                    val frame=readFolderFrame(io.input)
                    val rejected=failure(frame)
                    if(rejected!=null)Result.Ok(rejected)
                    else {
                        if(frame.meta.opt("kind")!="claimed"||!jsonKeys(frame.meta,"kind")||frame.raw.isNotEmpty())
                            throw IOException("Invalid folder host claim receipt")
                        Result.Ok(null)
                    }
                }
            },{ refused,session ->
                if(refused==null)FolderHostOpen.Opened(LinkedFolderHostSession(expected,session))
                else { session.close();FolderHostOpen.Failed(refused.message,refused.uncertain) }
            })
        }
    }
    fun next():Call<FolderHostEvent> = retained.command(null){io,_->
        if(original.get()!=null)return@command Pair(Result.Rejected,true)
        val frame=readFolderFrame(io.input)
        val retired=failure(frame)
        if(retired!=null)return@command Pair(Result.Ok(FolderHostEvent.Retired(retired.message)),false)
        val request=hostRequest(frame,last)
        check(original.compareAndSet(null,request));last=request.id
        Pair(Result.Ok(FolderHostEvent.Request(request)),true)
    }
    /** [result] is the actual local operation receipt, not an arbitrary
     * remote command. Bytes are retained immutable through completion. */
    fun reply(request:FolderHostRequest,result:Any,raw:ByteArray=ByteArray(0),
              timeoutMillis:Long=20_000):Call<FolderHostSettlement> = retained.command(timeoutMillis){io,pending->
        if(original.get()!==request)return@command Pair(Result.Rejected,true)
        require(result is JSONObject||result is JSONArray)
        if(!pending.effect())return@command Pair(Result.Cancelled,false)
        writeFolderFrame(io.output,JSONObject().put("kind","reply").put("request_id",request.id).put("result",result),raw)
        val settled=hostSettlement(readFolderFrame(io.input),request.id)
        check(original.compareAndSet(request,null))
        Pair(Result.Ok(settled),true)
    }
    override fun close()=retained.close()
}
