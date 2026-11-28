package com.smallthingz.centeralsync

internal fun NativeSyncScreen.bindDialogs() {
    val confirmation = foreground.accountConfirmation
    if (confirmation != null) {
        val controls = accountConfirmationControls(foreground, repository.busy.value || !controlsReady, pickerInFlight,
            owner::dismissAccountConfirmation)
        val cancel = { controls.dismiss?.invoke(); Unit }
        modal("confirm:${confirmation.expectedSet.id}:${confirmation.accountId}", "Confirm folder account",
            guarded = true, dismissible = controls.dismiss != null, cancel = cancel, content = {
                label("explanation", "This folder was saved before account ownership was recorded. Confirming allows this folder to sync with the account shown below. A sync already requested may then continue.")
                label("folder", confirmation.expectedSet.name, title = true)
                label("account", "Account ID: ${confirmation.accountId}", selectable = true)
                label("space", "Space ID: ${confirmation.expectedSet.id}", selectable = true)
                label("uri", "Folder URI: ${confirmation.expectedSet.treeUri}", selectable = true)
                if (changing || !confirmation.matches(snapshot)) label("stale",
                    "The folder or current account changed. Close this confirmation and review the current folder.", error = true)
                this@bindDialogs.error?.let { label("error", it, error = true) }
                if (busy) progress()
            }, actions = {
                actions("account", SyncAction("Cancel", controls.dismiss != null, click = cancel),
                    SyncAction("Confirm account", controls.confirmEnabled) {
                        if (!busy && this@bindDialogs.foreground.accountConfirmation == confirmation && confirmation.matches(snapshot))
                            owner.submit(SyncForegroundAction.ConfirmAccount(confirmation.expectedSet, confirmation.accountId))
                    })
            })
        return
    }
    snapshot.sharingReview?.takeIf { it.expectedSet.accountId == snapshot.accountId && !changing }?.let {
        bindSharingReview(it)
        return
    }
    when (val route = draft.route) {
        is SyncDialogRoute.Add -> addDialog(route)
        is SyncDialogRoute.Setup -> {
            val item = snapshot.available.singleOrNull { it.id == route.item.id && it.accountId == route.item.accountId }
            if (route.generation != generation || (snapshot.accountId != null && snapshot.accountId != route.item.accountId) ||
                (snapshot.providerGeneration != null && route.provider != snapshot.providerGeneration) ||
                (item != null && item.canWrite != route.item.canWrite) || snapshot.sets.any { it.id == route.item.id } ||
                (snapshot.availableAccessCurrent && item == null)) closeRoute()
            else if (item != null) setupDialog(route, item)
            else retireDialog()
        }
        is SyncDialogRoute.Mode -> {
            val set = snapshot.sets.singleOrNull { it.id == route.setId && it.accountId == route.account && it.mode == route.original }
            if (set == null) { retireMissingFolderDialog(); return }
            val allowed = !busy && set.accountId != null && set.accountId == snapshot.accountId
            modal("mode:${set.id}", "Sync mode for ${set.name}", folderRoute = route, cancel = ::closeRoute, content = {
                label("folder", "Folder: ${set.name}", selectable = true)
                modeSelector(draft.selectedMode, allowed) { draft.selectedMode = it; this@bindDialogs.invalidate() }
                label("mode-hint", "Changing mode keeps your files and saved sync history. Publishing still requires write access.")
            }, actions = {
                actions("mode", SyncAction("Cancel", click = ::closeRoute), SyncAction("Save mode", allowed) {
                    if (owner.submit(SyncForegroundAction.SetMode(set, draft.selectedMode))) closeRoute()
                })
            })
        }
        is SyncDialogRoute.Sharing -> {
            val set = snapshot.sets.singleOrNull { it.id == route.setId && it.accountId == route.account }
            if (set == null) retireMissingFolderDialog() else bindSharingOptions(set)
        }
        null -> retireDialog()
    }
}

private fun NativeSyncScreen.retireMissingFolderDialog() {
    if (snapshot.accountId == null || changing || refreshing) retireDialog() else closeRoute()
}

private fun NativeSyncScreen.addDialog(add: SyncDialogRoute.Add) {
    val screen = this
    val same = add.account == snapshot.accountId
    val allowed = canChoose && same
    val pickerOwnsDraft = pickerPending || pickerInFlight || foreground.preparingFolderSelection ||
        foreground.pickerLaunchRequest != null
    if (pickerOwnsDraft) draft.nameLockedForPicker = true
    else if (!refreshing) draft.nameLockedForPicker = false
    // Keep a submitted Name locked until its completion reaches this presentation.
    // An unrelated refresh never starts this lock or interrupts local editing.
    val nameEditable = controlsReady && same && !snapshot.accountId.isNullOrBlank() &&
        !draft.nameLockedForPicker
    fun groupsReady() = draft.groups.isEmpty() || snapshot.sharingProjectionAvailable
    val invalidName = syncSpaceNameError(draft.name.trim())
    if (snapshot.accountId != null && !same) draft.editingAccount = null
    modal("add:${add.account}", "New sync space", folderRoute = add, cancel = ::dismissFolderDraft, content = {
        if (failedLaunch) {
            action("retry-picker", "Retry folder chooser", !busy) { owner.retryPickerLaunch() }
            action("cancel-picker", "Cancel folder selection", !refreshing, click = ::cancelPicker)
        }
        if (!same) label("changed", "The current account changed or is unavailable. Close this dialog and retry discovery before choosing a folder.", error = true)
        screen.error?.let { label("error", it, error = true) }
        val nameField = retain("name-field") { SyncNameField(theme, draft, screen::folderNameInput, screen::invalidate) }
        field = nameField
        nameField.bind(nameEditable, invalidName)
        label("account", "Account ID: ${add.account}", selectable = true)
        modeSelector(draft.selectedMode, allowed, allowReceiveOnly = false) {
            draft.selectedMode = it
            screen.invalidate()
        }
        label("linked", "Your linked devices · always")
        if (same) {
            snapshot.groups.forEach { group ->
                val checked = group.id in draft.groups
                toggle(group.id, group.name, group.id, checked, allowed && (group.canShareNewSpace || checked)) { selected ->
                    if (canChoose && add.account == snapshot.accountId && (!selected || group.canShareNewSpace)) {
                        if (selected) draft.groups.add(group.id) else draft.groups.remove(group.id)
                        screen.invalidate()
                    }
                }
                if (!group.canShareNewSpace) label("admin:${group.id}", "Sharing a new sync space requires group admin access.")
                label("id:${group.id}", "Group ID: ${group.id}", selectable = true)
            }
            unavailableFolderGroupControls(snapshot.groups, draft.groups, allowed) {
                draft.groups.remove(it)
                screen.invalidate()
            }.forEach { control ->
                toggle(control.id, "Unavailable group", control.id, true, control.remove != null) {
                    if (!it) control.remove?.invoke()
                }
                label("missing:${control.id}", "Uncheck this group to create a new sync space. Choosing an already attached folder keeps its name and sharing settings.")
                label("id:${control.id}", "Group ID: ${control.id}", selectable = true)
            }
        }
    }, actions = {
        actions("create", SyncAction(draftDismissLabel(), click = ::dismissFolderDraft),
            SyncAction("Choose folder", allowed && invalidName == null && groupsReady()) {
                if (draft.route == add && groupsReady() && syncSpaceNameError(draft.name.trim()) == null)
                    choose(PendingFolderOperation(draft.name, draft.groups.toSet(), null, add.account, draft.selectedMode))
            })
    })
}

private fun NativeSyncScreen.draftDismissLabel() =
    if (pickerPending && !requiresFolderDraftCancellation(foreground)) "Close" else "Cancel"

private fun NativeSyncScreen.setupDialog(route: SyncDialogRoute.Setup, item: AvailableSet) {
    val screen = this
    val name = item.name.ifBlank { "Unnamed folder" }
    val confirmed = confirmedAvailableFolderWriteAccess(item, snapshot.accountId, controlsReady && snapshot.availableAccessCurrent)
    val allowed = canChoose && confirmed != null
    modal("setup:${item.accountId}:${item.id}", "Set up folder · $name", folderRoute = route, cancel = ::dismissFolderDraft, content = {
        if (failedLaunch) action("retry-picker", "Retry folder chooser", !busy) { owner.retryPickerLaunch() }
        if (pickerPending) action("cancel-picker", "Cancel folder selection", !refreshing, click = ::cancelPicker)
        screen.error?.let { label("error", it, error = true) }
        if (confirmed == null) label("unconfirmed", "Folder access is unconfirmed. Close setup and use Refresh and sync.")
        modeSelector(draft.selectedMode, allowed, canPublish = confirmed) {
            draft.selectedMode = it
            draft.optionModes.putString(optionKey(item), it.wireName)
            screen.invalidate()
        }
        action("details", if (draft.setupDetails) "Hide folder details" else "Folder details",
            description = "Folder details for $name", expanded = draft.setupDetails) {
            draft.setupDetails = !draft.setupDetails
            screen.invalidate()
        }
        if (draft.setupDetails) {
            label("name", name, selectable = true)
            label("space", "Space ID: ${item.id}", selectable = true)
            item.accountId?.let { label("account", "Account ID: $it", selectable = true) }
        }
    }, actions = {
        actions("choose", SyncAction(draftDismissLabel(), click = ::dismissFolderDraft),
            SyncAction("Choose local folder", allowed && (confirmed == true || !draft.selectedMode.publishes),
                "Choose local folder for $name") {
                if (route == draft.route && route.generation == generation &&
                    availableFolderSetupStillCurrent(item, draft.selectedMode, route.provider, snapshot))
                    choose(PendingFolderOperation(item.name, emptySet(), item, item.accountId, draft.selectedMode))
            })
    })
}
