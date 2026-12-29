package com.smallthingz.centeral.transfer

import org.json.JSONObject

internal data class DeviceSendSelection(val owner: TransferOwner, val recipient: TransferRecipient, val deviceName: String) {
    init { require(owner.accountId == recipient.accountId && owner.accountGeneration >= 0 && owner.providerGeneration.isNotBlank()) }
    fun toJson(): JSONObject = JSONObject().put("account", owner.accountId).put("generation", owner.accountGeneration)
        .put("provider", owner.providerGeneration).put("device", recipient.deviceId).put("name", deviceName)
    companion object {
        fun fromJson(value: JSONObject): DeviceSendSelection {
            val owner = TransferOwner(value.transferString("account"), value.transferLong("generation"), value.transferString("provider"))
            return DeviceSendSelection(owner, TransferRecipient(owner.accountId, value.transferString("device")), value.getString("name"))
        }
    }
}
