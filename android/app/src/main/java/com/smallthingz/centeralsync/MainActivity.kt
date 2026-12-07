package com.smallthingz.centeralsync

import android.content.res.Configuration
import android.os.Bundle
import androidx.activity.ComponentActivity
import smallthingz.ui.components.NativeWindowInsetsBinding
import com.smallthingz.centeralsync.ui.theme.SyncAppearancePreference
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.lifecycle.ViewModelProvider
import java.text.DateFormat
import java.util.Date
import java.util.Locale

class MainActivity : ComponentActivity() {
    private val appearance by lazy { SyncAppearancePreference(this) }
    private lateinit var screen: NativeSyncScreen
    private lateinit var insets: NativeWindowInsetsBinding

    override fun onCreate(savedInstanceState: Bundle?) {
        appearance.applyActivityStyle()
        super.onCreate(savedInstanceState)
        val owner = ViewModelProvider(this, SyncForegroundOwner.Factory(applicationContext))[SyncForegroundOwner::class.java]
        screen = NativeSyncScreen(this, owner, savedInstanceState?.getBundle(STATE) ?: savedInstanceState, embedded = false, appearance = appearance)
        setContentView(screen.view)
        WindowCompat.setDecorFitsSystemWindows(window, false)
        screen.theme.applyWindow(window, screen.view)
        insets = NativeWindowInsetsBinding(screen.view) { value ->
            val safe = value.getInsets(WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout()
                or WindowInsetsCompat.Type.ime())
            screen.view.setPadding(safe.left, safe.top, safe.right, safe.bottom)
        }
    }

    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        if (::screen.isInitialized) {
            appearance.applyActivityStyle()
            screen.refreshAppearance()
        }
    }

    override fun onResume() {
        super.onResume()
        screen.onResume()
    }

    override fun onPause() {
        screen.onPause()
        super.onPause()
    }

    override fun onSaveInstanceState(outState: Bundle) {
        outState.putBundle(STATE, screen.save())
        super.onSaveInstanceState(outState)
    }

    override fun onDestroy() {
        insets.close()
        screen.close()
        super.onDestroy()
    }

    private companion object { const val STATE = "centeralsync.native.ui" }
}

// A completed preparation still owns Cancel until its successful launch is acknowledged.
internal fun requiresFolderDraftCancellation(state: SyncForegroundState): Boolean =
    state.preparingFolderSelection || state.pickerLaunchRequest?.let { it.failure == null } == true

// Retained Cancel/Back callbacks must consult current ownership, not a rendered snapshot.
internal fun closeSyncFolderDraft(
    owner: SyncForegroundOwner,
    cancelPicker: () -> Unit,
    closeDraft: () -> Unit,
) {
    val current = owner.state.value
    if (requiresFolderDraftCancellation(current)) cancelPicker()
    closeDraft()
}

internal data class AccountConfirmationControls(
    val confirmEnabled: Boolean,
    val dismiss: (() -> Unit)?,
)

// Repository work may block a new confirmation, but dismissing its UI is local.
// The callback still goes through the owner, which rejects stale dismissals after admission.
internal fun accountConfirmationControls(
    foreground: SyncForegroundState,
    repositoryBusy: Boolean,
    pickerWorking: Boolean,
    onDismiss: () -> Unit,
): AccountConfirmationControls {
    val confirmation = foreground.accountConfirmation
    return AccountConfirmationControls(
        confirmEnabled = !foreground.busy && !repositoryBusy && !pickerWorking &&
            confirmation?.matches(foreground.snapshot) == true,
        dismiss = onDismiss.takeIf { confirmation != null && !foreground.busy },
    )
}

internal data class UnavailableFolderGroupControl(val id: String, val remove: (() -> Unit)?)

// Saved drafts retain explicit choices even when discovery no longer contains the group.
internal fun unavailableFolderGroupControls(
    groups: List<Group>,
    selectedGroups: Set<String>,
    canChooseNewFolder: Boolean,
    onRemove: (String) -> Unit,
): List<UnavailableFolderGroupControl> {
    val selectedCount = selectedGroups.size
    if (selectedCount == 0) return emptyList()
    val found = HashSet<String>()
    for (group in groups) {
        if (group.id in selectedGroups && found.add(group.id) && found.size == selectedCount) return emptyList()
    }
    val missing = ArrayList<UnavailableFolderGroupControl>()
    for (id in selectedGroups) {
        if (id !in found) missing.add(UnavailableFolderGroupControl(id, if (canChooseNewFolder) ({ onRemove(id) }) else null))
    }
    missing.sortBy { it.id }
    return missing
}

internal fun syncConflictHistory(set: SyncSet, locale: Locale): String? {
    if (set.lastConflictCount <= 0 || set.lastConflictMs <= 0) return null
    val dateTime = DateFormat.getDateTimeInstance(DateFormat.SHORT, DateFormat.SHORT, locale)
        .format(Date(set.lastConflictMs))
    val conflicts = if (set.lastConflictCount == 1) "1 conflict" else set.lastConflictCount.toString() + " conflicts"
    return "Last conflict resolution: $dateTime\n$conflicts resolved automatically."
}

internal data class SyncLocalResultText(val heading: String, val detail: String? = null, val recordedTime: String? = null) {
    val fullText: String get() = detail?.let { "$heading\n$it" } ?: heading
}

internal fun syncLocalResultText(set: SyncSet, view: SyncLocalResultView, locale: Locale): SyncLocalResultText {
    fun time(value: Long) = DateFormat.getDateTimeInstance(DateFormat.SHORT, DateFormat.SHORT, locale).format(Date(value))
    val recorded = (view as? SyncLocalResultView.Recorded)?.result
    if (recorded == null) {
        val previous = if (set.lastSyncMs == 0L) "No sync recorded" else "Last sync activity: ${time(set.lastSyncMs)}"
        return SyncLocalResultText(previous, "Saved sync result unavailable".takeIf { view == SyncLocalResultView.Unavailable })
    }
    fun changes(count: Int, direction: String) = "$count $direction " + if (count == 1) "change" else "changes"
    val completedAt = time(recorded.completedAtMs)
    val detail = buildString {
        if (recorded.outgoingChanges == 0 && recorded.incomingChanges == 0) {
            append("No changes in the last sync.")
        } else {
            append(changes(recorded.outgoingChanges, "outgoing"))
            append(" · ")
            append(changes(recorded.incomingChanges, "incoming"))
        }
        if (recorded.mode != set.mode) append("\nRecorded in ${recorded.mode.label.lowercase(locale)} mode.")
    }
    return SyncLocalResultText("Last sync on this device: $completedAt", detail, completedAt)
}
