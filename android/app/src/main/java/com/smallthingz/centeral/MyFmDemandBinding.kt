// SPDX-License-Identifier: MIT
package com.smallthingz.centeral

import android.content.ComponentName
import android.content.Context
import android.content.ServiceConnection
import android.os.Handler
import android.os.IBinder
import android.os.Message
import android.os.Messenger
import com.smallthingz.mysync.client.LinkedHostBinding as Wire

/** Exact outgoing OS component, pinned to the currently installed signed
 * MyFM caller; never trust a component/UID from a native peer frame. */
internal data class MyFmDemandEndpoint(
    val installation:LocalPackageInstallation,val component:ComponentName,val source:String
) {
    val uid get()=installation.principal.uid
}
internal fun verifiedMyFmDemandEndpoint(app:Context):MyFmDemandEndpoint?=try{
    val pm=app.packageManager
    val service=pm.resolveService(Wire.intent(),0)?.serviceInfo?:error("MyFM service unavailable")
    val info=service.applicationInfo?:error("MyFM application unavailable")
    val installed=verifiedMyFmFolderInstallation(app,service.packageName,info.uid)
        ?:error("MyFM installation unavailable")
    val source=info.sourceDir?:error("MyFM installation source unavailable")
    val component=ComponentName(service.packageName,service.name)
    val actual=pm.getApplicationInfo(MYFM_UPLOAD_PACKAGE,0)
    if(component!=Wire.component||info.packageName!=MYFM_UPLOAD_PACKAGE||!service.exported||!service.enabled||
        !info.enabled||service.permission!=MYFM_UPLOAD_PERMISSION||actual.uid!=info.uid||
        !source.startsWith("/")||actual.sourceDir!=source)null
    else MyFmDemandEndpoint(installed,component,source)
}catch(_:Exception){null}

/** ACK is a local lifecycle observation, never native host/peer authority.
 * The exact originating native token remains immutable. */
internal class MyFmDemandReceiptGate(private val demand:Wire.Demand,private val endpoint:MyFmDemandEndpoint){
    enum class Phase { WAITING,CLAIMED,STOPPING,CLOSED }
    var phase=Phase.WAITING;private set
    fun accept(senderUid:Int,current:MyFmDemandEndpoint?,receipt:Wire.Receipt):Wire.Receipt? {
        if(phase==Phase.CLOSED||senderUid!=endpoint.uid||current!=endpoint||receipt.demand!=demand)return null
        return when(receipt.state){
            Wire.State.Claimed->{
                if(phase!=Phase.WAITING)null else {phase=Phase.CLAIMED;receipt}
            }
            Wire.State.NoGrants,Wire.State.Refused->{
                if(phase==Phase.WAITING){phase=Phase.CLOSED;receipt}
                else if(phase==Phase.STOPPING)null
                else {phase=Phase.CLOSED;receipt.copy(state=Wire.State.Unknown)}
            }
            Wire.State.Retired,Wire.State.Unknown->{phase=Phase.CLOSED;receipt}
        }
    }
    fun stop():Boolean{
        if(phase==Phase.CLOSED||phase==Phase.STOPPING)return false
        phase=Phase.STOPPING;return true
    }
    fun disconnect(startSent:Boolean,reason:String):Wire.Receipt? {
        if(phase==Phase.CLOSED)return null
        phase=Phase.CLOSED
        return Wire.Receipt(demand,if(startSent)Wire.State.Unknown else Wire.State.Refused,reason)
    }
}

/** One explicit Android bind for one original authenticated native host
 * demand. Call only from existing MySync FGS lifecycle/native event owner.
 * No native event source is manufactured here; stillCurrent must verify the
 * original real native demand/epoch independently. No network/tunnel/UI.
 * All connection/receipt/timer transitions serialized on supplied handler. */
internal class MyFmDemandBinding(context:Context,private val handler:Handler):AutoCloseable{
    private val app=context.applicationContext
    private var active:Lease?=null
    private var closed=false
    private inner class Lease(val demand:Wire.Demand,val endpoint:MyFmDemandEndpoint,
        val stillCurrent:()->Boolean,val observe:(Wire.Receipt)->Unit){
        val gate=MyFmDemandReceiptGate(demand,endpoint)
        var bound=false
        var sent=false
        var peer:Messenger?=null
        var death:IBinder.DeathRecipient?=null
        var timeout:Runnable?=null
        val replies=Messenger(Handler(handler.looper){message->receipt(this@Lease,message);true})
        val connection=object:ServiceConnection{
            override fun onServiceConnected(name:ComponentName,binder:IBinder){handler.post{connected(this@Lease,name,binder)}}
            override fun onServiceDisconnected(name:ComponentName){handler.post{lost(this@Lease,"MyFM host service disconnected")}}
            override fun onBindingDied(name:ComponentName){handler.post{lost(this@Lease,"MyFM installation or binding changed")}}
            override fun onNullBinding(name:ComponentName){handler.post{lost(this@Lease,"MyFM host service refused binding")}}
        }
        fun current()=active===this&&!closed&&runCatching(stillCurrent).getOrDefault(false)&&verifiedMyFmDemandEndpoint(app)==endpoint
    }
    fun start(demand:Wire.Demand,remainingMillis:Long,stillCurrent:()->Boolean,observe:(Wire.Receipt)->Unit){
        require(remainingMillis in 1..15_000)
        // Remaining original route time includes local dispatch queue.
        val expiry=android.os.SystemClock.elapsedRealtime()+remainingMillis
        handler.post{
            if(closed||!runCatching(stillCurrent).getOrDefault(false)){
                observe(Wire.Receipt(demand,Wire.State.Refused,"Original linked demand retired before binding"));return@post
            }
            val endpoint=verifiedMyFmDemandEndpoint(app)
            if(endpoint==null){observe(Wire.Receipt(demand,Wire.State.Refused,"The signed MyFM host service is unavailable"));return@post}
            if(active!=null){observe(Wire.Receipt(demand,Wire.State.Refused,"Original MyFM host is already bound"));return@post}
            val time=expiry-android.os.SystemClock.elapsedRealtime()
            if(time<=0){observe(Wire.Receipt(demand,Wire.State.Refused,"Original linked demand expired"));return@post}
            val lease=Lease(demand,endpoint,stillCurrent,observe)
            active=lease
            try{
                lease.bound=app.bindService(Wire.intent(),lease.connection,Context.BIND_AUTO_CREATE)
                if(!lease.bound){lost(lease,"MyFM host service could not be bound");return@post}
                val afterBind=expiry-android.os.SystemClock.elapsedRealtime()
                if(afterBind<=0)lost(lease,"Original linked demand expired")
                else schedule(lease,afterBind,"MyFM host did not acknowledge the original demand")
            }catch(error:Exception){lost(lease,"MyFM host bind failed: ${error.javaClass.simpleName}")}
        }
    }
    private fun connected(lease:Lease,name:ComponentName,binder:IBinder){
        if(!lease.current()||name!=lease.endpoint.component){lost(lease,"Original MyFM binding changed");return}
        try{
            val death=IBinder.DeathRecipient{handler.post{lost(lease,"Original MyFM host binder died")}}
            binder.linkToDeath(death,0);lease.death=death
            val peer=Messenger(binder);lease.peer=peer
            // First possible host admission crosses uncertainty boundary.
            lease.sent=true
            peer.send(Wire.start(lease.demand,lease.replies))
        }catch(error:Exception){lost(lease,"MyFM host start failed: ${error.javaClass.simpleName}")}
    }
    private fun receipt(lease:Lease,message:Message){
        if(active!==lease)return
        // Stop acknowledgment retires exact old lease even if its native
        // demand is no longer current. Late Claimed is ignored in STOPPING.
        if((lease.gate.phase!=MyFmDemandReceiptGate.Phase.STOPPING&&!lease.current())||
            verifiedMyFmDemandEndpoint(app)!=lease.endpoint){lost(lease,"Original MyFM installation or owner changed");return}
        val original=try{Wire.receipt(message)}catch(_:Exception){return}
        val accepted=lease.gate.accept(message.sendingUid,verifiedMyFmDemandEndpoint(app),original)?:return
        when(accepted.state){
            Wire.State.Claimed->{clearTimeout(lease);try{lease.observe(accepted)}catch(_:Exception){cleanup(lease)}}
            else->{cleanup(lease);runCatching{lease.observe(accepted)}}
        }
    }
    private fun schedule(lease:Lease,millis:Long,reason:String){
        clearTimeout(lease)
        val timeout=Runnable{lost(lease,reason)}
        lease.timeout=timeout;handler.postDelayed(timeout,millis)
    }
    private fun clearTimeout(lease:Lease){lease.timeout?.let(handler::removeCallbacks);lease.timeout=null}
    private fun cleanup(lease:Lease){
        if(active!==lease)return
        active=null
        clearTimeout(lease)
        lease.death?.let{death->runCatching{lease.peer?.binder?.unlinkToDeath(death,0)}}
        lease.death=null;lease.peer=null
        if(lease.bound){lease.bound=false;runCatching{app.unbindService(lease.connection)}}
    }
    private fun lost(lease:Lease,reason:String){
        if(active!==lease)return
        val receipt=lease.gate.disconnect(lease.sent,reason)
        cleanup(lease)
        if(receipt!=null)runCatching{lease.observe(receipt)}
    }
    /** Stop only exact old demand. Retired acknowledgment is proof of the
     * MyFM worker joining; a timeout/disconnect remains explicitly unknown. */
    fun stop(demand:Wire.Demand,remainingMillis:Long,onMissing:()->Unit={}){
        require(remainingMillis in 1..15_000)
        handler.post{
            val lease=active?.takeIf{it.demand==demand}?:run{onMissing();return@post}
            if(!lease.gate.stop())return@post
            val peer=lease.peer
            if(peer==null&&!lease.sent){
                cleanup(lease);runCatching{lease.observe(Wire.Receipt(demand,Wire.State.Retired,null))};return@post
            }
            try{
                checkNotNull(peer).send(Wire.stop(demand,lease.replies))
                schedule(lease,remainingMillis,"Original MyFM host retirement unconfirmed")
            }catch(error:Exception){lost(lease,"MyFM host stop failed: ${error.javaClass.simpleName}")}
        }
    }
    /** FGS retirement does not claim local join. Native original fd/host
     * registry independently closes admission; Android unbind cancels host. */
    override fun close(){handler.post{closed=true;active?.let{lost(it,"Original MySync foreground owner retired")}}}
}
