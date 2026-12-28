package com.smallthingz.centeral

import android.app.Activity
import android.content.ContentProvider
import android.content.pm.PackageManager
import android.os.Binder
import android.os.Process

/** The future registration-only review components must call these actual OS
 * entry gates. No caller-supplied package, UID or Intent extras are accepted.
 * No Activity or provider is registered by this file. */
internal object MyFmUploadReviewCaller {
    // Activity is launched explicitly for result; Binder.getCallingUid on the
    // UI thread is not the originating Activity identity. Android's framework
    // retained callingPackage/callingActivity is authoritative here. The
    // future manifest must also require the exact signature SYNC permission.
    fun activity(activity: Activity): MyFmUploadEndpointIdentity? {
        if (activity.callingPackage != MYFM_UPLOAD_PACKAGE ||
            activity.callingActivity?.packageName != MYFM_UPLOAD_PACKAGE) return null
        val actual = verifiedMyFmUploadEndpoint(activity) ?: return null
        if (activity.packageManager.checkPermission(MYFM_UPLOAD_PERMISSION, MYFM_UPLOAD_PACKAGE) !=
            PackageManager.PERMISSION_GRANTED) return null
        return actual
    }

    // Must execute synchronously on the real ContentProvider call entry
    // before handing any work to an executor, not after clearCallingIdentity.
    fun provider(provider: ContentProvider): LocalPackagePrincipal? {
        val context = provider.context ?: return null
        if (provider.callingPackage != MYFM_UPLOAD_PACKAGE ||
            context.checkCallingPermission(MYFM_UPLOAD_PERMISSION) != PackageManager.PERMISSION_GRANTED) return null
        val callerUid = Binder.getCallingUid()
        if (callerUid == Process.myUid()) return null
        val actual = verifiedMyFmUploadEndpoint(context) ?: return null
        if (actual.principal.uid != callerUid) return null
        return actual.principal
    }
}
