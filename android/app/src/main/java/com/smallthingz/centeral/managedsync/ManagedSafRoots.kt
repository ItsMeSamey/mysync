package com.smallthingz.centeral.managedsync

import android.content.ContentProviderClient
import android.content.Context
import android.database.Cursor
import android.net.Uri
import android.os.Bundle
import android.os.CancellationSignal
import android.os.Looper
import android.os.OperationCanceledException
import android.provider.DocumentsContract

internal data class SafRootIdentity(val authority: String, val documentId: String)
internal data class KnownSafRoot(val key: String, val treeUri: Uri)
internal enum class SafRootSeparation { DifferentAuthority, ProviderConfirmed, ProviderObservedAncestry }
internal data class SafRootCheck(val known: KnownSafRoot, val identity: SafRootIdentity, val separation: SafRootSeparation)
internal enum class SafRootAccess { ReadOnly, ReadWrite }

/** A read-time observation, not approval, a registry reservation, or transferable URI authority. */
internal data class ValidatedSafRoot(
    val callerPackage: String,
    val treeUri: Uri,
    val documentUri: Uri,
    val identity: SafRootIdentity,
    val displayName: String,
    val checked: List<SafRootCheck>,
    val access: SafRootAccess = SafRootAccess.ReadWrite,
)
internal enum class SafRootProblem {
    InvalidTree, InvalidKnownRoots, RetainedAuthorityMissing, DocumentUnavailable,
    EqualRoot, SelectedContainsKnown, KnownContainsSelected, AncestryUnavailable,
}
internal enum class SafAncestryStage { PairComparison, SelfComparison, RootMetadata, RootMembership }
internal class SafRootValidationException(val problem: SafRootProblem, val knownKey: String? = null,
    val ancestryStage: SafAncestryStage? = null, val accessDenied: Boolean = false) :
    IllegalStateException(when (problem) {
        SafRootProblem.InvalidTree -> "Choose a document-tree root through Centeral's folder picker."
        SafRootProblem.InvalidKnownRoots -> "The saved folder ownership list needs review."
        SafRootProblem.RetainedAuthorityMissing -> "Centeral no longer has the required saved folder access."
        SafRootProblem.DocumentUnavailable -> "The selected or saved folder is unavailable or changed."
        SafRootProblem.EqualRoot, SafRootProblem.SelectedContainsKnown, SafRootProblem.KnownContainsSelected ->
            "This folder overlaps an existing native or application folder. Resolve that ownership first."
        SafRootProblem.AncestryUnavailable ->
            if (accessDenied) "The folder provider did not allow the access check. Your saved folders were not changed."
            else "The folder provider could not confirm that these folders are separate. Choose another folder or resolve the existing ownership."
    })

/** Call off-main under the coordinator's serialized root-registry admission. Revalidate before
 * each admission: this helper owns neither the registry lock nor provider topology/grant lifetime. */
internal class ManagedSafRoots(context: Context) {
    private val application = context.applicationContext
    private val resolver = application.contentResolver

    fun validate(selected: Uri, known: List<KnownSafRoot>, signal: CancellationSignal? = null): ValidatedSafRoot {
        return validateForAccess(selected, known, signal, SafRootAccess.ReadWrite)
    }

    /** Separate admission observation only; it does not create an export reservation or approval. */
    fun validateReadOnly(selected: Uri, known: List<KnownSafRoot>, signal: CancellationSignal? = null): ValidatedSafRoot {
        return validateForAccess(selected, known, signal, SafRootAccess.ReadOnly)
    }

    private fun validateForAccess(selected: Uri, known: List<KnownSafRoot>, signal: CancellationSignal?,
        access: SafRootAccess): ValidatedSafRoot {
        check(Looper.myLooper() != Looper.getMainLooper()) { "SAF validation must run off the UI thread" }
        signal?.throwIfCanceled()
        if (known.size > MAX_ROOTS || known.any { it.key.isBlank() || it.key.length > 256 } ||
            known.map { it.key }.toSet().size != known.size) fail(SafRootProblem.InvalidKnownRoots)
        val selectedId = parse(selected)
        val parsedKnown = known.map { row -> row to parse(row.treeUri, row.key) }
        // Compare opaque provider identities, including differently encoded URI spellings.
        parsedKnown.firstOrNull { it.second == selectedId }?.let { fail(SafRootProblem.EqualRoot, it.first.key) }
        val retained = retainedTree(selectedId, write = access == SafRootAccess.ReadWrite)
        val selectedDocument = DocumentsContract.buildDocumentUriUsingTree(retained, selectedId.documentId)
        val name = document(selectedDocument, selectedId, signal)
        val checks = parsedKnown.map { (row, identity) ->
            signal?.throwIfCanceled()
            if (identity.authority != selectedId.authority) {
                SafRootCheck(row, identity, SafRootSeparation.DifferentAuthority)
            } else {
                val otherGrant = retainedTree(identity, write = false, knownKey = row.key)
                val otherDocument = DocumentsContract.buildDocumentUriUsingTree(otherGrant, identity.documentId)
                document(otherDocument, identity, signal, row.key)
                val separation = ancestry(SafAncestryStage.PairComparison, row.key) {
                    val client = resolver.acquireUnstableContentProviderClient(selectedDocument)
                        ?: error("Ancestry provider unavailable")
                    client.use {
                        if (isChild(it, selectedDocument, otherDocument, signal)) fail(SafRootProblem.SelectedContainsKnown, row.key)
                        if (isChild(it, otherDocument, selectedDocument, signal)) fail(SafRootProblem.KnownContainsSelected, row.key)
                        // Base DocumentsProvider returns false for an unimplemented isChildDocument.
                        // Require positive support evidence for both exact granted directories.
                        requireAncestrySupport(it, selectedDocument, otherDocument, signal, row.key)
                    }
                }
                retainedTree(identity, write = false, knownKey = row.key)
                SafRootCheck(row, identity, separation)
            }
        }
        signal?.throwIfCanceled()
        retainedTree(selectedId, write = access == SafRootAccess.ReadWrite)
        return ValidatedSafRoot(application.packageName, retained, selectedDocument, selectedId, name, checks.toList(), access)
    }

    private fun parse(uri: Uri, knownKey: String? = null): SafRootIdentity = guarded(SafRootProblem.InvalidTree, knownKey) {
        val authority = uri.authority
        if (uri.scheme != "content" || authority.isNullOrBlank() || authority.length > 256 ||
            '@' in authority || ':' in authority || uri.query != null || uri.fragment != null ||
            uri.toString().length > 8192) fail(SafRootProblem.InvalidTree, knownKey)
        val segments = uri.pathSegments
        if (!(segments.size == 2 && segments[0] == "tree") &&
            !(segments.size == 4 && segments[0] == "tree" && segments[2] == "document" && segments[1] == segments[3])) {
            fail(SafRootProblem.InvalidTree, knownKey)
        }
        val id = DocumentsContract.getTreeDocumentId(uri)
        if (id.isEmpty() || id.length > 4096) fail(SafRootProblem.InvalidTree, knownKey)
        SafRootIdentity(authority, id)
    }

    private fun retainedTree(identity: SafRootIdentity, write: Boolean, knownKey: String? = null): Uri =
        guarded(SafRootProblem.RetainedAuthorityMissing, knownKey) {
            // Never take, release, copy or manufacture grants, including a broader ancestor grant.
            resolver.persistedUriPermissions.firstOrNull { permission ->
                permission.isReadPermission && (!write || permission.isWritePermission) &&
                    permission.uri.pathSegments.size == 2 &&
                    runCatching { parse(permission.uri) }.getOrNull() == identity
            }?.uri ?: fail(SafRootProblem.RetainedAuthorityMissing, knownKey)
        }

    private fun document(uri: Uri, expected: SafRootIdentity, signal: CancellationSignal?, knownKey: String? = null): String =
        guarded(SafRootProblem.DocumentUnavailable, knownKey) {
            signal?.throwIfCanceled()
            resolver.query(uri, arrayOf(DocumentsContract.Document.COLUMN_DOCUMENT_ID,
                DocumentsContract.Document.COLUMN_MIME_TYPE, DocumentsContract.Document.COLUMN_DISPLAY_NAME),
                null, null, null, signal)?.use { cursor ->
                complete(cursor)
                check(cursor.moveToFirst())
                check(string(cursor, DocumentsContract.Document.COLUMN_DOCUMENT_ID) == expected.documentId)
                check(string(cursor, DocumentsContract.Document.COLUMN_MIME_TYPE) == DocumentsContract.Document.MIME_TYPE_DIR)
                val name = string(cursor, DocumentsContract.Document.COLUMN_DISPLAY_NAME)
                check(name.isNotBlank() && name.length <= 4096 && !cursor.moveToNext())
                signal?.throwIfCanceled()
                name
            } ?: fail(SafRootProblem.DocumentUnavailable, knownKey)
        }

    @Suppress("DEPRECATION") // Inspect the Bundle's actual type; getBoolean would coerce a malformed value to false.
    private fun isChild(client: ContentProviderClient, parent: Uri, child: Uri, signal: CancellationSignal?): Boolean {
        signal?.throwIfCanceled()
        // Exact AOSP DocumentsContract call protocol; ordinary ContentProviderClient retains caller permission checks.
        val extras = Bundle().apply { putParcelable(EXTRA_URI, parent); putParcelable(EXTRA_TARGET_URI, child) }
        val reply = client.call(METHOD_IS_CHILD, null, extras) ?: error("Missing ancestry result")
        check(reply.keySet() == setOf(EXTRA_RESULT))
        val result = reply.get(EXTRA_RESULT)
        check(result is Boolean)
        signal?.throwIfCanceled()
        return result
    }

    private fun requireAncestrySupport(client: ContentProviderClient, selected: Uri, other: Uri,
        signal: CancellationSignal?, knownKey: String): SafRootSeparation {
        val observedSupport = ancestry(SafAncestryStage.SelfComparison, knownKey) {
            // DocumentsProvider dispatches these to its ancestry implementation; the
            // framework's tree-URI equality check does not manufacture a true result.
            // False remains unknown: a strict-descendant provider may exclude itself.
            val selectedSupported = isChild(client, selected, selected, signal)
            val otherSupported = isChild(client, other, other, signal)
            selectedSupported && otherSupported
        }
        // Like advertised flags and the two cross-comparisons, these observations
        // rely on the provider honoring DocumentsProvider's ancestry contract.
        if (observedSupport) return SafRootSeparation.ProviderObservedAncestry
        // Only explicit false replies reach this path. Denied, malformed or cancelled
        // self comparisons propagate; they never trigger another access route.
        requireDeclaredSupport(client, selected, other, signal, knownKey)
        return SafRootSeparation.ProviderConfirmed
    }

    private fun requireDeclaredSupport(client: ContentProviderClient, selected: Uri, other: Uri,
        signal: CancellationSignal?, knownKey: String) {
        val authority = checkNotNull(selected.authority)
        // Root metadata identifies provider browse roots, not every selected descendant.
        // Neither listing those roots nor reading a root parent is implied by a tree grant.
        val supported = ancestry(SafAncestryStage.RootMetadata, knownKey) {
            signal?.throwIfCanceled()
            client.query(DocumentsContract.buildRootsUri(authority), arrayOf(DocumentsContract.Root.COLUMN_ROOT_ID,
                DocumentsContract.Root.COLUMN_DOCUMENT_ID, DocumentsContract.Root.COLUMN_FLAGS), null, null, null, signal)?.use { cursor ->
                complete(cursor)
                val supported = mutableSetOf<String>()
                val rootIds = mutableSetOf<String>()
                val documents = mutableSetOf<String>()
                var count = 0
                while (cursor.moveToNext()) {
                    signal?.throwIfCanceled()
                    check(++count <= MAX_ROOTS)
                    val root = string(cursor, DocumentsContract.Root.COLUMN_ROOT_ID)
                    val document = string(cursor, DocumentsContract.Root.COLUMN_DOCUMENT_ID)
                    check(root.isNotBlank() && root.length <= 4096 && rootIds.add(root))
                    check(document.isNotEmpty() && document.length <= 4096 && documents.add(document))
                    val index = cursor.getColumnIndexOrThrow(DocumentsContract.Root.COLUMN_FLAGS)
                    check(cursor.getType(index) == Cursor.FIELD_TYPE_INTEGER)
                    val flags = cursor.getLong(index)
                    check(flags in 0..Int.MAX_VALUE.toLong())
                    if ((flags.toInt() and DocumentsContract.Root.FLAG_SUPPORTS_IS_CHILD) != 0) supported += document
                }
                supported.toSet()
            } ?: error("Missing root metadata")
        }
        ancestry(SafAncestryStage.RootMembership, knownKey) {
            for (document in listOf(selected, other)) {
                signal?.throwIfCanceled()
                val id = DocumentsContract.getDocumentId(document)
                check(id in supported || supported.any { root ->
                    // Use the ordinary root document URI. Wrapping it in a selected tree
                    // would falsely claim that the root is covered by that narrower grant.
                    isChild(client, DocumentsContract.buildDocumentUri(authority, root), document, signal)
                }) { "No supported provider root was established for this document" }
            }
        }
    }

    private inline fun <T> ancestry(stage: SafAncestryStage, knownKey: String, action: () -> T): T = try {
        action()
    } catch (failure: OperationCanceledException) { throw failure
    } catch (failure: SafRootValidationException) { throw failure
    } catch (_: SecurityException) {
        throw SafRootValidationException(SafRootProblem.AncestryUnavailable, knownKey, stage, accessDenied = true)
    } catch (_: Exception) {
        throw SafRootValidationException(SafRootProblem.AncestryUnavailable, knownKey, stage)
    }

    private fun string(cursor: Cursor, column: String): String {
        val index = cursor.getColumnIndexOrThrow(column)
        check(cursor.getType(index) == Cursor.FIELD_TYPE_STRING)
        return cursor.getString(index)
    }
    @Suppress("DEPRECATION")
    private fun complete(cursor: Cursor) {
        val extras = cursor.extras
        if (extras.containsKey(DocumentsContract.EXTRA_LOADING)) check(extras.get(DocumentsContract.EXTRA_LOADING) == false)
        check(!extras.containsKey(DocumentsContract.EXTRA_ERROR))
    }
    private inline fun <T> guarded(problem: SafRootProblem, knownKey: String? = null, action: () -> T): T = try {
        action()
    } catch (failure: OperationCanceledException) { throw failure
    } catch (failure: SafRootValidationException) { throw failure
    } catch (_: Exception) { fail(problem, knownKey) }
    private fun fail(problem: SafRootProblem, knownKey: String? = null): Nothing = throw SafRootValidationException(problem, knownKey)

    private companion object {
        const val MAX_ROOTS = 256
        const val METHOD_IS_CHILD = "android:isChildDocument"
        const val EXTRA_URI = "uri"
        const val EXTRA_TARGET_URI = "android.content.extra.TARGET_URI"
        const val EXTRA_RESULT = "result"
    }
}
