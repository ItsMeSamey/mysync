package com.smallthingz.centeral

import android.content.ContentProvider
import android.content.ContentValues
import android.database.Cursor
import android.net.Uri
import android.os.Bundle

/** Android IPC surface for local applications using Centeral. */
class CenteralProvider : ContentProvider() {
    override fun onCreate(): Boolean {
        val app = context?.applicationContext ?: return false
        RustBridge.initialize(app)
        runCatching { CenteralBackgroundService.start(app) }
        return true
    }

    override fun call(method: String, arg: String?, extras: Bundle?): Bundle {
        if (method != METHOD_REQUEST) throw IllegalArgumentException("unknown Centeral IPC method")
        val appId = extras?.getString(KEY_APP_ID)
            ?: throw IllegalArgumentException("missing app_id")
        val request = extras.getString(KEY_REQUEST)
            ?: throw IllegalArgumentException("missing request")
        val caller = callingPackage
            ?: throw SecurityException("Centeral IPC requires an identifiable Android package")
        if (caller != appId) {
            throw SecurityException("app_id must match the calling Android package")
        }
        val app = context?.applicationContext
            ?: throw IllegalStateException("Centeral provider has no application context")
        // ContentProvider calls run on Binder threads. Bootstrap here if the
        // foreground service has not finished yet, rather than doing network
        // startup on the process main thread in onCreate().
        RustBridge.nativeBootstrap(app.filesDir.absolutePath)
        return Bundle().apply {
            putString(KEY_RESPONSE, RustBridge.nativeRequest(appId, request))
        }
    }

    override fun getType(uri: Uri): String = "application/vnd.smallthingz.centeral.alpha+json"
    override fun query(
        uri: Uri,
        projection: Array<out String>?,
        selection: String?,
        selectionArgs: Array<out String>?,
        sortOrder: String?,
    ): Cursor? = null
    override fun insert(uri: Uri, values: ContentValues?): Uri? = null
    override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?): Int = 0
    override fun update(
        uri: Uri,
        values: ContentValues?,
        selection: String?,
        selectionArgs: Array<out String>?,
    ): Int = 0

    companion object {
        const val METHOD_REQUEST = "request"
        const val KEY_APP_ID = "app_id"
        const val KEY_REQUEST = "request"
        const val KEY_RESPONSE = "response"
    }
}
