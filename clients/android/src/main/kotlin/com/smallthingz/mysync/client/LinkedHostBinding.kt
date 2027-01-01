// SPDX-License-Identifier: MIT
package com.smallthingz.mysync.client

import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Bundle
import android.os.Message
import android.os.Messenger
import android.os.Process
import android.os.UserHandle

/** Local, explicit same-signed service demand. The network peer never
 * supplies these messages or any filesystem path/operation. Actual native
 * authenticated session admission remains independently authoritative. */
object LinkedHostBinding {
    const val START=1
    const val STOP=2
    const val RESULT=3
    val component=ComponentName("app.itsmesamey.myfm","dev.myfm.centeral.LinkedFolderHostService")
    fun intent()=Intent().setComponent(component)
    data class Demand(val token:String,val owner:Identity) {
        init { require(token.length==32&&token.all{it in 'a'..'f'||it in '0'..'9'}) }
    }
    data class Command(val start:Boolean,val demand:Demand,val reply:Messenger)
    enum class State(val wire:String) {
        Claimed("claimed"),NoGrants("no_grants"),Retired("retired"),Refused("refused"),Unknown("unknown")
    }
    data class Receipt(val demand:Demand,val state:State,val reason:String?)
    private fun identity(demand:Demand)=Bundle().apply{
        putString("token",demand.token)
        putString("account",demand.owner.account)
        putString("device",demand.owner.local)
        putString("epoch",demand.owner.epoch)
    }
    private fun demand(data:Bundle)=Demand(requireNotNull(data.getString("token")),
        Identity(requireNotNull(data.getString("account")),requireNotNull(data.getString("device")),requireNotNull(data.getString("epoch"))))
    fun start(demand:Demand,reply:Messenger)=message(START,demand,reply)
    fun stop(demand:Demand,reply:Messenger)=message(STOP,demand,reply)
    private fun message(kind:Int,demand:Demand,reply:Messenger)=Message.obtain().apply{
        what=kind;data=identity(demand);replyTo=reply
    }
    fun command(message:Message):Command {
        require(message.what==START||message.what==STOP)
        require(message.obj==null&&message.arg1==0&&message.arg2==0)
        val data=message.data
        require(data.keySet()==setOf("token","account","device","epoch"))
        return Command(message.what==START,demand(data),requireNotNull(message.replyTo))
    }
    fun result(demand:Demand,state:State,reason:String?=null):Message {
        validateReason(state,reason)
        return Message.obtain().apply{
            what=RESULT;data=identity(demand).apply{putString("state",state.wire);putString("reason",reason)}
        }
    }
    fun receipt(message:Message):Receipt {
        require(message.what==RESULT&&message.obj==null&&message.arg1==0&&message.arg2==0&&message.replyTo==null)
        val data=message.data
        require(data.keySet()==setOf("token","account","device","epoch","state","reason"))
        val state=State.entries.single{it.wire==data.getString("state")}
        val reason=data.getString("reason")
        validateReason(state,reason)
        return Receipt(demand(data),state,reason)
    }
    private fun validateReason(state:State,reason:String?){
        if(state==State.Claimed||state==State.Retired)require(reason==null)
        else require(!reason.isNullOrBlank()&&reason.length<=512&&reason.none(Char::isISOControl))
    }
}

/** Verify actual framework-authenticated Messenger UID, never a field in
 * the message/Intent. Same signing cert on another app isn't sufficient. */
fun ProviderTrust.verifyHostCaller(context:Context,sendingUid:Int):Boolean=try{
    val pm=context.packageManager
    val actual=verifyProvider(context)
    sendingUid>=0&&actual==sendingUid&&sendingUid!=Process.myUid()&&
        UserHandle.getUserHandleForUid(sendingUid)==Process.myUserHandle()&&
        pm.getPackagesForUid(sendingUid)?.singleOrNull()==packageName&&
        pm.checkPermission(MySyncClient.WAKE_PERMISSION,packageName)==PackageManager.PERMISSION_GRANTED
}catch(_:Exception){false}
