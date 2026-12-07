package com.smallthingz.centeral.managedsync

import android.app.Application
import android.content.ContentProvider
import android.content.ContentValues
import android.content.Intent
import android.content.pm.ProviderInfo
import android.database.Cursor
import android.database.MatrixCursor
import android.net.Uri
import android.os.Bundle
import android.os.CancellationSignal
import android.os.OperationCanceledException
import android.provider.DocumentsContract
import java.util.concurrent.Callable
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.ExecutionException
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import org.robolectric.shadows.ShadowContentResolver

/** Actual ContentResolver/ContentProviderClient and helper, with a synthetic provider only.
 * Persisted grants are seeded solely in Robolectric's in-memory resolver; no device/picker/grants. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, manifest = Config.NONE)
class ManagedSafRootsTest {
    @Test fun readOnlyAdmissionUsesExistingReadGrantWithoutWeakeningManagedWriteDefault() = fixture { f ->
        f.grant(A, Intent.FLAG_GRANT_READ_URI_PERMISSION)
        val before = f.grants()
        val root = f.validateReadOnly(A)
        assertEquals(SafRootAccess.ReadOnly, root.access)
        assertEquals(A, root.treeUri)
        assertEquals(SafRootProblem.RetainedAuthorityMissing, f.failure(A).problem)
        assertEquals(before, f.grants())
        assertEquals(0, f.provider.mutations)
    }

    @Test fun readOnlyAdmissionStillRejectsOverlapAndMissingOrLostReadGrant() {
        fixture { f ->
            f.grant(A, Intent.FLAG_GRANT_READ_URI_PERMISSION)
            assertEquals(SafRootProblem.EqualRoot,
                assertThrows(SafRootValidationException::class.java) {
                    f.validateReadOnly(A, listOf(KnownSafRoot("native", A)))
                }.problem)
        }
        fixture { f ->
            f.grant(A, Intent.FLAG_GRANT_WRITE_URI_PERMISSION)
            assertEquals(SafRootProblem.RetainedAuthorityMissing,
                assertThrows(SafRootValidationException::class.java) { f.validateReadOnly(A) }.problem)
        }
        fixture { f ->
            f.grant(A, Intent.FLAG_GRANT_READ_URI_PERMISSION)
            f.provider.afterDocumentQuery = { f.app.contentResolver.persistedUriPermissions.clear() }
            assertEquals(SafRootProblem.RetainedAuthorityMissing,
                assertThrows(SafRootValidationException::class.java) { f.validateReadOnly(A) }.problem)
        }
    }

    @Test fun firstRootUsesExistingAuthorityAndReadsOnlyItsDirectoryMetadata() = fixture { f ->
        f.grant(A)
        val before = f.grants()
        val checked = f.validate(A)
        assertEquals(SafRootIdentity(AUTHORITY, "alpha:opaque/with slash"), checked.identity)
        assertEquals(f.app.packageName, checked.callerPackage)
        assertEquals(A, checked.treeUri)
        assertEquals(doc(A), checked.documentUri)
        assertEquals("Selected folder", checked.displayName)
        assertTrue(checked.checked.isEmpty())
        assertEquals(listOf(doc(A)), f.provider.queries.toList())
        assertTrue(f.provider.calls.isEmpty())
        assertEquals(before, f.grants())
        assertEquals(0, f.provider.mutations)
        assertTrue(f.provider.cursors.all { it.isClosed })
    }

    @Test fun equalOpaqueRootRejectsAlternateTreeDocumentUriWithoutProviderProbe() = fixture { f ->
        f.grant(A)
        val error = f.failure(A, listOf(KnownSafRoot("native", doc(A))))
        assertEquals(SafRootProblem.EqualRoot, error.problem)
        assertEquals("native", error.knownKey)
        assertTrue(f.provider.calls.isEmpty())
        assertTrue(f.provider.queries.isEmpty())
    }

    @Test fun ancestorInEitherDirectionRejectsUsingExactGrantedDocumentUris() {
        for (selectedParent in listOf(true, false)) fixture { f ->
            f.grant(A); f.grant(B)
            f.provider.ancestor = if (selectedParent) doc(A) to doc(B) else doc(B) to doc(A)
            f.provider.selfSupported = setOf(id(A), id(B))
            val before = f.grants()
            val error = f.failure(A, listOf(KnownSafRoot("managed", B)))
            assertEquals(if (selectedParent) SafRootProblem.SelectedContainsKnown else SafRootProblem.KnownContainsSelected, error.problem)
            assertEquals("managed", error.knownKey)
            assertEquals(doc(A) to doc(B), f.provider.calls.first())
            if (!selectedParent) assertEquals(doc(B) to doc(A), f.provider.calls.last())
            assertFalse(f.provider.queries.any { it.pathSegments == listOf("root") })
            assertEquals(before, f.grants())
        }
    }

    @Test fun twoNegativeResultsRequireExplicitSupportForBothExactProviderRoots() {
        for (support in listOf("exact-root", "descendant", "observed")) fixture { f ->
            f.grant(A); f.grant(B)
            val before = f.grants()
            if (support == "descendant") {
                f.provider.rootDocuments = listOf("provider-top")
                f.provider.rootChildren = setOf("provider-top" to id(A), "provider-top" to id(B))
            }
            f.provider.supportedRoots = f.provider.rootDocuments.toSet()
            if (support == "observed") {
                f.provider.selfSupported = setOf(id(A), id(B))
                f.provider.supportedRoots = emptySet()
                f.provider.denyRoots = true
                f.provider.denyRootParentRead = true
            }
            val result = f.validate(A, listOf(KnownSafRoot("native", B)))
            assertEquals(if (support == "observed") SafRootSeparation.ProviderObservedAncestry
                else SafRootSeparation.ProviderConfirmed, result.checked.single().separation)
            val expectedCalls = mutableListOf(doc(A) to doc(B), doc(B) to doc(A), doc(A) to doc(A), doc(B) to doc(B))
            if (support == "descendant") {
                val root = DocumentsContract.buildDocumentUri(AUTHORITY, "provider-top")
                expectedCalls += root to doc(A)
                expectedCalls += root to doc(B)
            }
            assertEquals(expectedCalls, f.provider.calls.toList())
            if (support == "observed") assertEquals(listOf(doc(A), doc(B)), f.provider.queries.toList())
            else assertEquals(DocumentsContract.buildRootsUri(AUTHORITY), f.provider.queries.last())
            assertEquals(before, f.grants())
            assertEquals(0, f.provider.mutations)
            assertTrue(f.provider.cursors.all { it.isClosed })
        }
    }

    @Test fun unimplementedDefaultFalseDoesNotMeanSeparateFolders() = fixture { f ->
        f.grant(A); f.grant(B)
        f.provider.supportedRoots = emptySet()
        val failure = f.failure(A, listOf(KnownSafRoot("native", B)))
        assertEquals(SafRootProblem.AncestryUnavailable, failure.problem)
        assertEquals(SafAncestryStage.RootMembership, failure.ancestryStage)
        assertFalse(failure.accessDenied)
        assertEquals(4, f.provider.calls.size)
    }

    @Test fun rootFlagsCannotBeBorrowedFromADifferentProviderRoot() {
        // Neither a wholly unrelated root nor proof for only one directory is enough.
        for (oneKnownChild in listOf(false, true)) for (oneSelf in listOf(false, true)) fixture { f ->
            f.grant(A); f.grant(B)
            val before = f.grants()
            f.provider.rootDocuments = listOf("unrelated-provider-root")
            f.provider.supportedRoots = f.provider.rootDocuments.toSet()
            if (oneKnownChild) f.provider.rootChildren = setOf("unrelated-provider-root" to id(A))
            if (oneSelf) f.provider.selfSupported = setOf(id(A))
            val failure = f.failure(A, listOf(KnownSafRoot("native", B)))
            assertEquals(SafRootProblem.AncestryUnavailable, failure.problem)
            assertEquals(SafAncestryStage.RootMembership, failure.ancestryStage)
            assertFalse(failure.accessDenied)
            assertEquals(before, f.grants())
        }
    }

    @Test fun ordinaryRootMetadataPermissionDenialRemainsUnknownWithoutFallback() {
        // Distinguish denied root listing from denied direct-root parent read. Neither
        // selected tree grant is represented as authority over the provider browse root.
        for (denyListing in listOf(true, false)) fixture { f ->
            f.grant(A); f.grant(B)
            val before = f.grants()
            f.provider.rootDocuments = listOf("provider-top")
            f.provider.supportedRoots = setOf("provider-top")
            f.provider.rootChildren = setOf("provider-top" to id(A), "provider-top" to id(B))
            f.provider.denyRoots = denyListing
            f.provider.denyRootParentRead = !denyListing
            val failure = f.failure(A, listOf(KnownSafRoot("native", B)))
            assertEquals(SafRootProblem.AncestryUnavailable, failure.problem)
            assertEquals(if (denyListing) SafAncestryStage.RootMetadata else SafAncestryStage.RootMembership,
                failure.ancestryStage)
            assertTrue(failure.accessDenied)
            assertEquals("native", failure.knownKey)
            assertTrue(failure.message!!.contains("did not allow the access check"))
            assertFalse(failure.message!!.contains("metadata"))
            assertFalse(failure.message!!.contains("membership"))
            assertFalse(failure.message!!.contains(id(A)))
            assertFalse(failure.message!!.contains(id(B)))
            assertEquals(listOf(doc(A), doc(B), DocumentsContract.buildRootsUri(AUTHORITY)), f.provider.queries.toList())
            assertEquals(if (denyListing) 4 else 5, f.provider.calls.size)
            assertEquals(before, f.grants())
            assertTrue(f.provider.cursors.all { it.isClosed })
        }
    }

    @Test fun differentAuthorityIsOnlyProviderNamespaceSeparationAndNeedsNoForeignProbe() = fixture { f ->
        f.grant(A)
        val foreign = DocumentsContract.buildTreeDocumentUri("different.documents", id(A))
        val result = f.validate(A, listOf(KnownSafRoot("native", foreign)))
        assertEquals(SafRootSeparation.DifferentAuthority, result.checked.single().separation)
        assertEquals("different.documents", result.checked.single().identity.authority)
        assertEquals(listOf(doc(A)), f.provider.queries.toList())
        assertTrue(f.provider.calls.isEmpty())
    }

    @Test fun selectedRequiresItsOwnRetainedReadAndWriteTreeGrant() {
        for (flags in listOf(0, Intent.FLAG_GRANT_READ_URI_PERMISSION, Intent.FLAG_GRANT_WRITE_URI_PERMISSION)) fixture { f ->
            if (flags != 0) f.grant(A, flags)
            val before = f.grants()
            assertEquals(SafRootProblem.RetainedAuthorityMissing, f.failure(A).problem)
            assertTrue(f.provider.queries.isEmpty())
            assertEquals(before, f.grants())
        }
    }

    @Test fun broaderOrSingleDocumentGrantCannotBeAdoptedAsTheSelectedTree() = fixture { f ->
        f.grant(B)
        f.grant(doc(A))
        val before = f.grants()
        assertEquals(SafRootProblem.RetainedAuthorityMissing, f.failure(A).problem)
        assertEquals(before, f.grants())
        assertTrue(f.provider.queries.isEmpty())
    }

    @Test fun lostKnownRootReadAuthorityBlocksBothWayComparison() = fixture { f ->
        f.grant(A)
        assertEquals(SafRootProblem.RetainedAuthorityMissing, f.failure(A, listOf(KnownSafRoot("native", B))).problem)
        assertTrue(f.provider.calls.isEmpty())
    }

    @Test fun malformedOrUnsupportedAncestryRepliesNeverBecomeFalseEvidence() {
        val replies: List<() -> Bundle?> = listOf(
            { null }, { Bundle() }, { Bundle().apply { putString("result", "false") } },
            { Bundle().apply { putInt("result", 0) } },
            { Bundle().apply { putBoolean("result", false); putString("error", "offline") } },
            { throw UnsupportedOperationException("unsupported") },
            { throw SecurityException("permission lost") },
        )
        for (reply in replies) fixture { f ->
            f.grant(A); f.grant(B)
            f.provider.supportedRoots = setOf(id(A), id(B))
            f.provider.reply = reply
            val failure = f.failure(A, listOf(KnownSafRoot("native", B)))
            assertEquals(SafRootProblem.AncestryUnavailable, failure.problem)
            assertEquals(SafAncestryStage.PairComparison, failure.ancestryStage)
            assertEquals(1, f.provider.calls.size)
            assertFalse(f.provider.queries.any { it.pathSegments == listOf("root") })
            assertTrue(f.provider.cursors.all { it.isClosed })
        }
        for (reply in replies) for (failedRoot in listOf(id(A), id(B))) fixture { f ->
            f.grant(A); f.grant(B)
            val before = f.grants()
            f.provider.supportedRoots = setOf(id(A), id(B))
            f.provider.selfSupported = setOf(id(A), id(B))
            f.provider.selfReplies = mapOf(failedRoot to reply)
            val failure = f.failure(A, listOf(KnownSafRoot("native", B)))
            assertEquals(SafRootProblem.AncestryUnavailable, failure.problem)
            assertEquals(SafAncestryStage.SelfComparison, failure.ancestryStage)
            assertEquals(if (failedRoot == id(A)) 3 else 4, f.provider.calls.size)
            assertFalse(f.provider.queries.any { it.pathSegments == listOf("root") })
            assertEquals(before, f.grants())
            assertTrue(f.provider.cursors.all { it.isClosed })
        }
    }

    @Test fun directoryIdentityTypeAndCompleteCursorAreRequired() {
        val changes: List<(Provider) -> Unit> = listOf(
            { it.returnedId = "replaced-root" }, { it.mimeType = "application/octet-stream" },
            { it.duplicateDocument = true }, { it.loading = true }, { it.missingDocument = true },
        )
        for (change in changes) fixture { f ->
            f.grant(A)
            change(f.provider)
            assertEquals(SafRootProblem.DocumentUnavailable, f.failure(A).problem)
            assertTrue(f.provider.calls.isEmpty())
            assertTrue(f.provider.cursors.all { it.isClosed })
        }
    }

    @Test fun authorityRevocationDuringReadIsDetectedBeforeReturningAValidation() = fixture { f ->
        f.grant(A)
        f.provider.afterDocumentQuery = { f.app.contentResolver.persistedUriPermissions.clear() }
        assertEquals(SafRootProblem.RetainedAuthorityMissing, f.failure(A).problem)
        assertTrue(f.provider.calls.isEmpty())
    }

    @Test fun malformedTreeOrKnownRegistryFailsWithoutProviderTraffic() = fixture { f ->
        for (uri in listOf(Uri.parse("file:///storage/folder"), DocumentsContract.buildDocumentUri(AUTHORITY, id(A)),
            DocumentsContract.buildDocumentUriUsingTree(A, "different-child"), A.buildUpon().appendQueryParameter("manage", "true").build())) {
            assertEquals(SafRootProblem.InvalidTree, f.failure(uri).problem)
        }
        assertEquals(SafRootProblem.InvalidKnownRoots,
            f.failure(A, listOf(KnownSafRoot("same-key", B), KnownSafRoot("same-key", B))).problem)
        assertTrue(f.provider.queries.isEmpty())
        assertTrue(f.provider.calls.isEmpty())
    }

    @Test fun preCancelledValidationMakesNoProviderCallAndPreservesTheCancellation() {
        fixture { f ->
            f.grant(A)
            val signal = CancellationSignal().apply { cancel() }
            assertThrows(OperationCanceledException::class.java) { f.validate(A, signal = signal) }
            assertTrue(f.provider.calls.isEmpty())
            assertTrue(f.provider.queries.isEmpty())
        }
        for (cancelledRoot in listOf(id(A), id(B))) fixture { f ->
            f.grant(A); f.grant(B)
            val before = f.grants()
            val signal = CancellationSignal()
            f.provider.selfSupported = setOf(id(A), id(B))
            f.provider.selfReplies = mapOf(cancelledRoot to {
                signal.cancel()
                Bundle().apply { putBoolean("result", true) }
            })
            assertThrows(OperationCanceledException::class.java) {
                f.validate(A, listOf(KnownSafRoot("native", B)), signal)
            }
            assertEquals(if (cancelledRoot == id(A)) 3 else 4, f.provider.calls.size)
            assertFalse(f.provider.queries.any { it.pathSegments == listOf("root") })
            assertEquals(before, f.grants())
        }
    }

    private class Provider : ContentProvider() {
        val queries = CopyOnWriteArrayList<Uri>()
        val calls = CopyOnWriteArrayList<Pair<Uri, Uri>>()
        val cursors = CopyOnWriteArrayList<Cursor>()
        var mutations = 0
        var ancestor: Pair<Uri, Uri>? = null
        var supportedRoots = emptySet<String>()
        var rootDocuments = listOf(id(A), id(B))
        var denyRoots = false
        var denyRootParentRead = false
        var rootChildren = emptySet<Pair<String, String>>()
        var selfSupported = emptySet<String>()
        var selfReplies = emptyMap<String, () -> Bundle?>()
        var reply: (() -> Bundle?)? = null
        var returnedId: String? = null
        var mimeType = DocumentsContract.Document.MIME_TYPE_DIR
        var duplicateDocument = false
        var loading = false
        var missingDocument = false
        var afterDocumentQuery: (() -> Unit)? = null
        override fun onCreate() = true
        override fun getType(uri: Uri) = DocumentsContract.Document.MIME_TYPE_DIR
        override fun query(uri: Uri, projection: Array<out String>?, selection: String?, selectionArgs: Array<out String>?, sortOrder: String?): Cursor {
            queries += uri
            check(uri.authority == AUTHORITY)
            if (uri.pathSegments == listOf("root")) {
                if (denyRoots) throw SecurityException("Ordinary caller cannot query root metadata")
                return MatrixCursor(arrayOf(DocumentsContract.Root.COLUMN_ROOT_ID,
                    DocumentsContract.Root.COLUMN_DOCUMENT_ID, DocumentsContract.Root.COLUMN_FLAGS)).apply {
                    rootDocuments.forEachIndexed { index, document -> addRow(arrayOf("root-$index", document,
                        if (document in supportedRoots) DocumentsContract.Root.FLAG_SUPPORTS_IS_CHILD else 0)) }
                    cursors += this
                }
            }
            check(uri.pathSegments.size == 4 && uri.pathSegments[0] == "tree" && uri.pathSegments[2] == "document")
            check(DocumentsContract.getTreeDocumentId(uri) == DocumentsContract.getDocumentId(uri))
            return MatrixCursor(arrayOf(DocumentsContract.Document.COLUMN_DOCUMENT_ID,
                DocumentsContract.Document.COLUMN_MIME_TYPE, DocumentsContract.Document.COLUMN_DISPLAY_NAME)).apply {
                if (!missingDocument) addRow(arrayOf(returnedId ?: DocumentsContract.getDocumentId(uri), mimeType, "Selected folder"))
                if (duplicateDocument) addRow(arrayOf(DocumentsContract.getDocumentId(uri), mimeType, "Duplicate folder"))
                if (loading) extras = Bundle().apply { putBoolean(DocumentsContract.EXTRA_LOADING, true) }
                cursors += this
                afterDocumentQuery?.invoke()
            }
        }
        @Suppress("DEPRECATION")
        override fun call(method: String, arg: String?, extras: Bundle?): Bundle? {
            check(method == "android:isChildDocument" && arg == null)
            check(checkNotNull(extras).keySet() == setOf("uri", "android.content.extra.TARGET_URI"))
            val parent = extras.getParcelable<Uri>("uri")!!
            val child = extras.getParcelable<Uri>("android.content.extra.TARGET_URI")!!
            check(parent.authority == AUTHORITY && child.authority == AUTHORITY)
            check(DocumentsContract.getTreeDocumentId(child) == DocumentsContract.getDocumentId(child))
            calls += parent to child
            if (parent.pathSegments.firstOrNull() == "document") {
                check(parent.pathSegments.size == 2 && DocumentsContract.getDocumentId(parent) in rootDocuments)
                // Models the separate ordinary DocumentsProvider parent-read boundary.
                // This synthetic provider does not claim device Binder permission coverage.
                if (denyRootParentRead) throw SecurityException("Provider root document is not granted")
                return Bundle().apply { putBoolean("result",
                    (DocumentsContract.getDocumentId(parent) to DocumentsContract.getDocumentId(child)) in rootChildren) }
            }
            check(DocumentsContract.getTreeDocumentId(parent) == DocumentsContract.getDocumentId(parent))
            if (parent == child) {
                selfReplies[DocumentsContract.getDocumentId(parent)]?.let { return it() }
                return Bundle().apply { putBoolean("result", DocumentsContract.getDocumentId(parent) in selfSupported) }
            }
            reply?.let { return it() }
            return Bundle().apply { putBoolean("result", ancestor == (parent to child)) }
        }
        override fun insert(uri: Uri, values: ContentValues?): Uri? { mutations++; error("Read-only validation") }
        override fun update(uri: Uri, values: ContentValues?, selection: String?, selectionArgs: Array<out String>?): Int { mutations++; error("Read-only validation") }
        override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?): Int { mutations++; error("Read-only validation") }
    }

    private class Fixture : AutoCloseable {
        val app: Application = RuntimeEnvironment.getApplication()
        val provider = Provider()
        private val workerThread = AtomicReference<Thread?>()
        private val worker = Executors.newSingleThreadExecutor { Thread(it, "ManagedSafRoots-test").also(workerThread::set) }
        private val roots = ManagedSafRoots(app)
        init {
            app.contentResolver.persistedUriPermissions.clear() // Robolectric shadow state only.
            provider.attachInfo(app, ProviderInfo().apply { authority = AUTHORITY })
            ShadowContentResolver.registerProviderInternal(AUTHORITY, provider)
        }
        fun grant(uri: Uri, flags: Int = Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION) {
            // Robolectric's implementation seeds in-memory UriPermission objects, without Android grants.
            app.contentResolver.takePersistableUriPermission(uri, flags)
        }
        fun grants() = app.contentResolver.persistedUriPermissions.map { Triple(it.uri, it.isReadPermission, it.isWritePermission) }
        fun validate(selected: Uri, known: List<KnownSafRoot> = emptyList(), signal: CancellationSignal? = null): ValidatedSafRoot = try {
            worker.submit(Callable { roots.validate(selected, known, signal) }).get(10, TimeUnit.SECONDS)
        } catch (failure: ExecutionException) { throw failure.cause ?: failure }
        fun validateReadOnly(selected: Uri, known: List<KnownSafRoot> = emptyList()): ValidatedSafRoot = try {
            worker.submit(Callable { roots.validateReadOnly(selected, known) }).get(10, TimeUnit.SECONDS)
        } catch (failure: ExecutionException) { throw failure.cause ?: failure }
        fun failure(selected: Uri, known: List<KnownSafRoot> = emptyList()): SafRootValidationException =
            assertThrows(SafRootValidationException::class.java) { validate(selected, known) }
        override fun close() {
            worker.shutdown()
            assertTrue(worker.awaitTermination(10, TimeUnit.SECONDS))
            workerThread.get()?.let { it.join(10_000); assertFalse(it.isAlive) }
            assertTrue(provider.cursors.all { it.isClosed })
            assertEquals(0, provider.mutations)
            app.contentResolver.persistedUriPermissions.clear()
        }
    }
    private fun fixture(action: (Fixture) -> Unit) { Fixture().use(action) }
    companion object {
        private const val AUTHORITY = "managed.saf.fixture"
        private val A = DocumentsContract.buildTreeDocumentUri(AUTHORITY, "alpha:opaque/with slash")
        private val B = DocumentsContract.buildTreeDocumentUri(AUTHORITY, "beta-opaque")
        private fun id(tree: Uri) = DocumentsContract.getTreeDocumentId(tree)
        private fun doc(tree: Uri) = DocumentsContract.buildDocumentUriUsingTree(tree, id(tree))
    }
}
