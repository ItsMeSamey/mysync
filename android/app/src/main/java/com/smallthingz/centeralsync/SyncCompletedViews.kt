package com.smallthingz.centeralsync

import android.os.SystemClock

internal fun NativeSyncScreen.bindCompleted(rows: SyncRows, set: SyncSet, details: NativeCompletedDetails, allowed: Boolean) {
    val screen = this
    val selected = selectedPeers[set.id]?.takeIf { it in details.targets }
    if (selected == null && details != NativeCompletedDetails.Unavailable) selectedPeers.remove(set.id)
    val now = SystemClock.elapsedRealtime()
    with(rows) {
        label("completed", "Completed syncs", title = true)
        val local = details.local
        val time = details.localCompletedAtElapsedMs
        if (local != null && time != null)
            label("local-age", "This device: ${local.mode.label} · last completed sync age when shown: ${completedViewAge(now, time).removeSuffix(" ago")}")
        action("refresh-peers", "Refresh devices", allowed) { owner.submit(SyncForegroundAction.RefreshCompletedPeers(set)) }
        details.targets.forEach { target ->
            val chosen = selected == target
            val identity = "Account: ${target.accountPublicKey}\nDevice: ${target.deviceId}"
            label("account:$target", "Account: ${target.accountPublicKey}", selectable = true)
            label("device:$target", "Device: ${target.deviceId}", selectable = true)
            action("select:$target", if (chosen) "Selected" else "Select device", allowed, description = "$identity, ${if (chosen) "Selected" else "Select device"}") {
                selectedPeers[set.id] = target
                screen.invalidate()
            }.isSelected = chosen
        }
        action("check-peer", "Check device", allowed && selected != null, theme.appearance.buttons.filled) {
            selected?.let { owner.submit(SyncForegroundAction.CheckCompletedPeer(set, it)) }
        }
        if (details.peers.isEmpty() && details.targets.isNotEmpty() && allowed)
            label("how-to", "Use Check device to request a sync report.")
        details.peers.forEach { peer ->
            card("peer:${peer.accountId}:${peer.deviceId}") {
                label("name", peer.displayName.ifBlank { "Device" }, title = true)
                val receipt = "Report age when shown: ${completedViewAge(now, peer.receivedAtElapsedMs).removeSuffix(" ago")}"
                val sample = peer.runningSampleLabel
                if (sample != null) {
                    label("running", "Running when checked")
                    label("received", receipt)
                    peer.runningActionSampleLabel?.let { label("actions", it) }
                    label("sample", sample)
                }
                val comparison = nativeCompletedComparisonAt(details, peer, now)
                label("comparison", comparison.label)
                if (comparison == NativeCompletedComparison.Unavailable && !peer.runningWhenChecked)
                    label("unavailable", "A comparison needs completed sync reports from both devices. A sync may still be running, or an app may not support reporting.")
                peer.view?.let {
                    label("peer-age", "Checked device: ${it.mode.label} · last completed sync age when reported: ${peer.ageAtPeerSnapshotMs / 1000}s")
                }
                if (sample == null) label("received", receipt)
            }
        }
        if (details.peers.isNotEmpty()) label("historical", "These results are from the last reported syncs. Files may have changed since then.")
    }
}
