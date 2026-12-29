package com.smallthingz.centeral.livefolder

import android.content.Intent
import com.smallthingz.centeral.CenteralApplication
import com.smallthingz.centeral.ProcessAccountOperations
import com.smallthingz.centeral.transfer.TransferForegroundSession
import java.io.File
import java.nio.file.Files
import java.util.concurrent.CompletableFuture
import java.util.concurrent.CopyOnWriteArraySet
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeout
import org.json.JSONObject

internal data class SafFolderDraftProcessView(val revision: Long,val drafts: List<SafExportDraftView>,
    val inventoryObserved: Boolean,val coldDebt: List<String>,val admissionOpen: Boolean,val inventoryIssue: String?=null,val busyDraftIds: Set<String> = emptySet(),val capturePending: Boolean=false,
    val legacyPlan: List<LegacySharedFolderMigration.Row> = emptyList(),val legacyIssue: String?=null)
internal data class SafFolderDraftClosure(val view: SafFolderDraftProcessView,val jobsJoined: Boolean,val settled: Boolean)

/** Retains original picker and producer Jobs independently of Activities. No cold draft is
 * rehydrated into an approval/resource registration. Unresolved disk evidence blocks admission. */
internal class SafExportDraftProcessOwner(private val application: CenteralApplication) {
    private val monitor=Any()
    private val scope=CoroutineScope(SupervisorJob()+Dispatchers.IO)
    private val entries=linkedMapOf<String,SafExportDraft>()
    private val active=mutableMapOf<String,Job>()
    private val jobs=mutableListOf<Job>()
    private val listeners=CopyOnWriteArraySet<(SafFolderDraftProcessView)->Unit>()
    private var foreground: TransferForegroundSession?=null
    private var stopped=false
    private var accountTransition=false
    private var inventoryObserved=false
    private var inventoryIssue: String?=null
    private var coldDebt=listOf<String>()
    private val legacyStopped=hashSetOf<LegacySharedFolderMigration.StopKey>()
    private var legacyAttempt: Pair<String,Long>?=null
    private var legacyPlan=listOf<LegacySharedFolderMigration.Row>()
    private var legacyIssue: String?=null
    private var revision=0L
    private var lastClosure: SafFolderDraftClosure?=null
    private var retirement: CompletableFuture<SafFolderDraftClosure>?=null
    @Volatile private var published=SafFolderDraftProcessView(0,emptyList(),false,emptyList(),false)
    init {
        launch("inventory",allowStopped=true) {
            val root=File(application.noBackupFilesDir,"shared-folders-drafts-v1")
            val debt=mutableListOf<String>()
            val stoppedRows=hashSetOf<LegacySharedFolderMigration.StopKey>()
            if(root.exists()) {
                check(root.isDirectory && !Files.isSymbolicLink(root.toPath()))
                val dirs=checkNotNull(root.listFiles());check(dirs.size<=256)
                for(dir in dirs) {
                    val settled=runCatching {
                        check(dir.isDirectory && !Files.isSymbolicLink(dir.toPath()) && dir.name.matches(Regex("[0-9a-f]{32}")))
                        val file=File(dir,"receipt.json");check(file.isFile && !Files.isSymbolicLink(file.toPath()) && file.length() in 1..131072 && !File(dir,"receipt.next").exists())
                        val receipt=JSONObject(file.readText());check(receipt.integer("version")==1L)
                        check(SafExportOwner.parse(receipt.getJSONObject("owner")).nonce==dir.name)
                        check(receipt.text("phase")=="fully_settled" && receipt.getBoolean("original_requester_settlement_verified") && receipt.getBoolean("requester_settled") && receipt.getBoolean("root_owner_settled"))
                        if(receipt.optBoolean("legacy_user_stopped") && !receipt.isNull("legacy_origin")) {
                            val original=receipt.getJSONObject("legacy_origin")
                            val legacyId=original.text("id")
                            check(legacyId.matches(Regex("[0-9a-f]{32}")))
                            stoppedRows+=LegacySharedFolderMigration.StopKey(SafExportOwner.parse(receipt.getJSONObject("owner")).account,
                                legacyId,receipt.text("tree"))
                        }
                    }.isSuccess
                    if(!settled)debt+=dir.name
                }
            }
            synchronized(monitor) {coldDebt=debt.toList();legacyStopped.addAll(stoppedRows);inventoryObserved=true}
        }
    }
    @Suppress("unused")
    private val legacyAccountSubscription=ProcessAccountOperations.get(application).observe { maybeMigrateLegacy() }

    fun currentView()=published
    fun subscribe(listener: (SafFolderDraftProcessView)->Unit): AutoCloseable {
        listeners+=listener;runCatching {listener(published)};return AutoCloseable {listeners-=listener}
    }
    private fun publish() {
        val next=synchronized(monitor) {
            SafFolderDraftProcessView(++revision,entries.values.map {it.snapshot()},inventoryObserved,coldDebt.toList(),
                !stopped && inventoryObserved && coldDebt.isEmpty() && foreground?.isActive()==true,inventoryIssue,
                active.filterValues {!it.isCompleted}.keys.map {it.removePrefix("cleanup:")}.filter {it in entries}.toSet(),active["capture"]?.isCompleted==false,legacyPlan.toList(),legacyIssue)
        }
        published=next;listeners.forEach {runCatching {it(next)}}
        maybeMigrateLegacy()
    }
    fun foregroundStarted(session: TransferForegroundSession) {
        synchronized(monitor) {
            check(session.isActive());check(foreground==null || foreground===session || foreground?.isActive()==false);foreground=session
            val closed=retirement
            if(!accountTransition && closed!=null && closed.isDone && !closed.isCompletedExceptionally && !closed.isCancelled &&
                closed.getNow(null)?.settled==true && jobs.all(Job::isCompleted)) {
                entries.clear();stopped=false;lastClosure=null;retirement=null
            }
        }
        publish()
    }
    fun foregroundLost(session: TransferForegroundSession) {
        synchronized(monitor) {if(foreground!==session)return;foreground=null;legacyAttempt=null;legacyPlan=emptyList();legacyIssue=null}
        closeAdmission();settleAll(false)
    }
    fun closeAdmission() {
        val retained=synchronized(monitor) {stopped=true;entries.values.toList()}
        retained.forEach {it.closeAdmission()};publish()
    }
    private fun requireReady(): TransferForegroundSession=synchronized(monitor) {
        check(!stopped && inventoryObserved && coldDebt.isEmpty())
        checkNotNull(foreground?.takeIf {it.isActive()})
    }
    private fun original(claim: SafFolderPickerClaim)=synchronized(monitor) {
        val draft=checkNotNull(entries[claim.id]);check(draft.picker===claim);draft
    }
    private fun <T> launch(key: String,allowStopped: Boolean=false,body: suspend ()->T): CompletableFuture<T> {
        val result=CompletableFuture<T>();var value: T?=null;var failure: Throwable?=null
        val job: Job
        synchronized(monitor) {
            check(allowStopped || !stopped);check(active[key]?.isCompleted!=false) {"Original folder draft operation is still active"}
            job=scope.launch(start=CoroutineStart.LAZY) {try {value=body()} catch(error: Throwable) {failure=error;if(key=="inventory")synchronized(monitor) {inventoryIssue=error.javaClass.simpleName;coldDebt=listOf("inventory_unavailable")}}}
            active[key]=job;jobs+=job
        }
        job.invokeOnCompletion { termination ->
            publish()
            val error=failure ?: termination
            if(error!=null)result.completeExceptionally(error) else {
                @Suppress("UNCHECKED_CAST") result.complete(value as T)
            }
        }
        publish();job.start();return result
    }
    /** Once per ready authenticated foreground/account, inspect only old
     * explicit rows. No picker, no native registration for missing grant or
     * stopped/revoked/duplicate rows, no startup work on a new install. */
    private fun maybeMigrateLegacy() {
        val account=ProcessAccountOperations.get(application).snapshot()
        val identity=account.identity?.takeIf { it.authenticated } ?: return
        if(account.operation!=null || account.dashboard.operation!=null)return
        val key=identity.publicId to account.accountGeneration
        synchronized(monitor) {
            if(stopped || !inventoryObserved || coldDebt.isNotEmpty() || foreground?.isActive()!=true ||
                legacyAttempt==key || active["capture"]?.isCompleted==false)return
            legacyAttempt=key;legacyIssue=null
        }
        try {
            launch("capture") {
                val session=requireReady()
                if(application.getSharedPreferences("shared-trees",0).all.keys.none { it.startsWith("${key.first}:") })
                    return@launch Unit
                // The native owner is captured only when old account rows exist.
                val observed=NativeFolderRequester.captureOwner(application,key.first,key.second)
                val stoppedRows=synchronized(monitor){legacyStopped.toSet()}
                val rows=LegacySharedFolderMigration.inspect(application,observed,application.managedRoots.exportSnapshot(),stoppedRows)
                synchronized(monitor){legacyPlan=rows}
                for(row in rows) {
                    if(row.status!=LegacySharedFolderMigration.Status.Ready)continue
                    val original=row.candidate
                    val migrationKey=LegacySharedFolderMigration.StopKey(key.first,original.id,original.tree)
                    if(synchronized(monitor){entries.size>=16 || entries.values.any { it.legacyKey()==migrationKey } ||
                            migrationKey in legacyStopped})continue
                    check(requireReady()===session)
                    // Every exact retained draft owns its own native nonce; the
                    // inventory capture is not reused as a resource registration.
                    val owner=NativeFolderRequester.captureOwner(application,key.first,key.second)
                    check(requireReady()===session)
                    val draft=SafExportDraft.createRetained(application,owner,session,original) { retained ->
                        synchronized(monitor) {
                            check(!stopped && foreground===session && entries.putIfAbsent(retained.id,retained)==null)
                            active[retained.id]=checkNotNull(active["capture"])
                        }
                    }
                    val review=draft.submitRetained(original)
                    draft.reviewRetainedAndMaybeStart(review)
                }
                Unit
            }.whenComplete { _, failure ->
                if(failure!=null)synchronized(monitor){legacyIssue=failure.javaClass.simpleName}
                publish()
            }
        } catch(failure: Throwable) {
            synchronized(monitor){if(legacyAttempt==key)legacyAttempt=null;legacyIssue=failure.javaClass.simpleName}
        }
    }

    fun preparePicker(account: String,accountGeneration: Long,label: String): CompletableFuture<SafFolderPickerClaim> =
        launch("capture") {
            val session=requireReady();synchronized(monitor) {check(entries.size<16)}
            val owner=NativeFolderRequester.captureOwner(application,account,accountGeneration)
            check(requireReady()===session)
            val draft=SafExportDraft.create(application,owner,session,label) { retained ->
                synchronized(monitor) {check(!stopped && foreground===session && entries.putIfAbsent(retained.id,retained)==null)}
            }
            draft.picker
        }
    fun claimPicker(claim: SafFolderPickerClaim): CompletableFuture<Intent> =launch(claim.id) {
        requireReady();original(claim).claimPicker(claim)
    }
    fun submitTree(claim: SafFolderPickerClaim,resultCode: Int,data: Intent?): CompletableFuture<SafFolderDraftReview?> {
        val retained=data?.let(::Intent)
        return launch(claim.id) {requireReady();original(claim).submitTree(claim,resultCode,retained)}
    }
    fun reviewRecipients(review: SafFolderDraftReview,recipient: FolderRecipientGroup?,policy: FolderPolicy): CompletableFuture<SafFolderStartReview> =launch(review.id) {
        requireReady();val draft=synchronized(monitor) {checkNotNull(entries[review.id])};check(draft.owner==review.owner)
        draft.reviewRecipients(review,recipient,policy)
    }
    fun start(review: SafFolderStartReview): CompletableFuture<SafExportRuntimeView> =launch(review.id) {
        requireReady();val draft=synchronized(monitor) {checkNotNull(entries[review.id])};check(draft.owner==review.owner)
        draft.approve(review)
    }
    fun pickerClaim(id: String,owner: SafExportOwner): SafFolderPickerClaim=synchronized(monitor) {
        val draft=checkNotNull(entries[id]);check(draft.owner==owner);draft.picker
    }
    fun cleanupOriginal(id: String,owner: SafExportOwner): CompletableFuture<SafExportDraftView> {
        val draft=synchronized(monitor) {checkNotNull(entries[id]).also {check(it.owner==owner)}}
        draft.stopLegacyExplicitly()?.let { synchronized(monitor){legacyStopped.add(it)} }
        draft.closeAdmission();return reconcile(draft)
    }
    fun cancel(claim: SafFolderPickerClaim): CompletableFuture<SafExportDraftView> {
        val draft=original(claim);draft.closeAdmission()
        return reconcile(draft)
    }
    private fun reconcile(draft: SafExportDraft): CompletableFuture<SafExportDraftView> {
        val previous=synchronized(monitor) {active[draft.id]}
        return launch("cleanup:${draft.id}",allowStopped=true) {
            if(previous!=null)withTimeout(30_000) {previous.join()}
            val value=draft.settleRequester()
            value.localRuntimeId?.let {application.liveFolders.stopOriginal(it,draft.owner).get(30,TimeUnit.SECONDS)}
            draft.completeSettlement()
        }
    }
    @Synchronized fun settleAll(forAccount: Boolean=true): CompletableFuture<SafFolderDraftClosure> {
        if(forAccount)synchronized(monitor) {accountTransition=true}
        retirement?.takeIf {!it.isDone}?.let {return it}
        closeAdmission();val previous=synchronized(monitor) {jobs.toList()}
        return launch("barrier",allowStopped=true) {
            for(job in previous)withTimeout(30_000) {job.join()}
            val retained=synchronized(monitor) {entries.values.toList()}
            for(draft in retained) {
                val value=draft.settleRequester()
                value.localRuntimeId?.let {application.liveFolders.stopOriginal(it,draft.owner).get(30,TimeUnit.SECONDS)}
                draft.completeSettlement()
            }
            publish();val actual=currentView()
            val roots=application.liveFolders.currentView()
            val settled=actual.inventoryObserved && actual.coldDebt.isEmpty() && actual.drafts.all {row ->
                row.phase==SafExportDraftPhase.Settled && row.requesterJoined && row.rootReviewCompleted && !row.pendingNative &&
                    (row.localRuntimeId==null || roots.exports.singleOrNull {it.record.id==row.localRuntimeId}?.let {
                        it.status==SafExportStatus.Settled && it.localIoJoined && it.hostPumpJoined && it.reservationSettled && it.foregroundReleased &&
                            it.providerClosureKind!=SafProviderClosureKind.Pending && !it.pendingNativeInvocation && it.activeTicket==null
                    }==true)
            }
            SafFolderDraftClosure(actual,true,settled).also {synchronized(monitor) {lastClosure=it}}
        }.also {retirement=it}
    }
    fun transitionCompleted(proof: SafFolderDraftClosure) {
        synchronized(monitor) {
            check(stopped && lastClosure===proof && proof.settled && jobs.all(Job::isCompleted))
            entries.clear();stopped=false;lastClosure=null;accountTransition=false;retirement=null;legacyAttempt=null;legacyPlan=emptyList();legacyIssue=null
        };publish()
    }
}
