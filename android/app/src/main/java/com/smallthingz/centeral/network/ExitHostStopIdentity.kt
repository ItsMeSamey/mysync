package com.smallthingz.centeral.network

internal object ExitHostStopIdentity {
    fun notification(capturedService: Any?, actualService: Any, capturedToken: String, deliveredToken: String?): Boolean =
        capturedService === actualService && deliveredToken != null && capturedToken == deliveredToken
}
