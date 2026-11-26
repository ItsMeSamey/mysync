package com.smallthingz.centeralsync

import android.os.Bundle
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch

/** A catalog detail view is a stable snapshot until the user explicitly refreshes it. */
internal class SyncBackupPresentation(private val repository: SyncRepository, private val scope: CoroutineScope,
                                     saved: Bundle?, private val changed: () -> Unit) {
    private var expanded = saved?.getBoolean("backup.expanded") == true
    private var identity: String? = saved?.getString("backup.identity")
    private var details: SyncBackupDetails? = null
    private var error = false
    private var loading = false
    private var load: Job? = null
    var notice: SyncInfoNotice? = null
        set(value) {
            val next = value?.let { if (it.catalogRevision != null) "catalog" else it.text }
            if (next != identity) {
                identity = next
                expanded = false
                clearDetails()
            }
            field = value
        }

    fun save(out: Bundle) {
        out.putBoolean("backup.expanded", expanded)
        out.putString("backup.identity", identity)
    }

    private fun clearDetails() {
        load?.cancel()
        load = null
        loading = false
        details = null
        error = false
    }

    private fun request() {
        load?.cancel()
        loading = true
        error = false
        load = scope.launch {
            try { details = repository.backupDetails() }
            catch (cancelled: CancellationException) { throw cancelled }
            catch (_: Exception) { error = true }
            loading = false
            changed()
        }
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
                if (expanded && info.catalogRevision != null) request() else clearDetails()
                changed()
            }
            if (!expanded) return
            if (info.catalogRevision == null) {
                label("backup-text", info.text.substringAfter('\n'), selectable = true)
                return
            }
            if (load == null) request()
            if (loading) {
                progress()
                label("loading-backup", "Loading backup details…", live = true)
            }
            if (error) label("backup-error", "Could not load backup details. Retry to view them.", error = true)
            details?.let { snapshot ->
                label("backup-count", "${snapshot.count} backup${if (snapshot.count == 1) "" else "s"} in this snapshot")
                label("backup-text", snapshot.text, selectable = true)
                if (snapshot.revision != info.catalogRevision)
                    label("backup-changed", "New backup details are available. Refresh to view them.")
            }
            action("refresh-backup", if (error) "Retry backup details" else "Refresh details", !loading) { request(); changed() }
        }
    }
}
