package com.smallthingz.centeralsync

import android.content.Intent
import android.net.Uri
import android.provider.Settings
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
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
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.work.ExistingPeriodicWorkPolicy
import androidx.work.PeriodicWorkRequestBuilder
import androidx.work.WorkManager
import java.util.concurrent.TimeUnit

@Composable
internal fun CenteralAccessGate(cancelFolderSelection: (() -> Unit)?, content: @Composable (() -> Unit) -> Unit) {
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
        if (access.allowed) {
            WorkManager.getInstance(context).enqueueUniquePeriodicWork("centeralsync", ExistingPeriodicWorkPolicy.UPDATE,
                PeriodicWorkRequestBuilder<SyncWorker>(15, TimeUnit.MINUTES).build())
        }
    }
    if (access.allowed) content(::refresh)
    else Column(Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(28.dp),
        verticalArrangement = Arrangement.spacedBy(16.dp)) {
        Text("CenteralSync", style = MaterialTheme.typography.headlineSmall)
        Text(access.explanation)
        error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
        if (access.installed) {
            Button(onClick = { requestAccess() }) { Text("Grant access") }
            TextButton(onClick = {
                open(Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
                    Uri.parse("package:${context.packageName}")))
            }) { Text("App settings") }
        }
        context.packageManager.getLaunchIntentForPackage(ProviderAccess.PACKAGE)?.let { intent ->
            TextButton(onClick = { open(intent) }) { Text("Open Centeral") }
        }
        Button(onClick = { refresh() }) { Text("Retry") }
        cancelFolderSelection?.let { cancel ->
            TextButton(onClick = {
                try { cancel() }
                catch (failure: Exception) { error = failure.message ?: "Cannot clear pending folder selection" }
            }) { Text("Cancel folder selection") }
        }
    }
}
