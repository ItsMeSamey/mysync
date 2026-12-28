package com.smallthingz.centeral

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import androidx.core.content.ContextCompat

/** The actual service owns exactly one current instance. Retain old instances
 * requiring cleanup separately: a Kotlin object or lost Binder reply cannot
 * constitute worker/native settlement. No active host registration here. */
internal object MyFmUploadHostRuntime {
    private val lock = Any()
    private var current: MyFmUploadHostSession? = null
    private val retiring = LinkedHashSet<MyFmUploadHostSession>()
    private val cleanupRunning=HashSet<MyFmUploadHostSession>()
    private val cleanupPending=HashSet<MyFmUploadHostSession>()
    private class Factory(
        val session:MyFmUploadHostSession,val capture:MyFmUploadHostSession.Capture,
        val actor:MyFmUploadNativeActorEntry,
    ){
        val transferred=java.util.concurrent.atomic.AtomicBoolean(false)
        val creationDone=java.util.concurrent.atomic.AtomicBoolean(false)
        val cleanupRunning=java.util.concurrent.atomic.AtomicBoolean(false)
        val closeEntered=java.util.concurrent.atomic.AtomicBoolean(false)
        val joinEntered=java.util.concurrent.atomic.AtomicBoolean(false)
        val cancelEntered=java.util.concurrent.atomic.AtomicBoolean(false)
    }
    private val pendingFactories=LinkedHashSet<Factory>()
    private fun sameCapture(a:MyFmUploadHostSession.Capture,b:MyFmUploadHostSession.Capture):Boolean=
        a.session===b.session && a.epoch===b.epoch && a.packageEpoch===b.packageEpoch && a.nativeOwner==b.nativeOwner

    /** Actual explicit signed review Activity worker creates one native owner.
     * No user root or target granted here. The original factory is retained
     * before JNI allocation; a stale/uncertain receipt is not a new factory. */
    internal fun ensureCurrentRootReviews(app:Context,caller:MyFmUploadEndpointIdentity):MyFmUploadRootReviewController {
        check(android.os.Looper.myLooper()!=android.os.Looper.getMainLooper())
        val context=app.applicationContext
        check(!context.isDeviceProtectedStorage &&
            context.getSystemService(android.os.UserManager::class.java)?.isUserUnlocked==true)
        val session=checkNotNull(synchronized(lock){current})
        val capture=checkNotNull(session.capture())
        val endpoint=checkNotNull(verifiedMyFmUploadEndpoint(context))
        check(endpoint==caller)
        session.requireOwner(capture)
        session.rootReviewsForCurrentOwner()?.let{return it}
        // Explicit new signed review may reconcile only old already-finished
        // factories, never retry their constructor or create a replacement
        // while exact original remains unresolved.
        val old=synchronized(lock){pendingFactories.filter{it.creationDone.get() && !it.transferred.get()}}
        old.forEach(::settleFailedFactory)
        val factory=synchronized(lock){
            check(current===session && pendingFactories.none{sameCapture(it.capture,capture)} &&
                pendingFactories.size<16)
            Factory(session,capture,MyFmUploadNativeActorEntry(context,capture,endpoint)).also{pendingFactories.add(it)}
        }
        try{
            factory.actor.ensureOnOriginalWorker()
            session.requireOwner(capture)
            check(synchronized(lock){current===session})
            // Transfer local ownership only once from the retained factory.
            session.installNativeOwners(capture,context,factory.actor)
            factory.transferred.set(true)
            factory.creationDone.set(true)
            synchronized(lock){check(pendingFactories.remove(factory))}
            if(!synchronized(lock){current===session}){
                session.close();error("Original folder owner retired")
            }
            val pump=checkNotNull(session.hostPumpForCurrentOwner())
            try{startOriginalPump(session,pump)}
            catch(failure:Throwable){session.retireExactPump(pump);throw failure}
            return checkNotNull(session.rootReviewsForCurrentOwner())
        }catch(failure:Throwable){
            factory.creationDone.set(true)
            if(!factory.transferred.get())settleFailedFactory(factory)
            throw failure
        }
    }
    private fun settleFailedFactory(factory:Factory) {
        if(!factory.creationDone.get() || factory.transferred.get() ||
            !factory.cleanupRunning.compareAndSet(false,true))return
        try{
            val actor=factory.actor
            val settled=if(actor.recoverOriginalStopHandleForCleanup()){
                if(factory.closeEntered.compareAndSet(false,true))actor.closeOriginalGate()
                val receipt=if(factory.joinEntered.compareAndSet(false,true))actor.joinOriginalOwner()
                    else actor.originalJoinStatus()
                if(receipt.fullyJoined()){actor.releaseJoinedOriginal(receipt);true}else false
            }else{
                // Actual Unentered transition at most once; later invocation
                // may only reconcile exact allocation absence/status.
                if(factory.cancelEntered.compareAndSet(false,true))actor.cancelUnenteredOnOriginalWorker()
                else actor.reconcileCancelledUnentered()
            }
            if(settled)synchronized(lock){pendingFactories.remove(factory)}
        }catch(_:Exception){/* Retain exact original factory/debt, never recreate. */}
        finally{factory.cleanupRunning.set(false)}
    }
    private fun startOriginalPump(session:MyFmUploadHostSession,pump:MyFmUploadHostPump){
        // Actual native bounded Notify wait. One worker for this original only,
        // never generic event poll or repeated external mutation on uncertainty.
        kotlin.concurrent.thread(start=true,isDaemon=true,name="centeral-original-folder-host"){
            try{
                while(synchronized(lock){current===session} && session.hostPumpForCurrentOwner()===pump){
                    pump.step(1000)
                }
            }catch(_:Exception){
                // Unexpected original event/ownership failure stops this exact
                // owner, never spins/rebinds an old root. Native/journal
                // retirement and independent status remain available.
                session.retireExactPump(pump)
            }
        }
    }
    private fun scheduleNativeCleanup(original:MyFmUploadHostSession){
        synchronized(lock){
            if(!cleanupRunning.add(original)){cleanupPending.add(original);return}
        }
        // Shared worker pool; no dedicated always-running thread or busy poll.
        // Only newly retired original bundles claimed once by session.
        try{
            java.util.concurrent.CompletableFuture.runAsync{
                do{
                    try{
                        val factories=synchronized(lock){pendingFactories.filter{it.session===original && it.creationDone.get()}}
                        factories.forEach(::settleFailedFactory)
                        original.settleRetiredNativeOwners()
                        synchronized(lock){if(current!==original && !original.hasRetainedNativeOwners() &&
                            pendingFactories.none{it.session===original})retiring.remove(original)}
                    }catch(_ :Exception){/* Exact unresolved owner remains retained/debt. */}
                }while(synchronized(lock){
                    if(cleanupPending.remove(original))true
                    else{cleanupRunning.remove(original);false}
                })
            }
        }catch(_ :RuntimeException){
            synchronized(lock){cleanupRunning.remove(original)}
        }
    }


    internal fun currentRootReviews(): MyFmUploadRootReviewController? =
        synchronized(lock) { current?.rootReviewsForCurrentOwner() }

    /** Cleanup-only lookup of exact retained original controller. Snapshot
     * runtime/session owners first, then check controller drafts without
     * holding runtime or session locks in reverse order.
     * A missing in-memory owner requires the separate native durable cold
     * recovery/status path; never use a replacement current owner.
     */
    internal fun rootReviewForCleanup(originalDraft:String):MyFmUploadRootReviewController? {
        val sessions=synchronized(lock){(listOfNotNull(current)+retiring.toList()).distinct()}
        val controllers=sessions.flatMap{
            listOfNotNull(it.rootReviewsForCurrentOwner())+it.retainedRootReviewsForCleanup()
        }.distinct()
        return controllers.filter{it.hasOriginalDraft(originalDraft)}.singleOrNull()
    }

    internal fun currentHostPump(): MyFmUploadHostPump? =
        synchronized(lock) { current?.hostPumpForCurrentOwner() }

    /** Actual factory runs on worker and owns original actor until combined
     * local attachment. Failure must close that same native gate/actor, no
     * fallback or implicit replacement. Caller retains unresolved original.
     */
    internal fun installNativeOwners(session:MyFmUploadHostSession,capture:MyFmUploadHostSession.Capture,
        app:Context,native:MyFmUploadNativeFgsOwner){
        check(synchronized(lock){current===session})
        session.installNativeOwners(capture,app,native)
        if(!synchronized(lock){current===session})session.close()
    }

    fun start(app: Context): MyFmUploadHostSession = synchronized(lock) {
        current?.close()
        var receiver: BroadcastReceiver? = null
        val session = MyFmUploadHostSession(LocalIntegrationRuntime::owner, onRetirement = { original ->
            receiver?.let { runCatching { app.unregisterReceiver(it) } }
            receiver = null
            synchronized(lock) {
                if (current === original) current = null
                if (original.retainedAttemptsForCleanup().isNotEmpty() ||
                    original.retainedRootReviewsForCleanup().isNotEmpty() ||
                    original.retainedHostPumpsForCleanup().isNotEmpty() ||
                    pendingFactories.any{it.session===original}) retiring.add(original)
            }
            scheduleNativeCleanup(original)
        }, onNativeRetirement = ::scheduleNativeCleanup)
        current = session
        val observer = object : BroadcastReceiver() {
            override fun onReceive(context: Context, intent: Intent) {
                if (intent.data?.schemeSpecificPart == MYFM_UPLOAD_PACKAGE) session.packageChanged()
            }
        }
        receiver = observer
        val filter = IntentFilter().apply {
            addAction(Intent.ACTION_PACKAGE_ADDED)
            addAction(Intent.ACTION_PACKAGE_REMOVED)
            addAction(Intent.ACTION_PACKAGE_REPLACED)
            addAction(Intent.ACTION_PACKAGE_CHANGED)
            addAction(Intent.ACTION_PACKAGE_DATA_CLEARED)
            addAction(Intent.ACTION_PACKAGE_RESTARTED)
            addDataScheme("package")
        }
        if (runCatching { ContextCompat.registerReceiver(app, observer, filter, ContextCompat.RECEIVER_NOT_EXPORTED) }
                .isFailure) session.close()
        session
    }
}
