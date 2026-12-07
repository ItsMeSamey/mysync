package com.smallthingz.centeral.transfer

import java.text.NumberFormat
import java.util.Locale

/** One live, uninterrupted outgoing attempt; never persisted or used for transfer admission. */
internal data class TransferTimingSummary(val payloadBytes: Long, val payloadNanos: Long, val confirmationNanos: Long) {
    init { require(payloadBytes > 0 && payloadNanos > 0 && confirmationNanos >= 0) }
}

internal class OutgoingTransferTiming(
    private val owner: TransferOwner,
    private val session: String,
    private val payloadBytes: Long,
    private val diagnostic: SenderAggregate? = null,
) {
    private var valid = payloadBytes > 0
    private var firstWrite: Long? = null
    private var finalAcknowledgment: Long? = null
    private var completed: TransferTimingSummary? = null

    private var terminalValidated = false
    fun invalidate() { valid = false; completed = null; diagnostic?.invalidate() }
    fun aggregate(currentOwner: TransferOwner?, currentSession: String?): SenderAggregate? =
        if (matches(currentOwner, currentSession)) diagnostic else null
    fun terminalValidated(currentOwner: TransferOwner?, currentSession: String?) {
        if (matches(currentOwner, currentSession)) terminalValidated = true
    }
    fun emitDiagnostic(currentOwner: TransferOwner?, currentSession: String?) {
        if (terminalValidated && matches(currentOwner, currentSession)) completed?.let { diagnostic?.emitCompleted(it) }
    }

    private fun matches(currentOwner: TransferOwner?, currentSession: String?): Boolean {
        if (currentOwner != owner || currentSession != session) invalidate()
        return valid
    }

    fun firstPayloadWrite(currentOwner: TransferOwner, currentSession: String?, offset: Long, now: () -> Long) {
        if (!matches(currentOwner, currentSession) || firstWrite != null) return
        if (offset != 0L) { invalidate(); return }
        val timestamp = now()
        if (timestamp < 0) { invalidate(); return }
        firstWrite = timestamp
    }

    fun finalDurableAcknowledgment(currentOwner: TransferOwner, currentSession: String?, bytes: Long, now: () -> Long) {
        if (!matches(currentOwner, currentSession)) return
        val start = firstWrite
        if (start == null || bytes != payloadBytes || finalAcknowledgment != null) { invalidate(); return }
        val timestamp = now()
        if (timestamp <= start) { invalidate(); return }
        finalAcknowledgment = timestamp
    }

    fun complete(currentOwner: TransferOwner, currentSession: String?, now: () -> Long) {
        if (!matches(currentOwner, currentSession)) return
        val start = firstWrite
        val acknowledged = finalAcknowledgment
        if (start == null || acknowledged == null || completed != null) { invalidate(); return }
        val timestamp = now()
        if (timestamp < acknowledged) { invalidate(); return }
        completed = TransferTimingSummary(payloadBytes, acknowledged - start, timestamp - acknowledged)
    }

    fun snapshot(currentOwner: TransferOwner?, currentSession: String?): TransferTimingSummary? =
        if (matches(currentOwner, currentSession)) completed else null
}

internal data class TransferTimingPresentation(val payload: String, val rate: String, val confirmation: String)

internal fun transferTimingPresentation(timing: TransferTimingSummary, locale: Locale = Locale.getDefault()): TransferTimingPresentation {
    fun duration(nanos: Long): String = when {
        nanos == 0L -> "0 s"
        nanos < 1_000L -> "<" + String.format(locale, "%.6f s", 0.000001)
        nanos < 1_000_000L -> String.format(locale, "%.6f s", nanos.toDouble() / 1_000_000_000.0)
        else -> String.format(locale, "%.3f s", nanos.toDouble() / 1_000_000_000.0)
    }
    val bytes = NumberFormat.getIntegerInstance(locale).format(timing.payloadBytes)
    val rate = timing.payloadBytes.toDouble() / (1024.0 * 1024.0) * 1_000_000_000.0 / timing.payloadNanos.toDouble()
    val formattedRate = if (rate < 0.005) "<" + String.format(locale, "%.2f", 0.01) else String.format(locale, "%.2f", rate)
    return TransferTimingPresentation(
        "File data: $bytes bytes in ${duration(timing.payloadNanos)}",
        "Average transfer rate: $formattedRate MiB/s",
        "Confirmation wait: ${duration(timing.confirmationNanos)}",
    )
}
