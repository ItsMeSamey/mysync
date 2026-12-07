package com.smallthingz.centeral.livefolder

import com.smallthingz.centeral.Identity
import com.smallthingz.centeral.managedsync.ManagedRuntimeClosure
import com.smallthingz.centeral.transfer.AccountTransitionManaged
import java.util.concurrent.CompletableFuture

/** Preserve the delegate's actual Sync receipt while also joining the original requester/copy
 * participant. A local session Close or an empty process map is never substituted for settlement. */
internal class SafCopyAccountBarrier(private val delegate: AccountTransitionManaged,
    private val copies: SafCopyProcessOwner): AccountTransitionManaged {
    private class Attempt(val delegate: CompletableFuture<ManagedRuntimeClosure>,
        val copies: CompletableFuture<SafCopyProcessClosure>,val result: CompletableFuture<ManagedRuntimeClosure>) {
        var delegateRelease: CompletableFuture<Unit>?=null
        var copiesReleased=false
    }
    private var current: Attempt?=null
    @Synchronized override fun retire(): CompletableFuture<ManagedRuntimeClosure> {
        current?.let { return it.result }
        copies.closeAdmission()
        return combine(delegate.retire(),copies.settleAll(5_000))
    }
    private fun combine(a: CompletableFuture<ManagedRuntimeClosure>,b: CompletableFuture<SafCopyProcessClosure>): CompletableFuture<ManagedRuntimeClosure> {
        val result=CompletableFuture<ManagedRuntimeClosure>();val attempt=Attempt(a,b,result);current=attempt
        CompletableFuture.allOf(a,b).whenComplete { _,failure ->
            if(failure!=null)result.completeExceptionally(failure)
            else try {
                check(b.getNow(null)?.settled==true) { "Original shared-folder requester/copy cleanup remains pending" }
                result.complete(checkNotNull(a.getNow(null)))
            } catch(error: Throwable) {result.completeExceptionally(error)}
        }
        return result
    }
    @Synchronized override fun retryCleanup(retirement: CompletableFuture<ManagedRuntimeClosure>): CompletableFuture<ManagedRuntimeClosure> {
        val old=checkNotNull(current);check(old.result===retirement && retirement.isDone && !retirement.isCancelled)
        check(old.delegate.isDone && old.copies.isDone)
        copies.closeAdmission()
        val aClosed=!old.delegate.isCompletedExceptionally && !old.delegate.isCancelled && old.delegate.getNow(null)?.let {
            it.joined && it.nativeReleased && it.foregroundReleased
        }==true
        val bClosed=!old.copies.isCompletedExceptionally && !old.copies.isCancelled && old.copies.getNow(null)?.settled==true
        return combine(if(aClosed)old.delegate else delegate.retryCleanup(old.delegate),
            if(bClosed)old.copies else copies.settleAll(5_000))
    }
    @Synchronized override fun transitionCompleted(retirement: CompletableFuture<ManagedRuntimeClosure>): CompletableFuture<Unit> {
        val original=checkNotNull(current)
        check(original.result===retirement && retirement.isDone && !retirement.isCompletedExceptionally && !retirement.isCancelled)
        val proof=checkNotNull(original.copies.getNow(null));check(proof.settled)
        val release=original.delegateRelease ?: delegate.transitionCompleted(original.delegate).also { original.delegateRelease=it }
        return release.thenApply {
            synchronized(this) {
                check(current===original)
                if(!original.copiesReleased) { copies.transitionCompleted(proof);original.copiesReleased=true }
                current=null
            };Unit
        }
    }
    @Synchronized override fun authenticated(identity: Identity,accountGeneration: Long): CompletableFuture<Unit> {
        check(current==null) { "Original account transition still owns requester/copy cleanup" }
        return delegate.authenticated(identity,accountGeneration)
    }
}
