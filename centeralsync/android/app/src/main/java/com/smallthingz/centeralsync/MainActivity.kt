package com.smallthingz.centeralsync

import android.net.Uri
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.animation.AnimatedContent
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.Add
import androidx.compose.material.icons.rounded.DeleteOutline
import androidx.compose.material.icons.rounded.Folder
import androidx.compose.material.icons.rounded.Sync
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.Checkbox
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.ExtendedFloatingActionButton
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.material3.OutlinedTextField
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.work.ExistingPeriodicWorkPolicy
import androidx.work.PeriodicWorkRequestBuilder
import androidx.work.WorkManager
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.smallthingz.centeralsync.ui.theme.CenteralSyncTheme
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.launch
import java.util.concurrent.TimeUnit

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        WorkManager.getInstance(this).enqueueUniquePeriodicWork(
            "centeralsync",
            ExistingPeriodicWorkPolicy.UPDATE,
            PeriodicWorkRequestBuilder<SyncWorker>(15, TimeUnit.MINUTES).build(),
        )
        setContent { CenteralSyncTheme { SyncApp() } }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun SyncApp() {
    val context = androidx.compose.ui.platform.LocalContext.current
    val repository = remember { SyncRepository(context.applicationContext) }
    val scope = rememberCoroutineScope()
    var sets by remember { mutableStateOf(emptyList<SyncSet>()) }
    var groups by remember { mutableStateOf(emptyList<Group>()) }
    var available by remember { mutableStateOf(emptyList<AvailableSet>()) }
    var working by remember { mutableStateOf(false) }
    val ownerBusy by repository.busy.collectAsStateWithLifecycle()
    val busy = working || ownerBusy
    var error by remember { mutableStateOf(repository.lastError()) }
    var info by remember { mutableStateOf(repository.lastInfo()) }
    var adding by remember { mutableStateOf(false) }
    var name by remember { mutableStateOf("") }
    var selectedGroups by remember { mutableStateOf(setOf<String>()) }
    var attaching by remember { mutableStateOf<AvailableSet?>(null) }

    fun runOperation(block: suspend () -> Unit) = scope.launch {
        working = true
        try {
            block()
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (failure: Exception) {
            error = failure.message ?: failure.toString()
        } finally {
            working = false
        }
    }

    fun refresh() = runOperation {
        sets = repository.sets()
        groups = repository.groups()
        available = repository.availableSets()
        error = repository.lastError()
        info = repository.lastInfo()
    }
    fun syncAll() = runOperation {
        repository.syncAll()
        sets = repository.sets()
        error = repository.lastError()
    }
    val folderPicker = rememberLauncherForActivityResult(
        ActivityResultContracts.OpenDocumentTree(),
    ) { uri: Uri? ->
        if (uri != null) {
            runOperation {
                val set = repository.add(uri, name, selectedGroups, attaching)
                // Keep the saved identity visible even if its first sync fails.
                sets = repository.sets()
                adding = false
                attaching = null
                available = available.filterNot { it.id == set.id }
                repository.sync(set)
                sets = repository.sets()
                error = repository.lastError()
            }
        }
    }
    DisposableEffect(repository) {
        val listener = android.content.SharedPreferences.OnSharedPreferenceChangeListener { _, key ->
            if (key == "sets") {
                try { sets = repository.sets() } catch (failure: Exception) { error = failure.message }
            }
            if (key == "last_error") error = repository.lastError()
            if (key == "last_info") info = repository.lastInfo()
        }
        repository.observeChanges(listener)
        onDispose { repository.stopObserving(listener) }
    }
    LaunchedEffect(Unit) {
        refresh().join()
        syncAll().join()
    }

    Scaffold(
        topBar = {
            TopAppBar(
                title = {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Icon(Icons.Rounded.Folder, null, tint = MaterialTheme.colorScheme.primary)
                        Text("  CenteralSync", fontWeight = FontWeight.SemiBold)
                    }
                },
                actions = {
                    IconButton(onClick = { syncAll() }, enabled = !busy) {
                        Icon(Icons.Rounded.Sync, "Sync now")
                    }
                },
                colors = TopAppBarDefaults.topAppBarColors(
                    containerColor = MaterialTheme.colorScheme.surfaceContainer,
                ),
            )
        },
        floatingActionButton = {
            ExtendedFloatingActionButton(
                onClick = { if (!busy) { adding = true; attaching = null; name = ""; selectedGroups = emptySet() } },
                icon = { Icon(Icons.Rounded.Add, null) },
                text = { Text("Folder") },
            )
        },
    ) { padding ->
        AnimatedContent(sets.isEmpty() && available.isEmpty(), label = "sync-content") { empty ->
            if (empty) EmptyState(Modifier.padding(padding), error, info, busy) {
                adding = true; attaching = null; name = ""; selectedGroups = emptySet()
            }
            else LazyColumn(
                modifier = Modifier.fillMaxSize().padding(padding),
                contentPadding = PaddingValues(16.dp),
                verticalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                error?.let { item { Text(it, color = MaterialTheme.colorScheme.error) } }
                info?.let { item { Text(it, color = MaterialTheme.colorScheme.onSurfaceVariant) } }
                items(sets, key = { it.id }) { set ->
                    SyncSetCard(set, busy, onSync = {
                        runOperation {
                            repository.sync(set)
                            sets = repository.sets()
                            error = repository.lastError()
                        }
                    }, onRemove = {
                        runOperation {
                            repository.remove(set.id)
                            sets = repository.sets()
                            available = repository.availableSets()
                        }
                    })
                }
                if (available.isNotEmpty()) {
                    item {
                        Text("AVAILABLE FROM CENTERAL", style = MaterialTheme.typography.labelSmall)
                    }
                    items(available, key = { it.id }) { item ->
                        TextButton(enabled = !busy, onClick = {
                            attaching = item
                            name = item.name
                            selectedGroups = emptySet()
                            folderPicker.launch(null)
                        }) { Text("Attach ${item.name}") }
                    }
                }
                item { Spacer(Modifier.height(76.dp)) }
            }
        }
    }

    if (adding) AlertDialog(
        onDismissRequest = { adding = false },
        title = { Text("New sync space") },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                OutlinedTextField(
                    value = name,
                    onValueChange = { name = it },
                    label = { Text("Name (optional)") },
                    singleLine = true,
                )
                Text("Your linked devices · always", style = MaterialTheme.typography.bodyMedium)
                groups.forEach { group ->
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Checkbox(
                            checked = group.id in selectedGroups,
                            onCheckedChange = { checked ->
                                selectedGroups = if (checked) selectedGroups + group.id
                                else selectedGroups - group.id
                            },
                        )
                        Text(group.name)
                    }
                }
                error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
            }
        },
        confirmButton = {
            Button(onClick = { folderPicker.launch(null) }, enabled = !busy) {
                Text("Choose folder")
            }
        },
        dismissButton = { TextButton(onClick = { adding = false }) { Text("Cancel") } },
    )
}

@Composable
private fun SyncSetCard(set: SyncSet, busy: Boolean, onSync: () -> Unit, onRemove: () -> Unit) {
    Card(
        modifier = Modifier.fillMaxWidth(),
        shape = RoundedCornerShape(18.dp),
        colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainer),
        elevation = CardDefaults.cardElevation(defaultElevation = 4.dp),
    ) {
        Column(Modifier.padding(18.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Icon(Icons.Rounded.Folder, null, tint = MaterialTheme.colorScheme.primary)
                Column(Modifier.weight(1f).padding(horizontal = 12.dp)) {
                    Text(set.name, style = MaterialTheme.typography.titleMedium)
                    Text(
                        if (set.lastSyncMs == 0L) "Not synced" else "Synced",
                        style = MaterialTheme.typography.labelMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
                IconButton(onClick = onRemove, enabled = !busy) { Icon(Icons.Rounded.DeleteOutline, "Remove") }
            }
            HorizontalDivider()
            Button(onClick = onSync, enabled = !busy, modifier = Modifier.fillMaxWidth()) {
                Text(if (busy) "Working…" else "Sync now")
            }
        }
    }
}

@Composable
private fun EmptyState(modifier: Modifier, error: String?, info: String?, busy: Boolean, onAdd: () -> Unit) {
    Box(modifier.fillMaxSize().padding(28.dp), contentAlignment = Alignment.Center) {
        Column(modifier = Modifier.verticalScroll(rememberScrollState()),
            horizontalAlignment = Alignment.CenterHorizontally, verticalArrangement = Arrangement.spacedBy(12.dp)) {
            Icon(Icons.Rounded.Folder, null, tint = MaterialTheme.colorScheme.primary)
            Text("Choose what stays together", style = MaterialTheme.typography.headlineSmall)
            error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
            info?.let { Text(it, color = MaterialTheme.colorScheme.onSurfaceVariant) }
            Button(onClick = onAdd, enabled = !busy) { Text("Add a folder") }
        }
    }
}
