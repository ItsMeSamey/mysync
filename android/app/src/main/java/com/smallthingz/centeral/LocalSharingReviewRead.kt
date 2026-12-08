package com.smallthingz.centeral

import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive

/** An accepted sheet exit can precede cancellation of its read job. Check the sheet on the caller's dispatcher. */
internal suspend fun <T> readSharingDetailsIfOpen(isOpen: () -> Boolean, read: suspend () -> T): Result<T>? {
    if (!isOpen()) return null
    val result = runCatching { read() }
    result.exceptionOrNull()?.let { if (it is CancellationException) throw it }
    currentCoroutineContext().ensureActive()
    return result.takeIf { isOpen() }
}
