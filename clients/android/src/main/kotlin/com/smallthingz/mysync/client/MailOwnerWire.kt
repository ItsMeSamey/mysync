// SPDX-License-Identifier: MIT
package com.smallthingz.mysync.client

/** Only the two existing account-only BetterMail resources. The installed
 * provider derives actual app ownership. No caller-specified resource ID. */
enum class MailResource(internal val selector: Byte) {
    Credentials(1), Settings(2)
}
enum class MailDeviceList(internal val opcode: Int) {
    Own(7), AppData(8)
}
internal const val MAIL_MODE = 11
internal const val MAIL_PLAIN_MAX = 32768
internal const val MAIL_SEALED_MAX = MAIL_PLAIN_MAX + 46
internal const val MAIL_METADATA_MAX = 262144

internal fun mailPlain(value:ByteArray): Boolean = value.size in 1..MAIL_PLAIN_MAX
internal fun mailSealed(value:ByteArray): Boolean = value.size in 46..MAIL_SEALED_MAX &&
    value[0]==67.toByte() && value[1]==84.toByte() && value[2]==82.toByte() &&
    value[3]==65.toByte() && value[4]==80.toByte() && value[5]==49.toByte()
private val scalarSettings = setOf("theme","names","textSize","lines","swipeLeft","swipeRight","pageOrder")
private val groupedSettings = setOf("refresh","folders","label","avatar")
private const val BASE64 = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"

internal fun mailCredentialKey(key:String):Boolean {
    if (key=="vault-v1" || key=="vault-desktop-v1") return true
    if (!key.startsWith("vault-device-v2:")) return false
    val suffix=key.removePrefix("vault-device-v2:")
    return runCatching { textBytes(suffix,1024) }.isSuccess
}
internal fun mailSettingsKey(key:String):Boolean {
    if (key in scalarSettings) return true
    val separator=key.indexOf('.')
    if (separator<0 || key.substring(0,separator) !in groupedSettings) return false
    val id=key.substring(separator+1)
    // Canonical standard base64 encoding of exactly 32 bytes, no Android
    // API26-only java.util.Base64 dependency (the client supports API24).
    return id.length==44 && id.last()=='=' && id.take(43).all { it in BASE64 } &&
        BASE64.indexOf(id[42])%4==0
}
internal fun mailKey(resource:MailResource,key:String):ByteArray {
    require(if(resource==MailResource.Credentials)mailCredentialKey(key) else mailSettingsKey(key))
    return textBytes(key,1040)
}
internal fun mailValue(resource:MailResource,value:ByteArray):Boolean =
    if(resource==MailResource.Credentials)mailSealed(value) else value.size<=MAIL_PLAIN_MAX

/** An internal request can only be constructed by the typed builders below.
 * Output shape is checked again after the shared transport validates status
 * and exact EOF. No arbitrary mode or caller app ID is exposed publicly. */
internal class MailFrame private constructor(
    val bytes:ByteArray, val allowApplied:Boolean, val allowValue:Boolean,
    val allowAbsent:Boolean,val maxReply:Int, private val accepts:(ByteArray)->Boolean,
) {
    fun validate(value:ByteArray):ByteArray {
        if(!accepts(value)) throw java.io.IOException("Invalid mail response")
        return value
    }

    companion object {
        private fun applied(op:Int,vararg fields:ByteArray)=
            MailFrame(frame(op,*fields),true,false,false,0){it.isEmpty()}
        private fun value(op:Int,max:Int,allowAbsent:Boolean=false,vararg fields:ByteArray,
                          accepts:(ByteArray)->Boolean)=
            MailFrame(frame(op,*fields),false,true,allowAbsent,max,accepts)
        private fun metadata(op:Int,vararg fields:ByteArray)=value(op,MAIL_METADATA_MAX,false,*fields) {
            it.isNotEmpty() && it.size<=MAIL_METADATA_MAX && runCatching { utf8Mail(it) }.isSuccess
        }
        fun registerApp()=applied(1)
        fun registerResource(resource:MailResource)=applied(2,byteArrayOf(resource.selector))
        fun get(resource:MailResource,key:String)=value(3,
            if(resource==MailResource.Credentials)MAIL_SEALED_MAX else MAIL_PLAIN_MAX,true,
            byteArrayOf(resource.selector),mailKey(resource,key)){ mailValue(resource,it) }
        fun put(resource:MailResource,key:String,bytes:ByteArray):MailFrame {
            require(mailValue(resource,bytes))
            return applied(4,byteArrayOf(resource.selector),mailKey(resource,key),bytes)
        }
        fun seedCredentials(key:String,bytes:ByteArray):MailFrame {
            require(key.startsWith("vault-device-v2:")&&canonical(key.removePrefix("vault-device-v2:"))&&mailSealed(bytes))
            // Fixed historical credentials resource, no resource selector.
            return applied(11,textBytes(key,1040),bytes)
        }
        fun seal(input:ByteArray):MailFrame {
            require(mailPlain(input))
            return value(5,MAIL_SEALED_MAX,false,input,accepts=::mailSealed)
        }
        fun open(input:ByteArray):MailFrame {
            require(mailSealed(input))
            return value(6,MAIL_PLAIN_MAX,false,input,accepts=::mailPlain)
        }
        fun devices(kind:MailDeviceList)=metadata(kind.opcode)
        fun session(id:String)=metadata(9,textBytes(id,1024))
        fun sessionPeer(id:String)=metadata(10,textBytes(id,1024))
    }
}

internal fun utf8Mail(value:ByteArray):String =
    Charsets.UTF_8.newDecoder()
        .onMalformedInput(java.nio.charset.CodingErrorAction.REPORT)
        .onUnmappableCharacter(java.nio.charset.CodingErrorAction.REPORT)
        .decode(java.nio.ByteBuffer.wrap(value)).toString()
