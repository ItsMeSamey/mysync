package com.smallthingz.centeral

import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.content.ContentResolver
import android.net.Uri
import android.os.CancellationSignal
import android.util.Size
import android.media.MediaMetadataRetriever
import org.json.JSONObject
import java.io.ByteArrayOutputStream
import java.io.FileDescriptor
import java.security.MessageDigest
import java.nio.ByteBuffer
import java.util.zip.CRC32
import java.util.concurrent.*

internal const val THUMB_EDGE=128
internal const val THUMB_MAX=96*1024
private val versionPattern=Regex("[a-f0-9]{64}")
internal enum class ThumbnailStage(val code:String) {
    Admission("thumbnail_host_admission"), BrokerPin("thumbnail_host_broker_pin"),
    BrokerHandoff("thumbnail_host_broker_handoff"), Decode("thumbnail_host_decode"),
    Version("thumbnail_host_version"), Png("thumbnail_host_png"),
    Busy("thumbnail_host_busy"), Timeout("thumbnail_host_timeout")
}
internal class ThumbnailFault(val stage:ThumbnailStage):IllegalArgumentException()
internal inline fun <T> thumbnailStage(stage:ThumbnailStage,block:()->T):T =
    try { block() } catch(e:ThumbnailFault) { throw e }
    catch(_:Exception) { throw ThumbnailFault(stage) }
internal fun thumbnailError(e:Throwable):JSONObject =
    JSONObject().put("error",(e as? ThumbnailFault)?.stage?.code ?: ThumbnailStage.Admission.code)

// Bitmap.compress supplies the image codec. Reframe only its locally encoded
// bounded PNG, never the input or a peer-supplied file. Fresh sRGB raster need
// not carry an encoder-specific profile/text/physical-density chunk. Validate
// CRC, dimensions and critical structure, discard other ancillary chunks.
internal fun canonicalThumbnailPng(bytes:ByteArray):ByteArray = thumbnailStage(ThumbnailStage.Png) {
    val signature=byteArrayOf(0x89.toByte(),80,78,71,13,10,26,10)
    require(bytes.size in 33..THUMB_MAX && bytes.copyOfRange(0,8).contentEquals(signature))
    val buffer=ByteBuffer.wrap(bytes)
    val out=ByteArrayOutputStream(bytes.size).apply { write(signature) }
    var off=8;var count=0;var data=false;var dataEnded=false;var palette=false;var transparency=false
    var color=-1;var depth=-1;var paletteEntries=0;var ended=false;var dataBytes=0
    val colorHints=mutableSetOf<String>()
    while(off<bytes.size) {
        require(count<64 && off<=bytes.size-12)
        val length=buffer.getInt(off)
        require(length>=0 && length<=bytes.size-off-12)
        val end=off+12+length
        val type=bytes.copyOfRange(off+4,off+8)
        require(type.all { it.toInt() in 65..90 || it.toInt() in 97..122 } && type[2].toInt() in 65..90)
        val tag=String(type,Charsets.US_ASCII)
        val crc=CRC32().apply { update(bytes,off+4,4+length) }.value
        require(crc == Integer.toUnsignedLong(buffer.getInt(end-4)))
        if(data && tag!="IDAT" && tag!="IEND") dataEnded=true
        val keep=when(tag) {
            "IHDR" -> {
                require(count==0 && length==13)
                require(buffer.getInt(off+8) in 1..THUMB_EDGE && buffer.getInt(off+12) in 1..THUMB_EDGE)
                depth=bytes[off+16].toInt() and 255;color=bytes[off+17].toInt() and 255
                require(when(color) { 0 -> depth in setOf(1,2,4,8,16); 2,4,6 -> depth in setOf(8,16); 3 -> depth in setOf(1,2,4,8); else -> false })
                require(bytes[off+18].toInt()==0 && bytes[off+19].toInt()==0 && bytes[off+20].toInt() in 0..1)
                true
            }
            "PLTE" -> {
                require(count>0 && !data && !palette && color !in setOf(0,4) && length in 3..768 && length%3==0)
                paletteEntries=length/3;require(color!=3 || paletteEntries <= (1 shl depth));palette=true;true
            }
            "tRNS" -> {
                require(count>0 && !data && !transparency)
                require(when(color) { 0 -> length==2;2 -> length==6;3 -> palette && length in 1..paletteEntries;else -> false })
                transparency=true;true
            }
            "IDAT" -> { require(count>0 && !dataEnded && (color!=3 || palette));data=true;dataBytes+=length;true }
            "IEND" -> { require(data && dataBytes>0 && length==0 && end==bytes.size);ended=true;true }
            // Keep only fixed-format colour-space hints from the fresh raster.
            "sRGB" -> { require(count>0 && !data && !palette && colorHints.add(tag) && length==1 && bytes[off+8].toInt() in 0..3);true }
            "gAMA" -> { require(count>0 && !data && !palette && colorHints.add(tag) && length==4);true }
            "cHRM" -> { require(count>0 && !data && !palette && colorHints.add(tag) && length==32);true }
            // Animated data is not a valid result of single-raster encoding.
            "acTL","fcTL","fdAT" -> error("animated PNG")
            else -> { require(count>0 && type[0].toInt() in 97..122);false }
        }
        if(keep)out.write(bytes,off,end-off)
        off=end;count++
        if(ended)break
    }
    require(ended && off==bytes.size)
    out.toByteArray().also { require(it.size in 33..THUMB_MAX) }
}
internal fun thumbnailRequest(q:JSONObject): String {
    require(q.length()==4 && q.getString("op")=="thumbnail" && q.getInt("edge")==THUMB_EDGE)
    return q.getString("version").also { require(versionPattern.matches(it)) }
}
internal fun thumbVersion(id:String,size:Long,modified:Long):String =
    MessageDigest.getInstance("SHA-256").digest("$id:$size:$modified".toByteArray()).toHexString()
internal fun thumbnailReply(q:JSONObject,png:ByteArray):JSONObject {
    require(png.size in 33..THUMB_MAX)
    return JSONObject().put("version",thumbnailRequest(q)).put("png",android.util.Base64.encodeToString(png,android.util.Base64.NO_WRAP))
}
// One worker and no backlog. A stubborn decoder never creates a second
// thread or blocks ordinary folder requests indefinitely.
private val decoder = ThreadPoolExecutor(1,1,15,TimeUnit.SECONDS,SynchronousQueue()).apply { allowCoreThreadTimeOut(true) }
internal fun decodeThumbnail(block:(CancellationSignal)->ByteArray):ByteArray {
    val signal=CancellationSignal()
    val future=thumbnailStage(ThumbnailStage.Busy) { decoder.submit<ByteArray> { block(signal) } }
    return try { future.get(6,TimeUnit.SECONDS) }
    catch(_:TimeoutException) { throw ThumbnailFault(ThumbnailStage.Timeout) }
    catch(e:ExecutionException) { throw (e.cause as? ThumbnailFault ?: ThumbnailFault(ThumbnailStage.Decode)) }
    finally { signal.cancel(); future.cancel(true) }
}
private fun encode(bitmap:Bitmap):ByteArray {
    try {
        require(bitmap.width in 1..32768 && bitmap.height in 1..32768 &&
            bitmap.width.toLong()*bitmap.height<=16000000)
        val scale=minOf(1f,THUMB_EDGE.toFloat()/maxOf(bitmap.width,bitmap.height))
        // Use a fresh sRGB raster, never encode provider metadata or profile.
        val raster=Bitmap.createBitmap(maxOf(1,(bitmap.width*scale).toInt()),
            maxOf(1,(bitmap.height*scale).toInt()),Bitmap.Config.ARGB_8888)
        val paint=android.graphics.Paint(android.graphics.Paint.FILTER_BITMAP_FLAG)
        return try {
            android.graphics.Canvas(raster).drawBitmap(bitmap,null,
                android.graphics.Rect(0,0,raster.width,raster.height),paint)
            val out=ByteArrayOutputStream()
            thumbnailStage(ThumbnailStage.Png) {
                check(raster.compress(Bitmap.CompressFormat.PNG,100,out))
                canonicalThumbnailPng(out.toByteArray())
            }
        } finally { raster.recycle() }
    } finally { bitmap.recycle() }
}
internal fun thumbnailFromProvider(resolver:ContentResolver, uri:Uri, signal:CancellationSignal):ByteArray =
    encode(resolver.loadThumbnail(uri,Size(THUMB_EDGE,THUMB_EDGE),signal))

internal fun thumbnailFromDescriptor(fd:FileDescriptor,mime:String):ByteArray {
    if(mime=="application/pdf") {
        val descriptor=android.os.ParcelFileDescriptor.dup(fd)
        val renderer=try { android.graphics.pdf.PdfRenderer(descriptor) }
            catch(e:Exception){descriptor.close();throw e}
        return renderer.use {
            require(it.pageCount>0)
            it.openPage(0).use { page ->
                require(page.width>0 && page.height>0)
                val scale=minOf(1f,THUMB_EDGE.toFloat()/maxOf(page.width,page.height))
                val bitmap=Bitmap.createBitmap(maxOf(1,(page.width*scale).toInt()),
                    maxOf(1,(page.height*scale).toInt()),Bitmap.Config.ARGB_8888)
                bitmap.eraseColor(android.graphics.Color.WHITE)
                try { page.render(bitmap,null,null,android.graphics.pdf.PdfRenderer.Page.RENDER_MODE_FOR_DISPLAY) }
                catch(e:Exception){bitmap.recycle();throw e}
                encode(bitmap)
            }
        }
    }
    if(mime.startsWith("video/")) {
        val reader=MediaMetadataRetriever()
        try {
            reader.setDataSource(fd)
            val w=requireNotNull(reader.extractMetadata(MediaMetadataRetriever.METADATA_KEY_VIDEO_WIDTH)).toInt()
            val h=requireNotNull(reader.extractMetadata(MediaMetadataRetriever.METADATA_KEY_VIDEO_HEIGHT)).toInt()
            require(w in 1..8192 && h in 1..8192 && w.toLong()*h<=16000000)
            val scale=minOf(1f,THUMB_EDGE.toFloat()/maxOf(w,h))
            return encode(requireNotNull(reader.getScaledFrameAtTime(-1,MediaMetadataRetriever.OPTION_CLOSEST_SYNC,
                maxOf(1,(w*scale).toInt()),maxOf(1,(h*scale).toInt()))))
        } finally { reader.release() }
    }
    require(mime.startsWith("image/"))
    val options=BitmapFactory.Options().apply{inJustDecodeBounds=true}
    BitmapFactory.decodeFileDescriptor(fd,null,options)
    require(options.outWidth in 1..32768 && options.outHeight in 1..32768 &&
        options.outWidth.toLong()*options.outHeight<=16000000)
    var sample=1
    while(maxOf(options.outWidth,options.outHeight)/sample>THUMB_EDGE*2)sample*=2
    return encode(requireNotNull(BitmapFactory.decodeFileDescriptor(fd,null,
        BitmapFactory.Options().apply { inSampleSize=sample; inPreferredConfig=Bitmap.Config.ARGB_8888 })))
}
