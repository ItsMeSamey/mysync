package com.smallthingz.centeral.sharedfolders

/** The Files route observes these published values without taking ownership of process work. */
internal interface SharedFoldersPresentation {
    val binding: SharedFoldersState<SharedFoldersHostBinding?>
    val notice: SharedFoldersState<String?>
    val coldRecovery: SharedFoldersState<SharedFoldersColdRecovery?>
    fun attachVisible(): AutoCloseable
}

internal interface SharedFoldersState<T> {
    val value: T
    fun observe(changed: () -> Unit): AutoCloseable
}

/** Main-thread presentation state. Subscription observes changes after registration. */
internal class SharedFoldersMutableState<T>(initial: T) : SharedFoldersState<T> {
    private val listeners = linkedSetOf<() -> Unit>()
    override var value = initial
        set(next) {
            if (field == next) return
            field = next
            listeners.toList().forEach { if (it in listeners) it() }
        }

    override fun observe(changed: () -> Unit): AutoCloseable {
        val listener = { changed() }
        listeners.add(listener)
        return AutoCloseable { listeners.remove(listener) }
    }
}

/** Each capability is backed by its actual owner; none substitutes for a lease. */
internal enum class SharedFoldersCapability { Start, Browse, SaveCopy, Stop, ManageAccess, CheckAdditions, AddFiles }

/** Separate actual joins for diagnostics; none is a destination commit or a completed copy. */
internal data class SharedFoldersCleanupEvidence(
    val localIoJoined: Boolean, val providerJoined: Boolean, val reservationSettled: Boolean,
    val foregroundReleased: Boolean, val pendingNativeInvocation: Boolean, val activeTicket: String?,
    val providerClosureKind: SharedFoldersProviderClosureKind,
    val hostPumpJoined: Boolean = true,
    val hostPumpFailure: String? = null,
    val copyOwnersJoined: Boolean = true,
)
internal enum class SharedFoldersProviderClosureKind { Pending, NoNativeOwner, NoApprovalEntered, OriginalProviderJoined }

internal data class SharedFoldersHostState(
    val ui: SharedFoldersSnapshot,
    val capabilities: Set<SharedFoldersCapability> = emptySet(),
    /** Includes work held outside the currently displayed page, such as a pending picker or join. */
    val retainedWork: Boolean = false,
    val cleanupEvidence: SharedFoldersCleanupEvidence? = null,
) {
    val hasRetainedWork: Boolean get() = retainedWork || when (val page = ui.page) {
        is SharedFoldersPage.Review -> true
        is SharedFoldersPage.Access -> true
        is SharedFoldersPage.Upload -> true
        is SharedFoldersPage.Browse -> page.copy != null ||
            (page.requesterOperationId != null && page.status != SharedFolderBrowseStatus.Closed)
        is SharedFoldersPage.Overview -> page.catalogWork != null || (page.own as? SharedFolderListing.Ready<SharedFolderRow>)?.entries
            ?.any { it.ownerState != null && it.ownerState != SharedFolderOwnerState.Stopped } == true
    }
    val usable: Boolean get() = ui.acceptsNewWork &&
        (SharedFoldersCapability.Browse in capabilities || SharedFoldersCapability.Start in capabilities || SharedFoldersCapability.ManageAccess in capabilities || SharedFoldersCapability.AddFiles in capabilities)
}

/**
 * Implemented by the controller attached to the real original-Runtime transaction owners.
 * State must remain subscribed until retained work settles, including after current account replacement.
 * dispatch must independently validate the original Runtime, export, ticket and per-operation permit;
 * it must never resolve an action against a newly current owner. SaveCopy includes destination commit.
 */
internal interface SharedFoldersHostBinding {
    val state: SharedFoldersState<SharedFoldersHostState>
    fun dispatch(intent: SharedFoldersIntent)
}

internal enum class SharedFoldersRouteMode { Hidden, CleanupOnly, Usable }
internal data class SharedFoldersRoute(
    val binding: SharedFoldersHostBinding,
    val observed: SharedFoldersHostState,
    val mode: SharedFoldersRouteMode,
) {
    val ui: SharedFoldersSnapshot get() = if (mode == SharedFoldersRouteMode.Usable)
        observed.ui.copy(capabilities = observed.capabilities)
        else observed.ui.copy(availability = SharedFoldersAvailability.Unavailable, capabilities = emptySet())

    /** Recheck the same binding and exact published revision at click time; no retarget to another host. */
    fun dispatch(intent: SharedFoldersIntent, currentBinding: SharedFoldersHostBinding?): Boolean {
        if (mode == SharedFoldersRouteMode.Hidden || binding.state.value != observed || !ui.accepts(intent)) return false
        if (mode == SharedFoldersRouteMode.Usable && binding !== currentBinding) return false
        if (mode != SharedFoldersRouteMode.Usable && intent !is SharedFoldersIntent.Stop &&
            intent !is SharedFoldersIntent.FinishSharingCleanup &&
            intent !is SharedFoldersIntent.CancelDraft && intent !is SharedFoldersIntent.CancelCopy &&
            intent !is SharedFoldersIntent.ReconcileCopy && intent !is SharedFoldersIntent.DismissCopy &&
            intent !is SharedFoldersIntent.FinishBrowsingCleanup &&
            intent !is SharedFoldersIntent.FinishCatalogCleanup && intent !is SharedFoldersIntent.CancelCatalog &&
            intent !is SharedFoldersIntent.Back && intent !is SharedFoldersIntent.ClosePolicy &&
            intent !is SharedFoldersIntent.CancelUpload && intent !is SharedFoldersIntent.ReconcileUpload &&
            intent !is SharedFoldersIntent.DismissUpload) return false
        binding.dispatch(intent)
        return true
    }
}

internal fun sharedFoldersRoute(current: SharedFoldersHostBinding?, retained: SharedFoldersHostBinding?): SharedFoldersRoute? {
    // An old Runtime's debt takes precedence over a new Runtime's usable pane until that debt settles.
    val binding = retained?.takeIf { it.state.value.hasRetainedWork } ?: current ?: return null
    val state = binding.state.value
    val mode = when {
        binding === current && state.usable -> SharedFoldersRouteMode.Usable
        state.hasRetainedWork -> SharedFoldersRouteMode.CleanupOnly
        else -> SharedFoldersRouteMode.Hidden
    }
    return SharedFoldersRoute(binding, state, mode).takeUnless { mode == SharedFoldersRouteMode.Hidden }
}

/** Delivers the initial route synchronously and follows retained cleanup through replacement. */
internal fun observeSharedFoldersRoute(controller: SharedFoldersPresentation,
    onRoute: (SharedFoldersRoute?) -> Unit): AutoCloseable {
    var retained: SharedFoldersHostBinding? = null
    var watches = emptyList<AutoCloseable>()
    var closed = false
    fun refresh() {
        if (closed) return
        watches.forEach { it.close() }
        val current = controller.binding.value
        val route = sharedFoldersRoute(current, retained)
        retained = route?.binding
        watches = listOfNotNull(current, retained?.takeUnless { it === current })
            .map { it.state.observe(::refresh) }
        onRoute(route)
    }
    val bindingWatch = controller.binding.observe(::refresh)
    try {
        refresh()
    } catch (failure: Throwable) {
        bindingWatch.close()
        watches.forEach { it.close() }
        throw failure
    }
    return AutoCloseable {
        closed = true
        bindingWatch.close()
        watches.forEach { it.close() }
    }
}

/** Existing wires and default stay unchanged. A stale saved fourth pane cannot fall through into Send. */
internal fun sharedFoldersFilesMode(saved: String, visible: Boolean): String =
    if (saved == "shared" && !visible) "sync" else saved
