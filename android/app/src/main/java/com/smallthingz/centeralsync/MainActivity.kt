package com.smallthingz.centeralsync

import android.net.Uri
import android.os.Bundle
import android.view.MotionEvent
import androidx.activity.ComponentActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.animation.AnimatedContent
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.consumeWindowInsets
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.ScrollState
import androidx.compose.foundation.focusable
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.relocation.BringIntoViewRequester
import androidx.compose.foundation.relocation.bringIntoViewRequester
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.Add
import androidx.compose.material.icons.rounded.Folder
import androidx.compose.material.icons.rounded.Sync
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.AlertDialogDefaults
import androidx.compose.material3.BasicAlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.Checkbox
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.ExtendedFloatingActionButton
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.ProvideTextStyle
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.Saver
import androidx.compose.runtime.saveable.listSaver
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.saveable.rememberSaveableStateHolder
import androidx.compose.runtime.setValue
import androidx.compose.runtime.withFrameNanos
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.drawBehind
import androidx.compose.foundation.focusGroup
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.input.InputMode
import androidx.compose.ui.input.key.KeyEventType
import androidx.compose.ui.input.key.onPreviewKeyEvent
import androidx.compose.ui.input.key.type
import androidx.compose.ui.input.pointer.motionEventSpy
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.layout.Layout
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalInputModeManager
import androidx.compose.ui.platform.LocalSoftwareKeyboardController
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.platform.LocalWindowInfo
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.semantics.testTagsAsResourceId
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.rememberTextMeasurer
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import androidx.lifecycle.ViewModelProvider
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.smallthingz.centeralsync.ui.theme.CenteralSyncTheme
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.text.DateFormat
import java.util.Date
import java.util.Locale

class MainActivity : ComponentActivity() {
    private val nameEditingRestoration = NameEditingRestoration()

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        nameEditingRestoration.restore(savedInstanceState)
        val owner = ViewModelProvider(this, SyncForegroundOwner.Factory(applicationContext))[SyncForegroundOwner::class.java]
        setContent { CenteralSyncTheme { Surface(Modifier.fillMaxSize()) { SyncRoot(owner, nameEditingRestoration) } } }
    }

    override fun onResume() {
        super.onResume()
        nameEditingRestoration.resume()
    }

    override fun onPause() {
        nameEditingRestoration.captureBeforePause()
        super.onPause()
    }

    override fun onSaveInstanceState(outState: Bundle) {
        nameEditingRestoration.save(outState)
        super.onSaveInstanceState(outState)
    }
}

internal data class NameEditingSnapshot(val account: String, val value: TextFieldValue? = null)

// Activity recreation owns this intent; access-screen recomposition must not restore old focus.
internal class NameEditingRestoration {
    var pendingEditing by mutableStateOf<NameEditingSnapshot?>(null)
        private set
    var snapshot: (() -> NameEditingSnapshot?)? = null
    private var pausedEditing: NameEditingSnapshot? = null
    private var pauseCaptured = false

    fun restore(state: Bundle?) {
        pendingEditing = null
        if (state == null) return
        val account = state.getString("new_space_name_editing_account") ?: return
        val text = state.getString("new_space_name_editing_text")
        val start = state.getInt("new_space_name_editing_selection_start")
        val end = state.getInt("new_space_name_editing_selection_end")
        val value = if (text != null &&
            state.containsKey("new_space_name_editing_selection_start") &&
            state.containsKey("new_space_name_editing_selection_end") &&
            start in 0..text.length && end in 0..text.length
        ) TextFieldValue(text, TextRange(start, end)) else null
        // Older saved state has only the account and can still restore editing focus.
        pendingEditing = NameEditingSnapshot(account, value)
    }

    fun resume() {
        pausedEditing = null
        pauseCaptured = false
    }

    fun captureBeforePause() {
        pausedEditing = pendingEditing ?: snapshot?.invoke()
        pauseCaptured = true
    }

    fun save(state: Bundle) {
        val editing = pendingEditing ?: if (pauseCaptured) pausedEditing else snapshot?.invoke()
        state.putString("new_space_name_editing_account", editing?.account)
        state.putString("new_space_name_editing_text", editing?.value?.text)
        state.putInt("new_space_name_editing_selection_start", editing?.value?.selection?.start ?: 0)
        state.putInt("new_space_name_editing_selection_end", editing?.value?.selection?.end ?: 0)
    }

    fun clear() {
        pendingEditing = null
        pausedEditing = null
        pauseCaptured = false
    }
}

// Accept an older Activity's String draft while saving new text and selection together.
private val NameDraftSaver = Saver<TextFieldValue, Any>(
    save = { value -> with(TextFieldValue.Saver) { save(value) } },
    restore = { saved -> if (saved is String) TextFieldValue(saved) else TextFieldValue.Saver.restore(saved) },
)

/** Presentation-only: false during the embedded visibility handoff, never an access grant. */
val LocalEmbeddedFilesControlsReady = androidx.compose.runtime.staticCompositionLocalOf { true }

@Composable
internal fun SyncRoot(
    owner: SyncForegroundOwner,
    nameEditingRestoration: NameEditingRestoration,
    embedded: Boolean = false,
    visible: Boolean = true,
    enabled: Boolean = true,
    expectedAccount: String? = null,
    accountGeneration: Long = 0,
    hostContent: (@Composable (@Composable ((@Composable () -> Unit)?) -> Unit) -> Unit)? = null,
) {
    val foreground by owner.state.collectAsStateWithLifecycle()
    val contentState = rememberSaveableStateHolder()
    val context = androidx.compose.ui.platform.LocalContext.current
    val prefs = remember { context.getSharedPreferences("sync", android.content.Context.MODE_PRIVATE) }
    val picker = remember { PendingFolderPicker(prefs) }
    val repository = remember { SyncRepository(context.applicationContext) }
    var recoveryInfo by remember { mutableStateOf<SyncInfoNotice?>(null) }
    var recoveryRevision by remember { mutableStateOf(0L) }
    val catalogRevision by repository.recoveryChanges.collectAsStateWithLifecycle()
    LaunchedEffect(repository, catalogRevision, recoveryRevision) {
        try {
            recoveryInfo = withContext(Dispatchers.IO) { repository.lastInfoNotice() }
        } catch (cancelled: CancellationException) { throw cancelled }
        catch (failure: Exception) {
            recoveryInfo = SyncInfoNotice(failure.message ?: "Could not load sync recovery information")
        }
    }
    val scope = rememberCoroutineScope()
    var pickerRevision by remember { mutableStateOf(0) }
    var pickerPending by remember { mutableStateOf(picker.hasPending()) }
    var pickerStoredError by remember { mutableStateOf(prefs.getString(PICKER_ERROR_KEY, null)) }
    var pickerError by remember { mutableStateOf<String?>(null) }
    var pickerWorkCount by remember { mutableStateOf(0) }
    var pickerGeneration by remember { mutableStateOf(0L) }
    val pickerWorking = pickerWorkCount != 0
    fun pickerChanged() {
        pickerPending = picker.hasPending()
        pickerStoredError = prefs.getString(PICKER_ERROR_KEY, null)
        if (!pickerPending && pickerStoredError == null) {
            // Settlement also invalidates older resume callbacks that could restore this warning.
            pickerGeneration++
            pickerError = null
        }
    }
    fun resumePicker() {
        // Queue every durable change. An older in-flight read must not drop a
        // result or cancellation received before its UI completion is delivered.
        val generation = ++pickerGeneration
        pickerWorkCount++
        scope.launch {
            try {
                val ready = repository.resumePendingFolderSelection()
                if (generation == pickerGeneration) {
                    if (ready) pickerRevision++
                    pickerError = null
                }
            } catch (cancelled: CancellationException) { throw cancelled }
            catch (failure: Exception) {
                if (generation == pickerGeneration) pickerError = failure.message ?: failure.toString()
            }
            finally { pickerPending = picker.hasPending(); pickerWorkCount-- }
        }
    }
    fun cancelPicker() {
        pickerGeneration++
        if (owner.cancelPreparedPicker()) {
            pickerChanged()
            return
        }
        try {
            picker.requestCancel()
            pickerChanged()
            resumePicker()
        } catch (failure: Exception) {
            pickerError = failure.message ?: failure.toString()
            pickerPending = picker.hasPending()
        }
    }
    val launcher = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocumentTree()) { uri ->
        if (uri == null) cancelPicker()
        else try {
            pickerGeneration++
            picker.receiveResult(uri)
            pickerChanged()
            resumePicker()
        } catch (failure: Exception) {
            pickerError = failure.message ?: failure.toString()
            pickerPending = picker.hasPending()
        }
    }
    val pendingLaunch = foreground.pickerLaunchRequest
    LaunchedEffect(pendingLaunch?.token, pendingLaunch?.failure, visible, enabled, expectedAccount, accountGeneration) {
        if (embedded) owner.embeddedContextChanged(expectedAccount, accountGeneration, visible, enabled)
        val request = pendingLaunch ?: return@LaunchedEffect
        if (request.failure != null || owner.state.value.pickerLaunchRequest != request) return@LaunchedEffect
        if (embedded && request.operation.accountId != expectedAccount) {
            owner.cancelPreparedPicker()
            return@LaunchedEffect
        }
        if (!visible || !enabled) return@LaunchedEffect
        try {
            // No suspension between launch and acknowledgment; a replacement
            // Activity can consume only an event that was not already launched.
            launcher.launch(null)
            owner.pickerLaunched(request.token)
        } catch (failure: Exception) {
            owner.pickerLaunchFailed(request.token, failure)
        }
    }
    // Resume a received/acquiring result even while Centeral permission is denied.
    LaunchedEffect(Unit) {
        if (picker.hasPending() || prefs.contains(PICKER_ERROR_KEY)) resumePicker()
    }
    DisposableEffect(prefs) {
        val listener = android.content.SharedPreferences.OnSharedPreferenceChangeListener { _, key ->
            if (key == "pending_folder_picker" || key == PICKER_ERROR_KEY) pickerChanged()
            if (key == "last_info" || key == "retained_backups" || key == "directory_backups" || key == "sets") {
                recoveryRevision++
            }
        }
        prefs.registerOnSharedPreferenceChangeListener(listener)
        onDispose { prefs.unregisterOnSharedPreferenceChangeListener(listener) }
    }
    val content: @Composable (() -> Unit, (@Composable () -> Unit)?) -> Unit = { refreshAccess, leadingControls ->
        contentState.SaveableStateProvider("sync-app") {
            SyncApp(repository, owner, nameEditingRestoration, recoveryInfo, pickerRevision, pickerPending, pickerError, pickerWorking, refreshAccess,
                cancelPicker = ::cancelPicker, pickerChanged = ::pickerChanged,
                embedded = embedded, expectedAccount = expectedAccount, expectedAccountGeneration = accountGeneration.takeIf { embedded }, enabled = enabled,
                leadingControls = leadingControls) { operation ->
                if (picker.hasPending() || pickerWorkCount != 0 || owner.state.value.busy || repository.busy.value) {
                    pickerChanged()
                    return@SyncApp
                }
                owner.prepareFolderSelection(operation)
            }
        }
    }
    if (embedded) {
        SideEffect {
            owner.embeddedContextChanged(expectedAccount, accountGeneration, visible, enabled)
        }
        LaunchedEffect(expectedAccount, visible, enabled) {
            if (visible && enabled && expectedAccount != null) schedulePeriodicSync(context)
        }
        val filesContent: @Composable ((@Composable () -> Unit)?) -> Unit = { leadingControls ->
            if (visible) content({ owner.embeddedContextChanged(expectedAccount, accountGeneration, visible, enabled) }, leadingControls)
            else androidx.compose.runtime.CompositionLocalProvider(LocalEmbeddedFilesControlsReady provides false) {
                leadingControls?.invoke() // Keep tabs mounted, but defer final-placement focus until Sync is visible.
            }
        }
        if (hostContent == null) filesContent(null) else hostContent(filesContent)
    } else {
        CenteralAccessGate(cancelFolderSelection = if (pickerPending) ::cancelPicker else null,
            folderSelectionError = listOfNotNull(pickerStoredError, pickerError).distinct()
                .takeIf { it.isNotEmpty() }?.joinToString("\n"), folderSelectionBusy = pickerWorking || foreground.busy,
            recoveryNotice = recoveryInfo, loadBackupDetails = repository::backupDetails,
            onAccessChanged = owner::accessChanged, content = { refreshAccess -> content(refreshAccess, null) })
    }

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
    val availableIds = groups.mapTo(HashSet()) { it.id }
    return selectedGroups.filterNot { it in availableIds }.sorted().map { id ->
        UnavailableFolderGroupControl(id, { onRemove(id) }.takeIf { canChooseNewFolder })
    }
}

@OptIn(ExperimentalMaterial3Api::class, ExperimentalLayoutApi::class)
@Composable
private fun SyncApp(repository: SyncRepository, owner: SyncForegroundOwner, nameEditingRestoration: NameEditingRestoration, recoveryInfo: SyncInfoNotice?,
    pickerRevision: Int, pickerPending: Boolean, pickerError: String?,
    pickerWorking: Boolean, refreshAccess: () -> Unit, cancelPicker: () -> Unit, pickerChanged: () -> Unit,
    embedded: Boolean = false, expectedAccount: String? = null, expectedAccountGeneration: Long? = null, enabled: Boolean = true,
    leadingControls: (@Composable () -> Unit)? = null,
    launchPicker: (PendingFolderOperation) -> Unit) {
    val foreground by owner.state.collectAsStateWithLifecycle()
    val sets = foreground.snapshot.sets
    val detachedFolder = foreground.snapshot.detachedFolder
    val groups = foreground.snapshot.groups
    val available = foreground.snapshot.available
    val ownerBusy by repository.busy.collectAsStateWithLifecycle()
    val refreshing = foreground.busy || ownerBusy || pickerWorking
    val accountId = foreground.snapshot.accountId
    val accountChanging = embedded && (expectedAccount == null || accountId != expectedAccount)
    val busy = refreshing || accountChanging || !enabled
    val canChooseFolder = !busy && !pickerPending && !accountId.isNullOrBlank()
    val errors = foreground.snapshot.errors
    val info = recoveryInfo
    // Quiet history follows configured folders and available offers; recovery notices stay leading.
    val backupHistory = info?.takeIf { (sets.isNotEmpty() || available.isNotEmpty()) && it.backupCount != null }
    val reusedFolderSelection = foreground.snapshot.reusedFolderSelection
    var handledPickerToken by rememberSaveable { mutableStateOf<String?>(null) }
    var adding by rememberSaveable { mutableStateOf(false) }
    var addingAccountId by rememberSaveable { mutableStateOf<String?>(null) }
    var newFolderMode by rememberSaveable { mutableStateOf(SyncMode.SendReceive.wireName) }
    var name by rememberSaveable(stateSaver = NameDraftSaver) { mutableStateOf(TextFieldValue()) }
    var selectedGroups by rememberSaveable(
        stateSaver = listSaver<Set<String>, String>(save = { it.toList() }, restore = { it.toSet() }),
    ) { mutableStateOf(setOf<String>()) }

    val canChooseNewFolder = canChooseFolder && addingAccountId != null && addingAccountId == accountId
    val nameError = remember(name.text) { syncSpaceNameError(name.text.trim()) }
    val failedPickerLaunch = foreground.pickerLaunchRequest?.failure != null
    fun closeAdding() {
        nameEditingRestoration.clear()
        closeSyncFolderDraft(owner, cancelPicker) { adding = false }
    }
    fun beginAdding() {
        if (!canChooseFolder) return
        nameEditingRestoration.clear()
        addingAccountId = accountId
        adding = true
        name = TextFieldValue()
        selectedGroups = emptySet()
        newFolderMode = SyncMode.SendReceive.wireName
    }
    fun chooseFolder(operation: PendingFolderOperation) {
        try { launchPicker(operation) }
        catch (failure: Exception) {
            owner.reportLocalFailure(failure)
            refreshAccess()
        }
    }
    LaunchedEffect(pickerRevision) { if (pickerRevision > 0) owner.pickerReady() }
    LaunchedEffect(foreground.completionRevision) {
        if (foreground.completionRevision > 0) refreshAccess()
    }
    LaunchedEffect(foreground.pickerCompletionToken) {
        val token = foreground.pickerCompletionToken
        if (token != null && token != handledPickerToken) {
            handledPickerToken = token
            adding = false
            pickerChanged()
        }
    }

    val error = (errors + listOfNotNull(pickerError)).distinct().takeIf { it.isNotEmpty() }?.joinToString("\n")
    val reviewFolders = if (sets.size >= 2 && enabled && !accountChanging && !pickerPending && !pickerWorking &&
        pickerError == null && foreground.pickerLaunchRequest == null && !foreground.preparingFolderSelection)
        foreground.snapshot.foldersNeedingReview() else null
    var showReview by remember(accountId, expectedAccount, expectedAccountGeneration, foreground.snapshot.providerGeneration) {
        mutableStateOf(false)
    }
    LaunchedEffect(reviewFolders == null) { if (reviewFolders == null) showReview = false }
    val filteredFolders = reviewFolders?.takeIf { showReview }
    val reviewToggleFocus = remember { FocusRequester() }
    val inputMode = LocalInputModeManager.current
    val window = LocalWindowInfo.current
    var focusedAttachedId by remember { mutableStateOf<String?>(null) }
    val filteredIds = filteredFolders?.map { it.id }
    val focusedBeforeChange = focusedAttachedId
    LaunchedEffect(filteredIds) {
        // Capture the old focused row before the lazy list removes it.
        if (filteredIds != null && focusedBeforeChange != null && focusedBeforeChange !in filteredIds &&
            (focusedAttachedId == null || focusedAttachedId == focusedBeforeChange) &&
            window.isWindowFocused && inputMode.inputMode == InputMode.Keyboard) reviewToggleFocus.requestFocus()
    }
    // A saved attachment can reach the preferences listener before picker cleanup returns.
    val attachedIds = sets.mapTo(HashSet()) { it.id }
    val availableToAttach = available.filterNot { it.id in attachedIds }
    val availableAccessKnown = !accountChanging && enabled && foreground.snapshot.availableAccessCurrent
    val availableSharingKnown = !accountChanging && enabled && foreground.snapshot.sharingProjectionAvailable
    val preferAvailableSetup = embedded && sets.isEmpty() && canChooseFolder && error == null &&
        availableToAttach.any { confirmedAvailableFolderWriteAccess(it, accountId, availableAccessKnown) != null }
    var folderInputRevision by remember { mutableStateOf(0L) }
    var folderFabHeightPx by remember { mutableStateOf(0) }
    val folderFabHeight = with(LocalDensity.current) {
        if (folderFabHeightPx > 0) folderFabHeightPx.toDp() else 56.dp
    }
    // Keep the scroll viewport above the FAB so focused actions are fully visible.
    val folderFabBottomPadding = if (!embedded && canChooseFolder) folderFabHeight + 16.dp else 0.dp

    SyncWorkspaceLayout(
        embedded = embedded,
        refreshing = refreshing,
        refreshEnabled = enabled && !refreshing,
        canChooseFolder = canChooseFolder,
        onRefresh = { owner.submit(SyncForegroundAction.RefreshAndSync) },
        onAdd = ::beginAdding,
        onFabHeight = { folderFabHeightPx = it },
        leadingControls = leadingControls,
        secondaryAdd = preferAvailableSetup,
    ) { padding ->
        // The dialog handles its own IME insets; keep the background list viewport stable.
        BoxWithConstraints(Modifier.padding(padding).consumeWindowInsets(padding).fillMaxSize()
            .motionEventSpy { event ->
                if (event.actionMasked == MotionEvent.ACTION_DOWN || event.actionMasked == MotionEvent.ACTION_SCROLL) {
                    folderInputRevision++
                }
            }
            .onPreviewKeyEvent { event ->
                if (event.type == KeyEventType.KeyDown) folderInputRevision++
                false
            }) {
            val feedbackMaxHeight = maxHeight / 3
            Column(Modifier.fillMaxSize()) {
                if (error != null || failedPickerLaunch || pickerPending || reusedFolderSelection != null || detachedFolder != null) {
                    val feedbackScroll = key(error, failedPickerLaunch, pickerPending, reusedFolderSelection, detachedFolder) { rememberScrollState() }
                    Column(
                        Modifier.fillMaxWidth().heightIn(max = feedbackMaxHeight)
                            .focusIndicatedVerticalScroll(feedbackScroll)
                            .semantics { liveRegion = LiveRegionMode.Polite }
                            .padding(horizontal = if (embedded) 0.dp else 16.dp),
                        verticalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        if (failedPickerLaunch) {
                            TextButton(onClick = { owner.retryPickerLaunch() }, enabled = !busy) { Text("Retry folder chooser") }
                        }
                        if (pickerPending) {
                            TextButton(onClick = cancelPicker, enabled = !refreshing) { Text("Cancel folder selection") }
                        }
                        detachedFolder?.let { removed -> Text("Detached local folder: ${removed.name}") }
                        error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
                        reusedFolderSelection?.let { existing ->
                            Text("Already attached as ${existing.name}. Its existing folder, name, and sharing settings were kept.")
                            SyncSpaceIdentity(existing.id)
                            SelectionContainer(modifier = Modifier.selectionFocusIndicator()) {
                                Text("Folder: ${runCatching { folderRootLabel(existing.treeUri) }.getOrDefault(existing.treeUri)}",
                                    style = MaterialTheme.typography.bodySmall)
                            }
                        }
                    }
                }
                if (reviewFolders != null) {
                    // Keep this target attached even when focus is far down the folder list.
                    TextButton(onClick = { showReview = !showReview }, modifier = Modifier
                        .padding(horizontal = if (embedded) 0.dp else 16.dp)
                        .heightIn(min = 48.dp).focusRequester(reviewToggleFocus)) {
                        Text(if (filteredFolders == null) "Show folders needing review" else "Show all folders")
                    }
                }
                AnimatedContent(sets.isEmpty() && availableToAttach.isEmpty(),
                    modifier = Modifier.weight(1f), label = "sync-content") { empty ->
                    if (empty) EmptyState(Modifier.padding(bottom = folderFabBottomPadding), info, busy, canChooseFolder,
                        showRefresh = !embedded,
                        loadBackupDetails = repository::backupDetails,
                        onRetry = { owner.submit(SyncForegroundAction.RefreshAndSync) }, onAdd = ::beginAdding)
                    else LazyColumn(
                        modifier = Modifier.fillMaxSize().padding(bottom = folderFabBottomPadding),
                        contentPadding = PaddingValues(horizontal = if (embedded) 0.dp else 16.dp, vertical = 16.dp),
                        verticalArrangement = Arrangement.spacedBy(12.dp),
                    ) {
                        if (!embedded) item { TextButton(onClick = { owner.submit(SyncForegroundAction.RefreshAndSync) }, enabled = !busy) { Text("Refresh and sync") } }
                        info?.takeUnless { it === backupHistory }?.let {
                            item(key = "sync-info") { SyncInfoMessage(it, repository::backupDetails) }
                        }
                        if (!preferAvailableSetup) item(key = "configured-folders-heading") {
                            if (sets.isEmpty() && availableToAttach.isNotEmpty() && !accountId.isNullOrBlank() &&
                                !busy && !pickerPending && error == null) {
                                Text("No folders set up here.", style = MaterialTheme.typography.bodyMedium,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant)
                            } else Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                                Text("On this device", style = MaterialTheme.typography.titleLarge)
                                if (sets.isEmpty()) Text("No folders set up here. Choose an available folder or add one.",
                                    style = MaterialTheme.typography.bodyMedium,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant)
                            }
                        }
                        if (filteredFolders?.isEmpty() == true) item(key = "configured-folders-review-empty") {
                            Text("No folders need review.", color = MaterialTheme.colorScheme.onSurfaceVariant)
                        }
                        items(filteredFolders ?: sets, key = { "attached:${it.id}" }) { set ->
                            SyncSetCard(set, busy, accountId.takeUnless { accountChanging }, groups,
                                foreground.snapshot.sharingProjectionAvailable,
                                foreground.snapshot.localResults[set.id] ?: SyncLocalResultView.NotRecorded,
                                activity = foreground.snapshot.folderActivity?.takeIf { activity ->
                                    enabled && !accountChanging && activity.set == set &&
                                        (!embedded || activity.accountGeneration == expectedAccountGeneration)
                                },
                                allowCompactSharing = enabled && !accountChanging && error == null,
                                completedViews = foreground.snapshot.completedViews[set.id] ?: NativeCompletedDetails.Unavailable,
                                onRefreshCompletedPeers = { owner.submit(SyncForegroundAction.RefreshCompletedPeers(set)) },
                                onCheckCompletedPeer = { target -> owner.submit(SyncForegroundAction.CheckCompletedPeer(set, target)) },
                                onRefreshSharing = { owner.submit(SyncForegroundAction.RefreshSharing) }, onSync = {
                                owner.submit(SyncForegroundAction.SyncOne(set.id))
                            }, onConfirmAccount = {
                                owner.requestAccountConfirmation(set)
                            }, onRemove = {
                                owner.submit(SyncForegroundAction.Remove(set.id))
                            }, onEnabledChange = { enabled ->
                                owner.submit(SyncForegroundAction.SetEnabled(set, enabled))
                            }, onModeChange = { mode ->
                                owner.submit(SyncForegroundAction.SetMode(set, mode))
                            }, onReviewSharing = { group, revoke ->
                                owner.submit(SyncForegroundAction.ReviewGroupSharing(set, group, revoke))
                            }, modifier = Modifier.onFocusChanged { focus ->
                                if (focus.hasFocus) focusedAttachedId = set.id
                                else if (focusedAttachedId == set.id) focusedAttachedId = null
                            }.focusGroup())
                        }
                        if (availableToAttach.isNotEmpty()) {
                            item(key = "available-folders-heading") {
                                Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                                    Text("Available folders", style = MaterialTheme.typography.titleLarge)
                                    Text("Choose a local location to sync these shared folders.",
                                        style = MaterialTheme.typography.bodyMedium,
                                        color = MaterialTheme.colorScheme.onSurfaceVariant)
                                }
                            }
                            items(availableToAttach, key = { "available:${it.id}" }) { item ->
                                val folderName = item.name.ifBlank { "Unnamed folder" }
                                val confirmedWriteAccess = confirmedAvailableFolderWriteAccess(item, accountId, availableAccessKnown)
                                var attachMode by rememberSaveable(item.id, item.accountId, item.canWrite) {
                                    mutableStateOf((if (item.canWrite == false) SyncMode.ReceiveOnly else SyncMode.SendReceive).wireName)
                                }
                                var setupExpanded by rememberSaveable(item.id, item.accountId, item.canWrite,
                                    accountId, expectedAccount, foreground.snapshot.providerGeneration) { mutableStateOf(false) }
                                val setupFocus = remember(item.id, item.accountId, item.canWrite,
                                    accountId, expectedAccount, foreground.snapshot.providerGeneration) { FocusRequester() }
                                val setupVisibility = remember(item.id, item.accountId, item.canWrite,
                                    accountId, expectedAccount, foreground.snapshot.providerGeneration) { BringIntoViewRequester() }
                                var setupReturnInputRevision by remember(item.id, item.accountId, item.canWrite,
                                    accountId, expectedAccount, foreground.snapshot.providerGeneration) { mutableStateOf<Long?>(null) }
                                val parentWindow = LocalWindowInfo.current
                                val inputModeManager = LocalInputModeManager.current
                                val setupEnabled = canChooseFolder && confirmedWriteAccess != null
                                val currentSetupEnabled by rememberUpdatedState(setupEnabled)
                                LaunchedEffect(setupReturnInputRevision, setupExpanded, parentWindow.isWindowFocused,
                                    setupEnabled, folderInputRevision, error) {
                                    val returnRevision = setupReturnInputRevision ?: return@LaunchedEffect
                                    if (setupExpanded || !setupEnabled || returnRevision != folderInputRevision) {
                                        setupReturnInputRevision = null
                                        return@LaunchedEffect
                                    }
                                    if (!parentWindow.isWindowFocused) return@LaunchedEffect
                                    // Error feedback and catalog updates may have moved the original row.
                                    // Wait for its current parent layout, then restore only this dismissed draft.
                                    withFrameNanos { }
                                    if (setupReturnInputRevision != returnRevision || setupExpanded ||
                                        folderInputRevision != returnRevision || !currentSetupEnabled) {
                                        setupReturnInputRevision = null
                                        return@LaunchedEffect
                                    }
                                    if (!parentWindow.isWindowFocused) return@LaunchedEffect
                                    val focusRestored = setupFocus.requestFocus()
                                    if (!focusRestored && inputModeManager.inputMode != InputMode.Touch) {
                                        // Do not force keyboard mode or retry a rejected keyboard focus request.
                                        setupReturnInputRevision = null
                                        return@LaunchedEffect
                                    }
                                    // Touch-mode buttons may reject focus; visibility still returns to this row.
                                    setupVisibility.bringIntoView()
                                    setupReturnInputRevision = null
                                }
                                Card(Modifier.fillMaxWidth(),
                                    colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow)) {
                                    Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                                        Text(folderName, style = MaterialTheme.typography.titleMedium)
                                        Text("Not set up here", style = MaterialTheme.typography.labelMedium,
                                            color = MaterialTheme.colorScheme.onSurfaceVariant)
                                        Text(availableFolderAccessLabel(item, accountId, availableAccessKnown),
                                            style = MaterialTheme.typography.bodySmall)
                                        Text(availableFolderSharingOverview(item, groups, accountId, availableSharingKnown),
                                            style = MaterialTheme.typography.bodySmall,
                                            color = MaterialTheme.colorScheme.onSurfaceVariant)
                                        if (item.accountId != accountId) {
                                            Text("Switch to this folder's account and refresh before choosing a local folder.",
                                                style = MaterialTheme.typography.bodySmall)
                                        } else if (confirmedWriteAccess == null) {
                                            Text("Refresh and sync to confirm access before setting up this folder.",
                                                style = MaterialTheme.typography.bodySmall)
                                        }
                                        SyncIdentityDetails(item.id, item.accountId, folderName,
                                            accountLabel = "Access account ID",
                                            detailsContent = { AvailableFolderSharingDetails(item, groups, accountId, availableSharingKnown) }) {
                                            Button(
                                                onClick = {
                                                    setupReturnInputRevision = null
                                                    setupExpanded = !setupExpanded
                                                },
                                                enabled = setupEnabled,
                                                modifier = Modifier.heightIn(min = 48.dp)
                                                    .focusRequester(setupFocus).bringIntoViewRequester(setupVisibility)
                                                    .testTag("sync:available:${item.accountId.orEmpty()}:${item.id}:setup").semantics {
                                                    testTagsAsResourceId = true
                                                    contentDescription = "Set up folder $folderName"
                                                    stateDescription = if (setupExpanded) "Expanded" else "Collapsed"
                                                },
                                            ) { Text(if (setupExpanded) "Hide setup" else "Set up folder") }
                                        }
                                        if (setupExpanded) {
                                            AvailableFolderSetupDialog(
                                                item = item,
                                                mode = SyncMode.entries.single { it.wireName == attachMode },
                                                chooseEnabled = setupEnabled, confirmedWriteAccess = confirmedWriteAccess,
                                                error = error, pickerPending = pickerPending,
                                                failedPickerLaunch = failedPickerLaunch,
                                                retryEnabled = !busy, cancelPickerEnabled = !refreshing,
                                                dismissLabel = if (pickerPending && !requiresFolderDraftCancellation(foreground)) "Close" else "Cancel",
                                                onModeChange = { attachMode = it.wireName },
                                                onRetryPicker = { owner.retryPickerLaunch() }, onCancelPicker = cancelPicker,
                                                onDismiss = {
                                                    closeSyncFolderDraft(owner, cancelPicker) {
                                                        setupExpanded = false
                                                        setupReturnInputRevision = folderInputRevision
                                                    }
                                                },
                                                onChoose = {
                                                    val mode = SyncMode.entries.single { it.wireName == attachMode }
                                                    if (availableFolderSetupStillCurrent(item, mode, foreground.snapshot.providerGeneration,
                                                            owner.state.value.snapshot)) {
                                                        chooseFolder(PendingFolderOperation(item.name, emptySet(), item, item.accountId, mode))
                                                    }
                                                },
                                            )
                                        }
                                    }
                                }
                            }
                        }
                        backupHistory?.let {
                            item(key = "sync-info") { SyncInfoMessage(it, repository::backupDetails) }
                        }
                    }
                }
            }
        }
    }

    foreground.snapshot.sharingReview?.takeIf { it.expectedSet.accountId == accountId && !accountChanging }?.let { review ->
        SyncSharingDialog(review,
            enabled = !busy && !pickerPending && sets.any { it == review.expectedSet } &&
                foreground.snapshot.providerGeneration == review.providerGeneration,
            dismissEnabled = !ownerBusy,
            dismiss = { owner.dismissSharingReview(review.id) },
            apply = { owner.submit(SyncForegroundAction.ApplySharing(review)) })
    }

    if (adding) BasicAlertDialog(
        modifier = Modifier.safeDrawingPadding().imePadding(),
        properties = DialogProperties(decorFitsSystemWindows = false),
        onDismissRequest = ::closeAdding,
    ) {
        Surface(
            modifier = Modifier.fillMaxWidth(),
            shape = AlertDialogDefaults.shape,
            color = AlertDialogDefaults.containerColor,
            contentColor = AlertDialogDefaults.textContentColor,
            tonalElevation = AlertDialogDefaults.TonalElevation,
        ) {
            ProvideTextStyle(MaterialTheme.typography.bodyMedium) {
                val accountChanged = addingAccountId == null || addingAccountId != accountId
                val nameFieldRequester = remember { BringIntoViewRequester() }
                var nameFieldFocused by remember { mutableStateOf(false) }
                val nameFocusRequester = remember { FocusRequester() }
                val dialogView = LocalView.current
                val windowFocused = LocalWindowInfo.current.isWindowFocused
                val keyboard = LocalSoftwareKeyboardController.current
                val currentEditingSnapshot by rememberUpdatedState<() -> NameEditingSnapshot?> {
                    if (canChooseNewFolder && nameFieldFocused &&
                        ViewCompat.getRootWindowInsets(dialogView)?.isVisible(WindowInsetsCompat.Type.ime()) == true
                    ) addingAccountId?.let { NameEditingSnapshot(it, name.copy(composition = null)) } else null
                }
                DisposableEffect(nameEditingRestoration, dialogView) {
                    val snapshot = { currentEditingSnapshot() }
                    nameEditingRestoration.snapshot = snapshot
                    onDispose {
                        if (nameEditingRestoration.snapshot === snapshot) {
                            nameEditingRestoration.snapshot = null
                            nameEditingRestoration.clear()
                        }
                    }
                }
                val pendingNameEditing = nameEditingRestoration.pendingEditing
                LaunchedEffect(pendingNameEditing, addingAccountId, accountId, canChooseNewFolder, windowFocused) {
                    if (pendingNameEditing == null || nameEditingRestoration.pendingEditing != pendingNameEditing) return@LaunchedEffect
                    val savedValue = pendingNameEditing.value
                    if (addingAccountId != pendingNameEditing.account ||
                        (!accountId.isNullOrBlank() && accountId != pendingNameEditing.account) ||
                        (savedValue != null && savedValue.text != name.text)
                    ) {
                        nameEditingRestoration.clear()
                    } else if (canChooseNewFolder && windowFocused && nameFocusRequester.requestFocus()) {
                        // Losing focus during recreation may collapse the saved draft's selection.
                        if (savedValue != null) name = name.copy(selection = savedValue.selection)
                        nameEditingRestoration.clear()
                        keyboard?.show()
                    }
                }
                LaunchedEffect(nameFieldFocused) {
                    // Keep the floating label and outline visible when focus returns to Name.
                    if (nameFieldFocused) nameFieldRequester.bringIntoView()
                }
                // Keep fields and actions at natural height inside one bounded scroll viewport.
                Column(
                    Modifier
                        .onPreviewKeyEvent {
                            if (it.type == KeyEventType.KeyDown) nameEditingRestoration.clear()
                            false
                        }
                        .motionEventSpy {
                            if (it.actionMasked == MotionEvent.ACTION_DOWN || it.actionMasked == MotionEvent.ACTION_SCROLL) {
                                nameEditingRestoration.clear()
                            }
                        }
                        .focusIndicatedVerticalScroll(rememberScrollState()).padding(24.dp),
                    verticalArrangement = Arrangement.spacedBy(16.dp),
                ) {
                    Text("New sync space", style = MaterialTheme.typography.headlineSmall,
                        color = AlertDialogDefaults.titleContentColor)
                    if (error != null || failedPickerLaunch || accountChanged) {
                        Column(
                            Modifier.fillMaxWidth().semantics { liveRegion = LiveRegionMode.Polite },
                            verticalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            if (failedPickerLaunch) {
                                TextButton(onClick = { owner.retryPickerLaunch() }, enabled = !busy) { Text("Retry folder chooser") }
                                TextButton(onClick = cancelPicker, enabled = !refreshing) { Text("Cancel folder selection") }
                            }
                            if (accountChanged) {
                                Text("The current account changed or is unavailable. Close this dialog and retry discovery before choosing a folder.",
                                    color = MaterialTheme.colorScheme.error)
                            }
                            error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
                        }
                    }
                    Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                        OutlinedTextField(
                            modifier = Modifier.focusRequester(nameFocusRequester).bringIntoViewRequester(nameFieldRequester)
                                .onFocusChanged { nameFieldFocused = it.isFocused },
                            value = name,
                            onValueChange = { if (canChooseNewFolder) name = it },
                            enabled = canChooseNewFolder,
                            label = { Text("Name (optional)") },
                            isError = nameError != null,
                            supportingText = if (nameError != null) { { Text(nameError) } } else null,
                            singleLine = true,
                        )
                        addingAccountId?.let { SyncAccountIdentity(it) }
                        SyncModeSelector(SyncMode.entries.single { it.wireName == newFolderMode }, canChooseNewFolder,
                            allowReceiveOnly = false, onChange = { newFolderMode = it.wireName })
                        Text("Your linked devices · always", style = MaterialTheme.typography.bodyMedium)
                        if (addingAccountId == accountId) groups.forEach { group ->
                            Row(verticalAlignment = Alignment.CenterVertically) {
                                Checkbox(
                                    modifier = Modifier.semantics { contentDescription = "${group.name}, group ID ${group.id}" },
                                    checked = group.id in selectedGroups,
                                    enabled = canChooseNewFolder && (group.canShareNewSpace || group.id in selectedGroups),
                                    onCheckedChange = { checked ->
                                        if (canChooseNewFolder && (!checked || group.canShareNewSpace)) {
                                            selectedGroups = if (checked) selectedGroups + group.id
                                            else selectedGroups - group.id
                                        }
                                    },
                                )
                                Column(Modifier.weight(1f)) {
                                    Text(group.name)
                                    if (!group.canShareNewSpace) {
                                        Text("Sharing a new sync space requires group admin access.",
                                            style = MaterialTheme.typography.bodySmall,
                                            color = MaterialTheme.colorScheme.onSurfaceVariant)
                                    }
                                    SelectionContainer(modifier = Modifier.fillMaxWidth().selectionFocusIndicator()) {
                                        Text(
                                            "Group ID: ${group.id}",
                                            modifier = Modifier.fillMaxWidth(),
                                            style = MaterialTheme.typography.bodySmall,
                                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                                        )
                                    }
                                }
                            }
                        }
                        if (addingAccountId == accountId) {
                            val unavailableGroups = unavailableFolderGroupControls(
                                groups, selectedGroups, canChooseNewFolder,
                            ) { id -> selectedGroups = selectedGroups - id }
                            unavailableGroups.forEach { control ->
                                key("unavailable-sync-group", control.id) {
                                    Row(verticalAlignment = Alignment.CenterVertically) {
                                        Checkbox(
                                            modifier = Modifier.semantics {
                                                contentDescription = "Unavailable group, group ID ${control.id}"
                                            },
                                            checked = true,
                                            enabled = control.remove != null,
                                            onCheckedChange = { checked -> if (!checked) control.remove?.invoke() },
                                        )
                                        Column(Modifier.weight(1f)) {
                                            Text("Unavailable group")
                                            Text("Uncheck this group to create a new sync space. Choosing an already attached folder keeps its name and sharing settings.",
                                                style = MaterialTheme.typography.bodySmall,
                                                color = MaterialTheme.colorScheme.onSurfaceVariant)
                                            SelectionContainer(modifier = Modifier.fillMaxWidth().selectionFocusIndicator()) {
                                                Text("Group ID: ${control.id}", modifier = Modifier.fillMaxWidth(),
                                                    style = MaterialTheme.typography.bodySmall,
                                                    color = MaterialTheme.colorScheme.onSurfaceVariant)
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    FlowRow(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.spacedBy(8.dp, Alignment.End),
                        verticalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        TextButton(onClick = ::closeAdding) { Text(if (pickerPending && !requiresFolderDraftCancellation(foreground)) "Close" else "Cancel") }
                        Button(onClick = {
                            if (canChooseNewFolder && nameError == null) chooseFolder(PendingFolderOperation(name.text, selectedGroups,
                                null, addingAccountId, SyncMode.entries.single { it.wireName == newFolderMode }))
                        }, enabled = canChooseNewFolder && nameError == null) {
                            Text("Choose folder")
                        }
                    }
                }
            }
        }
    }

    foreground.accountConfirmation?.let { confirmation ->
        val current = !accountChanging && confirmation.matches(foreground.snapshot)
        val controls = accountConfirmationControls(foreground, ownerBusy || accountChanging || !enabled, pickerWorking,
            owner::dismissAccountConfirmation)
        AlertDialog(
            onDismissRequest = { controls.dismiss?.invoke() },
            title = { Text("Confirm folder account") },
            text = {
                Column(Modifier.verticalScroll(rememberScrollState()),
                    verticalArrangement = Arrangement.spacedBy(12.dp)) {
                    Text("This folder was saved before account ownership was recorded. Confirming allows this folder to sync with the account shown below. A sync already requested may then continue.")
                    Text(confirmation.expectedSet.name, style = MaterialTheme.typography.titleMedium)
                    SyncAccountIdentity(confirmation.accountId)
                    SyncSpaceIdentity(confirmation.expectedSet.id)
                    SelectionContainer(modifier = Modifier.selectionFocusIndicator()) { Text("Folder URI: ${confirmation.expectedSet.treeUri}",
                        modifier = Modifier.fillMaxWidth(), style = MaterialTheme.typography.bodySmall) }
                    if (!current) Text("The folder or current account changed. Close this confirmation and review the current folder.",
                        color = MaterialTheme.colorScheme.error,
                        modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite })
                    error?.let { Text(it, color = MaterialTheme.colorScheme.error,
                        modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite }) }
                    if (busy) LinearProgressIndicator(Modifier.fillMaxWidth())
                }
            },
            confirmButton = {
                Button(enabled = controls.confirmEnabled, onClick = {
                    owner.submit(SyncForegroundAction.ConfirmAccount(confirmation.expectedSet, confirmation.accountId))
                }) { Text("Confirm account") }
            },
            dismissButton = {
                TextButton(enabled = controls.dismiss != null, onClick = { controls.dismiss?.invoke() }) { Text("Cancel") }
            },
        )
    }
}

@OptIn(ExperimentalMaterial3Api::class, ExperimentalLayoutApi::class)
@Composable
internal fun SyncWorkspaceLayout(
    embedded: Boolean,
    refreshing: Boolean,
    refreshEnabled: Boolean,
    canChooseFolder: Boolean,
    onRefresh: () -> Unit,
    onAdd: () -> Unit,
    onFabHeight: (Int) -> Unit,
    leadingControls: (@Composable () -> Unit)? = null,
    secondaryAdd: Boolean = false,
    content: @Composable (PaddingValues) -> Unit,
) {
    if (embedded) {
        Column(Modifier.fillMaxSize()) {
            val actions: @Composable () -> Unit = {
              FlowRow(Modifier.fillMaxWidth().padding(vertical = 4.dp),
                horizontalArrangement = Arrangement.spacedBy(8.dp, Alignment.End),
                verticalArrangement = Arrangement.spacedBy(8.dp)) {
                TextButton(modifier = Modifier.heightIn(min = 48.dp), onClick = onRefresh, enabled = refreshEnabled) {
                    Icon(Icons.Rounded.Sync, null)
                    Text("Refresh and sync")
                }
                // Keep Refresh in place while discovery changes folder admission.
                Button(modifier = Modifier.heightIn(min = 48.dp), onClick = onAdd, enabled = canChooseFolder,
                    colors = if (secondaryAdd) ButtonDefaults.outlinedButtonColors(contentColor = MaterialTheme.colorScheme.primary)
                        else ButtonDefaults.buttonColors(),
                    border = if (secondaryAdd) BorderStroke(1.dp, MaterialTheme.colorScheme.outline) else null,
                ) {
                    Icon(Icons.Rounded.Add, null)
                    Text("Add folder")
                }
              }
            }
            if (leadingControls == null) actions() else {
                val landscape = LocalConfiguration.current.orientation == android.content.res.Configuration.ORIENTATION_LANDSCAPE
                val standardText = LocalDensity.current.fontScale <= 1f
                Layout(content = {
                    Box { leadingControls() }
                    Box { actions() }
                }, modifier = Modifier.fillMaxWidth()) { children, constraints ->
                    val gap = 8.dp.roundToPx()
                    val leadingWidth = children[0].maxIntrinsicWidth(androidx.compose.ui.unit.Constraints.Infinity)
                    val actionWidth = children[1].maxIntrinsicWidth(androidx.compose.ui.unit.Constraints.Infinity)
                    // Intrinsics include full labels, padding and target minimums; never compose probes.
                    val inline = landscape && standardText && constraints.hasBoundedWidth &&
                        leadingWidth.toLong() + actionWidth.toLong() + gap <= constraints.maxWidth.toLong()
                    val leading = children[0].measure(constraints.copy(minWidth = 0, minHeight = 0,
                        maxWidth = if (inline) leadingWidth else constraints.maxWidth))
                    val trailing = children[1].measure(constraints.copy(minWidth = 0, minHeight = 0,
                        maxWidth = if (inline) actionWidth else constraints.maxWidth))
                    val height = if (inline) maxOf(leading.height, trailing.height) else leading.height + trailing.height
                    layout(constraints.maxWidth, height) {
                        leading.placeRelative(0, if (inline) (height - leading.height) / 2 else 0)
                        trailing.placeRelative(if (inline) constraints.maxWidth - trailing.width else 0,
                            if (inline) (height - trailing.height) / 2 else leading.height)
                    }
                }
            }
            if (refreshing) {
                Text("Updating folder sync…", style = MaterialTheme.typography.bodySmall,
                    modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
                    color = MaterialTheme.colorScheme.onSurfaceVariant)
                LinearProgressIndicator(Modifier.fillMaxWidth())
            }
            Box(Modifier.weight(1f)) { content(PaddingValues()) }
        }
    } else {
        Scaffold(
            topBar = {
                Column {
                    TopAppBar(
                        title = {
                            Row(verticalAlignment = Alignment.CenterVertically) {
                                Icon(Icons.Rounded.Folder, null, tint = MaterialTheme.colorScheme.primary)
                                Text("  ${BuildConfig.APP_DISPLAY_NAME}", fontWeight = FontWeight.SemiBold)
                            }
                        },
                        actions = {
                            IconButton(onClick = onRefresh, enabled = refreshEnabled) {
                                Icon(Icons.Rounded.Sync, "Refresh and sync")
                            }
                        },
                        colors = TopAppBarDefaults.topAppBarColors(containerColor = MaterialTheme.colorScheme.surfaceContainer),
                    )
                    if (refreshing) {
                        Text("Updating folder sync…", style = MaterialTheme.typography.bodySmall,
                            modifier = Modifier.padding(horizontal = 16.dp).semantics { liveRegion = LiveRegionMode.Polite },
                            color = MaterialTheme.colorScheme.onSurfaceVariant)
                        LinearProgressIndicator(Modifier.fillMaxWidth())
                    }
                }
            },
            floatingActionButton = {
                if (canChooseFolder) ExtendedFloatingActionButton(
                    modifier = Modifier.onSizeChanged { onFabHeight(it.height) }
                        .semantics { contentDescription = "Add folder" },
                    onClick = onAdd,
                    icon = { Icon(Icons.Rounded.Add, null) },
                    text = { Text("Folder") },
                )
            },
            content = content,
        )
    }
}

@Composable
private fun Modifier.selectionFocusIndicator(): Modifier {
    var focused by remember { mutableStateOf(false) }
    // SelectionContainer appends its existing focus target after this observer.
    return this.onFocusChanged { focused = it.isFocused }.focusIndicator(focused)
}

@Composable
private fun Modifier.focusIndicatedVerticalScroll(state: ScrollState): Modifier {
    var focused by remember { mutableStateOf(false) }
    // Paint the viewport, then observe the explicit target after the scroll modifier.
    return this.focusIndicator(focused).verticalScroll(state)
        .onFocusChanged { focused = it.isFocused }.focusable()
}

@Composable
private fun Modifier.focusIndicator(focused: Boolean): Modifier {
    val color = MaterialTheme.colorScheme.primary
    return this.drawBehind {
        if (focused) {
            drawRect(color.copy(alpha = 0.12f))
            val width = 2.dp.toPx()
            val inset = width / 2
            drawRect(
                color = color,
                topLeft = Offset(inset, inset),
                size = Size((size.width - width).coerceAtLeast(0f), (size.height - width).coerceAtLeast(0f)),
                style = Stroke(width),
            )
        }
    }
}

@Composable
private fun SyncSpaceIdentity(id: String) {
    SelectionContainer(modifier = Modifier.fillMaxWidth().selectionFocusIndicator()) {
        Text(
            "Space ID: $id",
            modifier = Modifier.fillMaxWidth(),
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

@Composable
private fun SyncAccountIdentity(id: String, label: String = "Account ID") {
    SelectionContainer(modifier = Modifier.fillMaxWidth().selectionFocusIndicator()) {
        Text("$label: $id", modifier = Modifier.fillMaxWidth(),
            style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
    }
}

@Composable
private fun AvailableFolderSharingDetails(item: AvailableSet, groups: List<Group>, accountId: String?, contextKnown: Boolean) {
    Text(availableFolderSharingSummary(item, groups, accountId, contextKnown),
        style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
    availableFolderSharingGroups(item, groups, accountId, contextKnown).forEach { (group, status) ->
        SelectionContainer(Modifier.fillMaxWidth().selectionFocusIndicator()) {
            Text("Group: ${group.name.ifBlank { "Unnamed group" }}", modifier = Modifier.fillMaxWidth(),
                style = MaterialTheme.typography.bodyMedium)
        }
        Text(status, style = MaterialTheme.typography.labelMedium)
        SelectionContainer(Modifier.fillMaxWidth().selectionFocusIndicator()) {
            Text("Group ID: ${group.id}", modifier = Modifier.fillMaxWidth(),
                style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class, ExperimentalLayoutApi::class)
@Composable
private fun AvailableFolderSetupDialog(
    item: AvailableSet, mode: SyncMode, chooseEnabled: Boolean, confirmedWriteAccess: Boolean?, error: String?,
    pickerPending: Boolean, failedPickerLaunch: Boolean, retryEnabled: Boolean,
    cancelPickerEnabled: Boolean, dismissLabel: String,
    onModeChange: (SyncMode) -> Unit, onRetryPicker: () -> Unit, onCancelPicker: () -> Unit,
    onDismiss: () -> Unit, onChoose: () -> Unit,
) {
    val folderName = item.name.ifBlank { "Unnamed folder" }
    val compactHeading = LocalConfiguration.current.screenHeightDp <= 480
    // Read the parent window before Dialog introduces its own wrap-content measurement probe.
    val availableHeight = with(LocalDensity.current) { LocalWindowInfo.current.containerSize.height.toDp() }
    BasicAlertDialog(
        onDismissRequest = onDismiss,
        modifier = Modifier.heightIn(max = availableHeight).safeDrawingPadding().imePadding()
            .padding(horizontal = 16.dp, vertical = 8.dp)
            .widthIn(max = 560.dp).fillMaxWidth(),
        properties = DialogProperties(decorFitsSystemWindows = false, usePlatformDefaultWidth = false),
    ) {
        Surface(Modifier.fillMaxWidth(), shape = AlertDialogDefaults.shape,
            color = AlertDialogDefaults.containerColor, contentColor = AlertDialogDefaults.textContentColor,
            tonalElevation = AlertDialogDefaults.TonalElevation) {
            BoxWithConstraints {
                // Narrow dialogs keep the chooser in the body so large mode text still has room.
                val keepChooseVisible = maxWidth >= 480.dp
                val chooseFolder: @Composable () -> Unit = {
                    Button(onClick = onChoose, enabled = chooseEnabled,
                        modifier = (if (keepChooseVisible) Modifier else Modifier.fillMaxWidth())
                            .heightIn(min = 48.dp)
                            .testTag("sync:setup:${item.accountId.orEmpty()}:${item.id}:choose").semantics {
                                testTagsAsResourceId = true
                                contentDescription = "Choose local folder for $folderName"
                            }) { Text("Choose local folder") }
                }
                Column(Modifier.fillMaxWidth().padding(20.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                    Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                        Text("Set up folder", style = MaterialTheme.typography.labelLarge)
                        Text(folderName, style = MaterialTheme.typography.titleLarge,
                            maxLines = if (compactHeading) 1 else 2, overflow = TextOverflow.Ellipsis)
                    }
                    HorizontalDivider()
                    // Keep selected context and cancellation visible while mode/details content scrolls.
                    Column(Modifier.weight(1f, fill = false).fillMaxWidth()
                        .focusIndicatedVerticalScroll(rememberScrollState()),
                        verticalArrangement = Arrangement.spacedBy(12.dp)) {
                        if (error != null || failedPickerLaunch || pickerPending) {
                            Column(Modifier.fillMaxWidth().semantics { liveRegion = LiveRegionMode.Polite },
                                verticalArrangement = Arrangement.spacedBy(8.dp)) {
                                if (failedPickerLaunch) {
                                    TextButton(onClick = onRetryPicker, enabled = retryEnabled) { Text("Retry folder chooser") }
                                }
                                if (pickerPending) {
                                    TextButton(onClick = onCancelPicker, enabled = cancelPickerEnabled) { Text("Cancel folder selection") }
                                }
                                error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
                            }
                        }
                        if (confirmedWriteAccess == null) {
                            Text("Folder access is unconfirmed. Close setup and use Refresh and sync.",
                                style = MaterialTheme.typography.bodySmall)
                        }
                        SyncModeSelector(mode, chooseEnabled, canPublish = confirmedWriteAccess, onChange = onModeChange)
                        SyncIdentityDetails(item.id, item.accountId, folderName, showFullName = true) {}
                        if (!keepChooseVisible) chooseFolder()
                    }
                    HorizontalDivider()
                    FlowRow(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(8.dp),
                        verticalArrangement = Arrangement.spacedBy(4.dp)) {
                        if (keepChooseVisible) chooseFolder()
                        TextButton(onClick = onDismiss,
                            modifier = (if (keepChooseVisible) Modifier else Modifier.fillMaxWidth()).heightIn(min = 48.dp)) {
                            Text(dismissLabel)
                        }
                    }
                }
            }
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun SyncIdentityDetails(spaceId: String, accountId: String?, folderName: String, showFullName: Boolean = false,
    accountLabel: String = "Account ID",
    detailsContent: @Composable () -> Unit = {},
    setupAction: @Composable () -> Unit) {
    var expanded by remember(spaceId, accountId) { mutableStateOf(false) }
    Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(4.dp)) {
        FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            setupAction()
            TextButton(onClick = { expanded = !expanded }, modifier = Modifier.heightIn(min = 48.dp)
                .testTag("sync:${if (showFullName) "setup" else "available"}:${accountId.orEmpty()}:$spaceId:details").semantics {
                testTagsAsResourceId = true
                contentDescription = "Folder details for $folderName"
                stateDescription = if (expanded) "Expanded" else "Collapsed"
            }) {
                Text(if (expanded) "Hide folder details" else "Folder details")
            }
        }
        if (expanded) {
            if (showFullName) {
                SelectionContainer(Modifier.fillMaxWidth().selectionFocusIndicator()) {
                    Text(folderName, modifier = Modifier.fillMaxWidth(), style = MaterialTheme.typography.bodyMedium)
                }
            }
            SyncSpaceIdentity(spaceId)
            accountId?.let { SyncAccountIdentity(it, accountLabel) }
            detailsContent()
        }
    }
}

internal fun syncConflictHistory(set: SyncSet, locale: Locale): String? {
    if (set.lastConflictCount <= 0 || set.lastConflictMs <= 0) return null
    val dateTime = DateFormat.getDateTimeInstance(DateFormat.SHORT, DateFormat.SHORT, locale)
        .format(Date(set.lastConflictMs))
    val conflicts = if (set.lastConflictCount == 1) "1 conflict" else set.lastConflictCount.toString() + " conflicts"
    return "Last conflict resolution: $dateTime\n$conflicts resolved automatically."
}

private data class SyncLocalResultText(val heading: String, val detail: String? = null, val recordedTime: String? = null) {
    val fullText: String get() = detail?.let { "$heading\n$it" } ?: heading
}

private fun syncLocalResultText(set: SyncSet, view: SyncLocalResultView, locale: Locale): SyncLocalResultText {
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

@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun SyncSetCard(set: SyncSet, busy: Boolean, currentAccountId: String?,
    groups: List<Group>, sharingKnown: Boolean, localResult: SyncLocalResultView, activity: SyncFolderActivity?, onRefreshSharing: () -> Unit,
    onSync: () -> Unit, onConfirmAccount: () -> Unit, onRemove: () -> Unit, onModeChange: (SyncMode) -> Boolean,
    onEnabledChange: (Boolean) -> Boolean,
    onReviewSharing: (String, Boolean) -> Unit,
    completedViews: NativeCompletedDetails = NativeCompletedDetails.Unavailable,
    onRefreshCompletedPeers: () -> Unit = {}, onCheckCompletedPeer: (NativeFolderPeerTarget) -> Unit = {},
    modifier: Modifier = Modifier, allowCompactSharing: Boolean = false) {
    val locale = LocalConfiguration.current.locales[0] ?: Locale.ROOT
    val folderLabel = remember(set.treeUri) {
        runCatching { "Folder: ${folderRootLabel(set.treeUri)}" }
            .getOrDefault("Folder location unavailable")
    }
    val resultText = syncLocalResultText(set, localResult, locale)
    var details by remember(set.id, set.accountId, set.treeUri, currentAccountId) { mutableStateOf(false) }
    val accountUnknown = set.accountId != null && currentAccountId.isNullOrBlank()
    val belongsToCurrentAccount = set.accountId != null && !accountUnknown && set.accountId == currentAccountId
    val localSyncTime = resultText.recordedTime.takeIf { activity == null && belongsToCurrentAccount }
    val recorded = (localResult as? SyncLocalResultView.Recorded)?.result
    val inlineNoChanges = localSyncTime != null && recorded != null && recorded.mode == set.mode &&
        recorded.outgoingChanges == 0 && recorded.incomingChanges == 0 && recorded.conflicts == 0 &&
        set.lastConflictCount == 0
    val compactGroups = if (allowCompactSharing && belongsToCurrentAccount && set.enabled && !busy &&
        activity == null && set.lastConflictCount == 0 &&
        localResult is SyncLocalResultView.Recorded && localResult.result.conflicts == 0) {
        completeConfiguredSharingGroups(set, groups, sharingKnown)
    } else null
    Card(
        modifier = modifier.fillMaxWidth(),
        shape = RoundedCornerShape(16.dp),
        colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainer,
            contentColor = MaterialTheme.colorScheme.onSurface),
        elevation = CardDefaults.cardElevation(defaultElevation = 1.dp),
    ) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Icon(Icons.Rounded.Folder, null, tint = MaterialTheme.colorScheme.primary)
                Column(Modifier.weight(1f).padding(start = 12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                    Text(set.name.ifBlank { "Unnamed folder" }, style = MaterialTheme.typography.titleMedium)
                    Text(folderLabel, style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant, maxLines = if (activity == null) 1 else 2, overflow = TextOverflow.Ellipsis)
                }
            }
            if (activity == null) {
                FlowRow(horizontalArrangement = Arrangement.spacedBy(12.dp),
                    verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    Text(if (set.enabled) "Automatic sync enabled" else "Paused on this device",
                        style = MaterialTheme.typography.titleSmall)
                    Text(set.mode.label, style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
            } else Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                Text("Syncing on this device", style = MaterialTheme.typography.titleSmall)
                activity.let {
                    Text(it.progress.summary(), style = MaterialTheme.typography.bodyMedium)
                    it.progress.currentFile?.let { file ->
                        // Full relative path wraps inside the existing scrollable folder list.
                        // Keep bytes separate so a long parent path cannot hide the observation.
                        Text(file.fileLabel(), style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant)
                        Text(file.payloadSummary(), style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant)
                    }
                }
                Text(set.mode.label, style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
            BoxWithConstraints(Modifier.fillMaxWidth()) {
                val resultStyle = MaterialTheme.typography.bodySmall
                val resultColor = MaterialTheme.colorScheme.onSurfaceVariant
                val stamp = localSyncTime?.let { "Last local sync: $it" }
                val inline = if (inlineNoChanges && stamp != null) {
                    val candidate = "$stamp · No changes"
                    val measured = rememberTextMeasurer().measure(candidate, style = resultStyle,
                        softWrap = false, maxLines = 1)
                    candidate.takeIf { measured.lineCount == 1 && !measured.hasVisualOverflow &&
                        measured.size.width <= constraints.maxWidth }
                } else null
                Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    (inline ?: stamp)?.let { Text(it, style = resultStyle, color = resultColor) }
                    if (set.accountId == null) {
                        Text("Account confirmation needed", style = MaterialTheme.typography.labelMedium)
                        Text("Confirm which account owns this folder before syncing.", style = MaterialTheme.typography.bodySmall)
                    } else if (!currentAccountId.isNullOrBlank() && !belongsToCurrentAccount) {
                        Text("Another account", style = MaterialTheme.typography.labelMedium)
                        Text("Switch to this folder's account and retry discovery before syncing.", style = MaterialTheme.typography.bodySmall)
                    }
                    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                        if (set.accountId == null) {
                            Button(onClick = onConfirmAccount, enabled = !busy && !currentAccountId.isNullOrBlank(),
                                modifier = Modifier.heightIn(min = 48.dp)) { Text("Confirm account") }
                        } else {
                            // Keep each action in its own stable focus slot as Pause becomes Resume.
                            Button(onClick = onSync, enabled = !busy && set.enabled && belongsToCurrentAccount,
                                colors = if (set.enabled) ButtonDefaults.buttonColors() else ButtonDefaults.textButtonColors(),
                                elevation = if (set.enabled) ButtonDefaults.buttonElevation() else null,
                                modifier = Modifier.heightIn(min = 48.dp)) { Text("Sync now") }
                            Button(onClick = { onEnabledChange(!set.enabled) }, enabled = !busy && belongsToCurrentAccount,
                                colors = if (!set.enabled) ButtonDefaults.buttonColors() else ButtonDefaults.textButtonColors(),
                                elevation = if (!set.enabled) ButtonDefaults.buttonElevation() else null,
                                modifier = Modifier.heightIn(min = 48.dp)) { Text(if (set.enabled) "Pause" else "Resume") }
                        }
                    }
                    if (inline == null) {
                        Text(if (localSyncTime == null) resultText.fullText else checkNotNull(resultText.detail),
                            style = resultStyle, color = resultColor)
                    }
                }
            }
            syncConflictHistory(set, locale)?.let { history ->
                Text(history, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
            if (accountUnknown) {
                Text("Folder access hasn’t been verified.",
                    style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
            } else if (compactGroups == null) {
                Text(if (belongsToCurrentAccount) "Your linked devices can access this folder."
                    else "Access belongs to this folder's saved account.",
                    style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                Text(folderSharingOverview(set, groups, sharingKnown && belongsToCurrentAccount),
                    modifier = Modifier.fillMaxWidth(), style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant)
            } else {
                Text("Your linked devices have access · ${folderSharingSummary(set, groups, sharingKnown)}",
                    modifier = Modifier.fillMaxWidth(), style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
            TextButton(onClick = { details = !details }, modifier = Modifier.heightIn(min = 48.dp).semantics {
                stateDescription = if (details) "Expanded" else "Collapsed"
            }) { Text(if (belongsToCurrentAccount) {
                if (details) "Hide details & sharing" else "Details & sharing"
            } else {
                if (details) "Hide settings and details" else "Settings and details"
            }) }
            if (details) {
                HorizontalDivider()
                // Keep sharing in one stable slot ahead of the unchanged detail controls.
                if (!accountUnknown) Column(Modifier.fillMaxWidth()) {
                    SyncSharingButtons(set, groups, sharingKnown && belongsToCurrentAccount,
                        enabled = !busy && belongsToCurrentAccount, refresh = onRefreshSharing,
                        review = onReviewSharing, showSummary = false)
                }
                if (belongsToCurrentAccount) {
                    Text("This account", style = MaterialTheme.typography.labelMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
                if (localResult is SyncLocalResultView.Recorded) {
                    Text("Counts include removals; other devices may still need to sync.",
                        style = MaterialTheme.typography.bodySmall)
                }
                SelectionContainer(modifier = Modifier.fillMaxWidth().selectionFocusIndicator()) {
                    Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                        Text(folderLabel, modifier = Modifier.fillMaxWidth(), style = MaterialTheme.typography.bodySmall)
                        Text("Folder URI: ${set.treeUri}", modifier = Modifier.fillMaxWidth(), style = MaterialTheme.typography.bodySmall)
                    }
                }
                if (!compactGroups.isNullOrEmpty()) {
                    Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                        Text("Groups with access", style = MaterialTheme.typography.titleSmall)
                        compactGroups.take(2).forEach { group ->
                            Text(group.name.ifBlank { "Unnamed group" }, style = MaterialTheme.typography.bodySmall)
                        }
                        if (compactGroups.size > 2) {
                            Text("${compactGroups.size - 2} more in Manage sharing", style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant)
                        }
                    }
                }
                NativeCompletedViewsDetails(if (belongsToCurrentAccount && activity == null) completedViews else NativeCompletedDetails.Unavailable,
                    enabled = belongsToCurrentAccount && !busy && activity == null,
                    refresh = onRefreshCompletedPeers, check = onCheckCompletedPeer)
                SyncSpaceIdentity(set.id)
                set.accountId?.let { SyncAccountIdentity(it) }
                SyncModeButton(set, enabled = !busy && belongsToCurrentAccount, onSave = onModeChange)
                HorizontalDivider()
                TextButton(onClick = onRemove, enabled = !busy, modifier = Modifier.heightIn(min = 48.dp),
                    colors = ButtonDefaults.textButtonColors(contentColor = MaterialTheme.colorScheme.error)) {
                    Text("Remove from this device")
                }
                Text("Your files stay in this folder.", style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
        }
    }
}

@Composable
internal fun NativeCompletedViewsDetails(details: NativeCompletedDetails, enabled: Boolean = false,
    refresh: () -> Unit = {}, check: (NativeFolderPeerTarget) -> Unit = {}) {
    var selected by remember(details.targets) { mutableStateOf<NativeFolderPeerTarget?>(null) }
    Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(4.dp)) {
        Text("Completed syncs", style = MaterialTheme.typography.titleSmall)
        val now = android.os.SystemClock.elapsedRealtime()
        val local = details.local
        if (local != null && details.localCompletedAtElapsedMs != null) {
            Text("This device: ${local.mode.label} · last completed sync age when shown: ${completedViewAge(now, details.localCompletedAtElapsedMs).removeSuffix(" ago")}",
                style = MaterialTheme.typography.bodySmall)
        }
        TextButton(onClick = refresh, enabled = enabled, modifier = Modifier.heightIn(min = 48.dp)) { Text("Refresh devices") }
        details.targets.forEach { target ->
            TextButton(onClick = { selected = target }, enabled = enabled,
                shape = MaterialTheme.shapes.medium,
                modifier = Modifier.fillMaxWidth().heightIn(min = 48.dp).semantics { this.selected = selected == target }) {
                Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                    Text("Account: ${target.accountPublicKey}", style = MaterialTheme.typography.bodySmall)
                    Text("Device: ${target.deviceId}", style = MaterialTheme.typography.bodySmall)
                    if (selected == target) Text("Selected", style = MaterialTheme.typography.labelMedium)
                }
            }
        }
        Button(onClick = { selected?.let(check) }, enabled = enabled && selected in details.targets,
            modifier = Modifier.heightIn(min = 48.dp)) { Text("Check device") }
        if (details.peers.isEmpty() && details.targets.isNotEmpty() && enabled) {
            Text("Use Check device to request a sync report.", style = MaterialTheme.typography.bodySmall)
        }
        details.peers.forEach { peer ->
            Text(peer.displayName.ifBlank { "Device" }, style = MaterialTheme.typography.labelLarge)
            val receiptAge = "Report age when shown: ${completedViewAge(now, peer.receivedAtElapsedMs).removeSuffix(" ago")}"
            val sampleAge = peer.runningSampleLabel
            if (sampleAge != null) {
                Text("Running when checked", style = MaterialTheme.typography.bodyMedium)
                Text(receiptAge, style = MaterialTheme.typography.bodySmall)
                peer.runningActionSampleLabel?.let { Text(it, style = MaterialTheme.typography.bodySmall) }
                Text(sampleAge, style = MaterialTheme.typography.bodySmall)
            }
            val comparison = nativeCompletedComparisonAt(details, peer, now)
            Text(comparison.label, style = MaterialTheme.typography.bodyMedium)
            if (comparison == NativeCompletedComparison.Unavailable && !peer.runningWhenChecked)
                Text("A comparison needs completed sync reports from both devices. A sync may still be running, or an app may not support reporting.", style = MaterialTheme.typography.bodySmall)
            peer.view?.let { view -> Text("Checked device: ${view.mode.label} · last completed sync age when reported: ${peer.ageAtPeerSnapshotMs / 1000}s",
                style = MaterialTheme.typography.bodySmall) }
            if (sampleAge == null) Text(receiptAge, style = MaterialTheme.typography.bodySmall)
        }
        if (details.peers.isNotEmpty()) Text("These results are from the last reported syncs. Files may have changed since then.",
            style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
    }
}

@Composable
internal fun SyncInfoMessage(info: SyncInfoNotice, loadBackupDetails: suspend () -> SyncBackupDetails) {
    if (info.catalogRevision != null) {
        CatalogBackupInfoMessage(info, loadBackupDetails)
        return
    }
    val count = info.backupCount
    if (count == null) {
        SelectionContainer(modifier = Modifier.selectionFocusIndicator()) {
            Text(info.text, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
        return
    }
    var expanded by rememberSaveable(info.text) { mutableStateOf(false) }
    Column(modifier = Modifier.fillMaxWidth()) {
        Text(
            "$count sync backup${if (count == 1) "" else "s"} retained.",
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        TextButton(
            onClick = { expanded = !expanded },
            modifier = Modifier.semantics { stateDescription = if (expanded) "Expanded" else "Collapsed" },
        ) {
            Text(if (expanded) "Hide backup details" else "Show backup details")
        }
        if (expanded) {
            SelectionContainer(modifier = Modifier.selectionFocusIndicator()) {
                Text(
                    info.text.substringAfter('\n'),
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }
    }
}

@Composable
private fun CatalogBackupInfoMessage(info: SyncInfoNotice, loadBackupDetails: suspend () -> SyncBackupDetails) {
    val loadDetails by rememberUpdatedState(loadBackupDetails)
    var expanded by rememberSaveable { mutableStateOf(false) }
    var requestVersion by remember { mutableStateOf(0L) }
    var details by remember { mutableStateOf<SyncBackupDetails?>(null) }
    var detailsError by remember { mutableStateOf<String?>(null) }
    var loading by remember { mutableStateOf(false) }
    LaunchedEffect(expanded, requestVersion) {
        if (!expanded) {
            details = null
            detailsError = null
            loading = false
            return@LaunchedEffect
        }
        val request = requestVersion
        loading = true
        detailsError = null
        try {
            val snapshot = loadDetails()
            if (expanded && requestVersion == request) {
                details = snapshot
                loading = false
            }
        } catch (cancelled: CancellationException) { throw cancelled }
        catch (_: Exception) {
            if (expanded && requestVersion == request) {
                detailsError = "Could not load backup details. Retry to view them."
                loading = false
            }
        }
    }
    Column(modifier = Modifier.fillMaxWidth()) {
        Text(info.text, color = MaterialTheme.colorScheme.onSurfaceVariant)
        TextButton(
            onClick = { expanded = !expanded; requestVersion++ },
            modifier = Modifier.semantics { stateDescription = if (expanded) "Expanded" else "Collapsed" },
        ) {
            Text(if (expanded) "Hide backup details" else "Show backup details")
        }
        if (expanded) {
            if (loading) {
                LinearProgressIndicator(modifier = Modifier.fillMaxWidth())
                Text("Loading backup details…", style = MaterialTheme.typography.bodySmall)
            }
            detailsError?.let { Text(it, color = MaterialTheme.colorScheme.error) }
            details?.let { snapshot ->
                Text(
                    "${snapshot.count} backup${if (snapshot.count == 1) "" else "s"} in this snapshot",
                    style = MaterialTheme.typography.labelMedium,
                )
                SelectionContainer(modifier = Modifier.selectionFocusIndicator()) {
                    Text(snapshot.text, style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
                if (snapshot.revision != info.catalogRevision) {
                    Text("New backup details are available. Refresh to view them.",
                        style = MaterialTheme.typography.bodySmall)
                }
            }
            TextButton(onClick = { requestVersion++ }, enabled = !loading) {
                Text(if (detailsError != null) "Retry backup details" else "Refresh details")
            }
        }
    }
}

@Composable
private fun EmptyState(modifier: Modifier, info: SyncInfoNotice?, busy: Boolean, canChooseFolder: Boolean,
    showRefresh: Boolean,
    loadBackupDetails: suspend () -> SyncBackupDetails,
    onRetry: () -> Unit, onAdd: () -> Unit) {
    Box(modifier.fillMaxSize().padding(28.dp), contentAlignment = Alignment.Center) {
        Column(modifier = Modifier.verticalScroll(rememberScrollState()),
            horizontalAlignment = Alignment.CenterHorizontally, verticalArrangement = Arrangement.spacedBy(12.dp)) {
            Icon(Icons.Rounded.Folder, null, tint = MaterialTheme.colorScheme.primary)
            Text("Choose what stays together", style = MaterialTheme.typography.headlineSmall)
            info?.let { SyncInfoMessage(it, loadBackupDetails) }
            if (showRefresh) TextButton(onClick = onRetry, enabled = !busy) { Text("Refresh and sync") }
            Button(onClick = onAdd, enabled = canChooseFolder) { Text("Add a folder") }
        }
    }
}
