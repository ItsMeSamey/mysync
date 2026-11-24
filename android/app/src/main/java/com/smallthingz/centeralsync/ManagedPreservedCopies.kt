package com.smallthingz.centeralsync

import org.json.JSONObject

/** Historical recorded location, not a claim that the document is still present or unchanged. */
data class ManagedPreservedCopy(val originalPath: String, val savedName: String, val directory: Boolean?,
    val reason: String?) {
    companion object {
        internal fun fromSaved(record: JSONObject, expectedTree: String): ManagedPreservedCopy {
            fun text(key: String): String = record.get(key).let {
                check(it is String && it.isNotEmpty()) { "Saved copy metadata is invalid: $key" }; it
            }
            check(text("tree") == expectedTree) { "Saved copy metadata belongs to a different folder root" }
            text("id") // A location without its originally recorded document identity is incomplete.
            val directory = if (record.has("directory")) record.get("directory").let {
                check(it is Boolean) { "Saved copy kind is invalid" }; it
            } else null
            val reason = if (record.has("reason")) record.get("reason").let {
                check(it is String) { "Saved copy reason is invalid" }; it
            } else null
            return ManagedPreservedCopy(text("path"), text("name"), directory, reason)
        }
    }
}

/** The latest saved conflict history and all retained backup records, not a conflict-resolution API. */
data class ManagedPreservedCopies(
    val binding: ManagedFolderEngineBinding,
    val existingStore: Boolean,
    val lastConflictCount: Int?,
    val lastConflictMs: Long?,
    val recoveryPending: Boolean,
    val copies: List<ManagedPreservedCopy>,
)
