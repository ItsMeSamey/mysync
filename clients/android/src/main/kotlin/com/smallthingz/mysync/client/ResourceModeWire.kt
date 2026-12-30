// SPDX-License-Identifier: MIT
package com.smallthingz.mysync.client

import java.io.DataInputStream
import java.io.DataOutputStream

/** Shared ORE2 exact identity confirmation for installed typed endpoints.
 * Only explicit source-qualified mode numbers; callers write their own exact
 * bounded frame and flush/half-close according to that typed protocol. */
internal fun confirmResourceMode(input:DataInputStream,output:DataOutputStream,
    expected:Identity,mode:Int,beforeEffect:()->Boolean):Result<Unit>{
    require(mode==2 || mode==4 || mode==5 || mode==8 || mode==9 || mode==10 || mode==11)
    mismatch(readIdentity(input),expected)?.let{return it}
    if(!beforeEffect())return Result.Cancelled
    output.writeByte(mode)
    output.write(expected.account.toByteArray(Charsets.US_ASCII))
    output.write(expected.epoch.toByteArray(Charsets.US_ASCII))
    return Result.Ok(Unit)
}
