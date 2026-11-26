package com.smallthingz.centeral

import android.os.Handler
import android.os.Looper
import com.smallthingz.centeral.livefolder.SafCopyProcessEnvironment
import com.smallthingz.centeral.livefolder.SafCopyProcessOwner
import com.smallthingz.centeral.livefolder.SafExportDraftProcessOwner
import com.smallthingz.centeral.livefolder.SafExportProcessOwner
import com.smallthingz.centeral.livefolder.SafUploadProcessEnvironment
import com.smallthingz.centeral.livefolder.SafUploadProcessOwner
import com.smallthingz.centeral.sharedfolders.SharedFoldersController
import com.smallthingz.centeral.transfer.FileTransferRuntime
import com.smallthingz.centeral.transfer.TransferAccountCoordinator
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.job
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.robolectric.Shadows.shadowOf
import org.robolectric.util.ReflectionHelpers
import java.util.concurrent.ExecutorService
import java.util.concurrent.TimeUnit

/** Process owners created by one real MainActivity fixture. The activity owns only their UI attachments. */
internal class MainRootFixtureOwners(private val application: CenteralApplication) : AutoCloseable {
    private var account: AccountOperationOwner<Identity>? = null
    private var runtime: FileTransferRuntime? = null
    private var coordinator: TransferAccountCoordinator? = null
    private var folders: SharedFoldersController? = null
    private var copies: SafCopyProcessOwner? = null
    private var uploads: SafUploadProcessOwner? = null
    private var exports: SafExportProcessOwner? = null
    private var drafts: SafExportDraftProcessOwner? = null
    private val path = application.filesDir.absolutePath

    fun acquire() {
        // Check all profile-bound slots before constructing the first owner. Recheck each slot
        // under the production getter's lock when claiming it.
        check(account == null)
        requireNoFixtureTransferRuntime()
        requireNoFixtureSharedFolders()
        synchronized(TransferAccountCoordinator.Companion) { requireNoCoordinator() }
        account = ProcessAccountOperations.get(application)
        runtime = synchronized(FileTransferRuntime.Companion) {
            requireNoFixtureTransferRuntime()
            FileTransferRuntime.get(application)
        }
        copies = synchronized(SafCopyProcessOwner.Companion) {
            requireEmptyFixtureSingleton(SafCopyProcessOwner::class.java, "process", "filesPath")
            SafCopyProcessOwner.get(application)
        }
        uploads = synchronized(SafUploadProcessOwner.Companion) {
            requireEmptyFixtureSingleton(SafUploadProcessOwner::class.java, "process", "path")
            SafUploadProcessOwner.get(application)
        }
        exports = application.liveFolders
        drafts = application.liveFolderDrafts
        folders = synchronized(SharedFoldersController.Companion) {
            requireEmptyFixtureSingleton(SharedFoldersController::class.java, "instance", "filesPath")
            SharedFoldersController.get(application)
        }
        coordinator = synchronized(TransferAccountCoordinator.Companion) {
            requireNoCoordinator()
            TransferAccountCoordinator.get(application)
        }
    }

    private fun requireNoCoordinator() {
        check(ReflectionHelpers.getStaticField<Any?>(TransferAccountCoordinator::class.java, "instance") == null) {
            "Previous account transfer coordinator must close before a new app profile"
        }
    }

    private fun checkAccount() {
        check(account != null &&
            ReflectionHelpers.getStaticField<Any?>(ProcessAccountOperations::class.java, "owner") === account &&
            ReflectionHelpers.getStaticField<String?>(ProcessAccountOperations::class.java, "filesPath") == path)
    }

    override fun close() {
        // A live coordinator can still use its dependencies. Once it has joined, retirement of
        // the file transfer runtime and the shared folders group can finish independently.
        coordinator?.let {
            closeCoordinator(it)
            coordinator = null
        }
        var failure: Throwable? = null
        try {
            runtime?.let {
                closeFixtureTransferRuntime(application, it)
                runtime = null
            }
        } catch (problem: Throwable) {
            failure = problem
        }
        try {
            if (copies != null || uploads != null || folders != null || exports != null || drafts != null) {
                closeSharedFolders(folders, copies, uploads, exports, drafts)
                folders = null
                copies = null
                uploads = null
                exports = null
                drafts = null
            }
        } catch (problem: Throwable) {
            if (failure == null) failure = problem else failure.addSuppressed(problem)
        }
        failure?.let { throw it }
    }

    private fun closeCoordinator(owner: TransferAccountCoordinator) {
        fun checkIdleOwner() {
            checkAccount()
            check(ReflectionHelpers.getStaticField<Any?>(TransferAccountCoordinator::class.java, "instance") === owner &&
                ReflectionHelpers.getField<Any?>(owner, "account") === account)
            val state = owner.snapshot()
            check(ReflectionHelpers.getField<Any?>(owner, "pending") == null && state.operation == null &&
                !state.cleanupPending && !state.cleanupRunning &&
                ReflectionHelpers.getField<Collection<*>>(owner, "listeners").isEmpty()) {
                "Activity must release the idle transfer account coordinator"
            }
        }
        synchronized(TransferAccountCoordinator.Companion) { checkIdleOwner() }
        ReflectionHelpers.getField<AutoCloseable>(owner, "accountSubscription").close()
        val executor = ReflectionHelpers.getField<ExecutorService>(owner, "cleanupExecutor")
        executor.shutdown()
        check(executor.awaitTermination(3, TimeUnit.SECONDS)) { "Transfer account cleanup executor must join" }
        drainMainRootFixtureCallbacks()
        synchronized(TransferAccountCoordinator.Companion) {
            checkIdleOwner()
            ReflectionHelpers.setStaticField(TransferAccountCoordinator::class.java, "instance", null)
        }
    }

    private fun requireNoFixtureTransferRuntime() = synchronized(FileTransferRuntime.Companion) {
        check(ReflectionHelpers.getStaticField<Any?>(FileTransferRuntime::class.java, "instance") == null &&
            ReflectionHelpers.getStaticField<String?>(FileTransferRuntime::class.java, "path") == null) {
            "Previous transfer fixture owner must close before a new app profile"
        }
    }

    private fun closeFixtureTransferRuntime(
        fixtureApplication: android.app.Application,
        runtime: FileTransferRuntime,
    ) {
        val singleton = FileTransferRuntime::class.java
        fun checkOwner() {
            check(ReflectionHelpers.getStaticField<Any?>(singleton, "instance") === runtime &&
                ReflectionHelpers.getStaticField<String?>(singleton, "path") == fixtureApplication.filesDir.absolutePath &&
                ReflectionHelpers.getField<Any?>(runtime, "app") === fixtureApplication.applicationContext) {
                "Transfer fixture Application ownership changed"
            }
        }
        synchronized(FileTransferRuntime.Companion) { checkOwner() }
        check(ReflectionHelpers.getField<Any?>(runtime, "foreground") == null &&
            ReflectionHelpers.getField<Collection<*>>(runtime, "listeners").isEmpty()) {
            "Transfer fixture still has a foreground owner or listeners"
        }
        val retirement = runtime.retire()
        val outcome = retirement.get(3, TimeUnit.SECONDS)
        check(outcome.safeForAccountShutdown && outcome.errors.isEmpty()) {
            "Transfer fixture retirement remains unresolved: ${outcome.errors}"
        }
        val coordinator = ReflectionHelpers.getField<ExecutorService>(runtime, "coordinator")
        coordinator.shutdown()
        check(coordinator.awaitTermination(3, TimeUnit.SECONDS)) { "Transfer coordinator must be joined" }
        synchronized(FileTransferRuntime.Companion) {
            checkOwner()
            check(runtime.snapshot().transfer == null && !runtime.snapshot().attaching &&
                !runtime.snapshot().retiring &&
                ReflectionHelpers.getField<Any?>(runtime, "foreground") == null &&
                ReflectionHelpers.getField<Collection<*>>(runtime, "listeners").isEmpty()) {
                "Transfer fixture still has active state or observers"
            }
            ReflectionHelpers.setStaticField(singleton, "instance", null)
            ReflectionHelpers.setStaticField(singleton, "path", null)
        }
    }

    private fun requireEmptyFixtureSingleton(type: Class<*>, owner: String, path: String) {
        check(ReflectionHelpers.getStaticField<Any?>(type, owner) == null &&
            ReflectionHelpers.getStaticField<String?>(type, path) == null) {
            "Previous ${type.simpleName} fixture owner must close before a new app profile"
        }
    }

    private fun requireNoFixtureSharedFolders() {
        synchronized(SharedFoldersController.Companion) {
            requireEmptyFixtureSingleton(SharedFoldersController::class.java, "instance", "filesPath")
        }
        synchronized(SafCopyProcessOwner.Companion) {
            requireEmptyFixtureSingleton(SafCopyProcessOwner::class.java, "process", "filesPath")
        }
        synchronized(SafUploadProcessOwner.Companion) {
            requireEmptyFixtureSingleton(SafUploadProcessOwner::class.java, "process", "path")
        }
    }

    private fun closeSharedFolders(
        controller: SharedFoldersController?,
        copies: SafCopyProcessOwner?,
        uploads: SafUploadProcessOwner?,
        exports: SafExportProcessOwner?,
        drafts: SafExportDraftProcessOwner?,
    ) {
        // Nulls are owners that this fixture never acquired if setup stopped partway.
        val originals = listOfNotNull(copies, uploads, exports, drafts)
        fun checkOwners() {
            checkAccount()
            if (controller != null) {
                check(ReflectionHelpers.getStaticField<Any?>(SharedFoldersController::class.java, "instance") === controller &&
                    ReflectionHelpers.getStaticField<String?>(SharedFoldersController::class.java, "filesPath") == path &&
                    ReflectionHelpers.getField<Any?>(controller, "application") === application &&
                    ReflectionHelpers.getField<Any?>(controller, "account") === account)
                check(ReflectionHelpers.getField<Any?>(controller, "process") === copies &&
                    ReflectionHelpers.getField<Any?>(controller, "uploads") === uploads &&
                    ReflectionHelpers.getField<Any?>(controller, "exports") === exports &&
                    ReflectionHelpers.getField<Any?>(controller, "drafts") === drafts)
            }
            if (copies != null) {
                check(ReflectionHelpers.getStaticField<Any?>(SafCopyProcessOwner::class.java, "process") === copies &&
                    ReflectionHelpers.getStaticField<String?>(SafCopyProcessOwner::class.java, "filesPath") == path &&
                    ReflectionHelpers.getField<SafCopyProcessEnvironment>(copies, "environment").context === application)
            }
            if (uploads != null) {
                check(ReflectionHelpers.getStaticField<Any?>(SafUploadProcessOwner::class.java, "process") === uploads &&
                    ReflectionHelpers.getStaticField<String?>(SafUploadProcessOwner::class.java, "path") == path &&
                    ReflectionHelpers.getField<SafUploadProcessEnvironment>(uploads, "environment").context === application)
            }
            if (exports != null) check(ReflectionHelpers.getField<Any?>(exports, "application") === application)
            if (drafts != null) check(ReflectionHelpers.getField<Any?>(drafts, "application") === application)
        }
        fun checkIdle() {
            if (controller != null) {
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
            if (copies != null) check(copies.snapshot().operations.isEmpty())
            if (uploads != null) check(uploads.snapshot().operations.isEmpty())
            if (drafts != null) check(drafts.currentView().drafts.isEmpty() && !drafts.currentView().capturePending)
            if (exports != null) check(ReflectionHelpers.getField<Map<*, *>>(exports, "owners").isEmpty() &&
                ReflectionHelpers.getField<Any?>(exports, "retirement") == null)
            for (original in originals) check(ReflectionHelpers.getField<Any?>(original, "foreground") == null)
        }
        fun checkObserversReleased() {
            if (copies != null) check(ReflectionHelpers.getField<Collection<*>>(copies, "listeners").isEmpty())
            if (uploads != null) check(ReflectionHelpers.getField<Collection<*>>(uploads, "listeners").isEmpty())
            if (exports != null) check(ReflectionHelpers.getField<Collection<*>>(exports, "observers").isEmpty())
            if (drafts != null) check(ReflectionHelpers.getField<Collection<*>>(drafts, "listeners").isEmpty())
        }
        checkOwners()
        checkIdle()
        if (controller != null) {
            for (field in listOf("processSubscription", "accountSubscription", "exportSubscription", "draftSubscription", "uploadSubscription")) {
                ReflectionHelpers.getField<AutoCloseable>(controller, field).close()
            }
        }
        checkObserversReleased()
        val copyRetirement = copies?.settleAll(3_000)
        val uploadRetirement = uploads?.settleAll(3_000)
        val draftRetirement = drafts?.settleAll()
        copyRetirement?.get(3, TimeUnit.SECONDS)?.let {
            check(it.settled && it.snapshot.captureTasksCompleted && it.snapshot.operations.isEmpty())
        }
        uploadRetirement?.get(3, TimeUnit.SECONDS)?.let { check(it.settled && it.snapshot.operations.isEmpty()) }
        draftRetirement?.get(3, TimeUnit.SECONDS)?.let {
            check(it.settled && it.jobsJoined && it.view.inventoryObserved && it.view.inventoryIssue == null &&
                it.view.coldDebt.isEmpty() && it.view.drafts.isEmpty())
        }
        // No export was admitted. Its uninitialized roots do not authorize export cleanup.
        val scopes = originals.map { ReflectionHelpers.getField<CoroutineScope>(it, "scope") }
        runBlocking { withTimeout(3_000) { scopes.forEach { it.coroutineContext.job.cancelAndJoin() } } }
        drainMainRootFixtureCallbacks()
        check(scopes.all { it.coroutineContext.job.isCompleted })
        synchronized(SharedFoldersController.Companion) {
            synchronized(SafCopyProcessOwner.Companion) {
                synchronized(SafUploadProcessOwner.Companion) {
                    checkOwners()
                    checkIdle()
                    checkObserversReleased()
                    if (controller != null) {
                        ReflectionHelpers.setStaticField(SharedFoldersController::class.java, "instance", null)
                        ReflectionHelpers.setStaticField(SharedFoldersController::class.java, "filesPath", null)
                    }
                    if (copies != null) {
                        ReflectionHelpers.setStaticField(SafCopyProcessOwner::class.java, "process", null)
                        ReflectionHelpers.setStaticField(SafCopyProcessOwner::class.java, "filesPath", null)
                    }
                    if (uploads != null) {
                        ReflectionHelpers.setStaticField(SafUploadProcessOwner::class.java, "process", null)
                        ReflectionHelpers.setStaticField(SafUploadProcessOwner::class.java, "path", null)
                    }
                }
            }
        }
    }
}

internal fun drainMainRootFixtureCallbacks() {
    val main = Looper.getMainLooper()
    val queue = shadowOf(main)
    var reached = false
    val barrier = Runnable { reached = true }
    val handler = Handler(main)
    check(handler.post(barrier))
    val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(3)
    try {
        // The FIFO marker was posted for now. Never advance to a future animation frame.
        while (!reached) {
            check(System.nanoTime() < deadline && !queue.isIdle) { "Fixture callback barrier was not ready" }
            queue.runOneTask()
        }
    } finally {
        handler.removeCallbacks(barrier)
    }
}
