package com.smallthingz.centeral.transfer

import android.os.SystemClock
import android.util.Log
import com.smallthingz.centeral.BuildConfig
import java.util.concurrent.atomic.AtomicLong

internal enum class SenderStage(val field: String) {
    StagedRead("staged_read"), FrameEncode("frame_encode"), LocalWriteCall("local_write_call"),
}

/** Fixed-size optional QA diagnostics. No payload, identity, session or path is exported. */
internal class SenderAggregate(
    private val ordinal: Long,
    private val clock: () -> Long,
    private val sink: (String) -> Unit,
) {
    private class Bucket(var count: Long = 0, var total: Long = 0, var maximum: Long = 0)
    private val buckets = Array(SenderStage.entries.size) { Bucket() }
    private var valid = ordinal > 0
    private var emitted = false

    fun invalidate() { valid = false }

    private fun timestamp(): Long? {
        if (!valid) return null
        return runCatching { clock().also { check(it >= 0) } }
            .getOrNull().also { if (it == null) invalidate() }
    }

    fun <T> measure(stage: SenderStage, action: () -> T): T {
        val start = timestamp()
        try {
            return action()
        } catch (failure: Throwable) {
            invalidate()
            throw failure // Preserve the original operation exception; never replay the action.
        } finally {
            if (start != null && valid) {
                val end = timestamp()
                if (end != null) runCatching {
                    check(end >= start)
                    val elapsed = Math.subtractExact(end, start)
                    val bucket = buckets[stage.ordinal]
                    bucket.count = Math.addExact(bucket.count, 1)
                    bucket.total = Math.addExact(bucket.total, elapsed)
                    bucket.maximum = maxOf(bucket.maximum, elapsed)
                }.onFailure { invalidate() }
            }
        }
    }

    fun emitCompleted(payload: TransferTimingSummary) {
        if (!valid || emitted) return
        // A successful fresh attempt must have observed every Chunk in every stage.
        val chunks = (payload.payloadBytes - 1) / PREFERRED_TRANSFER_CHUNK + 1
        if (buckets.any { it.count != chunks }) { invalidate(); return }
        emitted = true // Sink failure/reentrancy must never enqueue or replay a record.
        runCatching {
            val line = buildString {
                append("send_aggregate_v1 attempt=").append(ordinal)
                append(" payload_bytes=").append(payload.payloadBytes)
                append(" payload_ns=").append(payload.payloadNanos)
                append(" staged_read_includes_first=true")
                SenderStage.entries.forEach { stage ->
                    val bucket = buckets[stage.ordinal]
                    append(' ').append(stage.field).append("_count=").append(bucket.count)
                    append(' ').append(stage.field).append("_total_ns=").append(bucket.total)
                    append(' ').append(stage.field).append("_max_ns=").append(bucket.maximum)
                }
            }
            check(line.length <= 2048)
            sink(line)
        }.onFailure { invalidate() }
    }

    companion object {
        private val nextOrdinal = AtomicLong()
        internal fun enabled(debug: Boolean, applicationId: String): Boolean =
            debug && applicationId.endsWith(".qa")

        fun createQa(): SenderAggregate? {
            if (!enabled(BuildConfig.DEBUG, BuildConfig.APPLICATION_ID)) return null
            return runCatching {
                val ordinal = nextOrdinal.incrementAndGet()
                if (ordinal <= 0) null else SenderAggregate(ordinal, SystemClock::elapsedRealtimeNanos) {
                    Log.i("Centeral", it)
                }
            }.getOrNull()
        }
    }
}
