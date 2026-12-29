package com.smallthingz.centeral.livefolder

import android.net.Uri
import android.provider.DocumentsContract
import org.json.JSONObject
import java.util.UUID

/** An observation of the original explicit same-package share, not authority to
 * start a native host or broaden the OS permission. No picker is needed for an
 * already retained exact tree; the current typed host still owns publication. */
internal object LegacySharedFolderMigration {
    internal data class Grant(val tree: Uri, val read: Boolean, val write: Boolean)
    internal data class Candidate(
        val id: String,
        val tree: String,
        val label: String,
        val previouslyWritable: Boolean,
        val retainedRead: Boolean,
        val retainedWrite: Boolean,
        val originalLabel: String = label,
    )
    internal enum class Status { Ready, NeedReadGrant, ExistingRoot, ExistingConflict, Stopped }
    internal data class StopKey(val account: String,val id: String,val tree: String)
    internal data class Effective(val account: String,val read: Boolean,val write: Boolean)
    /** Old remote service authenticated only a nonrevoked, noncurrent linked
     * device of this account. Current Foundation's linked-device capture applies
     * precisely that filter; no group or external account belongs to old scope. */
    fun sameScope(account: String, actualAccount: String, groups: Int, connectedAccounts: List<String>,
        current: Boolean, prospective: Boolean, exactAccountReadPolicy: Boolean, effective: List<Effective>): Boolean =
        account == actualAccount && groups == 0 && connectedAccounts.isEmpty() && current && prospective &&
            exactAccountReadPolicy && effective.any { it.account == account && it.read && !it.write } &&
            effective.all { !it.write && (!it.read || it.account == account) }
    internal data class Row(val candidate: Candidate, val status: Status)

    private fun rootKey(tree: Uri): Pair<String,String> = checkNotNull(tree.authority) to DocumentsContract.getTreeDocumentId(tree)
    /** Legacy Shares.add limited UTF-16, while resource labels use UTF-8 bytes.
     * Normalizing only display metadata keeps the exact old label and grant. */
    private fun displayLabel(original: String): String {
        val name = StringBuilder()
        var bytes = 0
        var position = 0
        while(position < original.length) {
            val code = original.codePointAt(position)
            position += Character.charCount(code)
            val shown = if(Character.isISOControl(code) || code in 0xD800..0xDFFF) "�" else String(Character.toChars(code))
            val size = shown.toByteArray(Charsets.UTF_8).size
            if(bytes + size > 255) break
            name.append(shown);bytes += size
        }
        return name.toString().ifBlank { "Shared folder" }
    }

    /** Old automatic volume/root bindings deliberately do not enter this SAF
     * migration: they depend on a different native/OS authority. */
    fun plan(account: String, records: Map<String, *>, grants: List<Grant>,
        existing: List<SafExportRecord>, stopped: Set<StopKey> = emptySet()): List<Row> {
        require(account.matches(Regex("[0-9a-f]{64}")))
        val prefix = "$account:"
        val observed = records.entries.sortedBy { it.key }.mapNotNull { (key, stored) ->
            if (!key.startsWith(prefix) || stored !is String) return@mapNotNull null
            val oldId = key.removePrefix(prefix)
            val uuid = runCatching { UUID.fromString(oldId) }.getOrNull()
                ?.takeIf { it.toString() == oldId } ?: return@mapNotNull null
            val row = runCatching { JSONObject(stored) }.getOrNull() ?: return@mapNotNull null
            if (row.has("binding") || row.has("whole") || row.keys().asSequence().toSet() != setOf("tree", "name", "writable"))
                return@mapNotNull null
            val rawTree = row.opt("tree") as? String ?: return@mapNotNull null
            val label = row.opt("name") as? String ?: return@mapNotNull null
            val write = row.opt("writable") as? Boolean ?: return@mapNotNull null
            // The old product stored at most 255 UTF-16 units. A valid old
            // Unicode or multiline label is not a reason to drop its grant.
            if (label.length > 255) return@mapNotNull null
            val tree = Uri.parse(rawTree)
            if (tree.scheme != "content" || tree.authority.isNullOrBlank() ||
                '@' in tree.authority!! || tree.port != -1 || tree.query != null || tree.fragment != null ||
                tree.pathSegments.size != 2 || tree.pathSegments[0] != "tree" ||
                runCatching { DocumentsContract.getTreeDocumentId(tree).isEmpty() }.getOrDefault(true))
                return@mapNotNull null
            val matching = grants.filter { it.tree == tree }
            val read = matching.any { it.read }
            val retainedWrite = write && matching.any { it.read && it.write }
            val id = uuid.toString().replace("-", "")
            val candidate = Candidate(id, rawTree, displayLabel(label), write, read, retainedWrite, label)
            // Deterministic identity for the old row: a retained original new
            // reservation (including pending/uncertain) must not be duplicated.
            val already = existing.filter { it.id == id }
            val actualKey = rootKey(tree)
            val exactRoot = existing.any { it.owner.account == account && rootKey(Uri.parse(it.tree)) == actualKey }
            val status = when {
                StopKey(account,id,rawTree) in stopped -> Status.Stopped
                already.isNotEmpty() -> if (already.size == 1 && already.single().owner.account == account &&
                    already.single().tree == rawTree) Status.ExistingRoot else Status.ExistingConflict
                exactRoot -> Status.ExistingRoot
                read -> Status.Ready
                else -> Status.NeedReadGrant
            }
            Row(candidate, status)
        }
        // Choose among actually retained READ rows, not first display name or
        // first URI spelling. A stopped duplicate is genuinely ambiguous, and
        // must not silently revive the same provider root.
        val stoppedRoots=observed.filter { it.status==Status.Stopped }.map { rootKey(Uri.parse(it.candidate.tree)) }.toSet()
        val planned=hashSetOf<Pair<String,String>>()
        return observed.map { row ->
            if(row.status!=Status.Ready)row else {
                val key=rootKey(Uri.parse(row.candidate.tree))
                if(key in stoppedRoots || !planned.add(key))row.copy(status=Status.ExistingConflict) else row
            }
        }
    }

}
