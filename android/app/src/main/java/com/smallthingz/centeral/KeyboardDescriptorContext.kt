// SPDX-License-Identifier: MIT
package com.smallthingz.centeral

/** Internal exact original broker owner, never caller input. Native must
 * separately verify this owner/revision/lease against the retained account
 * and authenticated peer before any typed action. */
internal class KeyboardDescriptorContext(
    override val owner:LocalProviderOwner,val revision:Long,val nativeLease:Long,val selectionEpoch:Long,
    private val validate:()->Boolean,
    private val subscribe:(()->Unit)->AutoCloseable?,
) : ResourceTypedOwnerGuard {
    init { require(revision>0 && nativeLease>0 && selectionEpoch>0) }
    override fun current()=validate()
    override fun onRetired(cancel:()->Unit):AutoCloseable?=subscribe(cancel)
}

/** Access serialized by existing KeyboardBrokerSession.lock. Shared typed
 * runtime supplies its own bounded slots before subscription; this registry
 * only remembers exact admitted descriptor owners, not a second FD pool.
 * No callback is executed under the broker lock. */
internal class KeyboardDescriptorRetirements<T:Any> {
    internal class Entry<T:Any>(val owner:T,val cancel:()->Unit)
    private val subscriptions=ArrayList<Entry<T>>()
    fun add(owner:T,cancel:()->Unit)=Entry(owner,cancel).also(subscriptions::add)
    fun remove(entry:Entry<T>){subscriptions.removeAll { it===entry }}
    fun retire(owner:T):List<()->Unit>{
        val original=subscriptions.filter { it.owner===owner }
        subscriptions.removeAll { it.owner===owner }
        return original.map { it.cancel }
    }
}
