package com.smallthingz.centeral.managedsync

import android.content.Context
import androidx.work.CoroutineWorker
import androidx.work.ExistingPeriodicWorkPolicy
import androidx.work.PeriodicWorkRequestBuilder
import androidx.work.WorkManager
import androidx.work.WorkerParameters
import androidx.work.workDataOf
import java.util.concurrent.TimeUnit

/** Implemented by the main Application's process owner, not an Activity or integrating application. */
interface ManagedSyncHost {
    val managedSyncAccess: ManagedSyncAccess
}

/** WorkManager is best-effort Android scheduling; it is not a continuous service guarantee. */
internal class ManagedSyncWorker(context: Context, parameters: WorkerParameters) : CoroutineWorker(context, parameters) {
    override suspend fun doWork(): Result {
        val account = inputData.getString("account") ?: return Result.failure()
        val provider = inputData.getString("provider_generation") ?: return Result.failure()
        val ownerNonce = inputData.getString("owner_nonce") ?: return Result.failure()
        val generation = inputData.getLong("account_generation", -1)
        if (generation < 0) return Result.failure()
        val host = applicationContext as? ManagedSyncHost ?: return Result.failure()
        val runtime = host.managedSyncAccess.runtime(account, generation, provider, ownerNonce) ?: return Result.success()
        // Also covers a persisted caller Stop whose notification was lost. This does not
        // retry saved failed cleanup or manufacture a new owner/terminal receipt.
        try { runtime.reconcileCallerStops(runtime.binding) }
        catch (cancelled: kotlinx.coroutines.CancellationException) { throw cancelled }
        catch (_: Exception) { return Result.failure() }
        // The runtime acquires the real Provider service's dataSync lease before native begin,
        // retaining it through actual actor/SAF closure. onStopped is not a cleanup receipt.
        val folders = runtime.folders().filter {
            it.request.intent.expectedAccount == account && it.phase == ManagedLocalPhase.Active &&
                it.request.status == ManagedSyncStatus.Approved
        }
        for (folder in folders) {
            // A UI-started first cycle may own the runtime. Defer this periodic pass without
            // cancelling, clearing or falsely failing that independently retained task.
            val result = runtime.runScheduledAttachment(folder.attachmentId) ?: continue
            if (result.cleanupError != null) return Result.failure()
            // Ordinary folder errors are persisted as NeedsReview; other approved folders remain independent.
        }
        return Result.success()
    }

    companion object {
        private const val WORK = "centeral-managed-application-folders"

        /** Cold Provider/account bootstrap calls this only after obtaining the actual admitted owner. */
        fun schedule(context: Context, binding: ManagedNativeBinding): androidx.work.Operation {
            val request = PeriodicWorkRequestBuilder<ManagedSyncWorker>(15, TimeUnit.MINUTES)
                .setInputData(workDataOf("account" to binding.account, "account_generation" to binding.accountGeneration,
                    "provider_generation" to binding.providerGeneration, "owner_nonce" to binding.nonce))
                .addTag(WORK).build()
            return WorkManager.getInstance(context).enqueueUniquePeriodicWork(WORK, ExistingPeriodicWorkPolicy.UPDATE, request)
        }
        /** Scheduling cancellation alone is not shutdown. The caller must await runtime.retireAndAwait too. */
        fun cancelScheduling(context: Context) = WorkManager.getInstance(context).cancelUniqueWork(WORK)
    }
}
