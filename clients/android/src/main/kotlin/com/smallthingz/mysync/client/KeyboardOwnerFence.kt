// SPDX-License-Identifier: MIT
package com.smallthingz.mysync.client

/** No app or peer selector on the wire. These are locally observed Android
 * installation facts, not a grant or a durable identity. */
internal data class KeyboardInstallation(
    val uid:Int,val first:Long,val updated:Long,val version:Long,val observation:String,
) {
    init { require(uid>=0 && first>0 && updated>=first && version>0 && canonical(observation)) }
}
internal data class KeyboardInstallations(
    val provider:KeyboardInstallation,val ime:KeyboardInstallation,
)
internal data class KeyboardOriginal(
    val installations:KeyboardInstallations,val identity:Identity,
) {
    fun mismatchWith(actual:Identity,current:KeyboardInstallations?):Result<Nothing>? =
        if(current!=installations)Result.OwnerChanged else mismatch(actual,identity)
}

/** One original common descriptor operation only. The actual codec will use
 * this fence after the ORE2 prelude, never as authorization to choose a mode.
 * Pending owns cancellation and sole descriptor shutdown; the external IME
 * payload gate separately records possible clipboard/training writes. */
internal class KeyboardEffectFence(
    private val owner:KeyboardOriginal,private val pending:Pending<*>,
) {
    private enum class Phase { Captured,Control,Payload,Completed }
    private var phase=Phase.Captured

    @Synchronized fun beginControl(actual:Identity,current:KeyboardInstallations?):Result<Nothing>? {
        if(phase!=Phase.Captured)return Result.Rejected
        owner.mismatchWith(actual,current)?.let{phase=Phase.Completed;return it}
        if(!pending.effect()){phase=Phase.Completed;return Result.Cancelled}
        phase=Phase.Control
        return null
    }

    @Synchronized fun beginPayload(
        actual:Identity,current:KeyboardInstallations?,admitApplicationWrite:()->Boolean,
    ):Result<Nothing>? {
        if(phase!=Phase.Control)return Result.Rejected
        // The control lease may already have been established. If anything
        // changed, never retry or pretend it was a payload ACK.
        if(owner.mismatchWith(actual,current)!=null || !pending.active()){
            phase=Phase.Completed;return Result.Unknown
        }
        // Retire the one application-write opportunity before invoking an
        // external callback; denial, exception or reentry cannot retry it.
        phase=Phase.Payload
        try {
            if(!admitApplicationWrite()){phase=Phase.Completed;return Result.Unknown}
        } catch(e:Exception) { phase=Phase.Completed;throw e }
        return null
    }

    /** A completed wake ACK and a completed application response are distinct
     * successes. In both cases the codec must have authenticated/verified the
     * actual response and original descriptor before calling this function. */
    @Synchronized fun acceptTerminal(
        actual:Identity,current:KeyboardInstallations?,payload:Boolean,confirmed:Boolean,
    ):Result<Unit> {
        val required=if(payload)Phase.Payload else Phase.Control
        if(phase!=required){phase=Phase.Completed;return Result.Rejected}
        phase=Phase.Completed
        return if(confirmed && pending.active() && owner.mismatchWith(actual,current)==null)
            Result.Ok(Unit) else Result.Unknown
    }
}
