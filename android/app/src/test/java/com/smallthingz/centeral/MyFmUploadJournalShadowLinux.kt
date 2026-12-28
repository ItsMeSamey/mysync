package com.smallthingz.centeral

import android.system.ErrnoException
import android.system.OsConstants
import com.smallthingz.centeral.transfer.DirectoryChannelShadowLinux
import java.io.IOException
import java.nio.file.AccessDeniedException
import java.nio.file.FileAlreadyExistsException
import java.nio.file.Files
import java.nio.file.NoSuchFileException
import java.nio.file.Paths
import java.nio.file.attribute.PosixFilePermissions
import org.robolectric.annotation.Implementation
import org.robolectric.annotation.Implements

/** Host fixture extension of the existing real FileChannel directory model.
 * Pinned ShadowLinux.mkdir ignores mode and EEXIST; use actual host atomic
 * POSIX directory creation instead. This does not qualify Android kernel
 * descriptor races or SELinux. No production source depends on this shadow. */
@Implements(className = "libcore.io.Linux", minSdk = 26, isInAndroidSdk = false)
class MyFmUploadJournalShadowLinux : DirectoryChannelShadowLinux() {
    @Implementation
    override fun mkdir(path: String, mode: Int) {
        if (mode and 0x1ff.inv() != 0) throw ErrnoException("mkdir", OsConstants.EINVAL)
        val symbols = "rwxrwxrwx"
        val permissions = symbols.indices.map { bit -> if (mode and (1 shl (8 - bit)) != 0) symbols[bit] else '-' }.joinToString("")
        try {
            Files.createDirectory(Paths.get(path),
                PosixFilePermissions.asFileAttribute(PosixFilePermissions.fromString(permissions)))
        } catch (_: FileAlreadyExistsException) {
            throw ErrnoException("mkdir", OsConstants.EEXIST)
        } catch (_: NoSuchFileException) {
            throw ErrnoException("mkdir", OsConstants.ENOENT)
        } catch (_: AccessDeniedException) {
            throw ErrnoException("mkdir", OsConstants.EACCES)
        } catch (_: IOException) {
            throw ErrnoException("mkdir", OsConstants.EIO)
        }
    }
}
