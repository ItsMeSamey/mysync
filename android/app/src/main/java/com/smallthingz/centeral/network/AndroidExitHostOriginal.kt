package com.smallthingz.centeral.network

import com.smallthingz.centeral.ProcessAccountOperations
import com.smallthingz.centeral.RustBridge
import org.json.JSONArray
import org.json.JSONObject
import java.util.concurrent.atomic.AtomicBoolean

/** Original account, foreground service and platform Network retained through cleanup. */
internal class AndroidExitHostOriginal(
    private val slot: AndroidExitHostSlot,
    private val platform: AndroidExitOriginalNetwork,
    private val originalProtected: Set<String>,
) : AndroidExitHostLifecycle.Original {
    private val context = slot.application
    private val owner = slot.owner
    private val device = slot.device
    private val names = slot.names
    private val stopped = AtomicBoolean(false)
    private val transport = ProviderAndroidExitOffer(context, owner, device, ::current)
    private var listed = emptyMap<AndroidExitHostLifecycle.TransportRequest, ProviderAndroidExitOffer.Request>()
    private var reviewedOffer: AndroidExitHostLifecycle.Offer? = null
    private var candidate: AndroidExitHostLifecycle.Offer? = null
    private var grantClosed = false
    private var publicationPossible = false
    private var worker: Thread? = null
    @Volatile private var workerResult: AndroidExitHostLifecycle.WorkerOutcome? = null

    override fun current(): Boolean {
        val account = ProcessAccountOperations.get(context).snapshot()
        return !stopped.get() && platform.isCurrent() &&
            account.accountGeneration == owner.accountGeneration && account.identity?.let {
                it.authenticated && it.publicId.equals(owner.account, true)
            } == true
    }

    fun register() {
        check(current() && originalProtected.intersect(platform.resolvers.toSet()).isEmpty())
        transport.register()
    }

    override fun publish(accepting: Boolean, issuedAtMillis: Long) {
        if (accepting) {
            check(current() && slot.openScope() == originalProtected)
            publicationPossible = true
            slot.control("advertise") {
                put("device", device)
                put("issued_at_unix_millis", issuedAtMillis)
                put("network_handle", platform.networkHandle)
                put("network_revision", platform.networkRevision)
                if (platform.usesAndroidSystemDns) put("system_dns", platform.resolvers.single())
            }.also { check(it.getBoolean("advertised")) }
        } else if (publicationPossible) {
            transport.publish(false, issuedAtMillis)
            publicationPossible = false
        }
    }

    override fun incoming(): List<AndroidExitHostLifecycle.TransportRequest> {
        listed = transport.poll().associateBy {
            AndroidExitHostLifecycle.TransportRequest(it.sessionId, names(it.account, it.device), it.account, it.device)
        }
        return listed.keys.toList()
    }

    override fun acceptTransport(request: AndroidExitHostLifecycle.TransportRequest) {
        check(current())
        transport.acceptTransport(checkNotNull(listed[request]))
    }

    override fun offers(): List<AndroidExitHostLifecycle.Offer>? {
        check(current())
        if (!transport.hasTransport()) return emptyList()
        candidate?.let {
            if (it.usesAndroidSystemDns &&
                !slot.control("candidate_current") { put("candidate", it.id) }.getBoolean("candidate_current")) {
                return null
            }
            return listOf(it)
        }
        val rows = slot.control("candidates").getJSONArray("candidates")
        check(rows.length() <= 64)
        val offers = (0 until rows.length()).mapNotNull { index ->
            val row = rows.getJSONObject(index)
            val peer = row.getJSONObject("peer")
            if (row.getString("local_account") != owner.account.lowercase() || !transport.owns(peer) ||
                row.getBoolean("system_dns") != platform.usesAndroidSystemDns) return@mapNotNull null
            val account = peer.getString("account_public_key")
            val device = peer.getString("device_id")
            AndroidExitHostLifecycle.Offer(row.getString("candidate"), names(account, device), account, device, platform.resolvers, platform.usesAndroidSystemDns)
        }
        check(offers.size <= 1 && (offers.isNotEmpty() || transport.awaitingFirstHello()))
        candidate = offers.singleOrNull()
        return offers
    }

    override fun retainReview(offer: AndroidExitHostLifecycle.Offer) {
        check(current() && offer.resolvers == platform.resolvers && offer.usesAndroidSystemDns == platform.usesAndroidSystemDns &&
            reviewedOffer == null && candidate == offer)
        val dns = JSONArray(offer.resolvers)
        val dnsService = JSONObject().put("resolver_addresses", dns)
        if (offer.usesAndroidSystemDns) dnsService.put("mode", "android_system_proxy")
        val reply = slot.control("review") {
            put("candidate", offer.id)
            put("network", JSONObject().put("mtu", 1280).put("ipv4", platform.clientAddress())
                .put("dns", dns).put("dns_service", dnsService))
            put("expires_at_unix_seconds", System.currentTimeMillis() / 1000 + 600)
        }
        check(reply.getBoolean("reviewed") && !reply.getBoolean("bound"))
        if (offer.usesAndroidSystemDns) check(reply.getBoolean("review_current"))
        val exact = reply.getJSONObject("approval")
        val peer = exact.getJSONObject("peer")
        check(transport.owns(peer) && peer.getString("account_public_key") == offer.account && peer.getString("device_id") == offer.device)
        val network = exact.getJSONObject("network")
        val service = network.getJSONObject("dns_service")
        val addresses = service.getJSONArray("resolver_addresses")
        check(network.getJSONArray("dns").let { (0 until it.length()).map(it::getString) } == offer.resolvers &&
            (0 until addresses.length()).map(addresses::getString) == offer.resolvers &&
            if (offer.usesAndroidSystemDns) service.getString("mode") == "android_system_proxy" else !service.has("mode"))
        reviewedOffer = offer
    }

    override fun reviewCurrent(offer: AndroidExitHostLifecycle.Offer): Boolean =
        reviewedOffer == offer && current() && slot.control("query").optBoolean("review_current")

    override fun confirm(offer: AndroidExitHostLifecycle.Offer) {
        check(reviewedOffer == offer && current())
        check(slot.control("confirm").optJSONObject("admission") != null)
    }

    override fun launch(offer: AndroidExitHostLifecycle.Offer): Boolean {
        check(reviewedOffer == offer && current())
        if (worker != null) return true
        if (!slot.control("negotiate").getBoolean("bound")) return false
        val thread = Thread({
            workerResult = try {
                if (RustBridge.nativeVpnHostRun(slot.ownerWire, platform) == "finished") AndroidExitHostLifecycle.WorkerOutcome.Finished
                else AndroidExitHostLifecycle.WorkerOutcome.Failed
            } catch (_: Exception) {
                AndroidExitHostLifecycle.WorkerOutcome.Failed
            }
        }, "Centeral IPv4 exit egress")
        worker = thread
        thread.start()
        return true
    }

    override fun workerOutcome(): AndroidExitHostLifecycle.WorkerOutcome? {
        if (worker?.isAlive != false) return null
        if (workerResult == AndroidExitHostLifecycle.WorkerOutcome.Finished) {
            return AndroidExitHostLifecycle.WorkerOutcome.Finished
        }
        return AndroidExitHostLifecycle.WorkerOutcome.Failed
    }

    override fun fence() {
        stopped.set(true)
        platform.fence()
        // Immediate exact native fence; eventual close independently proves original settlement.
        runCatching { check(RustBridge.nativeVpnHostFence(slot.ownerWire) == "fenced") }
    }

    override fun finish(): Boolean {
        val original = worker
        if (original != null) {
            original.join(100)
            if (original.isAlive) return false
        }
        if (RustBridge.nativeVpnHostFinish(slot.ownerWire, platform) != "finished" || !platform.shutdownOriginal()) return false
        if (!grantClosed) {
            val receipt = slot.control("close")
            grantClosed = receipt.optBoolean("offer_closed") && (receipt.optBoolean("lane_closed") || receipt.optBoolean("lane_retired") || receipt.optBoolean("lane_never_admitted_after_withdrawal")) && receipt.optBoolean("withdrawn")
            if (!grantClosed) return false
        }
        return transport.closeTransport()
    }
}
