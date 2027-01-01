package com.smallthingz.centeral

import android.content.Context
import android.os.Environment
import android.os.storage.StorageManager
import android.os.storage.StorageVolume
import org.json.JSONObject

internal fun StorageVolume.sharedKey(): String? =
    (if (isPrimary) "primary" else uuid)?.let { "volume:$it" }

internal fun Context.shareableVolumes(edit: Boolean) =
    getSystemService(StorageManager::class.java).storageVolumes.filter {
        it.sharedKey() != null && it.directory != null &&
            (it.state == Environment.MEDIA_MOUNTED || !edit && it.state == Environment.MEDIA_MOUNTED_READ_ONLY)
    }

// No peer-supplied path. Recheck each request, including already open files.
private fun Context.volumeCommand(key: String, edit: Boolean, command: JSONObject, whole: Boolean) {
    check(publicStorageEnabled())
    val volume = shareableVolumes(edit).single { it.sharedKey() == key }
    val dir = requireNotNull(volume.directory)
    check(dir.absoluteFile == dir.canonicalFile && dir.absolutePath.startsWith("/storage/"))
    command.put("base", dir.absolutePath).put("edit", edit)
    if (whole) command.put("whole", true)
}
internal fun Context.publicVolume(key: String, edit: Boolean, command: JSONObject, whole: Boolean = false): String {
    volumeCommand(key,edit,command,whole)
    return launch("folders", "--volume").reply(command.toString().toByteArray(), 12, 2_000_000)
}

// LocalSocket allocates its underlying descriptor lazily in connect().
internal fun connectThumbnailListener(socket:android.net.LocalSocket,address:android.net.LocalSocketAddress) {
    socket.connect(address)
    socket.soTimeout=3000
}

// Only the local host may request this descriptor. The native helper owns
// the read-only checked inode and verifies its version once decoding ends.
internal fun Context.publicVolumeThumbnail(key: String, command: JSONObject, whole: Boolean, mime: String): ByteArray {
    thumbnailStage(ThumbnailStage.Admission) { volumeCommand(key,false,command,whole) }
    val random=ByteArray(32).also(java.security.SecureRandom()::nextBytes).toHexString()
    command.put("socket",random)
    val child=thumbnailStage(ThumbnailStage.BrokerPin) { launch("folders","--volume-thumbnail") }
    val timeout=deadlines.schedule({ child.destroyForcibly() },5,java.util.concurrent.TimeUnit.SECONDS)
    try {
        thumbnailStage(ThumbnailStage.BrokerPin) {
            child.outputStream.use { it.write(command.toString().toByteArray()) }
            check(child.inputStream.bufferedReader().readLine()=="ready")
        }
        android.net.LocalSocket().use { socket ->
            val marker=thumbnailStage(ThumbnailStage.BrokerHandoff) {
                connectThumbnailListener(socket,android.net.LocalSocketAddress(random,android.net.LocalSocketAddress.Namespace.ABSTRACT))
                check(socket.peerCredentials.uid==android.os.Process.myUid())
                socket.inputStream.read()
            }
            val fds=thumbnailStage(ThumbnailStage.BrokerHandoff) {
                socket.ancillaryFileDescriptors ?: emptyArray()
            }
            val result=try {
                val descriptor=thumbnailStage(ThumbnailStage.BrokerHandoff) {
                    // Always close received descriptors, even when a bad marker
                    // or descriptor count is rejected.
                    check(marker==84 && fds.size==1)
                    android.os.ParcelFileDescriptor.dup(fds.single())
                }
                descriptor.use { thumbnailStage(ThumbnailStage.Decode) { thumbnailFromDescriptor(it.fileDescriptor,mime) } }
            } finally { fds.forEach { runCatching { android.system.Os.close(it) } } }
            thumbnailStage(ThumbnailStage.Version) {
                socket.outputStream.write(75)
                socket.outputStream.flush()
                check(child.waitFor(1,java.util.concurrent.TimeUnit.SECONDS) && child.exitValue()==0)
            }
            return result
        }
    } finally { timeout.cancel(false); if(child.isAlive)child.destroyForcibly() }
}

// Some profiles have no primary storage volume. Keep Settings usable there.
internal fun publicStorageEnabled() = runCatching { Environment.isExternalStorageManager() }.getOrDefault(false)

private val rootProvider = android.net.Uri.parse("content://app.itsmesamey.myfm.rootvolume")

internal fun Context.myFmRoot(command: JSONObject? = null): String {
    val pm = packageManager
    check(pm.resolveContentProvider(rootProvider.authority!!, 0)?.packageName == "app.itsmesamey.myfm")
    check(pm.checkSignatures(packageName,"app.itsmesamey.myfm") == android.content.pm.PackageManager.SIGNATURE_MATCH)
    if (command == null) {
        check(contentResolver.call(rootProvider,"status",null,null)?.getBoolean("enabled") == true)
        return ""
    }
    val args = android.os.Bundle().apply { putByteArray("request",command.toString().toByteArray()) }
    return requireNotNull(contentResolver.call(rootProvider,"volume",null,args)?.getByteArray("reply")).decodeToString()
}
