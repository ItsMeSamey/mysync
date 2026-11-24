package com.smallthingz.centeralsync

import android.content.Context
import androidx.work.CoroutineWorker
import androidx.work.ListenableWorker.Result
import androidx.work.WorkerParameters
import kotlinx.coroutines.CancellationException

class SyncWorker(context: Context, parameters: WorkerParameters) :
    CoroutineWorker(context, parameters) {
    override suspend fun doWork(): Result = runSyncWork(applicationContext)
}

/** Preparation has no repository owner yet; the returned action owns its error persistence. */
internal suspend fun runSyncWork(
    context: Context,
    prepare: () -> (suspend () -> Unit) = {
        val repository = SyncRepository(context)
        suspend { repository.syncAll(); Unit }
    },
): Result {
    val synchronize = try {
        ProviderAccess.requireAllowed(context)
        prepare()
    } catch (cancelled: CancellationException) {
        throw cancelled
    } catch (failure: Exception) {
        try { ProviderAccess.persistWorkerError(context, failure) }
        catch (persistenceFailure: Exception) {
            android.util.Log.e("CenteralSync", "Background sync error could not be saved", persistenceFailure)
        }
        return Result.retry()
    }
    return try {
        synchronize()
        Result.success()
    } catch (cancelled: CancellationException) {
        throw cancelled
    } catch (failure: Exception) {
        // owned() has already saved this failure and released its mutex. A later success may
        // have cleared it, so this delayed catch must not write the old error again.
        if (failure.suppressed.isNotEmpty()) {
            android.util.Log.e("CenteralSync", "Background sync error persistence failed", failure)
        }
        Result.retry()
    }
}
