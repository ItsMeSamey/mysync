package com.smallthingz.centeral

import android.os.Bundle
import android.view.View
import android.widget.FrameLayout
import android.widget.LinearLayout
import androidx.activity.ComponentActivity
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.nativeui.CenteralTextTone
import com.smallthingz.centeral.transfer.*
import smallthingz.ui.text.NativeTypographyRole

/** One window and one result registration per feature, including while the account is opening. */
internal class MainRootHost(
    private val activity: ComponentActivity,
    private val ui: CenteralNativeUi,
    private val files: FileTransfersWorkspace,
    private val sharedReview: NativeSharedFileReviewHost,
    private val shares: SharedFileActivity,
    private val tunnels: BuiltInTunnelModel,
    private val internet: InternetRoutingModel,
    private val mesh: DeviceMeshModel,
    private val account: AccountOperationOwner<Identity>,
    private val transfers: TransferAccountCoordinator,
    saved: Bundle?,
    debugTab: String?,
    private val debugLogout: Boolean,
    private val appearance: MainRootAppearance,
    private val invalidate: () -> Unit,
) : AutoCloseable {
    private var restored = saved?.getBundle("main.dashboard")
    private val application = activity.application as CenteralApplication
    private val drafts = onboardingDrafts(activity)
    private val onboarding = MainRootOnboarding(activity, ui, saved, drafts, account)
    private val transitionNotice = ConnectionCleanupNotice(ui) { transfers.retryCleanup() }
    private val cleanupTitle = ui.text("", NativeTypographyRole.TITLE_MEDIUM)
    private val cleanupError = ui.text("", tone = CenteralTextTone.ERROR)
    private val retryCleanup = ui.button("Retry cleanup") {
        val state = account.snapshot()
        state.identity?.let { account.retryDashboardCleanup(it, state.accountGeneration) }
    }
    private val cleanup = ui.scroll(ui.group(ui.column(cleanupTitle, ui.text(
        "Finish the existing cleanup before changing accounts or starting another operation. Retrying does not remove the integration again."),
        cleanupError, retryCleanup)))
    private var tab = mobileDestination(saved?.getString("main.destination") ?: debugTab)
    private val chrome = WorkspaceChrome(ui, ::navigate)
    private val pages = FrameLayout(activity)
    private var previousSection = mobileDestination(saved?.getString("main.beforeSettings")).takeUnless { it == MobileTab.Account } ?: MobileTab.Overview
    val view = ui.column(gapDp = 0)
    private var session: MainRootDashboard? = null
    private var closed = false
    private var authenticated = false
    private var applyFromRevision = saved?.takeIf { it.containsKey("main.applyFromRevision") }
        ?.getLong("main.applyFromRevision")

    init {
        view.isFocusableInTouchMode = true
        view.addView(sharedReview.view, LinearLayout.LayoutParams(-1, -2))
        view.addView(transitionNotice, LinearLayout.LayoutParams(-1, -2))
        view.addView(cleanup, LinearLayout.LayoutParams(-1, -2))
        view.addView(pages, LinearLayout.LayoutParams(-1, 0, 1f))
        pages.addView(onboarding.view, FrameLayout.LayoutParams(-1, -1))
        pages.addView(chrome, FrameLayout.LayoutParams(-1, -1))
        // The Files controller and its embedded Sync editor keep their view and launcher throughout the activity.
        chrome.pages.addView(files.view, FrameLayout.LayoutParams(-1, -1))
        chrome.visibility = View.GONE
        files.view.visibility = View.GONE
        onboarding.view.visibility = View.VISIBLE
        cleanup.visibility = View.GONE
        chrome.restoreChooser(saved?.getBundle("main.navigationChooser"))
        saved?.getString("main.navigationFocus")?.let { name ->
            mobileDestinations.firstOrNull { it.name == name }
        }?.let { chrome.restoreNavigationFocus(it, tab, view) }
    }

    fun cancelNavigationFocusRestore() {
        chrome.cancelNavigationFocusRestore()
        chrome.cancelChooserRestore()
    }

    private fun navigate(next: MobileTab) = navigateTo(next, fromBack = false)

    private fun navigateTo(next: MobileTab, fromBack: Boolean) {
        cancelNavigationFocusRestore()
        val route = next.visibleDestination()
        if (route == tab) return
        if (tab == MobileTab.Account) {
            if (!appearance.leave(fromBack = fromBack)) {
                // Bind both navigation guidance and Back cues without waiting for a coalesced frame.
                bindSettingsAppearance()
                return
            }
            applyFromRevision = null
            appearance.discard()
        }
        if (route == MobileTab.Account) previousSection = tab
        if (tab == MobileTab.Files) session?.exitFiles()
        tab = route
        invalidate()
    }

    fun openInternet() {
        internet.selectInternet(true)
        navigate(MobileTab.Tunnels)
    }

    fun bind(state: AccountOperationState<Identity>, transition: TransferAccountTransition,
             mode: ThemeMode, started: Boolean, resumed: Boolean) {
        if (closed) return
        val identity = state.identity
        val current = identity?.takeIf { it.authenticated }
        val busy = state.operation != null || transition.operation != null || transition.cleanupPending || state.dashboard.cleanupPending
        val binding = current?.takeUnless { busy }?.let { BuiltInTunnelBinding(it.publicId, state.accountGeneration) }
        tunnels.bind(binding)
        internet.bind(binding)
        mesh.bind(binding)
        application.managedRemovalRecovery.bind(current, state.accountGeneration)
        transitionNotice.bind(transition)
        cleanup.visibility = if (state.dashboard.cleanupPending) View.VISIBLE else View.GONE
        if (state.dashboard.cleanupPending) {
            val dashboard = state.dashboard
            cleanupTitle.setText(if (dashboard.cleanupRunning) "Finishing integration changes" else "Integration cleanup needs attention")
            cleanupError.setText(dashboard.error.orEmpty())
            cleanupError.visibility = if (dashboard.error == null) View.GONE else View.VISIBLE
            ui.bindButton(retryCleanup, if (dashboard.cleanupRunning) "Finishing cleanup…" else "Retry cleanup",
                dashboard.canRetryCleanup) {
                val latest = account.snapshot()
                if (latest.identity == identity && latest.accountGeneration == state.accountGeneration && identity != null)
                    account.retryDashboardCleanup(identity, state.accountGeneration)
            }
            val limit = view.height / 3
            val targetHeight = minOf(limit, (160 * activity.resources.displayMetrics.density).toInt())
            if (targetHeight > 0 && cleanup.layoutParams.height != targetHeight)
                cleanup.layoutParams = cleanup.layoutParams.apply { height = targetHeight }
        }
        if (session?.matches(current, state.accountGeneration, state.sessionGeneration) == false) {
            val retired = checkNotNull(session)
            // Search and scroll follow the signed-in session even if an account operation failed.
            restored = retired.carryPresentationTo(current, state.accountGeneration, state.sessionGeneration)
            if (restored == null) {
                applyFromRevision = null
                appearance.discard()
            }
            retired.close()
            session = null
        }
        drafts.observeAccount(identity?.authenticated, identity?.publicId)
        if (current == null) {
            chrome.endSettingsBackPreview(animate = false)
            files.bind(FilesWorkspaceBinding(false, null, state.accountGeneration, !busy))
            sharedReview.bind(true, null, state.accountGeneration, !busy, { it }, { it.deviceId }, {})
            chrome.visibility = View.GONE
            onboarding.view.visibility = View.VISIBLE
            onboarding.bind(state, transition, transfers)
        } else {
            if (!authenticated) onboarding.deactivate()
            onboarding.view.visibility = View.GONE
            chrome.visibility = View.VISIBLE
            val dashboard = session ?: MainRootDashboard(activity, ui, chrome, files, shares, account, transfers,
                current, state.accountGeneration, state.sessionGeneration, tunnels, internet, mesh,
                restored?.takeIf { mainRootStateMatches(it, current, state.accountGeneration, state.sessionGeneration) },
                debugLogout, ::navigate, appearance::edit, { !appearance.saving }, invalidate).also { session = it; restored = null }
            val attempted = applyFromRevision
            if (attempted != null && !appearance.saving) {
                applyFromRevision = null
                if (appearance.successfulApplyRevision > attempted && tab == MobileTab.Account)
                    navigate(previousSection)
            }
            dashboard.bind(state, transition, tab, mode, started, resumed)
            bindSettingsAppearance()
            sharedReview.bind(true, current.publicId, state.accountGeneration, !busy && state.dashboard.operation == null,
                dashboard::accountName, dashboard::deviceName, dashboard::openSend)
        }
        authenticated = current != null
    }

    private fun bindSettingsAppearance() {
        chrome.bindSettings(appearance.dirty, appearance.saving, appearance.message,
            { navigateTo(previousSection, fromBack = true) }, appearance::undo, {
                if (appearance.dirty && !appearance.saving) {
                    applyFromRevision = appearance.successfulApplyRevision
                    appearance.apply()
                }
            }, appearance.backWarning)
    }

    fun startSettingsBackPreview(fromRight: Boolean, progress: Float) {
        if (authenticated && tab == MobileTab.Account) chrome.startSettingsBackPreview(fromRight, progress)
    }

    fun updateSettingsBackPreview(progress: Float) {
        if (authenticated && tab == MobileTab.Account) chrome.updateSettingsBackPreview(progress)
    }

    fun endSettingsBackPreview() {
        chrome.endSettingsBackPreview(animate = authenticated && tab == MobileTab.Account)
    }

    fun onBack(): Boolean {
        cancelNavigationFocusRestore()
        if (sharedReview.onBack()) return true
        if (!authenticated) return false
        if (tab == MobileTab.Account) {
            navigateTo(previousSection, fromBack = true)
            return true
        }
        return tab == MobileTab.Files && files.onBack()
    }
    fun pause() {
        chrome.cancelNavigationFocusRestore()
        chrome.endSettingsBackPreview(animate = false)
        session?.pause()
    }
    fun stop() { session?.stop() }

    fun save(out: Bundle) {
        out.putString("main.destination", tab.name)
        out.putString("main.navigationFocus", chrome.keyboardNavigationDestination()?.name)
        out.putBundle("main.navigationChooser", chrome.saveChooser())
        out.putString("main.beforeSettings", previousSection.name)
        applyFromRevision?.let { out.putLong("main.applyFromRevision", it) }
        out.putBundle("main.dashboard", session?.save() ?: restored)
        onboarding.save(out)
    }

    override fun close() {
        closed = true
        session?.close()
        onboarding.close()
        chrome.close()
    }
}

internal fun mainRootStateMatches(saved: Bundle, identity: Identity, generation: Long, session: Long): Boolean =
    saved.getString("owner") == identity.publicId && saved.getLong("generation", -1L) == generation &&
        saved.getLong("session", -1L) == session
