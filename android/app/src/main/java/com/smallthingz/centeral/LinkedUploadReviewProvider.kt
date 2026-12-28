package com.smallthingz.centeral

import android.content.ContentProvider
import android.content.ContentValues
import android.database.Cursor
import android.net.Uri
import android.os.Bundle

/** Dedicated signed registration-only endpoint. Not in the manifest until
 * the actual native draft/registry owner, both apps and the signed physical
 * route qualify. No generic provider or filesystem operation fallback. */
class LinkedUploadReviewProvider : ContentProvider() {
    override fun onCreate(): Boolean = true

    override fun call(method: String, arg: String?, extras: Bundle?): Bundle {
        // Must obtain actual synchronous Binder caller before any executor,
        // identity clearing, Context bootstrap or native operation.
        val caller = MyFmUploadReviewCaller.provider(this)
            ?: throw SecurityException("Original folder review caller unavailable")
        require(arg == null)
        val request = requireNotNull(extras)
        require(request.keySet() == setOf("draft", "grant", "root_identity"))
        @Suppress("DEPRECATION")
        fun field(name: String): String = (request.get(name) as? String)
            ?.takeIf { localPermissionHex(it, 64) }
            ?: throw IllegalArgumentException("Invalid original folder review identity")
        val draft = field("draft")
        val grant = field("grant")
        val root = field("root_identity")
        require(setOf(draft, grant, root).size == 3)
        return when(method){
            "finalize","registration_status" -> {
                // No lazy bootstrap, replacement FGS or generic provider.
                val original=MyFmUploadHostRuntime.currentRootReviews()
                val receipt=if(method=="finalize"){
                    (original ?:throw IllegalStateException("Original folder review unavailable"))
                        .finalizeOriginal(caller,draft,grant,root)
                }else original?.observeOriginal(caller,draft,grant,root)
                Bundle().apply {
                    if(receipt==null)putString("state","unobserved")
                    else putByteArray("receipt",MyFmUploadWire.registrationReceiptBytes(receipt))
                }
            }
            "revoke","withdrawal_status" -> {
                val original=MyFmUploadHostRuntime.rootReviewForCleanup(draft)
                // No replacement current controller or fake cold status. A
                // missing memory owner stays unobserved pending actual native
                // durable cleanup-only bridge integration.
                if(original==null)Bundle().apply{putString("state","unobserved")}
                else {
                    val receipt=if(method=="revoke")original.revokeOriginal(caller,draft,grant,root)
                        else original.withdrawalStatus(caller,draft,grant,root)
                    Bundle().apply {
                        if(receipt==null)putString("state","unobserved")
                        else putByteArray("receipt",MyFmUploadWire.withdrawalReceiptBytes(receipt))
                    }
                }
            }
            else->throw UnsupportedOperationException("Unsupported folder review operation")
        }
    }

    override fun query(uri: Uri, projection: Array<out String>?, selection: String?,
        selectionArgs: Array<out String>?, sortOrder: String?): Cursor? = unsupported()
    override fun getType(uri: Uri): String? = unsupported()
    override fun insert(uri: Uri, values: ContentValues?): Uri? = unsupported()
    override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?): Int = unsupported()
    override fun update(uri: Uri, values: ContentValues?, selection: String?, selectionArgs: Array<out String>?): Int = unsupported()
    private fun unsupported(): Nothing = throw UnsupportedOperationException("Registration-only folder review")
}
