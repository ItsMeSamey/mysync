package com.smallthingz.mysync.client

import java.net.InetAddress
import java.net.ServerSocket
import java.net.Socket
import java.security.KeyFactory
import java.security.KeyStore
import java.security.MessageDigest
import java.security.cert.CertificateFactory
import java.security.cert.X509Certificate
import java.security.spec.PKCS8EncodedKeySpec
import java.util.Base64
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import javax.net.ssl.KeyManagerFactory
import javax.net.ssl.SSLContext
import javax.net.ssl.SSLSocket
import org.junit.Assert.*
import org.junit.Test

/** Real standard JVM TLS peer over an owned OS byte stream, separate from
 * Android PFD and native paired-owner fixtures. No user data or account. */
class KeyboardTlsTest {
    private val cert by lazy {
        requireNotNull(javaClass.getResourceAsStream("/keyboard-local-test-cert.pem")).use{
            CertificateFactory.getInstance("X.509").generateCertificate(it) as X509Certificate
        }
    }
    private val proof by lazy {
        MessageDigest.getInstance("SHA-256").digest(cert.encoded)
            .joinToString(""){(it.toInt() and 255).toString(16).padStart(2,'0')}+"e".repeat(64)
    }
    private val serverContext by lazy {
        val pem=requireNotNull(javaClass.getResourceAsStream("/keyboard-local-test-key.pem")).bufferedReader().use{it.readText()}
        val key=KeyFactory.getInstance("RSA").generatePrivate(PKCS8EncodedKeySpec(Base64.getDecoder().decode(
            pem.replace("-----BEGIN PRIVATE KEY-----","").replace("-----END PRIVATE KEY-----","").filterNot(Char::isWhitespace))))
        val store=KeyStore.getInstance(KeyStore.getDefaultType()).apply{
            load(null)
            setKeyEntry("owned-test",key,CharArray(0),arrayOf(cert))
        }
        val factory=KeyManagerFactory.getInstance(KeyManagerFactory.getDefaultAlgorithm()).apply{init(store,CharArray(0))}
        SSLContext.getInstance("TLS").apply{init(factory.keyManagers,null,null)}
    }
    private fun fixture(wrongPin:Boolean=false,truncated:Boolean=false){
        val request="{\"code\":\"${"e".repeat(64)}\",\"fixture\":true}\n".toByteArray()
        val response="{\"ok\":true,\"fixture\":\"owned\"}".toByteArray()
        val writes=AtomicInteger()
        val owner=Executors.newSingleThreadExecutor()
        ServerSocket(0,1,InetAddress.getLoopbackAddress()).use{listener->
            listener.soTimeout=4000
            val server=owner.submit {
                listener.accept().use{raw->
                    raw.soTimeout=4000
                    val tls=serverContext.socketFactory.createSocket(raw,"localhost",listener.localPort,false) as SSLSocket
                    tls.useClientMode=false
                    try{
                        tls.startHandshake()
                        val bytes=ByteArray(request.size)
                        java.io.DataInputStream(tls.inputStream).readFully(bytes)
                        assertArrayEquals(request,bytes);writes.incrementAndGet()
                        tls.outputStream.write(response,0,9);tls.outputStream.flush()
                        Thread.sleep(10)
                        tls.outputStream.write(response,9,response.size-9);tls.outputStream.flush()
                        if(truncated)raw.close() else tls.close()
                    }catch(e:Exception){if(!wrongPin)throw e}
                }
            }
            try{
                Socket(InetAddress.getLoopbackAddress(),listener.localPort).use{client->
                    client.soTimeout=4000
                    val pin=if(wrongPin)"0".repeat(64)+proof.substring(64) else proof
                    val actual=runCatching {
                        val tls=KeyboardTls.pinned(pin,client.inputStream,client.outputStream)
                        tls.handshake();tls.writeRequest(request);tls.readReply()
                    }
                    if(wrongPin||truncated)assertTrue(actual.isFailure)
                    else assertArrayEquals(response,actual.getOrThrow())
                }
                server.get(5,TimeUnit.SECONDS)
                assertEquals(if(wrongPin)0 else 1,writes.get())
            }finally{owner.shutdownNow();assertTrue(owner.awaitTermination(5,TimeUnit.SECONDS))}
        }
    }
    @Test fun genuinePinnedTlsOneRequestFragmentedAuthenticatedReply()=fixture()
    @Test fun wrongDesktopCertificateStopsBeforeAnyApplicationWrite()=fixture(wrongPin=true)
    @Test fun missingAuthenticatedCloseDoesNotAcceptTruncatedReply()=fixture(truncated=true)
}
