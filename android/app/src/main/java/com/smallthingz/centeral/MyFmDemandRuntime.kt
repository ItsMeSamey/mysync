// SPDX-License-Identifier: MIT
package com.smallthingz.centeral

import android.content.Context
import android.os.Handler
import android.os.HandlerThread
import androidx.annotation.Keep
import com.smallthingz.mysync.client.Identity
import com.smallthingz.mysync.client.LinkedHostBinding as Wire
import org.json.JSONObject
import org.json.JSONTokener
import java.util.UUID
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference

internal sealed interface MyFmNativeDemandEvent {
    val demand:Wire.Demand
    data class Start(override val demand:Wire.Demand,val remainingMillis:Long):MyFmNativeDemandEvent
    data class Retire(override val demand:Wire.Demand):MyFmNativeDemandEvent
}
internal fun parseMyFmNativeDemand(raw:String):MyFmNativeDemandEvent {
    require(raw.length in 1..512)
    val parser=JSONTokener(raw)
    val q=parser.nextValue() as? JSONObject ?: error("Invalid original linked host demand")
    require(parser.nextClean()=='\u0000')
    fun string(key:String)=q.get(key) as? String ?: error("Invalid original linked demand identity")
    val kind=string("kind")
    val keys=setOf("kind","token","account","local","epoch")
    require(q.keys().asSequence().toSet()==if(kind=="start")keys+"remaining_millis" else keys)
    val demand=Wire.Demand(string("token"),Identity(string("account"),string("local"),string("epoch")))
    return when(kind){
        "start"->{
            val value=q.get("remaining_millis")
            require(value is Int||value is Long)
            val remaining=(value as Number).toLong()
            require(remaining in 1..15_000)
            MyFmNativeDemandEvent.Start(demand,remaining)
        }
        "retire"->MyFmNativeDemandEvent.Retire(demand)
        else->error("Unknown original linked host demand event")
    }
}

@Keep
internal object MyFmDemandNativeBridge {
    external fun attach(account:String,generation:String,observer:String):Boolean
    external fun next(account:String,generation:String,observer:String):String
    external fun current(account:String,generation:String,observer:String,token:String):Boolean
    external fun finish(account:String,generation:String,observer:String,token:String,result:String):Boolean
    external fun retireObserver(account:String,generation:String,observer:String):Boolean
}

/** One real Provider FGS observer per authenticated account generation.
 * One blocking native event wait and one serialized Binder handler, with
 * no polling, no UI-thread JNI or generic resource notification. Native
 * observer token retires the exact waiter even in the same Provider epoch. */
internal class MyFmDemandRuntime private constructor(private val app:Context):AutoCloseable {
    private val lock=Any()
    private var active:Run?=null
    private var closed=false
    companion object { fun start(app:Context)=MyFmDemandRuntime(app.applicationContext) }

    fun accountChanged(account:String?,generation:Long){
        val (old,next)=synchronized(lock){
            if(closed)return
            val key=account?.let{it to generation}
            if(active?.key==key)return
            val previous=active
            val replacement=key?.let{Run(it)}
            active=replacement
            previous to replacement
        }
        old?.stop()
        next?.start()
    }
    private fun isCurrent(run:Run)=synchronized(lock){!closed&&active===run}
    override fun close(){
        val old=synchronized(lock){if(closed)return;closed=true;active.also{active=null}}
        old?.stop()
    }
    private inner class Run(val key:Pair<String,Long>){
        private val alive=AtomicBoolean(true)
        private val attached=AtomicBoolean(false)
        private val cleaned=AtomicBoolean(false)
        private val observer=UUID.randomUUID().toString().replace("-","")
        private val owner=AtomicReference<LocalProviderOwner?>(null)
        private val handler=AtomicReference<Handler?>(null)
        private val binding=AtomicReference<MyFmDemandBinding?>(null)
        private val eventThread=Thread(::run,"MySync-MyFM-demand")
        @Volatile private var binderThread:HandlerThread?=null
        fun start(){eventThread.start()}
        private fun live()=alive.get()&&isCurrent(this)
        private fun retireNative(){
            val observed=owner.get()?:return
            if(attached.compareAndSet(true,false))runCatching{
                MyFmDemandNativeBridge.retireObserver(observed.accountId,observed.providerGeneration,observer)
            }
        }
        private fun clean(){
            if(!cleaned.compareAndSet(false,true))return
            binding.getAndSet(null)?.close()
            retireNative()
            binderThread?.quitSafely()
        }
        fun stop(){
            alive.set(false)
            // Never block FGS/main. If this races initial attach, the
            // waiter itself retires the exact observer in finally.
            // The handler may be waiting for the exact native Claimed
            // marker. Retire the blocked observer independently so same-
            // epoch FGS replacement cannot leave an old waiter behind.
            if(attached.get())Thread(::retireNative,"MySync-MyFM-retire").start()
            handler.get()?.post(::clean)
        }
        private fun exact(observed:LocalProviderOwner,demand:Wire.Demand)=
            demand.owner.account==observed.accountId&&demand.owner.epoch==observed.providerGeneration
        private fun nativeCurrent(observed:LocalProviderOwner,demand:Wire.Demand):Boolean =
            live()&&attached.get()&&exact(observed,demand)&&runCatching{
                MyFmDemandNativeBridge.current(observed.accountId,observed.providerGeneration,observer,demand.token)
            }.getOrDefault(false)
        private fun finish(observed:LocalProviderOwner,receipt:Wire.Receipt):Boolean =
            attached.get()&&exact(observed,receipt.demand)&&runCatching{
                MyFmDemandNativeBridge.finish(observed.accountId,observed.providerGeneration,observer,
                    receipt.demand.token,receipt.state.wire)
            }.getOrDefault(false)

        private fun run(){
            try{
                if(!live())return
                val observed=LocalIntegrationRuntime.owner()?.takeIf{it.accountId==key.first}?:return
                owner.set(observed)
                if(!live())return
                if(!MyFmDemandNativeBridge.attach(observed.accountId,observed.providerGeneration,observer))return
                attached.set(true)
                if(!live())return
                val thread=HandlerThread("MySync-MyFM-binding").apply{start()}
                binderThread=thread
                val serial=Handler(thread.looper)
                val local=MyFmDemandBinding(app,serial)
                binding.set(local);handler.set(serial)
                if(!live())return
                while(live()){
                    val raw=MyFmDemandNativeBridge.next(observed.accountId,observed.providerGeneration,observer)
                    if(raw.isEmpty())break
                    val event=parseMyFmNativeDemand(raw)
                    check(exact(observed,event.demand)){"Original folder demand owner changed"}
                    if(!live())break
                    when(event){
                        is MyFmNativeDemandEvent.Start->local.start(event.demand,event.remainingMillis,
                            stillCurrent={nativeCurrent(observed,event.demand)},
                            observe={receipt->
                                // Native verifies its actual original claimed
                                // FD/epoch; a local ACK alone never proves it.
                                if(!finish(observed,receipt)&&receipt.state==Wire.State.Claimed)
                                    local.stop(receipt.demand,15_000)
                            })
                        is MyFmNativeDemandEvent.Retire->local.stop(event.demand,15_000){
                            // Missing local binding is not worker-join proof.
                            finish(observed,Wire.Receipt(event.demand,Wire.State.Unknown,"Original local binding unavailable"))
                        }
                    }
                }
            }catch(error:Exception){
                if(live())android.util.Log.w("MySync","Original linked-host observation ended: ${error.javaClass.simpleName}")
            }finally{
                alive.set(false)
                // If native next returns before Android handler creation,
                // only this worker owns the attached observer.
                val serial=handler.get()
                if(serial==null)clean() else serial.post(::clean)
                synchronized(lock){if(active===this)active=null}
            }
        }
    }
}
