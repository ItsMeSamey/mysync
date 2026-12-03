package com.smallthingz.centeralsync

import android.view.View

internal fun NativeSyncScreen.bindWorkspace(toolbar: SyncRows, feedback: SyncRows, list: SyncRows, bottom: SyncRows) {
    val screen = this
    val account = snapshot.accountId
    val refresh = { owner.submit(SyncForegroundAction.RefreshAndSync); Unit }
    val add = {
        if (canChoose && account != null && account == snapshot.accountId) {
            draft.beginAdd(account)
            invalidate()
        }
    }
    val sets = snapshot.sets
    val attached = sets.mapTo(HashSet()) { it.id }
    val offers = snapshot.available.filterNot { it.id in attached }
    val preferSetup = embedded && sets.isEmpty() && canChoose && error == null && offers.any {
        confirmedAvailableFolderWriteAccess(it, account, snapshot.availableAccessCurrent && controlsReady) != null
    }
    val review = if (sets.size >= 2 && controlsReady && !pickerPending && !pickerInFlight &&
        currentPickerError == null && foreground.pickerLaunchRequest == null && !foreground.preparingFolderSelection)
        snapshot.foldersNeedingReview() else null

    val focused = list.findFocus()
    embeddedActions?.bind(SyncAction("Refresh and sync", hostEnabled && !refreshing, click = refresh),
        SyncAction("Add folder", canChoose, click = add), primarySecond = !preferSetup)
    toolbar.update {
        if (!embedded) {
            label("app", BuildConfig.APP_DISPLAY_NAME, title = true)
            action("refresh", "Refresh and sync", !refreshing, click = refresh)
        }
        if (refreshing) {
            label("updating", "Updating folder sync…", live = true)
            progress()
        }
        if (review != null) action("review", if (reviewOnly) "Show all folders" else "Show folders needing review") {
            reviewOnly = !reviewOnly
            screen.invalidate()
        }.tag = "review-toggle"
    }
    bottom.update {
        if (!embedded && canChoose) action("add", "Add folder", recipe = theme.appearance.buttons.filled, click = add)
    }
    feedback.update {
        if (failedLaunch) action("retry-picker", "Retry folder chooser", !busy) { owner.retryPickerLaunch() }
        if (pickerPending) action("cancel-picker", "Cancel folder selection", !refreshing, click = ::cancelPicker)
        snapshot.detachedFolder?.let { label("detached", "Detached local folder: ${it.name}", live = true) }
        screen.error?.let { label("error", it, error = true) }
        snapshot.reusedFolderSelection?.let {
            label("reused", "Already attached as ${it.name}. Its existing folder, name, and sharing settings were kept.", live = true)
            label("reused-id", "Space ID: ${it.id}", selectable = true)
            label("reused-tree", "Folder: ${runCatching { folderRootLabel(it.treeUri) }.getOrDefault(it.treeUri)}", selectable = true)
        }
    }
    list.update {
        if (sets.isEmpty() && offers.isEmpty()) {
            card("empty") {
                label("empty-title", "Choose what stays together", title = true)
                backup.bind(this)
                if (!embedded) action("empty-refresh", "Refresh and sync", !busy, click = refresh)
                action("new", "Add a folder", canChoose, theme.appearance.buttons.filled, click = add)
            }
        } else {
            val history = backup.notice?.backupCount != null
            if (!history) backup.bind(this)
            if (!preferSetup) {
                if (sets.isEmpty() && canChoose && screen.error == null) label("no-sets", "No folders set up here.")
                else {
                    label("configured", "On this device", title = true)
                    if (sets.isEmpty()) label("no-sets", "No folders set up here. Choose an available folder or add one.")
                }
            }
            if (reviewOnly && review?.isEmpty() == true) label("no-review", "No folders need review.")
            (review.takeIf { reviewOnly } ?: sets).forEach { set ->
                card("attached:${set.accountId}:${set.id}") { screen.bindFolder(this, set) }
            }
            if (offers.isNotEmpty()) {
                label("available", "Available folders", title = true)
                label("available-hint", "Choose a local location to sync these shared folders.")
            }
            offers.forEach { item -> card("offer:${item.accountId}:${item.id}") { screen.bindOffer(this, item) } }
            if (history) backup.bind(this)
        }
        screen.bindAppearance(this)
    }
    if (reviewOnly && focused != null && !focused.isAttachedToWindow && !view.isInTouchMode) {
        toolbar.findViewWithTag<View>("review-toggle")?.requestFocus()
    }
}

internal fun NativeSyncScreen.optionKey(item: AvailableSet) = "${item.accountId}:${item.id}:${item.canWrite}"

private fun NativeSyncScreen.bindOffer(rows: SyncRows, item: AvailableSet) {
    val screen = this
    val account = snapshot.accountId
    val folderName = item.name.ifBlank { "Unnamed folder" }
    val accessKnown = controlsReady && snapshot.availableAccessCurrent
    val sharingKnown = controlsReady && snapshot.sharingProjectionAvailable
    val confirmed = confirmedAvailableFolderWriteAccess(item, account, accessKnown)
    val key = "offer:${item.accountId}:${item.id}"
    with(rows) {
        label("name", folderName, title = true)
        label("status", "Not set up here")
        label("access", availableFolderAccessLabel(item, account, accessKnown))
        label("sharing", availableFolderSharingOverview(item, snapshot.groups, account, sharingKnown))
        if (item.accountId != account) label("account-warning", "Switch to this folder's account and refresh before choosing a local folder.")
        else if (confirmed == null) label("access-warning", "Refresh and sync to confirm access before setting up this folder.")
        action("setup", "Set up folder", canChoose && confirmed != null, theme.appearance.buttons.filled,
            description = "Set up folder $folderName") {
            if (canChoose && item in snapshot.available) {
                draft.route = SyncDialogRoute.Setup(item, snapshot.providerGeneration, generation)
                draft.setupDetails = false
                draft.selectedMode = SyncMode.entries.singleOrNull { it.wireName == draft.optionModes.getString(optionKey(item)) }
                    ?: if (item.canWrite == false) SyncMode.ReceiveOnly else SyncMode.SendReceive
                screen.invalidate()
            }
        }.tag = "setup:${item.accountId}:${item.id}"
        val open = key in expanded
        action("details", if (open) "Hide folder details" else "Folder details",
            description = "Folder details for $folderName", expanded = open) {
            if (open) expanded.remove(key) else expanded.add(key)
            screen.invalidate()
        }
        if (open) {
            label("space", "Space ID: ${item.id}", selectable = true)
            item.accountId?.let { label("account", "Access account ID: $it", selectable = true) }
            label("sharing-details", availableFolderSharingSummary(item, snapshot.groups, account, sharingKnown))
            availableFolderSharingGroups(item, snapshot.groups, account, sharingKnown).forEach { (group, status) ->
                label("group:${group.id}", "Group: ${group.name.ifBlank { "Unnamed group" }}\n$status\nGroup ID: ${group.id}", selectable = true)
            }
        }
    }
}

private fun NativeSyncScreen.bindFolder(rows: SyncRows, set: SyncSet) {
    val screen = this
    val displayName = set.name.ifBlank { "Unnamed folder" }
    val account = snapshot.accountId.takeUnless { changing }
    val belongs = set.accountId != null && !account.isNullOrBlank() && account == set.accountId
    val unknown = set.accountId != null && account.isNullOrBlank()
    val activity = snapshot.folderActivity?.takeIf { controlsReady && it.set == set && (!embedded || it.accountGeneration == generation) }
    val result = snapshot.localResults[set.id] ?: SyncLocalResultView.NotRecorded
    val known = belongs && snapshot.sharingProjectionAvailable
    val groups = snapshot.groups
    val compact = if (controlsReady && error == null && belongs && set.enabled && !busy && activity == null &&
        set.lastConflictCount == 0 && result is SyncLocalResultView.Recorded && result.result.conflicts == 0)
        completeConfiguredSharingGroups(set, groups, known) else null
    val locale = rows.resources.configuration.locales[0] ?: java.util.Locale.ROOT
    val resultText = syncLocalResultText(set, result, locale)
    val location = runCatching { "Folder: ${folderRootLabel(set.treeUri)}" }.getOrDefault("Folder location unavailable")
    val key = "attached:${set.id}:${set.accountId}:${set.treeUri}"
    with(rows) {
        label("name", displayName, title = true)
        label("location", location, maxLines = if (activity == null) 1 else 2)
        if (activity == null) {
            label("enabled", if (set.enabled) "Automatic sync enabled" else "Paused on this device")
        } else {
            label("active", "Syncing on this device", title = true)
            label("phase", activity.progress.summary(), live = true)
            activity.progress.currentFile?.let { file ->
                label("file", file.fileLabel())
                label("bytes", file.payloadSummary())
            }
        }
        label("mode", set.mode.label)
        val stamp = resultText.recordedTime.takeIf { belongs && activity == null }?.let { "Last local sync: $it" }
        val stampLabel = stamp?.let { label("stamp", it, deferText = true) }
        if (set.accountId == null) {
            label("confirm-needed", "Account confirmation needed")
            label("confirm-hint", "Confirm which account owns this folder before syncing.")
            action("confirm", "Confirm account", !busy && !account.isNullOrBlank(), theme.appearance.buttons.filled) {
                owner.requestAccountConfirmation(set)
            }
        } else {
            if (!account.isNullOrBlank() && !belongs) {
                label("other", "Another account")
                label("switch", "Switch to this folder's account and retry discovery before syncing.")
            }
            actions("sync", SyncAction("Sync now", !busy && set.enabled && belongs,
                description = "Sync now: $displayName") {
                owner.submit(SyncForegroundAction.SyncOne(set.id))
            }, SyncAction(if (set.enabled) "Pause" else "Resume", !busy && belongs,
                description = "${if (set.enabled) "Pause" else "Resume"} sync for $displayName") {
                owner.submit(SyncForegroundAction.SetEnabled(set, !set.enabled))
            })
        }
        val detail = label("result", if (stamp == null) resultText.fullText else resultText.detail.orEmpty())
        val recorded = (result as? SyncLocalResultView.Recorded)?.result
        fitResult(stampLabel, stamp.orEmpty(), detail, recorded != null && recorded.mode == set.mode && recorded.outgoingChanges == 0 &&
            recorded.incomingChanges == 0 && recorded.conflicts == 0 && set.lastConflictCount == 0)
        syncConflictHistory(set, locale)?.let { label("conflicts", it) }
        if (unknown) label("unknown", "Folder access hasn’t been verified.")
        else if (compact == null) {
            label("devices", if (belongs) "Your linked devices can access this folder." else "Access belongs to this folder's saved account.")
            label("sharing", folderSharingOverview(set, groups, known))
        } else label("sharing", "Your linked devices have access · ${folderSharingSummary(set, groups, known)}")
        val open = key in expanded
        val heading = if (belongs) "Details & sharing" else "Settings and details"
        action("details", if (open) "Hide ${heading.lowercase(locale)}" else heading, expanded = open) {
            if (open) expanded.remove(key) else expanded.add(key)
            screen.invalidate()
        }
        if (open) {
            if (!unknown) action("sharing", "Manage sharing", !busy && belongs) {
                draft.route = SyncDialogRoute.Sharing(set.id, set.accountId)
                screen.invalidate()
            }
            if (belongs) label("owner", "This account")
            if (result is SyncLocalResultView.Recorded) label("counts", "Counts include removals; other devices may still need to sync.")
            label("full-location", location, selectable = true)
            label("uri", "Folder URI: ${set.treeUri}", selectable = true)
            if (!compact.isNullOrEmpty()) {
                label("groups", "Groups with access", title = true)
                compact.take(2).forEach { label("group:${it.id}", it.name.ifBlank { "Unnamed group" }) }
                if (compact.size > 2) label("more", "${compact.size - 2} more in Manage sharing")
            }
            screen.bindCompleted(this, set, if (belongs && activity == null) snapshot.completedViews[set.id]
                ?: NativeCompletedDetails.Unavailable else NativeCompletedDetails.Unavailable, belongs && !busy && activity == null)
            label("space", "Space ID: ${set.id}", selectable = true)
            set.accountId?.let { label("account", "Account ID: $it", selectable = true) }
            action("change-mode", "Sync mode: ${set.mode.label}", !busy && belongs) {
                draft.route = SyncDialogRoute.Mode(set.id, set.accountId, set.mode)
                draft.selectedMode = set.mode
                screen.invalidate()
            }
            action("remove", "Remove from this device", !busy, theme.appearance.buttons.destructiveText,
                revisionKey = set.copy(lastSyncMs = 0, lastConflictCount = 0, lastConflictMs = 0)) {
                owner.submit(SyncForegroundAction.Remove(set))
            }
            label("remove-hint", "Your files stay in this folder.")
        }
    }
}
