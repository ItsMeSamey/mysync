package com.smallthingz.centeral.transfer

import java.math.BigInteger
import java.util.Locale

internal data class TransferProgressPresentation(
    val byteLabel: String,
    val percent: Int?,
    val fraction: Float?,
    val indeterminate: Boolean,
    val awaitingVerification: Boolean,
)

internal fun formatTransferBytes(bytes: Long, locale: Locale = Locale.getDefault()): String {
    if (bytes < 0) return "Unknown size"
    if (bytes < 1024) return "$bytes B"
    val units = arrayOf("B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB")
    var scaled = bytes.toDouble()
    var unit = 0
    while (scaled >= 1024 && unit < units.lastIndex) {
        scaled /= 1024
        unit++
    }
    return String.format(locale, "%.1f %s", scaled, units[unit])
}

/** Counts are staging/peer checkpoints, not progress through document-provider save or verification. */
internal fun transferProgressPresentation(
    phase: TransferPhase,
    transferred: Long,
    size: Long?,
    locale: Locale = Locale.getDefault(),
): TransferProgressPresentation {
    val network = phase == TransferPhase.Sending || phase == TransferPhase.Receiving
    val saving = phase == TransferPhase.SavingToProvider
    val valid = transferred >= 0 && (size == null || (size >= 0 && transferred <= size))
    val knownPositive = valid && size != null && size > 0
    val label = when {
        !valid -> "Progress unavailable"
        size == null -> "${formatTransferBytes(transferred, locale)} transferred · Size unknown"
        else -> "${formatTransferBytes(transferred, locale)} / ${formatTransferBytes(size, locale)}"
    }
    val percent = if (network && knownPositive) {
        // Avoid overflow and avoid rounding a near-complete Long count up to 100%.
        BigInteger.valueOf(transferred).multiply(BigInteger.valueOf(100))
            .divide(BigInteger.valueOf(checkNotNull(size))).toInt()
    } else null
    val fraction = if (percent != null) {
        if (transferred == size) 1f else
            (transferred.toDouble() / checkNotNull(size).toDouble()).toFloat().coerceAtMost(Math.nextDown(1f))
    } else null
    return TransferProgressPresentation(label, percent, fraction,
        indeterminate = saving || (network && !knownPositive),
        awaitingVerification = network && valid && size != null && transferred == size)
}
