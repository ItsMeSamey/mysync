// SPDX-License-Identifier: MIT
package com.smallthingz.mysync.client

import java.io.ByteArrayOutputStream
import java.io.EOFException
import java.io.IOException
import java.io.InputStream
import java.io.OutputStream
import java.nio.ByteBuffer
import java.security.MessageDigest
import java.security.cert.CertificateException
import java.security.cert.X509Certificate
import javax.net.ssl.SSLContext
import javax.net.ssl.SSLEngine
import javax.net.ssl.SSLEngineResult
import javax.net.ssl.SSLException
import javax.net.ssl.X509TrustManager

/** Standard platform TLS engine over the SAME installed-service descriptor.
 * One synchronous request/reply, no native TLS library, extra socket, helper
 * process, reader thread, queue or new transport. Only bounded TLS records
 * and the actual application bytes are buffered. */
internal class KeyboardTls private constructor(
    private val engine:SSLEngine,private val source:InputStream,private val sink:OutputStream,
) {
    companion object {
        private const val MAX_TLS_BUFFER=65536
        const val MAX_PAYLOAD=1200000
        internal fun withEngine(engine:SSLEngine,source:InputStream,sink:OutputStream)=
            KeyboardTls(engine,source,sink)
        fun pinned(proof:String,source:InputStream,sink:OutputStream):KeyboardTls {
            require(proof.length==128 && proof.all { it in '0'..'9' || it in 'a'..'f' })
            val expected=ByteArray(32){i->proof.substring(i*2,i*2+2).toInt(16).toByte()}
            val trust=object:X509TrustManager {
                override fun getAcceptedIssuers()=emptyArray<X509Certificate>()
                override fun checkClientTrusted(chain:Array<X509Certificate>,authType:String){
                    throw CertificateException("Unexpected client certificate")
                }
                override fun checkServerTrusted(chain:Array<X509Certificate>,authType:String) {
                    val peer=chain.firstOrNull() ?: throw CertificateException("Missing desktop certificate")
                    val actual=MessageDigest.getInstance("SHA-256").digest(peer.encoded)
                    if(!MessageDigest.isEqual(expected,actual))throw CertificateException("Unexpected desktop certificate")
                    peer.checkValidity()
                }
            }
            val context=SSLContext.getInstance("TLS").apply { init(null,arrayOf(trust),null) }
            val engine=context.createSSLEngine().apply { useClientMode=true }
            return KeyboardTls(engine,source,sink)
        }
    }
    private fun bounded(size:Int):Int {
        if(size !in 1..MAX_TLS_BUFFER)throw SSLException("Keyboard TLS buffer limit")
        return size
    }
    private var encryptedIn=ByteBuffer.allocate(bounded(engine.session.packetBufferSize)).apply{limit(0)}
    private var encryptedOut=ByteBuffer.allocate(bounded(engine.session.packetBufferSize))
    private var plain=ByteBuffer.allocate(bounded(engine.session.applicationBufferSize))
    private val empty=ByteBuffer.allocate(0)

    private fun grow(buffer:ByteBuffer,hint:Int):ByteBuffer {
        val capacity=bounded(maxOf(buffer.capacity()+1,hint,minOf(MAX_TLS_BUFFER,buffer.capacity()*2)))
        return ByteBuffer.allocate(capacity)
    }
    private fun receiveRecord() {
        encryptedIn.compact()
        if(!encryptedIn.hasRemaining()){
            val old=encryptedIn;old.flip()
            encryptedIn=grow(old,engine.session.packetBufferSize).apply{put(old)}
        }
        val count=source.read(encryptedIn.array(),encryptedIn.position(),encryptedIn.remaining())
        if(count<0){
            // A peer EOF without authenticated TLS closure is not a successful
            // reply. The application never receives possibly truncated JSON.
            engine.closeInbound()
            throw EOFException("Keyboard TLS record ended unexpectedly")
        }
        if(count==0)throw IOException("Keyboard TLS record made no progress")
        encryptedIn.position(encryptedIn.position()+count)
        encryptedIn.flip()
    }
    private fun tasks() {
        var ran=false
        while(true) {
            val task=engine.delegatedTask ?: break
            ran=true;task.run()
        }
        if(!ran)throw SSLException("Keyboard TLS delegated task unavailable")
    }
    private fun wrap(data:ByteBuffer):SSLEngineResult {
        while(true) {
            encryptedOut.clear()
            val r=engine.wrap(data,encryptedOut)
            if(r.status==SSLEngineResult.Status.BUFFER_OVERFLOW){
                if(r.bytesConsumed()!=0||r.bytesProduced()!=0)throw SSLException("Partial TLS buffer overflow")
                encryptedOut=grow(encryptedOut,engine.session.packetBufferSize);continue
            }
            if(r.status==SSLEngineResult.Status.BUFFER_UNDERFLOW)throw SSLException("TLS write underflow")
            if(encryptedOut.position()>0){
                sink.write(encryptedOut.array(),0,encryptedOut.position());sink.flush()
            }
            return r
        }
    }
    private fun unwrap():SSLEngineResult {
        while(true) {
            plain.clear()
            val r=engine.unwrap(encryptedIn,plain)
            when(r.status) {
                SSLEngineResult.Status.BUFFER_OVERFLOW -> {
                    if(r.bytesConsumed()!=0||r.bytesProduced()!=0)throw SSLException("Partial TLS plaintext overflow")
                    plain=grow(plain,engine.session.applicationBufferSize)
                }
                SSLEngineResult.Status.BUFFER_UNDERFLOW -> {
                    if(plain.position()!=0)throw SSLException("Partial TLS plaintext underflow")
                    receiveRecord()
                }
                else -> return r
            }
        }
    }
    private fun requireNoApplicationData() {
        if(plain.position()!=0)throw SSLException("Unexpected keyboard TLS application data before request")
    }
    private fun handshakeSteps() {
        // NEED_UNWRAP_AGAIN is present on modern engines; name avoids a
        // class-link dependency on an enum constant on older Android builds.
        while(true)when(engine.handshakeStatus.name){
            "NOT_HANDSHAKING","FINISHED" -> return
            "NEED_TASK" -> tasks()
            "NEED_WRAP" -> {
                val r=wrap(empty)
                if(r.status==SSLEngineResult.Status.CLOSED)throw SSLException("Keyboard TLS handshake closed")
                if(r.bytesConsumed()==0&&r.bytesProduced()==0&&engine.handshakeStatus.name=="NEED_WRAP")
                    throw SSLException("Keyboard TLS handshake made no progress")
            }
            "NEED_UNWRAP","NEED_UNWRAP_AGAIN" -> {
                val before=engine.handshakeStatus.name
                val r=unwrap();requireNoApplicationData()
                if(r.status==SSLEngineResult.Status.CLOSED)throw SSLException("Keyboard TLS handshake retired")
                if(r.bytesConsumed()==0&&r.bytesProduced()==0&&engine.handshakeStatus.name==before)
                    throw SSLException("Keyboard TLS handshake made no progress")
            }
            else -> throw SSLException("Unknown keyboard TLS handshake state")
        }
    }
    fun handshake(){engine.beginHandshake();handshakeSteps()}
    fun writeRequest(bytes:ByteArray) {
        require(bytes.isNotEmpty() && bytes.size<MAX_PAYLOAD)
        val input=ByteBuffer.wrap(bytes)
        while(input.hasRemaining()) {
            handshakeSteps()
            val r=wrap(input)
            if(r.status==SSLEngineResult.Status.CLOSED)throw SSLException("Keyboard TLS write closed")
            if(r.bytesConsumed()==0&&r.bytesProduced()==0&&engine.handshakeStatus.name=="NOT_HANDSHAKING")
                throw SSLException("Keyboard TLS write made no progress")
        }
        sink.flush()
    }
    fun readReply():ByteArray {
        val output=ByteArrayOutputStream(4096)
        while(!engine.isInboundDone) {
            when(engine.handshakeStatus.name){
                "NEED_TASK" -> {tasks();continue}
                "NEED_WRAP" -> {
                    val r=wrap(empty)
                    if(r.bytesProduced()==0&&engine.handshakeStatus.name=="NEED_WRAP")
                        throw SSLException("Keyboard TLS response handshake made no progress")
                    continue
                }
            }
            val before=engine.handshakeStatus.name
            val r=unwrap()
            val count=plain.position()
            if(count>0) {
                if(output.size()+count>=MAX_PAYLOAD)throw IOException("Oversized keyboard response")
                output.write(plain.array(),0,count)
            }
            if(r.status==SSLEngineResult.Status.CLOSED)break
            if(r.bytesConsumed()==0&&count==0&&before=="NOT_HANDSHAKING"&&engine.handshakeStatus.name==before)
                throw SSLException("Keyboard TLS response made no progress")
        }
        if(!engine.isInboundDone || output.size()==0)throw IOException("Incomplete keyboard response")
        // The desktop disconnects after its authenticated JSON response.
        // Reply with proper TLS closure on the same descriptor, not raw status
        // bytes, and allow the native duplex to settle its original stream.
        engine.closeOutbound()
        while(!engine.isOutboundDone) {
            val r=wrap(empty)
            if(engine.handshakeStatus.name=="NEED_TASK")tasks()
            if(r.bytesProduced()==0&&!engine.isOutboundDone)throw SSLException("Keyboard TLS close made no progress")
        }
        return output.toByteArray()
    }
}
