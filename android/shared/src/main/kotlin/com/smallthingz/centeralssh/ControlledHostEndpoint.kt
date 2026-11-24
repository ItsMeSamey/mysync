package com.smallthingz.centeralssh

/** Runtime-only native publication capability. Never place this in preferences or saved UI state. */
internal class ControlledHostEndpoint(val port: Int, val capability: String) {
    init {
        require(port in 1..65535) { "Invalid native shell port" }
        require(Regex("[0-9a-f]{64}").matches(capability)) { "Invalid native shell capability" }
    }
    override fun toString() = "ControlledHostEndpoint(port=" + port + ", capability=<redacted>)"
}
