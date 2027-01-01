package com.smallthingz.centeral

import android.content.*
import android.net.Uri
import android.os.*
import android.provider.Settings
import org.json.*
import java.io.*
import java.net.*

private const val CLIENT="app.itsmesamey.mykb"
private const val TOPIC="mykb.sync"

// The provider endpoint stays inside Central. Callers cannot choose the app,
// destination, operation, tunnel, or message body.
private class Channel(ctx:Context) {
    private val endpoint=JSONObject(File(ctx.filesDir,"run/centeral/endpoint.json").readText())
    fun call(op:String,kind:String,args:JSONObject=JSONObject()):JSONObject {
        val frame=JSONObject().put("token",endpoint.getString("token")).put("app_id",CLIENT)
            .put("request",args.put("operation",op)).toString().toByteArray()
        return Socket().use { s ->
            s.soTimeout=if(op=="wait_events")32000 else 6500
            s.connect(InetSocketAddress("127.0.0.1",endpoint.getInt("port")),1000)
            DataOutputStream(s.getOutputStream()).apply {writeInt(frame.size);write(frame)}
            val input=DataInputStream(s.getInputStream())
            val n=input.readInt()
            check(n in 1..4194304)
            val reply=JSONObject(String(ByteArray(n).also {input.readFully(it)},Charsets.UTF_8))
            check(reply.optString("result")==kind)
            reply
        }
    }
    val account=call("get_identity","identity").getJSONObject("data").getString("public_key")
    fun roster():List<JSONObject> {
        val rows=call("list_devices","devices").getJSONArray("data")
        return (0 until rows.length()).map{rows.getJSONObject(it)}.filterNot{it.getBoolean("revoked")}
    }
    fun open(id:String,tunnel:String):Int {
        val target=JSONObject().put("type","device").put("device_id",id)
        val r=call("open_local_tcp_forward","local_forward",JSONObject().put("target",target)
            .put("tunnel_id",tunnel)).getJSONObject("data")
        check(r.getString("host")=="127.0.0.1")
        return r.getInt("port").also { check(it in 1..65535) }
    }
}

private fun Context.selected():Boolean =
    Settings.Secure.getString(contentResolver,Settings.Secure.DEFAULT_INPUT_METHOD)?.substringBefore('/')==CLIENT &&
        packageManager.checkPermission("$packageName.permission.KEYBOARD_EVENTS",CLIENT)==0

private data class Offer(val device:String,val proof:String,val owner:Channel,val at:Long=SystemClock.elapsedRealtime())
class KeyboardEvents:ContentProvider() {
    companion object {
        @Volatile private var offer:Offer?=null
        fun listen(app:Context,service:java.lang.Process) {
            var delay=1000L
            while(service.isAlive){
                try {
                    val channel=Channel(app)
                    val local=channel.roster().single {it.getBoolean("current")}.getString("id")
                    channel.call("register_app","app",JSONObject().put("display_name","mykb").put("protocols",JSONArray().put(TOPIC)))
                    var seq=0L
                    // Skip old sessions on restart. Only a fresh offer can wake the client.
                    while(service.isAlive){
                        val rows=channel.call("poll_events","events",JSONObject().put("after_sequence",seq).put("limit",64)).getJSONArray("data")
                        if(rows.length()==0)break
                        seq=rows.getJSONObject(rows.length()-1).getLong("sequence")
                    }
                    delay=1000L
                    android.util.Log.i("CentralWake","Keyboard subscription ready")
                    if(app.selected())signal(app,"Ready")
                    while(service.isAlive){
                        val rows=channel.call("wait_events","events",JSONObject().put("after_sequence",seq)
                            .put("limit",64).put("timeout_ms",25000)).getJSONArray("data")
                        for(i in 0 until rows.length()){
                            val record=rows.getJSONObject(i)
                            seq=record.getLong("sequence")
                            val e=record.getJSONObject("event")
                            val target=e.optJSONObject("target")
                            if(e.optString("type")!="message" || e.optString("from")!=channel.account ||
                                e.optString("protocol")!=TOPIC || target?.optString("type")!="device" ||
                                target.optString("device_id")!=local || !app.selected())continue
                            val bytes=e.getJSONArray("payload")
                            if(bytes.length()!=193)continue
                            val text=String(ByteArray(193){bytes.getInt(it).toByte()},Charsets.US_ASCII)
                            if(!text.matches(Regex("[0-9a-f]{64}:[0-9a-f]{128}")))continue
                            val device=text.take(64)
                            if(channel.roster().none{!it.getBoolean("current") && it.getString("id")==device})continue
                            offer=Offer(device,text.takeLast(128),channel)
                            signal(app,"Offer")
                            android.util.Log.d("CentralWake","Offer delivered")
                        }
                    }
                } catch(e:Exception) {
                    android.util.Log.w("CentralWake","Subscription suspended: "+e.javaClass.simpleName)
                    if(service.isAlive)Thread.sleep(delay)
                    delay=minOf(30000L,delay*2)
                }
            }
        }
        private fun signal(ctx:Context,event:String){
            val intent=Intent("dev.mykb.$event").setClassName(CLIENT,"dev.mykb.Wake")
            ctx.sendBroadcast(intent,"${ctx.packageName}.permission.KEYBOARD_EVENTS")
        }
    }
    override fun call(method:String,arg:String?,extras:Bundle?):Bundle {
        val app=requireNotNull(context)
        app.enforceCallingPermission("${app.packageName}.permission.KEYBOARD_EVENTS","Keyboard only")
        if(callingPackage!=CLIENT || app.packageManager.getPackagesForUid(Binder.getCallingUid())?.singleOrNull()!=CLIENT ||
            !app.selected()) throw SecurityException("Selected keyboard only")
        val out=Bundle()
        when(method){
            "wake" -> {
                val c=Channel(app)
                val desktops=c.roster().filter{!it.getBoolean("current") && !it.getString("platform").contains("android",true)}
                val dc=desktops.singleOrNull() ?: desktops.single{it.getString("name").startsWith("DC",true)}
                val port=c.open(dc.getString("id"),"mykb-wake")
                Socket().use {
                    it.connect(InetSocketAddress("127.0.0.1",port),1000)
                    it.getOutputStream().write(1)
                    it.soTimeout=3500
                    check(it.getInputStream().read()==1)
                }
                out.putBoolean("ok",true)
            }
            "open" -> {
                val o=requireNotNull(offer)
                check(SystemClock.elapsedRealtime()-o.at<60000)
                check(o.owner.roster().any{it.getString("id")==o.device && !it.getBoolean("current")})
                out.putInt("port",o.owner.open(o.device,"mykb"))
                out.putString("proof",o.proof)
            }
            else -> throw IllegalArgumentException()
        }
        return out
    }
    override fun onCreate()=true
    override fun getType(uri:Uri):String?=null
    override fun query(uri:Uri,p:Array<out String>?,s:String?,a:Array<out String>?,o:String?)=null
    override fun insert(uri:Uri,v:ContentValues?)=null
    override fun update(uri:Uri,v:ContentValues?,s:String?,a:Array<out String>?)=0
    override fun delete(uri:Uri,s:String?,a:Array<out String>?)=0
}
