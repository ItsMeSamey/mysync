package com.smallthingz.centeral

object RustBridge {
    init { System.loadLibrary("centeral_android_bridge") }

    external fun nativeBootstrap(filesDir: String): String
    external fun nativeCreateAccount(): String
    external fun nativeRestoreAccount(seedHex: String): String
    external fun nativeRequest(appId: String, requestJson: String): String
    external fun nativeExportSecret(): String
    external fun nativeLogout(): String
}
