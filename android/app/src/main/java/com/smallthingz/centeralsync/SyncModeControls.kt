package com.smallthingz.centeralsync

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.unit.dp

internal fun SyncMode.description(): String = when (this) {
    SyncMode.SendReceive -> "Reconcile local and remote changes."
    SyncMode.SendOnly -> "Publish local changes. Pause when remote changes require updating this folder."
    SyncMode.ReceiveOnly -> "Download remote changes. Keep local edits and pause until you resolve them."
}

@Composable
internal fun SyncModeSelector(mode: SyncMode, enabled: Boolean, allowReceiveOnly: Boolean = true,
    canPublish: Boolean? = null, onChange: (SyncMode) -> Unit) {
    val modes = SyncMode.entries.filter { allowReceiveOnly || it != SyncMode.ReceiveOnly }
    val displayModes = if (canPublish == false) modes.sortedBy { it.publishes } else modes
    Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
        Text("Sync mode", style = MaterialTheme.typography.labelLarge)
        if (canPublish == false) Text("This account currently has read-only access.",
            style = MaterialTheme.typography.bodySmall)
        displayModes.forEach { option ->
            key(option) {
                val allowed = enabled && (!option.publishes || canPublish != false)
                Row(Modifier.fillMaxWidth().selectable(selected = mode == option, enabled = allowed,
                    role = Role.RadioButton, onClick = { onChange(option) }).padding(vertical = 4.dp),
                    verticalAlignment = Alignment.CenterVertically) {
                    RadioButton(selected = mode == option, onClick = null, enabled = allowed)
                    Column(Modifier.padding(start = 8.dp)) {
                        Text(option.label, style = MaterialTheme.typography.bodyMedium)
                        Text(option.description(), style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant)
                    }
                }
            }
        }
    }
}

@Composable
internal fun SyncModeButton(set: SyncSet, enabled: Boolean, onSave: (SyncMode) -> Boolean) {
    var expanded by rememberSaveable(set.id, set.mode.wireName) { mutableStateOf(false) }
    var selected by rememberSaveable(set.id, set.mode.wireName) { mutableStateOf(set.mode.wireName) }
    TextButton(onClick = { expanded = true }, enabled = enabled, modifier = Modifier.fillMaxWidth()) {
        Text("Sync mode: ${set.mode.label}")
    }
    if (expanded) AlertDialog(
        onDismissRequest = { expanded = false },
        title = { Text("Sync mode for ${set.name}") },
        text = { Column(Modifier.verticalScroll(rememberScrollState())) {
            SyncModeSelector(SyncMode.entries.single { it.wireName == selected }, enabled,
                onChange = { selected = it.wireName })
            Text("Changing mode keeps your files and saved sync history. Publishing still requires write access.",
                style = MaterialTheme.typography.bodySmall, modifier = Modifier.padding(top = 12.dp))
        } },
        confirmButton = { TextButton(enabled = enabled, onClick = {
            if (onSave(SyncMode.entries.single { it.wireName == selected })) expanded = false
        }) { Text("Save mode") } },
        dismissButton = { TextButton(onClick = { expanded = false }) { Text("Cancel") } },
    )
}
