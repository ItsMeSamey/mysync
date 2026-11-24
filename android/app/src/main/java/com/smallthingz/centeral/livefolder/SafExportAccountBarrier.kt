package com.smallthingz.centeral.livefolder

import com.smallthingz.centeral.Identity
import com.smallthingz.centeral.managedsync.ManagedRuntimeClosure
import com.smallthingz.centeral.transfer.AccountTransitionManaged
import java.util.concurrent.CompletableFuture

/** Account mutation awaits two real participants. The returned ManagedRuntimeClosure is still the
 * delegate's unchanged receipt, never a fabricated combined Sync attachment or worker proof. */
internal class SafExportAccountBarrier(private val managed: AccountTransitionManaged,
    private val folders: SafExportProcessOwner) : AccountTransitionManaged {
    private class Attempt(val managed: CompletableFuture<ManagedRuntimeClosure>,
        val folders: CompletableFuture<SafExportsClosure>, val result: CompletableFuture<ManagedRuntimeClosure>) {
        var managedReleased: CompletableFuture<Unit>? = null
        var foldersReleased: CompletableFuture<Unit>? = null
    }
    private var current: Attempt? = null
    @Synchronized override fun retire(): CompletableFuture<ManagedRuntimeClosure> {
        current?.let { return it.result }
        // Close SAF admission before a potentially asynchronous managed cleanup begins.
        val folder = folders.retire()
        return combine(managed.retire(), folder)
    }
    private fun combine(a: CompletableFuture<ManagedRuntimeClosure>, b: CompletableFuture<SafExportsClosure>): CompletableFuture<ManagedRuntimeClosure> {
        val result = CompletableFuture<ManagedRuntimeClosure>()
        val attempt = Attempt(a, b, result);current = attempt
        CompletableFuture.allOf(a, b).whenComplete { _, failure ->
            if (failure != null) result.completeExceptionally(failure)
            else try {
                check(b.getNow(null)?.joined == true) { "Original shared-folder cleanup remains pending" }
                result.complete(checkNotNull(a.getNow(null)))
            } catch (problem: Throwable) { result.completeExceptionally(problem) }
        }
        return result
    }
    @Synchronized override fun retryCleanup(retirement: CompletableFuture<ManagedRuntimeClosure>): CompletableFuture<ManagedRuntimeClosure> {
        val old = checkNotNull(current);check(old.result === retirement && retirement.isDone && !retirement.isCancelled)
        check(old.managed.isDone && old.folders.isDone)
        val managedClosed = !old.managed.isCompletedExceptionally && !old.managed.isCancelled && old.managed.getNow(null)?.let {
            it.joined && it.nativeReleased && it.foregroundReleased
        } == true
        val folderClosed = !old.folders.isCompletedExceptionally && !old.folders.isCancelled && old.folders.getNow(null)?.joined == true
        return combine(if (managedClosed) old.managed else managed.retryCleanup(old.managed),
            if (folderClosed) old.folders else folders.retryCleanup(old.folders))
    }
    @Synchronized override fun transitionCompleted(retirement: CompletableFuture<ManagedRuntimeClosure>): CompletableFuture<Unit> {
        val attempt = checkNotNull(current)
        check(attempt.result === retirement && retirement.isDone && !retirement.isCompletedExceptionally && !retirement.isCancelled)
        check(attempt.folders.getNow(null)?.joined == true)
        val a = attempt.managedReleased ?: managed.transitionCompleted(attempt.managed).also { attempt.managedReleased = it }
        val b = attempt.foldersReleased ?: folders.transitionCompleted(attempt.folders).also { attempt.foldersReleased = it }
        return CompletableFuture.allOf(a, b).thenApply {
            synchronized(this) { check(current === attempt);current = null };Unit
        }
    }
    @Synchronized override fun authenticated(identity: Identity, accountGeneration: Long): CompletableFuture<Unit> {
        check(current == null) { "Original account transition still owns cleanup" }
        return managed.authenticated(identity, accountGeneration)
    }
}
