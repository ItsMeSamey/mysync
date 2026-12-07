package com.smallthingz.centeral.network

/** Network-local policy identity, retained privately and never advertised as an upstream. */
internal data class AndroidExitDnsSelection(
    val linkResolvers: List<String>,
    val privateDnsActive: Boolean,
    val privateDnsName: String?,
) {
    val needsSystemResolver: Boolean get() = privateDnsActive || privateDnsName != null

    override fun toString() = "AndroidExitDnsSelection(active=$privateDnsActive, named=${privateDnsName != null})"

    fun canProxy(sdk: Int): Boolean = sdk >= 29 && needsSystemResolver &&
        (privateDnsName == null || privateDnsActive)
}
