package com.smallthingz.centeral.transfer

import android.content.Context
import android.system.Os
import android.system.OsConstants
import java.io.File

/**
 * Resolve platform-owned ancestor aliases only at the Context's app-private root.
 * Journal children are derived afterwards and retain their strict no-symlink checks.
 * This does not migrate, recreate, or erase any saved transfer data.
 */
internal fun transferPrivateRoot(context: Context): File = resolvePrivateContextRoot(context.noBackupFilesDir)

/** Only for platform Context roots; journal children must retain their own checks. */
internal fun resolvePrivateContextRoot(root: File): File {
    val supplied = root.absoluteFile
    val before = Os.lstat(supplied.path)
    val uid = Os.getuid()
    check(OsConstants.S_ISDIR(before.st_mode) && before.st_uid == uid) {
        "Transfer app-private root is not an owned direct directory"
    }
    val canonical = supplied.canonicalFile
    val resolved = Os.lstat(canonical.path)
    check(OsConstants.S_ISDIR(resolved.st_mode) && resolved.st_uid == uid &&
        resolved.st_dev == before.st_dev && resolved.st_ino == before.st_ino) {
        "Transfer app-private root identity changed during resolution"
    }
    val after = Os.lstat(supplied.path)
    check(OsConstants.S_ISDIR(after.st_mode) && after.st_uid == uid &&
        after.st_dev == resolved.st_dev && after.st_ino == resolved.st_ino &&
        supplied.canonicalFile == canonical && canonical.canonicalFile == canonical) {
        "Transfer app-private root changed during resolution"
    }
    return canonical
}
