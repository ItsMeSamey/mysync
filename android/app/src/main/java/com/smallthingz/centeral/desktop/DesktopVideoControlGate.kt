package com.smallthingz.centeral.desktop

internal enum class DesktopPictureConfirmation { None, Rendered, User }

internal data class DesktopVideoControlSnapshot(
    val epoch: Long,
    val outputSubmitted: Boolean,
    val confirmation: DesktopPictureConfirmation,
) {
    val controlAllowed: Boolean get() = confirmation != DesktopPictureConfirmation.None
    val manualConfirmationEpoch: Long?
        get() = epoch.takeIf { outputSubmitted && !controlAllowed }
}

/** One current decoder/Surface recovery epoch; output submission is not render proof. */
internal class DesktopVideoControlGate {
    private var epoch = 0L
    private var outputSubmitted = false
    private var confirmation = DesktopPictureConfirmation.None

    @Synchronized
    fun invalidate(): Long {
        epoch++
        outputSubmitted = false
        confirmation = DesktopPictureConfirmation.None
        return epoch
    }

    @Synchronized
    fun noteOutput(expectedEpoch: Long): Boolean {
        if (expectedEpoch != epoch) return false
        outputSubmitted = true
        return true
    }

    @Synchronized
    fun confirmRendered(expectedEpoch: Long): Boolean {
        if (expectedEpoch != epoch || !outputSubmitted) return false
        confirmation = DesktopPictureConfirmation.Rendered
        return true
    }

    @Synchronized
    fun confirmPicture(expectedEpoch: Long): Boolean {
        if (expectedEpoch != epoch || !outputSubmitted) return false
        if (confirmation == DesktopPictureConfirmation.None) confirmation = DesktopPictureConfirmation.User
        return true
    }

    @Synchronized
    fun snapshot() = DesktopVideoControlSnapshot(epoch, outputSubmitted, confirmation)

    /** Linearize ordinary native input admission against recovery invalidation. */
    @Synchronized
    fun <T> withCurrentPicture(action: () -> T): T? =
        if (confirmation != DesktopPictureConfirmation.None) action() else null
}
