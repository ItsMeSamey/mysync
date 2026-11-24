package org.example.centeral.syncpointreference

import android.app.Activity
import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.provider.DocumentsContract
import android.view.View
import android.widget.Button
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import com.smallthingz.centeralsync.ApplicationAvailableFolder
import com.smallthingz.centeralsync.ApplicationFolderSync
import com.smallthingz.centeralsync.ApplicationSyncFolder
import com.smallthingz.centeralsync.ApplicationSyncResource
import com.smallthingz.centeralsync.SyncMode
import java.security.MessageDigest
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Job
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.json.JSONArray
import org.json.JSONObject

/** All admissions run on the main thread, including across Activity recreation. */
internal class ReferenceOperationOwner {
    private var previous: Job? = null
    fun start(scope: CoroutineScope, operation: suspend () -> Unit): Boolean {
        if (previous?.isCompleted == false) return false
        val job = scope.launch(start = CoroutineStart.LAZY) { operation() }
        previous = job
        return job.start()
    }
}

class ReferenceActivity : Activity() {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private lateinit var form: LinearLayout
    private lateinit var receipt: TextView
    private lateinit var fields: List<EditText>
    private lateinit var choose: Button
    private lateinit var attach: Button
    private lateinit var first: Button
    private lateinit var second: Button
    private lateinit var remove: Button
    private var tree: Uri? = null
    private var api: ApplicationFolderSync? = null
    private var selection: Expected? = null
    private var folder: ApplicationSyncFolder? = null
    private var phase = Phase.Choose
    private var busy = false
    private var resumeRequired = false
    private lateinit var resume: Button
    private val progress get() = getSharedPreferences("owned_reference", MODE_PRIVATE)

    private enum class Phase { Choose, Attach, Attaching, First, SyncingFirst, Second, SyncingSecond, Remove, Removing, Release, Done }
    private data class Expected(
        val account: String,
        val id: String,
        val resources: List<ApplicationSyncResource>,
        val first: String,
        val second: String,
    )
    private data class FileProof(val bytes: Long, val hash: String)
    private data class RevisionProof(val notes: FileProof, val backup: FileProof?)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        title = "Centeral folder sync reference"
        form = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            val padding = (16 * resources.displayMetrics.density).toInt()
            setPadding(padding, padding, padding, padding)
        }
        setContentView(ScrollView(this).apply { addView(form) })
        form.addView(TextView(this).apply {
            text = "Receive only. Enter the desktop reference's exact folder identity and two SHA-256 values. Choose a fresh empty folder from Android's picker. Sync revision 2 only after the desktop confirms it was published."
        })
        fields = listOf("Expected receiver account ID", "Expected folder ID", "Files public key",
            "Manifest public key", "Entries public key", "Revision 1 SHA-256", "Revision 2 SHA-256").map { label ->
            EditText(this).apply {
                hint = label
                isSingleLine = true
                isSaveEnabled = false
                form.addView(this)
            }
        }
        action("Request Centeral Provider permission") {
            val access = ApplicationFolderSync.access(this)
            when {
                !access.providerInstalled -> record("The selected Centeral Provider is unavailable.")
                access.permissionGranted -> record("Android access to the Provider is granted. Check Centeral Apps separately for any pending request.")
                else -> requestPermissions(arrayOf(ApplicationFolderSync.PROVIDER_PERMISSION), REQUEST_PROVIDER)
            }
        }
        choose = action("Choose an empty folder") {
            startActivityForResult(Intent(Intent.ACTION_OPEN_DOCUMENT_TREE).addFlags(
                GRANT_FLAGS or Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION), PICK_TREE)
        }
        resume = action("Check saved session") { execute(reconciling = true) { reconcile() } }
        attach = action("Discover and attach receive only") { execute { attachExact() } }
        first = action("Sync and verify revision 1") { execute { syncAndRead(Phase.First) } }
        second = action("Sync and verify revision 2") { execute { syncAndRead(Phase.Second) } }
        remove = action("Remove this attachment") { execute { retire() } }
        receipt = TextView(this).apply {
            text = "Caller: $packageName"
            importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_YES
            accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
            form.addView(this)
        }
        resumeRequired = progress.contains("record")
        if (resumeRequired) record("Check the saved session before continuing.")
        renderControls()
    }

    private fun action(label: String, onClick: () -> Unit): Button = Button(this).apply {
        text = label
        setOnClickListener { onClick() }
        form.addView(this)
    }

    override fun onRequestPermissionsResult(requestCode: Int, permissions: Array<out String>, grantResults: IntArray) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode == REQUEST_PROVIDER) {
            val access = ApplicationFolderSync.access(this)
            record(if (access.permissionGranted) "Android access to the Provider is granted. Check Centeral Apps separately for any pending request."
                else "Android access to the Provider was not granted. This request did not start folder work.")
        }
    }

    @Deprecated("Uses the platform Activity's ordinary document picker result")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode != PICK_TREE || resultCode != RESULT_OK || phase != Phase.Choose || busy) return
        execute {
            val result = checkNotNull(data)
            val selected = checkNotNull(result.data)
            val expected = expected()
            check(DocumentsContract.isTreeUri(selected)) { "The picker did not return a document tree." }
            check(result.flags and GRANT_FLAGS == GRANT_FLAGS) { "The picker did not grant read and write access." }
            withContext(Dispatchers.IO) {
                check(contentResolver.persistedUriPermissions.isEmpty()) {
                    "This reference caller already owns a persisted grant. Use a fresh reference installation."
                }
                check(listDocuments(selected).isEmpty()) { "The selected folder is not empty." }
                save(Phase.Choose, expected, selected)
            }
            resumeRequired = true
            withContext(Dispatchers.IO) {
                contentResolver.takePersistableUriPermission(selected, GRANT_FLAGS)
                requireOwnedGrant(selected)
            }
            tree = selected
            selection = expected
            advance(Phase.Attach)
            resumeRequired = false
            record("Caller owns a persisted read/write grant to the selected empty tree.")
        }
    }

    private fun expected(): Expected {
        val values = fields.map { it.text.toString().trim() }
        check(values[1].matches(HEX_ID)) { "Enter the exact 32-digit lowercase folder ID." }
        check(values.filterIndexed { index, _ -> index != 1 }.all { it.matches(HEX_DIGEST) }) {
            "Enter the exact 64-digit lowercase account, resource keys and hashes."
        }
        check(values[5] != values[6]) { "The two expected hashes must differ." }
        val prefix = "sync/${values[1]}"
        return Expected(values[0], values[1], listOf(
            ApplicationSyncResource("$prefix/files", values[2], "hyperdrive"),
            ApplicationSyncResource("$prefix/manifest", values[3], "key_value"),
            ApplicationSyncResource("$prefix/entries", values[4], "append_only_log"),
        ), values[5], values[6])
    }

    private suspend fun attachExact() {
        val expected = checkNotNull(selection)
        val selectedTree = checkNotNull(tree)
        val access = ApplicationFolderSync.access(this)
        check(access.providerInstalled && access.permissionGranted) {
            "Centeral Provider and its ordinary access permission are required."
        }
        val engine = ApplicationFolderSync.open(this, "Sync point reference QA")
        check(engine.appId == packageName && engine.folders().isEmpty()) {
            "This reference caller must have an empty attachment store."
        }
        val discovery = engine.discover(includeGroups = false)
        check(discovery.accountId == expected.account) { "The discovered account differs from the desktop reference." }
        val discovered = discovery.available.singleOrNull { it.id == expected.id }
            ?: error("The exact desktop folder was not discovered by this caller.")
        verifyBundle(discovered, expected)
        withContext(Dispatchers.IO) {
            requireOwnedGrant(selectedTree)
            check(listDocuments(selectedTree).isEmpty()) { "The selected tree is no longer empty." }
        }
        advance(Phase.Attaching)
        resumeRequired = true
        val handle = engine.attach(discovered, selectedTree, mode = SyncMode.ReceiveOnly)
        verifyFolder(handle, expected, selectedTree)
        api = engine
        selection = expected
        folder = handle
        advance(Phase.First)
        resumeRequired = false
        record("Discovered exact account ${expected.account} and folder ${expected.id}.")
        expected.resources.forEach { record("${it.id} · ${it.kind} · ${it.publicKey}") }
        record("Attached Receive only to the caller's persisted tree.")
    }

    private fun verifyBundle(discovered: ApplicationAvailableFolder, expected: Expected) {
        check(discovered.accountId == expected.account && discovered.id == expected.id &&
            discovered.resources.size == expected.resources.size &&
            discovered.resources.toSet() == expected.resources.toSet()) {
            "The discovered folder or its three bound resource identities differ from the desktop reference."
        }
    }

    private fun verifyFolder(handle: ApplicationSyncFolder, expected: Expected, selectedTree: Uri) {
        check(handle.id == expected.id && handle.accountId == expected.account && handle.treeUri == selectedTree &&
            handle.mode == SyncMode.ReceiveOnly && handle.groupIds.isEmpty()) {
            "The saved attachment no longer matches this exact receive-only operation."
        }
    }

    private suspend fun syncAndRead(revision: Phase) {
        val engine = checkNotNull(api)
        val expected = checkNotNull(selection)
        val selectedTree = checkNotNull(tree)
        val handle = checkNotNull(folder)
        verifyFolder(handle, expected, selectedTree)
        withContext(Dispatchers.IO) { requireOwnedGrant(selectedTree) }
        advance(if (revision == Phase.First) Phase.SyncingFirst else Phase.SyncingSecond)
        resumeRequired = true
        val report = engine.sync(handle)
        val current = engine.folders().singleOrNull() ?: error("The exact attachment could not be refreshed.")
        verifyFolder(current, expected, selectedTree)
        // A completed reconciliation advances the configuration even if the independent read fails.
        folder = current
        check(report.uploaded == 0 && report.conflicts == 0) {
            "Unexpected receive-only result: ${report.uploaded} uploaded, ${report.conflicts} conflicts."
        }
        val firstRevision = revision == Phase.First
        val proof = withContext(Dispatchers.IO) { readRevision(selectedTree, expected, firstRevision) }
        recordRevision(if (firstRevision) 1 else 2, proof)
        advance(if (revision == Phase.First) Phase.Second else Phase.Remove)
        resumeRequired = false
    }

    private suspend fun retire() {
        val engine = checkNotNull(api)
        val expected = checkNotNull(selection)
        val selectedTree = checkNotNull(tree)
        if (phase != Phase.Release) {
            val handle = checkNotNull(folder)
            verifyFolder(handle, expected, selectedTree)
            withContext(Dispatchers.IO) { readRevision(selectedTree, expected, firstRevision = false) }
            advance(Phase.Removing)
            resumeRequired = true
            engine.remove(handle)
            check(engine.folders().isEmpty()) { "The reference attachment still appears in the caller's store." }
            advance(Phase.Release)
            resumeRequired = false
        }
        withContext(Dispatchers.IO) { readRevision(selectedTree, expected, firstRevision = false) }
        withContext(Dispatchers.IO) {
            requireOwnedGrant(selectedTree)
            contentResolver.releasePersistableUriPermission(selectedTree, GRANT_FLAGS)
            check(contentResolver.persistedUriPermissions.none { it.uri == selectedTree }) {
                "The caller's tree grant is still present."
            }
        }
        advance(Phase.Done)
        record("Exact attachment removed. Revision 2 was unchanged at EOF after removal; this caller then released its own tree grant.")
    }

    private fun save(next: Phase, expected: Expected, selectedTree: Uri) {
        val values = listOf(expected.account, expected.id) + expected.resources.map { it.publicKey } +
            listOf(expected.first, expected.second)
        val record = JSONObject().put("phase", next.name).put("uri", selectedTree.toString())
            .put("expected", JSONArray(values))
        check(progress.edit().putString("record", record.toString()).commit()) {
            "Could not save the reference's exact operation record."
        }
    }

    private fun advance(next: Phase) {
        save(next, checkNotNull(selection), checkNotNull(tree))
        phase = next
    }

    private suspend fun reconcile() {
        val saved = JSONObject(checkNotNull(progress.getString("record", null)))
        val retained = Phase.valueOf(saved.getString("phase"))
        val selectedTree = Uri.parse(saved.getString("uri"))
        check(DocumentsContract.isTreeUri(selectedTree))
        val values = saved.getJSONArray("expected")
        fields.forEachIndexed { index, field -> field.setText(values.getString(index)) }
        val expected = expected()
        selection = expected
        tree = selectedTree
        if (retained == Phase.Done) {
            phase = retained
            resumeRequired = false
            record("This reference session already finished.")
            return
        }
        if (retained == Phase.SyncingSecond) {
            reconcileSecondRead(expected, selectedTree)
            return
        }
        if (retained in setOf(Phase.Attaching, Phase.SyncingFirst, Phase.Removing)) {
            val operation = when (retained) {
                Phase.Attaching -> "Attachment setup"
                Phase.SyncingFirst -> "Revision 1 sync"
                else -> "Attachment removal"
            }
            error("$operation has an unknown outcome. Keep the records and folder access. No retry started.")
        }
        val engine = ApplicationFolderSync.open(this, "Sync point reference QA")
        check(engine.appId == packageName)
        val existing = engine.folders()
        val readWrite = withContext(Dispatchers.IO) {
            contentResolver.persistedUriPermissions.any {
                it.uri == selectedTree && it.isReadPermission && it.isWritePermission
            }
        }
        val reconciled = when (retained) {
            Phase.Choose, Phase.Attach -> {
                check(existing.isEmpty() && readWrite) {
                    "No exact retained tree grant was found. This session cannot perform attachment or cleanup."
                }
                Phase.Attach
            }
            Phase.First, Phase.Second, Phase.Remove -> {
                val handle = existing.singleOrNull() ?: error(
                    "No exact attachment was found. The earlier mutation is unresolved; this session will not retry it by ID."
                )
                check(readWrite) { "The exact tree grant is missing." }
                verifyFolder(handle, expected, selectedTree)
                folder = handle
                retained
            }
            Phase.Release -> {
                check(existing.isEmpty()) { "An unexpected attachment is present." }
                if (readWrite) Phase.Release else error(
                    "The attachment was removed, but the exact grant is no longer readable. This session will not claim complete cleanup."
                )
            }
            else -> error("No completed operation receipt for this phase.")
        }
        api = engine
        advance(reconciled)
        resumeRequired = false
        val next = when (reconciled) {
            Phase.Attach -> "Discover and attach the original folder."
            Phase.First -> "Ready to sync and verify revision 1."
            Phase.Second -> "Ready to sync and verify revision 2."
            Phase.Remove -> "Ready to remove this attachment."
            Phase.Release -> "Verify the retained file and release folder access."
            else -> error("Unexpected saved session step.")
        }
        record(next)
    }

    // execute() owns the same process-wide job slot used by syncAndRead. An unfinished
    // previous operation prevents this check from opening the app store or the tree.
    private suspend fun reconcileSecondRead(expected: Expected, selectedTree: Uri) {
        // The original attachment receipt already authenticated this exact three-key bundle.
        // A local-only recovery compares its saved tuple; discover omits attached entries.
        check(packageName == MEMBER_REFERENCE_PACKAGE &&
            selectedTree.authority == RETAINED_TREE_AUTHORITY &&
            DocumentsContract.getTreeDocumentId(selectedTree) == RETAINED_TREE_ID &&
            expected.account == RETAINED_ACCOUNT && expected.id == RETAINED_SET &&
            expected.resources.map { it.publicKey } == RETAINED_RESOURCE_KEYS &&
            expected.first == RETAINED_FIRST_SHA256 && expected.second == RETAINED_SECOND_SHA256) {
            "No read-only recovery is bound to this saved revision pair. No operation was retried."
        }
        val engine = ApplicationFolderSync.open(this, "Sync point reference QA")
        check(engine.appId == packageName)
        val handle = engine.folders().singleOrNull()
            ?: error("The exact previous attachment could not be found. No operation was retried.")
        verifyFolder(handle, expected, selectedTree)
        val proof = withContext(Dispatchers.IO) { readRevision(selectedTree, expected, firstRevision = false) }
        check(proof.notes == FileProof(116, expected.second) && proof.backup == FileProof(57, expected.first)) {
            "The retained V2 file or V1 backup has an unexpected byte count. No operation was retried."
        }
        val current = engine.folders().singleOrNull()
            ?: error("The exact attachment changed during read-only verification.")
        verifyFolder(current, expected, selectedTree)
        check(current.lastSyncActivityMs == handle.lastSyncActivityMs && current.lastConflictCount == handle.lastConflictCount) {
            "Attachment sync status changed during read-only verification. No operation was retried."
        }
        api = engine
        folder = current
        advance(Phase.Remove)
        resumeRequired = false
        recordRevision(2, proof)
        record("Read-only recovery verified the retained bytes. No sync or removal was started and folder access was kept.")
    }

    private fun recordRevision(revision: Int, proof: RevisionProof) {
        record("Revision $revision: notes.txt read to EOF through the persisted tree, ${proof.notes.bytes} bytes, SHA-256 ${proof.notes.hash}.")
        proof.backup?.let { record("Retained V1 backup read to EOF, ${it.bytes} bytes, SHA-256 ${it.hash}.") }
    }

    private fun requireOwnedGrant(selectedTree: Uri) {
        check(contentResolver.persistedUriPermissions.any {
            it.uri == selectedTree && it.isReadPermission && it.isWritePermission
        }) { "The caller's exact persisted read/write grant is missing." }
    }

    private data class Document(val id: String, val name: String, val mime: String)

    private fun listDocuments(selectedTree: Uri): List<Document> {
        val children = DocumentsContract.buildChildDocumentsUriUsingTree(selectedTree,
            DocumentsContract.getTreeDocumentId(selectedTree))
        val columns = arrayOf(DocumentsContract.Document.COLUMN_DOCUMENT_ID,
            DocumentsContract.Document.COLUMN_DISPLAY_NAME, DocumentsContract.Document.COLUMN_MIME_TYPE)
        return checkNotNull(contentResolver.query(children, columns, null, null, null)) {
            "The document provider did not return children for the selected tree."
        }.use { cursor ->
            val id = cursor.getColumnIndexOrThrow(columns[0])
            val name = cursor.getColumnIndexOrThrow(columns[1])
            val mime = cursor.getColumnIndexOrThrow(columns[2])
            buildList {
                while (cursor.moveToNext()) {
                    check(size < 128) { "The selected tree exceeds the reference's document budget." }
                    add(Document(cursor.getString(id), cursor.getString(name), cursor.getString(mime)))
                }
            }
        }
    }

    private fun readRevision(selectedTree: Uri, expected: Expected, firstRevision: Boolean): RevisionProof {
        requireOwnedGrant(selectedTree)
        val documents = listDocuments(selectedTree)
        check(documents.map { it.id }.toSet().size == documents.size &&
            documents.map { it.name }.toSet().size == documents.size) {
            "The selected tree contains a duplicate document ID or display name."
        }
        val notes = documents.singleOrNull { it.name == "notes.txt" }
            ?: error("The caller's tree does not contain exactly one notes.txt.")
        val backup = if (firstRevision) {
            check(documents.size == 1) { "Unexpected additional document in revision 1." }
            null
        } else {
            check(documents.size == 2) { "Revision 2 must contain notes.txt and exactly one retained backup." }
            documents.singleOrNull { it.name.matches(BACKUP_NAME) }
                ?: error("Revision 2 has no single documented replacement backup.")
        }
        val notesProof = readDocument(selectedTree, notes)
        val requiredHash = if (firstRevision) expected.first else expected.second
        check(notesProof.hash == requiredHash) {
            "notes.txt read to EOF: ${notesProof.bytes} bytes, SHA-256 ${notesProof.hash}; expected $requiredHash."
        }
        val backupProof = backup?.let { readDocument(selectedTree, it) }
        check(backupProof == null || backupProof.hash == expected.first) {
            "Retained replacement backup does not match revision 1."
        }
        check(listDocuments(selectedTree).sortedBy { it.id } == documents.sortedBy { it.id }) {
            "The selected tree changed during verification."
        }
        requireOwnedGrant(selectedTree)
        return RevisionProof(notesProof, backupProof)
    }

    private fun readDocument(selectedTree: Uri, document: Document): FileProof {
        check(document.mime != DocumentsContract.Document.MIME_TYPE_DIR) { "${document.name} is a folder." }
        val uri = DocumentsContract.buildDocumentUriUsingTree(selectedTree, document.id)
        val digest = MessageDigest.getInstance("SHA-256")
        var bytes = 0L
        checkNotNull(contentResolver.openInputStream(uri)) { "Could not read ${document.name}." }.use { stream ->
            val buffer = ByteArray(8192)
            while (true) {
                val read = stream.read(buffer)
                if (read == -1) break
                check(read > 0) { "The document stream made no progress." }
                bytes += read
                check(bytes <= 1024 * 1024) { "${document.name} exceeds the reference's one MiB read budget." }
                digest.update(buffer, 0, read)
            }
        }
        return FileProof(bytes, digest.digest().joinToString("") { "%02x".format(it.toInt() and 0xff) })
    }

    private fun execute(reconciling: Boolean = false, block: suspend () -> Unit) {
        if (busy) return
        busy = true
        renderControls()
        val started = operationOwner.start(scope) {
            try {
                val savedPhase = progress.getString("record", null)?.let { Phase.valueOf(JSONObject(it).getString("phase")) }
                if (!reconciling && savedPhase != (phase.takeUnless { it == Phase.Choose })) {
                    resumeRequired = true
                    error("The saved session changed. Reconcile the original operation before continuing.")
                }
                block()
            } catch (failure: CancellationException) {
                throw failure
            } catch (failure: Exception) {
                record("Stopped: ${failure.message ?: failure.javaClass.simpleName}")
                if (resumeRequired) record("Check the saved session before taking another action.")
            } finally {
                busy = false
                if (!isDestroyed) renderControls()
            }
        }
        if (!started) {
            busy = false
            renderControls()
            record("The prior operation has not finished. Wait for its actual completion before continuing.")
        }
    }

    private fun record(message: String) { receipt.append("\n$message") }

    private fun renderControls() {
        resume.isEnabled = !busy && resumeRequired
        choose.isEnabled = !busy && !resumeRequired && phase == Phase.Choose
        attach.isEnabled = !busy && !resumeRequired && phase == Phase.Attach
        first.isEnabled = !busy && !resumeRequired && phase == Phase.First
        second.isEnabled = !busy && !resumeRequired && phase == Phase.Second
        remove.text = if (phase == Phase.Release) "Verify retained file and release folder access" else "Remove this attachment"
        remove.isEnabled = !busy && !resumeRequired && (phase == Phase.Remove || phase == Phase.Release)
        fields.forEach { it.isEnabled = !busy && !resumeRequired && phase == Phase.Choose }
    }

    override fun onDestroy() {
        scope.cancel()
        super.onDestroy()
    }

    private companion object {
        val operationOwner = ReferenceOperationOwner()
        const val MEMBER_REFERENCE_PACKAGE = "org.example.centeral.syncpointreference.qa"
        const val RETAINED_TREE_AUTHORITY = "com.android.externalstorage.documents"
        const val RETAINED_TREE_ID = "primary:Documents/Centeral-Reference-118826be"
        const val RETAINED_ACCOUNT = "765133b3ea0ef19543a0924dc605dce876a14807fe8bfa55b35e386570fff29c"
        const val RETAINED_SET = "118826be6d622ad28f7ec536f50b58f5"
        val RETAINED_RESOURCE_KEYS = listOf(
            "0b3b8390efb58cea8a56dc42077c14d5ae8d19968bebbb24a983bbf0dcb7614d",
            "c9bf60ac318275d5ce9cce40dd45629c493bf5819011297d31ca246c9baa4ac1",
            "2f2fcc03e893ccdbc140e4419dfe57ccef107c348fd0f2b63b3a0cc558a43389",
        )
        const val RETAINED_FIRST_SHA256 = "5767308c10ae7e7dff712e079dd1ec7af9133ca229baefd7ebfba2ee563f7311"
        const val RETAINED_SECOND_SHA256 = "175ab7594bd32bc38d7213f0ba8d6eadf3738167cf6371352f55b2f6cae95daa"
        val BACKUP_NAME = Regex("\\.centeralsync-backup-[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}")
        const val PICK_TREE = 1
        const val REQUEST_PROVIDER = 2
        const val GRANT_FLAGS = Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION
        val HEX_ID = Regex("[0-9a-f]{32}")
        val HEX_DIGEST = Regex("[0-9a-f]{64}")
    }
}
