package com.smallthingz.centeral.desktop

/**
 * Private first-party JNI entrypoints. Start is dispatched through the same
 * account-operation owner as logout; returned handles pin the native provider.
 * Call these methods from owned background work, never from the main thread.
 */
object NativeDesktopBridge {
    init { System.loadLibrary("centeral_android_bridge") }

    fun start(
        expectedAccount: String,
        accountGeneration: Long,
        streamGeneration: Long,
        requestJson: String,
    ): String = nativeDesktopStart(
        expectedAccount,
        accountGeneration,
        streamGeneration,
        requestJson,
    )

    fun status(handle: String): String = nativeDesktopStatus(handle)

    /** Nonblocking. Null means no complete access unit is currently queued. */
    fun pollFrame(handle: String): ByteArray? = nativeDesktopPollFrame(handle)

    fun requestKeyframe(handle: String): String = nativeDesktopKeyframe(handle)

    fun input(handle: String, payloadJson: String): String =
        nativeDesktopInput(handle, payloadJson)

    fun control(handle: String, active: Boolean): String = nativeDesktopControl(handle, active)

    /**
     * Returns joined=true only after the owned media/control workers close.
     * A joined=false result retains the handle for a subsequent cleanup call.
     */
    fun stop(handle: String): String = nativeDesktopStop(handle)

    /** Release the compact native receipt only after its joined result has been consumed. */
    fun acknowledgeStop(handle: String): String = nativeDesktopAcknowledgeStop(handle)

    private external fun nativeDesktopStart(
        expectedAccount: String,
        accountGeneration: Long,
        streamGeneration: Long,
        requestJson: String,
    ): String
    private external fun nativeDesktopStatus(handle: String): String
    private external fun nativeDesktopPollFrame(handle: String): ByteArray?
    private external fun nativeDesktopKeyframe(handle: String): String
    private external fun nativeDesktopInput(handle: String, payloadJson: String): String
    private external fun nativeDesktopControl(handle: String, active: Boolean): String
    private external fun nativeDesktopStop(handle: String): String
    private external fun nativeDesktopAcknowledgeStop(handle: String): String
}
