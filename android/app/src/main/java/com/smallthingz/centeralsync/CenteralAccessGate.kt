package com.smallthingz.centeralsync

import android.content.Intent
import android.content.Context
import android.net.Uri
import android.provider.Settings
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.work.ExistingPeriodicWorkPolicy
import androidx.work.PeriodicWorkRequestBuilder
import androidx.work.WorkManager
import java.util.concurrent.TimeUnit

@Composable
internal fun CenteralAccessGate(cancelFolderSelection: (() -> Unit)?, folderSelectionError: String?,
    folderSelectionBusy: Boolean, loadBackupDetails: suspend () -> SyncBackupDetails,
    recoveryNotice: SyncInfoNotice? = null,
    onAccessChanged: (Boolean) -> Unit = {},
    content: @Composable (() -> Unit) -> Unit) {
    val context = LocalContext.current
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    var access by remember { mutableStateOf(ProviderAccess.read(context)) }
    var error by remember { mutableStateOf<String?>(null) }
    fun refresh() { access = ProviderAccess.read(context) }
    val permission = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { refresh() }
    fun open(intent: Intent) {
        try { context.startActivity(intent) }
        catch (failure: Exception) { error = failure.message ?: "Cannot open this app on the device" }
    }
    fun requestAccess() {
        refresh()
        if (!access.installed || access.granted) return
        try { permission.launch(ProviderAccess.PERMISSION) }
        catch (failure: Exception) { error = failure.message ?: "Cannot request Centeral access" }
    }
    DisposableEffect(lifecycle) {
        val observer = LifecycleEventObserver { _, event -> if (event == Lifecycle.Event.ON_RESUME) refresh() }
        lifecycle.addObserver(observer)
        onDispose { lifecycle.removeObserver(observer) }
    }
    LaunchedEffect(access.allowed) {
        onAccessChanged(access.allowed)
        if (access.allowed) {
            schedulePeriodicSync(context)
        }
    }
    if (access.allowed) content(::refresh)
    else Column(Modifier.fillMaxSize().background(MaterialTheme.colorScheme.surface)
        .verticalScroll(rememberScrollState()).padding(28.dp),
        verticalArrangement = Arrangement.spacedBy(16.dp)) {
        Text(BuildConfig.APP_DISPLAY_NAME, style = MaterialTheme.typography.headlineSmall)
        Text(access.explanation)
        recoveryNotice?.let { SyncInfoMessage(it, loadBackupDetails) }
        listOfNotNull(error, folderSelectionError).distinct().forEach {
            Text(it, color = MaterialTheme.colorScheme.error,
                modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite })
        }
        if (access.installed) {
            Button(onClick = { requestAccess() }) { Text("Grant access") }
            TextButton(onClick = {
                open(Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
                    Uri.parse("package:${context.packageName}")))
            }) { Text("App settings") }
        }
        context.packageManager.getLaunchIntentForPackage(ProviderAccess.PACKAGE)?.let { intent ->
            TextButton(onClick = { open(intent) }) { Text("Open ${BuildConfig.CENTERAL_PROVIDER_NAME}") }
        }
        Button(onClick = { refresh() }) { Text("Retry") }
        cancelFolderSelection?.let { cancel ->
            TextButton(enabled = !folderSelectionBusy, onClick = {
                try { cancel() }
                catch (failure: Exception) { error = failure.message ?: "Cannot clear pending folder selection" }
            }) { Text("Cancel folder selection") }
        }
    }
}

internal fun schedulePeriodicSync(context: Context) {
    WorkManager.getInstance(context).enqueueUniquePeriodicWork("centeralsync", ExistingPeriodicWorkPolicy.UPDATE,
        PeriodicWorkRequestBuilder<SyncWorker>(15, TimeUnit.MINUTES).build())
}
