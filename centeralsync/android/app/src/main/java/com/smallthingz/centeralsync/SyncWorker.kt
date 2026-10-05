package com.smallthingz.centeralsync

import android.content.Context
import androidx.work.CoroutineWorker
import androidx.work.WorkerParameters
import kotlinx.coroutines.CancellationException

class SyncWorker(context: Context, parameters: WorkerParameters) :
    CoroutineWorker(context, parameters) {
    override suspend fun doWork(): Result = try {
        ProviderAccess.withAccess(applicationContext) {
            SyncRepository(applicationContext).syncAll()
            Result.success()
        }
    } catch (cancelled: CancellationException) {
        throw cancelled
    } catch (failure: Exception) {
        // Access failures happen before repository construction; expose them too.
        try { ProviderAccess.persistError(applicationContext, failure.message ?: failure.toString()) }
        catch (persistenceFailure: Exception) {
            android.util.Log.e("CenteralSync", "Background sync error could not be saved", persistenceFailure)
        }
        Result.retry()
    }
}

