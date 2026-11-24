package com.smallthingz.centeral

import android.os.Looper
import com.smallthingz.centeral.livefolder.SafCopyProcessOwner
import com.smallthingz.centeral.livefolder.SafExportDraftProcessOwner
import com.smallthingz.centeral.livefolder.SafExportProcessOwner
import com.smallthingz.centeral.livefolder.SafUploadProcessOwner
import com.smallthingz.centeral.managedsync.ManagedRemovalRecoveryModel
import com.smallthingz.centeral.sharedfolders.SharedFoldersController
import com.smallthingz.centeral.transfer.FileTransferRuntime
import java.util.concurrent.ExecutorService
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.job
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.robolectric.Shadows.shadowOf
import org.robolectric.util.ReflectionHelpers

/** Owns only process objects acquired by one test, across all of its Activity recreations. */
internal class MainActivityProcessFixture(private val application: CenteralApplication) : AutoCloseable {
    private var account: AccountOperationOwner<Identity>? = null
    private var transfer: FileTransferRuntime? = null
    private var copies: SafCopyProcessOwner? = null
    private var uploads: SafUploadProcessOwner? = null
    private var exports: SafExportProcessOwner? = null
    private var drafts: SafExportDraftProcessOwner? = null
    private var folders: SharedFoldersController? = null
    private var recovery: ManagedRemovalRecoveryModel? = null
    private var acquired = false

    fun acquire() {
        check(Looper.myLooper() == Looper.getMainLooper())
        if (acquired) {
            checkOwners()
            return
        }
        // A previous fixture's owner must report its own unresolved cleanup.
        requireEmpty(ProcessAccountOperations::class.java, "owner", "filesPath")
        requireEmpty(FileTransferRuntime::class.java, "instance", "path")
        requireEmpty(SafCopyProcessOwner::class.java, "process", "filesPath")
        requireEmpty(SafUploadProcessOwner::class.java, "process", "path")
        requireEmpty(SharedFoldersController::class.java, "instance", "filesPath")
        requireEmpty(ManagedRemovalRecoveryModel::class.java, "instance", "application")
        account = synchronized(ProcessAccountOperations) {
            requireEmpty(ProcessAccountOperations::class.java, "owner", "filesPath")
            ProcessAccountOperations.get(application)
        }
        transfer = synchronized(FileTransferRuntime.Companion) {
            requireEmpty(FileTransferRuntime::class.java, "instance", "path")
            FileTransferRuntime.get(application)
        }
        copies = synchronized(SafCopyProcessOwner.Companion) {
            requireEmpty(SafCopyProcessOwner::class.java, "process", "filesPath")
            SafCopyProcessOwner.get(application)
        }
        uploads = synchronized(SafUploadProcessOwner.Companion) {
            requireEmpty(SafUploadProcessOwner::class.java, "process", "path")
            SafUploadProcessOwner.get(application)
        }
        exports = application.liveFolders
        drafts = application.liveFolderDrafts
        folders = synchronized(SharedFoldersController.Companion) {
            requireEmpty(SharedFoldersController::class.java, "instance", "filesPath")
            SharedFoldersController.get(application)
        }
        recovery = synchronized(ManagedRemovalRecoveryModel.Companion) {
            requireEmpty(ManagedRemovalRecoveryModel::class.java, "instance", "application")
            ManagedRemovalRecoveryModel.get(application)
        }
        acquired = true
    }

    private fun requireEmpty(type: Class<*>, owner: String, profile: String) {
        check(ReflectionHelpers.getStaticField<Any?>(type, owner) == null &&
            ReflectionHelpers.getStaticField<Any?>(type, profile) == null) {
            "Previous ${type.simpleName} fixture owner must complete its cleanup"
        }
    }

    private fun checkOwner(type: Class<*>, field: String, profile: String, expected: Any) {
        check(ReflectionHelpers.getStaticField<Any?>(type, field) === expected &&
            ReflectionHelpers.getStaticField<String?>(type, profile) == application.filesDir.absolutePath) {
            "${type.simpleName} fixture ownership changed"
        }
    }

    private fun checkOwners() {
        account?.let { checkOwner(ProcessAccountOperations::class.java, "owner", "filesPath", it) }
        transfer?.let { checkOwner(FileTransferRuntime::class.java, "instance", "path", it) }
        copies?.let { checkOwner(SafCopyProcessOwner::class.java, "process", "filesPath", it) }
        uploads?.let { checkOwner(SafUploadProcessOwner::class.java, "process", "path", it) }
        folders?.let { checkOwner(SharedFoldersController::class.java, "instance", "filesPath", it) }
        recovery?.let {
            check(ReflectionHelpers.getStaticField<Any?>(ManagedRemovalRecoveryModel::class.java, "instance") === it &&
                ReflectionHelpers.getStaticField<Any?>(ManagedRemovalRecoveryModel::class.java, "application") === application)
        }
    }

    override fun close() {
        checkOwners()
        var failure: Throwable? = null
        for (cleanup in listOf(::closeSharedFolders, ::closeTransfer, ::closeRecovery)) {
            try { cleanup() } catch (error: Throwable) {
                val previous = failure
                if (previous == null) failure = error else previous.addSuppressed(error)
            }
        }
        failure?.let { throw it }
        account?.let { owner ->
            owner.close()
            for (field in listOf("worker", "preparationWorker")) {
                val worker = ReflectionHelpers.getField<ExecutorService>(owner, field)
                check(worker.awaitTermination(3, TimeUnit.SECONDS)) { "Account $field must join" }
            }
            synchronized(ProcessAccountOperations) {
                checkOwner(ProcessAccountOperations::class.java, "owner", "filesPath", owner)
                ReflectionHelpers.setStaticField(ProcessAccountOperations::class.java, "owner", null)
                ReflectionHelpers.setStaticField(ProcessAccountOperations::class.java, "filesPath", null)
                account = null
            }
        }
    }

    private fun closeTransfer() {
        val runtime = transfer ?: return
        checkOwner(FileTransferRuntime::class.java, "instance", "path", runtime)
        check(ReflectionHelpers.getField<Any?>(runtime, "foreground") == null)
        val outcome = runtime.retire().get(3, TimeUnit.SECONDS)
        check(outcome.safeForAccountShutdown && outcome.errors.isEmpty()) {
            "Transfer fixture retirement remains unresolved: ${outcome.errors}"
        }
        val coordinator = ReflectionHelpers.getField<ExecutorService>(runtime, "coordinator")
        coordinator.shutdown()
        check(coordinator.awaitTermination(3, TimeUnit.SECONDS)) { "Transfer coordinator must join" }
        synchronized(FileTransferRuntime.Companion) {
            checkOwner(FileTransferRuntime::class.java, "instance", "path", runtime)
            check(runtime.snapshot().transfer == null && !runtime.snapshot().attaching && !runtime.snapshot().retiring &&
                ReflectionHelpers.getField<Any?>(runtime, "foreground") == null &&
                ReflectionHelpers.getField<Collection<*>>(runtime, "listeners").isEmpty())
            ReflectionHelpers.setStaticField(FileTransferRuntime::class.java, "instance", null)
            ReflectionHelpers.setStaticField(FileTransferRuntime::class.java, "path", null)
            transfer = null
        }
    }

    private fun checkSharedFoldersIdle() {
        folders?.let { controller ->
            check(ReflectionHelpers.getField<Any?>(controller, "account") === account &&
                ReflectionHelpers.getField<Any?>(controller, "process") === copies &&
                ReflectionHelpers.getField<Any?>(controller, "uploads") === uploads &&
                ReflectionHelpers.getField<Any?>(controller, "exports") === exports &&
                ReflectionHelpers.getField<Any?>(controller, "drafts") === drafts)
            check(ReflectionHelpers.getField<Int>(controller, "visibleHosts") == 0 &&
                !ReflectionHelpers.getField<Boolean>(controller, "capturing") &&
                !ReflectionHelpers.getField<Boolean>(controller, "preparingFolder"))
            val pickers = ReflectionHelpers.getField<Any>(controller, "pickerAttachments")
            for (field in listOf("active", "retained")) {
                check(ReflectionHelpers.getField<Collection<*>>(pickers, field).isEmpty())
            }
            for (field in listOf("draftBusy", "draftCleanupRequested", "draftCleanupBusy", "policyBusy", "stoppingExports")) {
                check(ReflectionHelpers.getField<Collection<*>>(controller, field).isEmpty())
            }
        }
        copies?.let { check(it.snapshot().operations.isEmpty()) }
        uploads?.let { check(it.snapshot().operations.isEmpty()) }
        drafts?.let { check(it.currentView().drafts.isEmpty() && !it.currentView().capturePending) }
        exports?.let {
            check(ReflectionHelpers.getField<Map<*, *>>(it, "owners").isEmpty() &&
                ReflectionHelpers.getField<Any?>(it, "retirement") == null)
        }
        for (owner in listOfNotNull(copies, uploads, exports, drafts)) {
            check(ReflectionHelpers.getField<Any?>(owner, "foreground") == null)
        }
    }

    private fun closeSharedFolders() {
        checkOwners()
        checkSharedFoldersIdle()
        folders?.let { controller ->
            for (field in listOf("processSubscription", "accountSubscription", "exportSubscription", "draftSubscription", "uploadSubscription")) {
                ReflectionHelpers.getField<AutoCloseable>(controller, field).close()
            }
        }
        copies?.let {
            val result = it.settleAll(3_000).get(3, TimeUnit.SECONDS)
            check(result.settled && result.snapshot.captureTasksCompleted && result.snapshot.operations.isEmpty())
        }
        uploads?.let {
            val result = it.settleAll(3_000).get(3, TimeUnit.SECONDS)
            check(result.settled && result.snapshot.operations.isEmpty())
        }
        drafts?.let {
            val result = it.settleAll().get(3, TimeUnit.SECONDS)
            check(result.settled && result.jobsJoined && result.view.inventoryObserved &&
                result.view.inventoryIssue == null && result.view.coldDebt.isEmpty() && result.view.drafts.isEmpty())
        }
        // These fixtures admit no exports. Join their observer scopes after the actual local cleanup.
        val scopes = listOfNotNull(copies, uploads, exports, drafts).map {
            ReflectionHelpers.getField<CoroutineScope>(it, "scope")
        }
        runBlocking { withTimeout(3_000) { scopes.forEach { it.coroutineContext.job.cancelAndJoin() } } }
        shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
        checkSharedFoldersIdle()
        for ((owner, field) in listOf(copies to "listeners", uploads to "listeners", exports to "observers", drafts to "listeners")) {
            owner?.let { check(ReflectionHelpers.getField<Collection<*>>(it, field).isEmpty()) }
        }
        synchronized(SharedFoldersController.Companion) {
            synchronized(SafCopyProcessOwner.Companion) {
                synchronized(SafUploadProcessOwner.Companion) {
                    checkOwners()
                    folders?.let {
                        ReflectionHelpers.setStaticField(SharedFoldersController::class.java, "instance", null)
                        ReflectionHelpers.setStaticField(SharedFoldersController::class.java, "filesPath", null)
                        folders = null
                    }
                    copies?.let {
                        ReflectionHelpers.setStaticField(SafCopyProcessOwner::class.java, "process", null)
                        ReflectionHelpers.setStaticField(SafCopyProcessOwner::class.java, "filesPath", null)
                        copies = null
                    }
                    uploads?.let {
                        ReflectionHelpers.setStaticField(SafUploadProcessOwner::class.java, "process", null)
                        ReflectionHelpers.setStaticField(SafUploadProcessOwner::class.java, "path", null)
                        uploads = null
                    }
                }
            }
        }
    }

    private fun closeRecovery() {
        val model = recovery ?: return
        checkOwners()
        check(model.state.value.active == null) { "Accepted removal recovery must finish before fixture cleanup" }
        val scope = ReflectionHelpers.getField<CoroutineScope>(model, "scope")
        runBlocking { withTimeout(3_000) { scope.coroutineContext.job.cancelAndJoin() } }
        synchronized(ManagedRemovalRecoveryModel.Companion) {
            checkOwners()
            ReflectionHelpers.setStaticField(ManagedRemovalRecoveryModel::class.java, "instance", null)
            ReflectionHelpers.setStaticField(ManagedRemovalRecoveryModel::class.java, "application", null)
            recovery = null
        }
    }
}
