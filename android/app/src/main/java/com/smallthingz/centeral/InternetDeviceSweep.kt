package com.smallthingz.centeral

internal data class InternetDeviceSweepRoute(val device: InternetDevice, val generation: String)

internal data class InternetDeviceSweepScope(val localDevice: String, val routes: List<InternetDeviceSweepRoute>)

internal data class InternetSweepLinkedDevice(val id: String, val current: Boolean?, val revoked: Boolean?)
internal data class InternetSweepConnection(val account: String, val device: String, val generation: String?)

internal fun internetDeviceSweepScope(
    choices: InternetChoices,
    linked: List<InternetSweepLinkedDevice>,
    metrics: List<InternetSweepConnection>,
): InternetDeviceSweepScope? {
    val local = choices.localDevice ?: return null
    val linkedById = linked.groupBy { it.id }
    val currentDevice = linked.filter { it.current == true && it.revoked == false }.singleOrNull()
    if (currentDevice?.id != local || linkedById[local]?.size != 1) return null
    val ownChoices = choices.devices.filter { it.account.equals(choices.owner.account, true) && it.device != local }
    val choiceCounts = ownChoices.groupingBy { it.device }.eachCount()
    val connections = metrics.filter { it.account.equals(choices.owner.account, true) }.groupBy { it.device }
    val routes = ownChoices.mapNotNull { device ->
        if (choiceCounts[device.device] != 1) return@mapNotNull null
        val link = linkedById[device.device]?.singleOrNull() ?: return@mapNotNull null
        if (link.current != false || link.revoked != false) return@mapNotNull null
        val generation = connections[device.device]?.singleOrNull()?.generation ?: return@mapNotNull null
        InternetDeviceSweepRoute(device, generation)
    }
    return InternetDeviceSweepScope(local, routes)
}

internal data class InternetDeviceSweepResult(
    val checked: Int,
    val total: Int,
    val accepting: InternetHostObservation?,
)

/** A bounded advisory wave. An admitted read returns to this worker even if the picker is retired. */
internal fun checkInternetDeviceSweepWave(
    choices: InternetChoices,
    scope: InternetDeviceSweepScope,
    checked: Int,
    now: () -> Long,
    waitUntil: (Long, () -> Boolean) -> Unit,
    current: () -> Boolean,
    routesCurrent: () -> Boolean,
    read: (InternetDevice) -> InternetHostObservation?,
): InternetDeviceSweepResult? {
    val deadline = now() + 1_500L
    val original = scope.routes.drop(checked).take(4)
    val attempts = mutableListOf<Pair<InternetDeviceSweepRoute, Long>>()
    val observations = mutableMapOf<InternetDeviceSweepRoute, InternetHostObservation>()

    fun mayRead(): Boolean = current() && now() < deadline
    fun observe(route: InternetDeviceSweepRoute): Boolean {
        val report = read(route.device) ?: return true
        if (report.owner != choices.owner || report.device != route.device || report.connectionGeneration != route.generation) return false
        observations[route] = report
        return true
    }

    for (route in original) {
        if (!mayRead()) break
        if (!routesCurrent()) return null
        if (!mayRead()) break
        attempts.add(route to now())
        if (!observe(route)) return null
    }
    for ((route, started) in attempts) {
        if (observations[route]?.availability.let { it != null && it != InternetHostAvailability.Unknown }) continue
        val retryAt = started + 200L
        if (!mayRead() || retryAt >= deadline) break
        waitUntil(retryAt, ::mayRead)
        if (!mayRead() || now() < retryAt) break
        if (now() >= started + 900L) continue
        if (!routesCurrent()) return null
        if (!mayRead()) break
        if (now() >= started + 900L) continue
        if (!observe(route)) return null
    }
    if (!current() || !routesCurrent() || !current()) return null
    val observedAt = now()
    return InternetDeviceSweepResult(checked + attempts.size, scope.routes.size, original.firstNotNullOfOrNull {
        observations[it]?.takeIf { report -> report.current(observedAt) == InternetHostAvailability.Accepting }
    })
}
