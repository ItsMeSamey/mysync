package com.smallthingz.centeral

/** Immutable expected root from exact retained native discovery/Requested
 * original. No path, caller peer ID, generic Request or local root authority.
 * Opaque draft/grant never generated or logged by this actor. */
internal class MyFmUploadRootExpectation(
    val draft:String,val grant:String,val approval:MyFmUploadApproval,val rootIdentity:String,
) {
    init {
        require(listOf(draft,grant,rootIdentity).all{localPermissionHex(it,64)} &&
            setOf(draft,grant,rootIdentity).size==3 && approval.account==approval.peerAccount &&
            approval.device!=approval.peerDevice)
    }
    internal fun same(other:MyFmUploadRootExpectation):Boolean=
        draft==other.draft && grant==other.grant && approval==other.approval && rootIdentity==other.rootIdentity
}

internal enum class MyFmUploadObservationKind { Discovery, Requested }
internal enum class MyFmUploadObservationOutcome { Committed, Rejected, Unresolved }

/** Actual trusted platform observation returned by stable signed MyFM broker,
 * not caller-supplied generic proof. Native independently matches the exact
 * original pending ticket/expectation and authenticated peer generation. */
internal class MyFmUploadObservedRoot internal constructor(
    val expected:MyFmUploadRootExpectation,
    val actual:MyFmUploadGrantFacts,
    val endpoint:MyFmUploadEndpointIdentity,
) {
    init {check(actual.approval==expected.approval && actual.rootIdentity==expected.rootIdentity)}
}

internal class MyFmUploadObservationWork internal constructor(
    val ticket:String,val kind:MyFmUploadObservationKind,roots:List<MyFmUploadRootExpectation>,
) {
    val roots=roots.toList()
    init {
        require(localPermissionHex(ticket,64) && roots.size<=16 &&
            (kind!=MyFmUploadObservationKind.Requested || roots.size==1) &&
            roots.map{it.draft}.distinct().size==roots.size && roots.map{it.grant}.distinct().size==roots.size &&
            roots.none{ticket==it.draft || ticket==it.grant || ticket==it.rootIdentity})
    }
    internal fun same(other:MyFmUploadObservationWork):Boolean=
        ticket==other.ticket && kind==other.kind && roots.size==other.roots.size &&
            roots.indices.all{roots[it].same(other.roots[it])}
}
