package com.smallthingz.centeralsync

import android.content.Context
import android.content.SharedPreferences
import android.graphics.Rect
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.View
import android.widget.LinearLayout
import androidx.activity.ComponentActivity
import androidx.activity.result.contract.ActivityResultContracts
import androidx.lifecycle.ViewModelProvider
import com.smallthingz.centeralsync.ui.theme.SyncAppearancePreference
import com.smallthingz.centeralsync.ui.theme.SyncTheme
import smallthingz.ui.components.NativeThemeMode
import smallthingz.ui.components.NativeChoice
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.collect
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

private const val WORKSPACE_INSET_DP = 12

internal class NativeSyncScreen(
    private val activity: ComponentActivity, val owner: SyncForegroundOwner, saved: Bundle?, val embedded: Boolean,
    private val appearance: SyncAppearancePreference? = null,
) : AutoCloseable {
    val theme = SyncTheme(activity).also { theme -> appearance?.let { theme.updateDark(it.dark) } }
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private val handler = Handler(Looper.getMainLooper())
    private var closed = false
    private var resumed = false
    private var bound = !embedded
    private var visible = !embedded
    private var enabled = true
    private var expectedAccount: String? = null
    var generation = 0L
        private set
    val draft = SyncDrafts(saved)
    private var pendingFolderScroll = draft.route?.let { route ->
        saved?.getInt("folder-body-y")?.takeIf { it > 0 }?.let { route to it }
    }
    private val prefs = activity.getSharedPreferences("sync", Context.MODE_PRIVATE)
    val repository = SyncRepository(activity.applicationContext)
    private val picker = PendingFolderPicker(prefs)
    private var pickerGeneration = 0L
    private var pickerWork = 0
    private var pickerError: String? = null
    val pickerPending get() = picker.hasPending()
    val pickerInFlight get() = pickerWork != 0
    val currentPickerError get() = pickerError
    val hostEnabled get() = enabled
    val foreground get() = owner.state.value
    val snapshot get() = foreground.snapshot
    val changing get() = embedded && (expectedAccount == null || expectedAccount != snapshot.accountId)
    val refreshing get() = foreground.busy || repository.busy.value || pickerWork != 0
    val busy get() = refreshing || changing || !enabled || !visible
    val canChoose get() = !busy && !pickerPending && !snapshot.accountId.isNullOrBlank()
    val controlsReady get() = enabled && visible && !changing
    val error get() = (snapshot.errors + listOfNotNull(pickerError)).distinct().takeIf { it.isNotEmpty() }?.joinToString("\n")
    val failedLaunch get() = foreground.pickerLaunchRequest?.failure != null
    private var lastCompletion = 0L
    private var scheduled = false

    private val gate = if (embedded) null else CenteralAccessGate(activity, ::accessChanged)
    private var launchedPreparation = saved?.getString("launched-preparation")
    private val tree = activity.activityResultRegistry.register(
        if (embedded) "centeral.files.tree" else "centeralsync.tree", activity,
        ActivityResultContracts.OpenDocumentTree(),
    ) { uri ->
        // The system result has no request payload. Only settle the exact durable intent
        // launched by this registry entry, including delivery to its replacement Activity.
        val preparation = launchedPreparation
        launchedPreparation = null
        try {
            if (preparation != null) synchronized(folderGrantLock) {
                if (picker.ownsPreparation(preparation)) {
                    if (uri == null) cancelPicker()
                    else {
                        pickerGeneration++
                        picker.receiveResult(uri)
                        pickerChanged()
                        resumePicker()
                    }
                }
            }
        } catch (failure: Exception) {
            pickerError = failure.message ?: failure.toString()
        } finally {
            invalidate()
        }
    }

    private val backupState = ViewModelProvider(activity).get(
        if (embedded) "centeral.embedded.files.backup" else "centeralsync.backup",
        SyncBackupState::class.java,
    )
    val backup = SyncBackupPresentation(repository, backupState, saved, ::invalidate)
    private var recoveryJob: Job? = null
    private val listener = SharedPreferences.OnSharedPreferenceChangeListener { _, key ->
        if (key == "pending_folder_picker" || key == PICKER_ERROR_KEY) pickerChanged()
        if (key in setOf("last_info", "retained_backups", "directory_backups", "sets")) loadRecovery()
    }
    private var inputRevision = 0L
    private data class SetupFocusReturn(val tag: String, val input: Long, val workspace: WorkspaceIdentity)
    private var returnFocus: SetupFocusReturn? = null
    private val setupFocusInput = SyncSetupFocusInput(::recordSetupInput)
    val view: LinearLayout = object : LinearLayout(activity) {
        override fun onAttachedToWindow() {
            super.onAttachedToWindow()
            invalidateScreen()
        }
        override fun onVisibilityAggregated(isVisible: Boolean) {
            super.onVisibilityAggregated(isVisible)
            if (isVisible && restoreScroll != null) invalidateScreen()
        }
        override fun onWindowFocusChanged(hasWindowFocus: Boolean) {
            super.onWindowFocusChanged(hasWindowFocus)
            if (hasWindowFocus && returnFocus != null) invalidateScreen()
        }
        override fun dispatchTouchEvent(event: MotionEvent): Boolean {
            if (event.actionMasked == MotionEvent.ACTION_DOWN) recordSetupInput()
            return super.dispatchTouchEvent(event)
        }
        override fun dispatchGenericMotionEvent(event: MotionEvent): Boolean {
            if (event.actionMasked == MotionEvent.ACTION_SCROLL) recordSetupInput()
            return super.dispatchGenericMotionEvent(event)
        }
        override fun dispatchKeyEvent(event: KeyEvent): Boolean {
            if (event.action == KeyEvent.ACTION_DOWN) recordSetupInput()
            return super.dispatchKeyEvent(event)
        }
    }.apply {
        orientation = LinearLayout.VERTICAL
        isFocusableInTouchMode = true
        if (Build.VERSION.SDK_INT >= 29) isForceDarkAllowed = false
        visibility = if (visible) View.VISIBLE else View.GONE
    }

    private val backdrop = theme.appearance.backdrops.attachPage(view, theme.colors)
    internal val embeddedActions = if (embedded) SyncActionPair(theme, toolbar = true, onInput = ::recordSetupInput) else null
    private val toolbar = SyncRows(theme).apply {
        if (!embedded) {
            val gutter = context.dp(WORKSPACE_INSET_DP)
            setPadding(gutter, 0, gutter, 0)
        }
    }
    private val list = SyncRows(theme, WORKSPACE_INSET_DP)
    private val feedback = SyncRows(theme, 8)
    private val feedbackScroll = SyncScroll(theme, feedback, limitToThird = true)
    private val scroll = SyncScroll(theme, list)
    private val bottom = SyncRows(theme)
    private var restoreScroll = saved?.takeIf { it.containsKey("scroll") }?.getInt("scroll")
    private var restoreScrollWorkspace = saved?.takeIf { restoreScroll != null }?.let {
        if (it.containsKey("scroll-workspace")) it.getBundle("scroll-workspace") else it.getBundle("workspace")
    }?.let {
        WorkspaceIdentity(it.getString("account"), it.getString("host"), it.getLong("generation"), it.getString("provider"))
    }
    private var scrollBoundSnapshot: SyncForegroundSnapshot? = null
    private var scrollBoundReady = false
    private val restoreScrollListener = View.OnLayoutChangeListener { _, _, _, _, _, _, _, _, _ ->
        applyRestoredScroll()
    }
    val expanded = mutableSetOf<String>()
    val selectedPeers = mutableMapOf<String, NativeFolderPeerTarget>()
    var reviewOnly = false
    private data class WorkspaceIdentity(val account: String?, val host: String?, val generation: Long, val provider: String?)
    private fun workspaceIdentity() = WorkspaceIdentity(snapshot.accountId, expectedAccount, generation, snapshot.providerGeneration)
    private var lastIdentity: WorkspaceIdentity? = null
    private var pendingWorkspace = saved?.getBundle("workspace")
    private var lastFeedback: List<Any?>? = null
    private var dialog: SyncNativeDialog? = null
    private var dialogInputRevision = 0L
    var field: SyncNameField? = null
    private var pausedName: Bundle? = null
    private var queued = false
    private val renderTask = Runnable {
        queued = false
        if (!closed) render()
    }

    init {
        embeddedActions?.let { view.addView(it) }
        view.addView(toolbar)
        view.addView(feedbackScroll)
        view.addView(scroll, LinearLayout.LayoutParams(-1, 0, 1f))
        view.addView(bottom)
        prefs.registerOnSharedPreferenceChangeListener(listener)
        scope.launch { backupState.changes.collect { invalidate() } }
        scope.launch { repository.recoveryChanges.collect { loadRecovery() } }
        scope.launch { owner.state.collect { invalidate() } }
        scope.launch { repository.busy.collect { invalidate() } }
        if (!embedded) accessChanged()
        if (pickerPending || prefs.contains(PICKER_ERROR_KEY)) resumePicker()
    }

    fun bind(visible: Boolean, accountId: String?, accountGeneration: Long, enabled: Boolean) {
        if (closed) return
        if (bound && this.visible == visible && expectedAccount == accountId && generation == accountGeneration && this.enabled == enabled) return
        bound = true
        this.visible = visible
        this.expectedAccount = accountId
        generation = accountGeneration
        this.enabled = enabled
        owner.embeddedContextChanged(accountId, accountGeneration, visible, enabled)
        scheduleIfActive(visible && enabled && accountId != null)
        view.visibility = if (visible) View.VISIBLE else View.GONE
        embeddedActions?.visibility = view.visibility
        if (!visible) {
            cancelSetupFocusReturn()
            retireDialog()
        }
        render()
    }

    fun takeToolbarActions(): View {
        val pair = requireNotNull(embeddedActions)
        if (pair.parent === view) view.removeView(pair)
        pair.visibility = view.visibility
        return pair
    }

    fun bindAppearance(rows: SyncRows) {
        val pref = appearance ?: return
        val palette = theme.colors.settingsControls
        with(rows) {
            label("appearance", "Theme", title = true)
            val selector = retain("appearance-selector") {
                theme.appearance.settingsSelectors.createSegmentedControl(context, palette)
            }
            val options = NativeThemeMode.entries.map { mode ->
                NativeChoice(mode.name, if (mode == NativeThemeMode.SYSTEM) "System" else context.getString(mode.labelRes))
            }
            selector.bind(options, pref.mode.name, palette)
            selector.onSelectionRequest = { id ->
                val mode = NativeThemeMode.entries.singleOrNull { it.name == id }
                if (mode != null) {
                    pref.select(mode)
                    refreshAppearance()
                    this@NativeSyncScreen.invalidate()
                }
                mode != null
            }
        }
    }

    fun refreshAppearance() {
        val pref = appearance ?: return
        setDark(pref.dark)
    }

    fun setDark(dark: Boolean) {
        if (closed || dark == theme.dark) return
        theme.updateDark(dark)
        theme.appearance.backdrops.bindPage(backdrop, theme.colors)
        if (!embedded) theme.applyWindow(activity.window, view)
        invalidate()
    }

    fun onResume() {
        resumed = true
        refreshAppearance()
        pausedName = null
        if (embedded) owner.embeddedLifecycleChanged(true) else gate?.refresh()
        invalidate()
    }

    fun onPause() {
        pausedName = captureName()
        resumed = false
        if (embedded) owner.embeddedLifecycleChanged(false)
    }

    private fun captureName(): Bundle? {
        val editor = field ?: return null
        editor.captureSelection()
        return Bundle().apply {
            putInt("start", draft.start)
            putInt("end", draft.end)
            putString("editing", draft.editingAccount ?: (draft.route as? SyncDialogRoute.Add)?.account?.takeIf { editor.isEditing() })
        }
    }

    fun save(): Bundle {
        val name = pausedName ?: captureName()
        val closing = dialog?.takeIf {
            it.folderRoute != null && it.folderRoute == draft.route && it.isDismissalRequested
        }?.folderRoute
        val focus = returnFocus?.takeIf(::ownsSetupFocus)
            ?: if (closing is SyncDialogRoute.Setup) setupFocusReturn() else null
        return draft.save().apply {
            if (name != null) {
                putInt("start", name.getInt("start"))
                putInt("end", name.getInt("end"))
                putString("new_space_name_editing_account", name.getString("editing"))
            }
            putString("launched-preparation", launchedPreparation)
            val folderOffset = dialog?.takeIf { it.folderRoute != null && it.folderRoute == draft.route }?.bodyY
                ?: pendingFolderScroll?.takeIf { it.first == draft.route }?.second
            if (folderOffset != null && folderOffset > 0) putInt("folder-body-y", folderOffset)
            putInt("scroll", restoreScroll ?: scroll.scrollY)
            // A newer reading position belongs to the visible list, not an older pending disclosure.
            val scrollIdentity = if (restoreScroll != null) restoreScrollWorkspace else lastIdentity
            putBundle("scroll-workspace", scrollIdentity?.let { identity ->
                Bundle().apply {
                    putString("account", identity.account)
                    putString("host", identity.host)
                    putLong("generation", identity.generation)
                    putString("provider", identity.provider)
                }
            })
            putBundle("workspace", pendingWorkspace?.let(::Bundle) ?: lastIdentity?.let { identity ->
                Bundle().apply {
                    putString("account", identity.account)
                    putString("host", identity.host)
                    putLong("generation", identity.generation)
                    putString("provider", identity.provider)
                    putStringArrayList("expanded", ArrayList(expanded))
                    putBoolean("review", reviewOnly)
                    focus?.takeIf { it.workspace == identity }?.let { putString("setup-focus", it.tag) }
                    putBundle("peers", Bundle().apply {
                        selectedPeers.forEach { (folder, target) ->
                            putBundle(folder, Bundle().apply {
                                putString("account", target.accountPublicKey)
                                putString("device", target.deviceId)
                                putLong("generation", target.generation)
                            })
                        }
                    })
                }
            })
            backup.save(this)
            // An accepted close can still be animating when the Activity saves its state.
            // Omit only this folder route's restoration; leave its live owner and callback intact.
            if (closing != null) {
                remove("route")
                remove("new_space_name_editing_account")
                remove("folder-body-y")
            } else if (dialog?.isClosingCurrentSharing() == true) {
                // The chooser owns this accepted exit, but not editor, body-scroll or opener-focus restoration.
                remove("route")
            }
        }
    }

    private fun scheduleIfActive(active: Boolean) {
        if (active && !scheduled) schedulePeriodicSync(activity)
        scheduled = active
    }

    private fun accessChanged() {
        val access = gate ?: return
        owner.accessChanged(access.access.allowed)
        scheduleIfActive(access.access.allowed)
        invalidate()
    }

    private fun loadRecovery() {
        recoveryJob?.cancel()
        recoveryJob = scope.launch {
            backup.notice = try { withContext(Dispatchers.IO) { repository.lastInfoNotice() } }
            catch (cancelled: CancellationException) { throw cancelled }
            catch (failure: Exception) { SyncInfoNotice(failure.message ?: "Could not load sync recovery information") }
            invalidate()
        }
    }

    private fun pickerChanged() {
        if (!pickerPending && !prefs.contains(PICKER_ERROR_KEY)) {
            pickerGeneration++
            pickerError = null
        }
        invalidate()
    }

    private fun resumePicker() {
        val admission = ++pickerGeneration
        pickerWork++
        scope.launch {
            try {
                val ready = repository.resumePendingFolderSelection()
                if (admission == pickerGeneration) {
                    pickerError = null
                    if (ready) owner.pickerReady()
                }
            } catch (cancelled: CancellationException) { throw cancelled }
            catch (failure: Exception) {
                if (admission == pickerGeneration) pickerError = failure.message ?: failure.toString()
            } finally {
                pickerWork--
                invalidate()
            }
        }
        invalidate()
    }

    fun cancelPicker() {
        pickerGeneration++
        if (owner.cancelPreparedPicker()) { pickerChanged(); return }
        try {
            picker.requestCancel()
            pickerChanged()
            resumePicker()
        } catch (failure: Exception) {
            pickerError = failure.message ?: failure.toString()
            invalidate()
        }
    }

    fun choose(operation: PendingFolderOperation) {
        if (!canChoose || operation.accountId != snapshot.accountId) return
        try {
            if (owner.prepareFolderSelection(operation) && draft.route is SyncDialogRoute.Add) {
                draft.nameLockedForPicker = true
                invalidate()
            }
        } catch (failure: Exception) {
            owner.reportLocalFailure(failure)
            gate?.refresh()
        }
    }

    private fun launchPrepared() {
        if (!bound || launchedPreparation != null) return
        val request = foreground.pickerLaunchRequest ?: return
        if (request.failure != null) return
        if (embedded && request.operation.accountId != expectedAccount) {
            owner.cancelPreparedPicker()
            return
        }
        if (!resumed || !visible || !enabled || gate?.access?.allowed == false) return
        try {
            launchedPreparation = request.preparationId
            tree.launch(null)
            owner.pickerLaunched(request.token)
        } catch (failure: Exception) {
            launchedPreparation = null
            owner.pickerLaunchFailed(request.token, failure)
        }
    }

    private fun invalidateScreen() = invalidate()
    fun invalidate() {
        if (!queued && !closed) {
            queued = true
            handler.post(renderTask)
        }
    }

    private fun render() {
        if (closed) return
        launchPrepared()
        if (!visible) return
        if (foreground.completionRevision != lastCompletion) {
            lastCompletion = foreground.completionRevision
            gate?.refresh()
        }
        foreground.pickerCompletionToken?.takeUnless { it == draft.handledToken }?.let {
            draft.handledToken = it
            if (draft.route is SyncDialogRoute.Add || draft.route is SyncDialogRoute.Setup) closeRoute()
            pickerChanged()
        }
        val identity = workspaceIdentity()
        if (lastIdentity != identity) {
            cancelSetupFocusReturn(preserveSaved = true)
            expanded.clear()
            selectedPeers.clear()
            reviewOnly = false
            lastIdentity = identity
        }
        if (restoreScroll != null) restoredScrollMatchesWorkspace(identity)

        pendingWorkspace?.let { state ->
            if ((bound && (identity.generation != state.getLong("generation") ||
                    identity.host != null && identity.host != state.getString("host"))) ||
                (!changing && identity.account != null && (identity.account != state.getString("account") ||
                    identity.provider != null && identity.provider != state.getString("provider")))) {
                pendingWorkspace = null
            }
            if (identity.account != null && !changing &&
                (identity.provider != null || state.getString("provider") == null)) {
                val savedIdentity = WorkspaceIdentity(state.getString("account"), state.getString("host"),
                    state.getLong("generation"), state.getString("provider"))
                if (identity == savedIdentity) {
                    state.getString("setup-focus")?.takeIf { draft.route == null }?.let {
                        returnFocus = SetupFocusReturn(it, inputRevision, identity)
                    }
                    expanded.addAll(state.getStringArrayList("expanded").orEmpty())
                    reviewOnly = state.getBoolean("review")
                    state.getBundle("peers")?.let { peers ->
                        for (folder in peers.keySet()) {
                            val peer = peers.getBundle(folder) ?: continue
                            val account = peer.getString("account") ?: continue
                            val device = peer.getString("device") ?: continue
                            selectedPeers[folder] = NativeFolderPeerTarget(account, device, peer.getLong("generation"))
                        }
                    }
                }
                pendingWorkspace = null
            }
        }

        val bindingSnapshot = snapshot
        val bindingReady = (bindingSnapshot.accountId != null && !changing) || gate?.access?.allowed == false
        if (gate != null && !gate.access.allowed) {
            retireDialog()
            feedback.update {}
            feedbackScroll.visibility = View.GONE
            toolbar.update {}
            bottom.update {}
            val warning = listOfNotNull(prefs.getString(PICKER_ERROR_KEY, null), pickerError).distinct()
                .takeIf { it.isNotEmpty() }?.joinToString("\n")
            gate.bind(list, warning, pickerWork == 0 && !foreground.busy, ::cancelPicker.takeIf { pickerPending }) {
                backup.bind(this)
                bindAppearance(this)
            }
        } else {
            bindWorkspace(toolbar, feedback, list, bottom)
            val notices = listOf(snapshot.detachedFolder, error, snapshot.reusedFolderSelection, failedLaunch, pickerPending)
            if (notices != lastFeedback) {
                feedbackScroll.scrollTo(0, 0)
                lastFeedback = notices
            }
            feedbackScroll.visibility = if (feedback.childCount > 0) View.VISIBLE else View.GONE
            if (resumed && view.isAttachedToWindow) bindDialogs()
            restoreSetupFocus()
        }
        scrollBoundSnapshot = bindingSnapshot.takeIf { snapshot === it }
        scrollBoundReady = scrollBoundSnapshot != null && bindingReady
        observeWorkspaceInput()
        if (restoreScroll != null && hasScrollContent() && restoredScrollMatchesWorkspace()) {
            scroll.addOnLayoutChangeListener(restoreScrollListener)
            scroll.requestLayout()
        }
    }

    private fun hasScrollContent() =
        list.childCount > 0 && (scrollBoundSnapshot?.sets?.isNotEmpty() == true || scrollBoundReady)

    private fun restoredScrollMatchesWorkspace(identity: WorkspaceIdentity = workspaceIdentity()): Boolean {
        val saved = restoreScrollWorkspace ?: return true
        // Discovery can fill unknown fields; a known replacement must never inherit this position.
        val replaced = (bound && identity.generation != saved.generation) ||
            (bound && identity.host != null && saved.host != null && identity.host != saved.host) ||
            (!changing && ((identity.account != null && saved.account != null && identity.account != saved.account) ||
                (identity.provider != null && saved.provider != null && identity.provider != saved.provider)))
        if (replaced) {
            cancelWorkspaceScrollRestore()
            observeWorkspaceInput()
            return false
        }
        return bound && identity.generation == saved.generation &&
            (saved.host == null || identity.host == saved.host) &&
            (saved.account == null || identity.account == saved.account) &&
            (saved.provider == null || identity.provider == saved.provider)
    }

    private fun cancelWorkspaceScrollRestore() {
        restoreScroll = null
        restoreScrollWorkspace = null
        scroll.removeOnLayoutChangeListener(restoreScrollListener)
    }

    private fun applyRestoredScroll() {
        val y = restoreScroll ?: return
        if (!visible || !scroll.isShown || scroll.width <= 0 || scroll.height <= 0 || list.height <= 0 ||
            list.isLayoutRequested || scrollBoundSnapshot == null || snapshot !== scrollBoundSnapshot ||
            !hasScrollContent() || !restoredScrollMatchesWorkspace()) return
        val range = (list.height + scroll.paddingTop + scroll.paddingBottom - scroll.height).coerceAtLeast(0)
        if (!scrollBoundReady && y > range) return
        scroll.scrollTo(0, y)
        cancelWorkspaceScrollRestore()
        observeWorkspaceInput()
    }

    fun modal(key: String, title: String, guarded: Boolean = false, dismissible: Boolean = true,
              folderRoute: SyncDialogRoute? = null, sharingEntry: SyncDialogRoute.Sharing? = null,
              cancel: () -> Unit, content: SyncRows.() -> Unit, actions: SyncRows.() -> Unit) {
        if (dialog?.key != key || dialog?.folderRoute != folderRoute || dialog?.sharingEntry !== sharingEntry) {
            cancelSetupFocusReturn()
            retireDialog()
            dialogInputRevision = inputRevision
            val offset = pendingFolderScroll?.takeIf { it.first == folderRoute }?.second
            dialog = SyncNativeDialog(key, view, guarded, theme, { draft.editingAccount = null }, cancel, folderRoute, offset, sharingEntry)
            if (folderRoute != null) pendingFolderScroll = null
        }
        val bodyReady = folderRoute !is SyncDialogRoute.Add ||
            snapshot.accountId == folderRoute.account && snapshot.sharingProjectionAvailable
        dialog!!.bind(title, cancel, dismissible, bodyReady, content, actions)
    }

    fun folderNameInput() {
        dialog?.cancelScrollRestore()
        draft.editingAccount = null
    }

    private fun SyncNativeDialog.isClosingCurrentSharing() =
        sharingEntry != null && sharingEntry === draft.route && isDismissalRequested

    fun retireDialog() {
        dialog?.let { current ->
            // Disposal cancels delivery of the exit callback. Do not reopen that same dismissed chooser.
            if (current.isClosingCurrentSharing()) draft.route = null
            current.folderRoute?.takeIf { it == draft.route }?.let { pendingFolderScroll = it to current.bodyY }
        }
        field?.captureSelection()
        field = null
        dialog?.close()
        dialog = null
    }

    fun closeRoute() {
        cancelSetupFocusReturn()
        retireDialog()
        pendingFolderScroll = null
        draft.route = null
        draft.editingAccount = null
        pausedName = null
        invalidate()
    }

    fun dismissFolderDraft() {
        val pending = setupFocusReturn()
        closeSyncFolderDraft(owner, ::cancelPicker, ::closeRoute)
        returnFocus = pending
        if (pending != null) setupFocusInput.bind(view, embeddedActions)
    }

    private fun setupFocusReturn(): SetupFocusReturn? {
        val route = draft.route as? SyncDialogRoute.Setup ?: return null
        val identity = workspaceIdentity()
        if (changing || dialog?.folderRoute != route || dialogInputRevision != inputRevision ||
            route.item.accountId != identity.account || route.generation != identity.generation ||
            route.provider != identity.provider) return null
        return SetupFocusReturn("setup:${route.item.accountId}:${route.item.id}", inputRevision, identity)
    }

    private fun recordSetupInput() {
        inputRevision++
        cancelWorkspaceScrollRestore()
        cancelSetupFocusReturn()
    }

    private fun cancelSetupFocusReturn(preserveSaved: Boolean = false) {
        returnFocus = null
        if (!preserveSaved) pendingWorkspace?.remove("setup-focus")
        observeWorkspaceInput()
    }

    private fun observeWorkspaceInput() {
        if (!closed && (restoreScroll != null || returnFocus != null ||
                pendingWorkspace?.containsKey("setup-focus") == true || dialog?.folderRoute is SyncDialogRoute.Setup)) {
            setupFocusInput.bind(view, embeddedActions)
        } else setupFocusInput.clear()
    }

    private fun ownsSetupFocus(pending: SetupFocusReturn) =
        !closed && visible && pending.input == inputRevision && pending.workspace == workspaceIdentity() &&
            draft.route == null && dialog == null

    private fun restoreSetupFocus() {
        val pending = returnFocus ?: return
        if (!ownsSetupFocus(pending)) {
            cancelSetupFocusReturn()
            return
        }
        if (!canChoose || !snapshot.availableAccessCurrent || !view.hasWindowFocus()) return
        view.postOnAnimation {
            if (returnFocus !== pending) return@postOnAnimation
            if (!ownsSetupFocus(pending)) {
                cancelSetupFocusReturn()
                return@postOnAnimation
            }
            if (!canChoose || !snapshot.availableAccessCurrent || !view.hasWindowFocus()) return@postOnAnimation
            cancelSetupFocusReturn()
            val target = view.findViewWithTag<View>(pending.tag) ?: return@postOnAnimation
            if (target.isEnabled) {
                if (!view.isInTouchMode && !target.requestFocus()) return@postOnAnimation
                target.requestRectangleOnScreen(Rect(0, 0, target.width, target.height))
            }
        }
    }

    override fun close() {
        if (closed) return
        closed = true
        cancelWorkspaceScrollRestore()
        cancelSetupFocusReturn()
        handler.removeCallbacks(renderTask)
        prefs.unregisterOnSharedPreferenceChangeListener(listener)
        scope.cancel()
        if (!activity.isChangingConfigurations) backupState.clearDetails()
        tree.unregister()
        gate?.close()
        retireDialog()
        feedbackScroll.close()
        feedback.close()
        scroll.close()
        embeddedActions?.apply {
            visibility = View.GONE
            close()
        }
        toolbar.close()
        list.close()
        bottom.close()
        view.removeAllViews()
    }
}
