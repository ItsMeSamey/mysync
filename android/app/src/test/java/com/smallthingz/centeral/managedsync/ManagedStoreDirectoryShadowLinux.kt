package com.smallthingz.centeral.managedsync

import android.system.OsConstants
import com.smallthingz.centeral.transfer.DirectoryChannelShadowLinux
import org.robolectric.annotation.Implements
import org.robolectric.annotation.Resetter

/**
 * ManagedAttachmentStore currently opens directories with O_RDONLY only. Model that exact
 * contract with the same real host channel/fsync/close backend; do not grant safety-flag
 * qualification to this caller. The backend's sampled-identity and host-UID limits still apply.
 */
@Implements(className = "libcore.io.Linux", minSdk = 26, isInAndroidSdk = false)
class ManagedStoreDirectoryShadowLinux : DirectoryChannelShadowLinux() {
    override fun acceptsDirectoryFlags(flags: Int): Boolean = flags == OsConstants.O_RDONLY

    companion object {
        @JvmStatic @Resetter
        fun resetManagedStoreHandles() = DirectoryChannelShadowLinux.reset()
    }
}
