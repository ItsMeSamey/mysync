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
internal fun Context.publicVolume(key: String, edit: Boolean, command: JSONObject): String {
    check(publicStorageEnabled())
    val volume = shareableVolumes(edit).single { it.sharedKey() == key }
    val dir = requireNotNull(volume.directory)
    check(dir.absoluteFile == dir.canonicalFile && dir.absolutePath.startsWith("/storage/"))
    command.put("base", dir.absolutePath).put("edit", edit)
    return launch("folders", "--volume").reply(command.toString().toByteArray(), 12, 2_000_000)
}

// Some profiles have no primary storage volume. Keep Settings usable there.
internal fun publicStorageEnabled() = runCatching { Environment.isExternalStorageManager() }.getOrDefault(false)
