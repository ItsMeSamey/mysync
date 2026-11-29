package com.smallthingz.centeralsync

import android.os.Bundle
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Job
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch

/** Retain only catalog data and work across configuration changes, never a screen or its callback. */
internal class SyncBackupState : ViewModel() {
    var details: SyncBackupDetails? = null
        private set
    var error = false
        private set
    var loading = false
        private set
    private var load: Job? = null
    private var generation = 0L
    private val revision = MutableStateFlow(0L)
    val changes = revision.asStateFlow()
    val requested get() = load != null

    fun clearDetails() {
        generation++
        load?.cancel()
        load = null
        loading = false
        details = null
        error = false
        revision.value++
    }

    fun request(repository: SyncRepository) {
        val requestGeneration = ++generation
        load?.cancel()
        loading = true
        error = false
        load = viewModelScope.launch {
            try {
                val next = repository.backupDetails()
                if (generation == requestGeneration) details = next
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (generation == requestGeneration) error = true
            } finally {
                if (generation == requestGeneration) {
                    loading = false
                    revision.value++
                }
            }
        }
        revision.value++
    }
}

/** A catalog detail view is a stable snapshot until the user explicitly refreshes it. */
internal class SyncBackupPresentation(private val repository: SyncRepository, private val state: SyncBackupState,
                                     saved: Bundle?, private val changed: () -> Unit) {
    private var expanded = saved?.getBoolean("backup.expanded") == true
    private var identity: String? = saved?.getString("backup.identity")

    init {
        if (!expanded || identity != "catalog") state.clearDetails()
    }

    var notice: SyncInfoNotice? = null
        set(value) {
            val next = value?.let { if (it.catalogRevision != null) "catalog" else it.text }
            if (next != identity) {
                identity = next
                expanded = false
                state.clearDetails()
            }
            field = value
        }

    fun save(out: Bundle) {
        // Catalog text can be large. A new process reloads it; only configuration changes retain it.
        out.putBoolean("backup.expanded", expanded)
        out.putString("backup.identity", identity)
    }

    fun bind(rows: SyncRows) {
        val info = notice ?: return
        val count = info.backupCount
        with(rows) {
            val summary = if (info.catalogRevision == null && count != null)
                "$count sync backup${if (count == 1) "" else "s"} retained." else info.text
            label("backup-summary", summary, selectable = true)
            if (count == null && info.catalogRevision == null) return
            action("backup-details", if (expanded) "Hide backup details" else "Show backup details", expanded = expanded) {
                expanded = !expanded
                if (expanded && info.catalogRevision != null) state.request(repository) else state.clearDetails()
                changed()
            }
            if (!expanded) return
            if (info.catalogRevision == null) {
                label("backup-text", info.text.substringAfter('\n'), selectable = true)
                return
            }
            if (!state.requested) state.request(repository)
            if (state.loading) {
                progress()
                label("loading-backup", "Loading backup details…", live = true)
            }
            if (state.error) label("backup-error", "Could not load backup details. Retry to view them.", error = true)
            state.details?.let { snapshot ->
                label("backup-count", "${snapshot.count} backup${if (snapshot.count == 1) "" else "s"} in this snapshot")
                label("backup-text", snapshot.text, selectable = true)
                if (snapshot.revision != info.catalogRevision)
                    label("backup-changed", "New backup details are available. Refresh to view them.")
            }
            action("refresh-backup", if (state.error) "Retry backup details" else "Refresh details", !state.loading) {
                state.request(repository)
                changed()
            }
        }
    }
}
