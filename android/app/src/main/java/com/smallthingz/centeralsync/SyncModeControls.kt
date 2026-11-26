package com.smallthingz.centeralsync

import smallthingz.ui.components.NativeChoice

internal fun SyncMode.description(): String = when (this) {
    SyncMode.SendReceive -> "Reconcile local and remote changes."
    SyncMode.SendOnly -> "Publish local changes. Pause when remote changes require updating this folder."
    SyncMode.ReceiveOnly -> "Download remote changes. Keep local edits and pause until you resolve them."
}

internal fun SyncRows.modeSelector(mode: SyncMode, enabled: Boolean, allowReceiveOnly: Boolean = true,
                                   canPublish: Boolean? = null, change: (SyncMode) -> Unit) {
    label("mode-title", "Sync mode", title = true)
    val options = SyncMode.entries.filter { allowReceiveOnly || it != SyncMode.ReceiveOnly }.let {
        if (canPublish == false) it.sortedBy { option -> option.publishes } else it
    }
    if (canPublish == false) label("read-only", "This account currently has read-only access.")
    val palette = theme.colors.settingsControls
    val selector = retain("mode-selector") { theme.appearance.settingsSelectors.createSegmentedControl(context, palette) }
    selector.isEnabled = enabled
    fun allowed(option: SyncMode) = enabled && (canPublish != false || !option.publishes)
    selector.onSelectionRequest = { id ->
        val selected = options.singleOrNull { it.wireName == id && allowed(it) }
        selected?.let(change)
        selected != null
    }
    selector.bind(options.map {
        NativeChoice(it.wireName, it.label, enabled = allowed(it), contentDescription = "${it.label}. ${it.description()}")
    }, mode.wireName, palette)
    options.forEach { label(it.wireName, "${it.label} · ${it.description()}") }
}
