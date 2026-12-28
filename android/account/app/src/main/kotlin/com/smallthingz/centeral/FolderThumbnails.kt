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
import java.util.concurrent.*

internal const val THUMB_EDGE=128
internal const val THUMB_MAX=96*1024
private val versionPattern=Regex("[a-f0-9]{64}")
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
    val future=decoder.submit<ByteArray> { block(signal) }
    return try { future.get(6,TimeUnit.SECONDS) }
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
            check(raster.compress(Bitmap.CompressFormat.PNG,100,out))
            out.toByteArray().also{require(it.size<=THUMB_MAX)}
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
