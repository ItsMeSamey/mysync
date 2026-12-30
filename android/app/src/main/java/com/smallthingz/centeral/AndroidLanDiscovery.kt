package com.smallthingz.centeral

import android.content.Context
import android.content.pm.PackageManager
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import androidx.annotation.Keep
import androidx.core.content.ContextCompat
import org.json.JSONArray
import org.json.JSONObject
import java.net.Inet4Address
import java.util.concurrent.ScheduledThreadPoolExecutor
import java.util.concurrent.TimeUnit

@Keep internal object AndroidLanNative {
    external fun prepare(account:String,provider:String,generation:Long,callback:AndroidLanRetirementCallback):String
    external fun activate(generation:Long,scope:String):String
    external fun fence(generation:Long):String
    external fun retire(generation:Long):String
}
@Keep internal class AndroidLanRetirementCallback(private val notify:(Long)->Unit) {
    @Keep fun ownerRetired(generation:Long)=notify(generation)
}
internal interface LanAccountSession:AutoCloseable {
    fun accountChanged(account:String?,generation:Long)
    fun providerReady() {}
}
internal data class LanAddress(val address:String,val prefix:Int)
internal data class LanLink(val network:Long,val name:String,val addresses:List<LanAddress>) {
    fun wire()=JSONObject().put("interface",name).put("addresses",JSONArray(addresses.map{
        JSONObject().put("address",it.address).put("prefix",it.prefix)
    })).toString()
}
internal data class LanDesired(val session:Any,val account:String,val accountGeneration:Long,val link:LanLink)
internal interface LanPlatform {
    fun owner():LocalProviderOwner?
    fun prepare(owner:LocalProviderOwner,generation:Long,retired:(Long)->Unit):String
    fun activate(generation:Long,link:LanLink):String
    fun fence(generation:Long)
    fun retire(generation:Long):String
    fun multicast():AutoCloseable
}
internal fun interface LanScheduler {
    fun schedule(delayMillis:Long,work:()->Unit):AutoCloseable
}

/** One process-wide serialized owner. Old foreground owners keep their actual multicast lease
 * until the original native token's Retired reply, even across service/account replacement.
 * Active steady state has no polling; only explicit pending/cleanup debt receives a retry. */
internal class LanLifecycle(private val platform:LanPlatform,private val scheduler:LanScheduler,
                            private val clock:()->Long={android.os.SystemClock.elapsedRealtime()}) {
    private val guard=Any()
    private var desired:LanDesired?=null
    private var blocked:LanDesired?=null
    private var current:Original?=null
    private var scheduled:AutoCloseable?=null
    private var nextGeneration=0L
    private var scheduleRevision=0L
    private var providerRecheck=false
    private class Original(val generation:Long,val desired:LanDesired,val started:Long) {
        var multicast:AutoCloseable?=null
        var prepared=false
        var provider:LocalProviderOwner?=null
        var active=false
        var retiring=false
        var retireAttempts=0
    }
    fun replace(next:LanDesired?)=synchronized(guard){
        if(next==desired)return@synchronized
        desired=next;blocked=null
        current?.takeIf{it.desired!=next}?.let(::fence)
        schedule(0)
    }
    private fun ownerRetired(generation:Long)=synchronized(guard){
        val exact=current?.takeIf{it.generation==generation}?:return@synchronized
        if(!exact.retiring&&desired==exact.desired)blocked=desired
        fence(exact);schedule(0)
    }
    fun providerReady()=synchronized(guard){
        // A trusted native bootstrap-ready signal, not a periodic snapshot. A
        // same-provider notification never restarts a healthy LAN owner.
        providerRecheck=true;blocked=null;schedule(0)
    }
    private fun fence(original:Original){
        original.retiring=true
        // Native fence is only a short registry lookup + exact atomic token.
        // It cannot block awaiting the daemon or release the Android lock.
        if(original.prepared)runCatching{platform.fence(original.generation)}
    }
    private fun schedule(delay:Long){
        scheduled?.close()
        val revision=++scheduleRevision
        scheduled=scheduler.schedule(delay){
            val run=synchronized(guard){if(revision!=scheduleRevision)false else {scheduled=null;true}}
            if(run)drain()
        }
    }
    private fun valid(original:Original)=synchronized(guard){current===original&&!original.retiring&&desired==original.desired}
    private fun block(original:Original)=synchronized(guard){
        if(desired==original.desired)blocked=desired
        fence(original)
    }
    private fun drain(){
        val original=synchronized(guard){
            current?:desired?.takeUnless{it==blocked}?.let{
                check(nextGeneration<Long.MAX_VALUE)
                Original(++nextGeneration,it,clock()).also{current=it}
            }
        }?:return
        if(!valid(original)) { retire(original);return }
        val inspectProvider=synchronized(guard){providerRecheck.also{providerRecheck=false}}
        if(inspectProvider&&original.prepared){
            val now=runCatching{platform.owner()}.getOrNull()
            if(now!=null&&now!=original.provider){synchronized(guard){fence(original)};retire(original);return}
        }
        if(original.active)return
        try {
            if(!original.prepared){
                val owner=platform.owner()?.takeIf{it.accountId==original.desired.account}
                    ?:run { block(original);retire(original);return }
                if(!valid(original)){retire(original);return}
                original.provider=owner
                check(platform.prepare(owner,original.generation,::ownerRetired)=="prepared")
                synchronized(guard){original.prepared=true;if(!valid(original))fence(original)}
                if(!valid(original)){retire(original);return}
            }
            if(original.multicast==null){
                original.multicast=platform.multicast()
                if(!valid(original)){retire(original);return}
            }
            when(platform.activate(original.generation,original.desired.link)){
                "retired" -> { block(original);settle(original);return }
                "active" -> synchronized(guard){
                    if(valid(original))original.active=true else {fence(original);schedule(0)}
                }
                "pending" -> synchronized(guard){
                    if(!valid(original)||clock()-original.started>125_000){block(original);schedule(0)}
                    else schedule(4_000) // exact signed-freshness debt only, not idle polling
                }
                else -> {block(original);retire(original)}
            }
        }catch (_:Exception){block(original);retire(original)}
        catch (_:LinkageError){block(original);retire(original)}
    }
    private fun retire(original:Original){
        synchronized(guard){fence(original)}
        val retired=runCatching{platform.retire(original.generation)=="retired"}.getOrDefault(false)
        if(retired)settle(original)
        else synchronized(guard){
            if(current===original){
                // Never infer retirement from Stale or a missing response. Keep exact lease.
                original.retireAttempts++
                if(original.retireAttempts<=5)schedule(if(original.retireAttempts==1)5_000 else 30_000)
                else android.util.Log.w("MySync","Original LAN retirement remains pending")
            }
        }
    }
    private fun settle(original:Original){
        // Native has acknowledged the exact original retirement. Release before admitting a successor.
        try { original.multicast?.close() }catch(_:RuntimeException){
            synchronized(guard){if(current===original)schedule(5_000)};return
        }
        synchronized(guard){
            if(current===original){current=null;schedule(0)}
        }
    }
}

internal object AndroidLanDiscovery {
    private var active:NetworkOwner?=null
    private var lifecycle:LanLifecycle?=null
    private val main=Handler(Looper.getMainLooper())
    fun start(context:Context):LanAccountSession {
        val app=context.applicationContext
        active?.close()
        val owner=NetworkOwner(app,lifecycle?:create(app).also{lifecycle=it})
        active=owner
        owner.start()
        return owner
    }
    fun permissionChanged(){if(Looper.myLooper()==Looper.getMainLooper())active?.refresh() else main.post{active?.refresh()}}
    private fun create(app:Context):LanLifecycle {
        val worker=ScheduledThreadPoolExecutor(1){r->Thread(r,"MySync-LAN").apply{isDaemon=true}}.apply{
            removeOnCancelPolicy=true;setKeepAliveTime(5,TimeUnit.SECONDS);allowCoreThreadTimeOut(true)
        }
        val scheduler=LanScheduler { delay,job ->
            val future=worker.schedule(Runnable{job()},delay,TimeUnit.MILLISECONDS)
            AutoCloseable{future.cancel(false)}
        }
        return LanLifecycle(object:LanPlatform {
            override fun owner()=LocalIntegrationRuntime.owner()
            override fun prepare(owner:LocalProviderOwner,generation:Long,retired:(Long)->Unit)=AndroidLanNative.prepare(owner.accountId,owner.providerGeneration,generation,AndroidLanRetirementCallback(retired))
            override fun activate(generation:Long,link:LanLink)=AndroidLanNative.activate(generation,link.wire())
            override fun fence(generation:Long){AndroidLanNative.fence(generation)}
            override fun retire(generation:Long)=AndroidLanNative.retire(generation)
            override fun multicast():AutoCloseable {
                val wifi=app.getSystemService(WifiManager::class.java)?:error("Wi-Fi multicast unavailable")
                val lock=wifi.createMulticastLock("MySync:LAN").apply{setReferenceCounted(false);acquire()}
                return AutoCloseable{if(lock.isHeld)lock.release()}
            }
        },scheduler)
    }
    private class NetworkOwner(private val app:Context,private val lifecycle:LanLifecycle):LanAccountSession {
        private val connectivity=app.getSystemService(ConnectivityManager::class.java)
        private val links=mutableMapOf<Network,LanLink>()
        private var account:Pair<String,Long>?=null
        private var registered=false
        private var closed=false
        private val callback=object:ConnectivityManager.NetworkCallback(){
            override fun onLinkPropertiesChanged(network:Network,properties:LinkProperties){
                if(closed||active!==this@NetworkOwner)return
                val name=properties.interfaceName
                val addresses=properties.linkAddresses.mapNotNull{entry->
                    val address=entry.address as? Inet4Address?:return@mapNotNull null
                    if(address.isLoopbackAddress||entry.prefixLength !in 1..31)null else LanAddress(address.hostAddress?:return@mapNotNull null,entry.prefixLength)
                }.distinctBy{it.address}.sortedBy{it.address}
                if(name.isNullOrBlank()||addresses.isEmpty()||addresses.size>4)links.remove(network)
                else links[network]=LanLink(network.networkHandle,name,addresses)
                refresh()
            }
            override fun onLost(network:Network){if(!closed&&active===this@NetworkOwner){links.remove(network);refresh()}}
        }
        fun start(){
            try {
                // Passive ordinary Wi-Fi only; no Internet/validated requirement, no network binding.
                connectivity?.registerNetworkCallback(NetworkRequest.Builder().addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
                    .addCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN).build(),callback,main)
                registered=connectivity!=null
            }catch(_:RuntimeException){android.util.Log.w("MySync","Wi-Fi discovery observation unavailable")}
        }
        override fun accountChanged(account:String?,generation:Long){if(!closed){this.account=account?.let{it to generation};refresh()}}
        override fun providerReady(){if(!closed&&active===this)lifecycle.providerReady()}
        fun refresh(){
            if(closed||active!==this)return
            val granted=Build.VERSION.SDK_INT<37||ContextCompat.checkSelfPermission(app,LOCAL_NETWORK_PERMISSION)==PackageManager.PERMISSION_GRANTED
            val own=account
            val link=links.values.minByOrNull{it.network}
            lifecycle.replace(if(granted&&own!=null&&link!=null)LanDesired(this,own.first,own.second,link)else null)
        }
        override fun close(){
            if(closed)return
            closed=true
            if(active===this){active=null;lifecycle.replace(null)}
            if(registered)runCatching{connectivity?.unregisterNetworkCallback(callback)}
            links.clear();account=null
        }
    }
}
