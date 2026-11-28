package com.smallthingz.centeral

import android.animation.Animator
import android.animation.AnimatorListenerAdapter
import android.animation.ValueAnimator
import android.graphics.Rect
import android.graphics.drawable.GradientDrawable
import android.graphics.drawable.StateListDrawable
import android.os.Bundle
import android.view.KeyEvent
import android.view.Gravity
import android.view.View
import android.view.ViewTreeObserver
import android.view.animation.DecelerateInterpolator
import android.widget.FrameLayout
import android.widget.LinearLayout
import androidx.annotation.DrawableRes
import androidx.core.view.AccessibilityDelegateCompat
import androidx.core.view.ViewCompat
import androidx.core.view.accessibility.AccessibilityNodeInfoCompat
import com.smallthingz.centeral.nativeui.CenteralButtonTier
import com.smallthingz.centeral.nativeui.CenteralNativeDialog
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.nativeui.CenteralTextTone
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.components.NativeToolbarActionTone
import smallthingz.ui.reverb.ReverbHeaderAction
import smallthingz.ui.reverb.ReverbSettingsTopBar
import smallthingz.ui.reverb.ReverbTitledTopBarLayout
import smallthingz.ui.reverb.ReverbToolbarActionView
import smallthingz.ui.text.NativeTypographyRole
import smallthingz.ui.scroll.NativeVerticalViewport
import kotlin.math.roundToInt

internal enum class MobileTab(
    val label: String,
    @param:DrawableRes val icon: Int,
    val primary: Boolean = true,
    val available: Boolean = true,
) {
    Overview("Devices", R.drawable.ic_nav_overview),
    Files("Files", R.drawable.ic_nav_files),
    Tunnels("Network", R.drawable.ic_nav_tunnels),
    People("People", R.drawable.ic_nav_people),
    Apps("Apps", R.drawable.ic_nav_apps),
    Account("Settings", R.drawable.ic_nav_account, false),
    // Retain serialized names so an Activity saved by an older version can restore safely.
    Ssh("SSH", R.drawable.ic_nav_ssh, false, false),
    Desktops("Desktops", R.drawable.ic_nav_desktops, false, false),
}

internal val mobileDestinations: List<MobileTab> = MobileTab.entries.filter { it.available }

internal fun MobileTab.visibleDestination(): MobileTab = takeIf { available } ?: MobileTab.Overview

internal fun mobileDestination(value: String?): MobileTab =
    if (value.equals("Home", ignoreCase = true)) MobileTab.Overview
    else if (value.equals("Integrations", ignoreCase = true)) MobileTab.Apps
    else mobileDestinations.firstOrNull {
        it.name.equals(value, ignoreCase = true) || it.label.equals(value, ignoreCase = true)
    } ?: MobileTab.Overview

internal enum class MainRootNavigationLayout { Rail, Bar, Chooser }

internal fun mainRootNavigationLayout(width: Int, density: Float, itemWidth: Int, count: Int): MainRootNavigationLayout =
    when {
        width >= (600f * density).roundToInt() -> MainRootNavigationLayout.Rail
        count > 0 && itemWidth <= width / count -> MainRootNavigationLayout.Bar
        else -> MainRootNavigationLayout.Chooser
    }

internal class WorkspaceChrome(
    private val ui: CenteralNativeUi,
    private val onSelect: (MobileTab) -> Unit,
) : LinearLayout(ui.context), AutoCloseable {
    private val primary = mobileDestinations.filter { it.primary }
    private fun dp(value: Int) = (value * resources.displayMetrics.density).roundToInt()
    private val mark = CenteralMark(context, ui.environment.palette)
    private val title = ui.text("", NativeTypographyRole.TITLE_LARGE)
    private val toolbarStyle = ui.environment.appearance.toolbars.let { it.copy(action = it.action.copy(sizeDp = 48f)) }
    private val inlineCaption = ui.text("", NativeTypographyRole.LABEL_MEDIUM, CenteralTextTone.MUTED)
    private val titleRow = object : LinearLayout(context) {
        override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
            super.onMeasure(MeasureSpec.makeMeasureSpec(MeasureSpec.getSize(widthMeasureSpec), MeasureSpec.EXACTLY),
                heightMeasureSpec)
        }
    }.apply {
        orientation = HORIZONTAL
        gravity = Gravity.CENTER_VERTICAL
        addView(title, LayoutParams(-2, -2))
        addView(View(context), LayoutParams(0, 1, 1f))
        addView(inlineCaption, LayoutParams(-2, -2).apply { marginStart = dp(16) })
    }
    private val settings = ReverbToolbarActionView(context, resources.displayMetrics.density,
        ui.environment.palette, { this }, MobileTab.Account.label, rolePresent = true).apply { bindStyle(toolbarStyle.action) }
    private val toolbar = ReverbTitledTopBarLayout(context, resources.displayMetrics.density,
        ui.environment.palette, mark, titleRow, settings, toolbarStyle)
    private val settingsBar = ReverbSettingsTopBar(context, ui.environment.theme, this)
    private val settingsMessage = ui.text("", NativeTypographyRole.BODY_MEDIUM).apply {
        accessibilityLiveRegion = ACCESSIBILITY_LIVE_REGION_POLITE
        setPaddingRelative(dp(16), 0, dp(16), dp(4))
    }
    private val caption = ui.text("", NativeTypographyRole.LABEL_MEDIUM, CenteralTextTone.MUTED)
    private val progress = ui.text("", NativeTypographyRole.LABEL_LARGE)
    val notices: LinearLayout = ui.column(gapDp = 4)
    val feedback = ui.column(gapDp = 4)
    private val feedbackScroll = ui.scroll(feedback)
    val pages = FrameLayout(context)
    val page = FrameLayout(context)
    private val body = LinearLayout(context).apply { orientation = VERTICAL }
    private val bottom = ui.row(gapDp = 0)
    private val railRows = ui.column(gapDp = 4)
    private val rail = ui.scroll(railRows)
    private val barButtons = primary.associateWith { tab ->
        tabButton(tab) { onSelect(tab) }
    }
    private val railButtons = mobileDestinations.associateWith { tab ->
        tabButton(tab) { onSelect(tab) }
    }
    private val chooser = ui.button("Choose section") { openChooser() }
    private val choices = mutableMapOf<MobileTab, NativeMaterialButtonView>()
    private var modal: CenteralNativeDialog? = null
    private var chooserCancel: NativeMaterialButtonView? = null
    private var pendingChooser: Bundle? = null
    private var chooserPlacement: Bundle? = null
    private data class ChooserInitialScroll(
        val viewport: NativeVerticalViewport,
        val position: Int,
        val accessibilityGeneration: Long,
    )
    private var chooserInitialScroll: ChooserInitialScroll? = null
    private var releaseChooserPlacement: (() -> Unit)? = null
    private var chooserScrollRestore: MainRootDialogScrollRestore? = null
    private val restoreChooser = Runnable { restoreChooserIfReady() }
    private var destination = MobileTab.Overview
    private var layoutMode: MainRootNavigationLayout? = null
    private data class NavigationFocusHandoff(
        val destination: MobileTab,
        val target: View,
        val fallback: View?,
        val closingChooser: Boolean,
    )
    private var navigationFocusHandoff: NavigationFocusHandoff? = null
    private data class NavigationFocusRestore(val destination: MobileTab, val selected: MobileTab, val fallback: View)
    private var navigationFocusRestore: NavigationFocusRestore? = null
    private var navigationRestoreObserver: ViewTreeObserver? = null
    private val navigationRestoreFocusListener = ViewTreeObserver.OnGlobalFocusChangeListener { _, next ->
        val pending = navigationFocusRestore
        if (pending != null && next != null && next !== pending.fallback) cancelNavigationFocusRestore()
    }
    private val paletteObserver: AutoCloseable

    private var closed = false
    private var railViewportHeight = -1
    private var railContentHeight = -1
    private var revealed: MobileTab? = null
    private data class SettingsBinding(
        val back: ReverbHeaderAction,
        val undo: ReverbHeaderAction?,
        val apply: ReverbHeaderAction,
        val message: String?,
        val backWarning: Any?,
    )
    private var settingsBinding: SettingsBinding? = null
    private var lastCue: Any? = null
    private val settingsBackViews = listOf(settingsBar, settingsMessage, page)
    private var settingsBackActive = false
    private var settingsBackFromRight = false
    private var settingsBackStart = 0f
    private var settingsBackPose = 0f
    private var settingsBackReturn: ValueAnimator? = null

    init {
        orientation = HORIZONTAL
        // The rail and content are adjacent panes, with no shared text baseline. A baseline
        // probe would measure the weighted content (including the toolbar) at unspecified width
        // before LinearLayout assigns its actual share of the viewport.
        isBaselineAligned = false
        railButtons.values.forEach { railRows.addView(it, LayoutParams(-1, dp(64))) }
        addView(rail, LayoutParams(dp(112), -1))
        addView(body, LayoutParams(0, -1, 1f))
        ViewCompat.setAccessibilityHeading(title, true)
        progress.accessibilityLiveRegion = ACCESSIBILITY_LIVE_REGION_POLITE
        progress.setPaddingRelative(dp(16), 0, dp(16), dp(4))
        body.addView(toolbar, LayoutParams(-1, -2))
        body.addView(settingsBar, LayoutParams(-1, -2))
        body.addView(caption, LayoutParams(-1, -2))
        body.addView(settingsMessage, LayoutParams(-1, -2))
        body.addView(progress, LayoutParams(-1, -2))
        feedback.accessibilityLiveRegion = ACCESSIBILITY_LIVE_REGION_POLITE
        body.addView(notices, LayoutParams(-1, -2))
        body.addView(feedbackScroll, LayoutParams(-1, -2))
        body.addView(pages, LayoutParams(-1, 0, 1f))
        pages.addView(page, FrameLayout.LayoutParams(-1, -1))
        body.addView(bottom, LayoutParams(-1, -2))
        barButtons.values.forEach { bottom.addView(it, LayoutParams(0, dp(48), 1f)) }
        bottom.addView(chooser, LayoutParams(0, dp(64), 1f))
        val settingsInk = ui.environment.palette.onSurface
        val settingsGlyph = requireNotNull(context.getDrawable(MobileTab.Account.icon)).mutate()
        // The action's initial tint cache assumes this tint is already on the drawable.
        settingsGlyph.setTint(settingsInk)
        settings.setGlyph(settingsGlyph, settingsInk)
        bindPalette()
        paletteObserver = ui.observePalette(::bindPalette)
    }

    fun showFeedback(visible: Boolean) {
        feedbackScroll.visibility = if (visible) VISIBLE else GONE
    }

    fun bind(tab: MobileTab, accountId: String, working: String?) {
        val next = tab.visibleDestination()
        if (pendingChooser?.getString("selected")?.let { it != next.name } == true) cancelChooserRestore()
        if (navigationFocusRestore?.let { it.selected != next } == true) cancelNavigationFocusRestore()
        val changed = destination != next
        if (changed && destination == MobileTab.Account) {
            endSettingsBackPreview(animate = false)
            settingsBinding = null
        }
        destination = next
        if (changed) bindSettingsBar()
        title.setText(when (next) {
            MobileTab.Overview -> context.getString(R.string.app_name)
            MobileTab.Apps -> "App integrations"
            else -> next.label
        })
        val short = if (accountId.length > 12) accountId.take(6) + "…" + accountId.takeLast(4) else accountId
        val account = if (accountId.isBlank()) "" else "Account · $short"
        caption.setText(account)
        inlineCaption.setText(account)
        progress.setText(working.orEmpty())
        progress.visibility = if (working == null) GONE else VISIBLE
        for (buttons in listOf(barButtons, railButtons, choices)) {
            for ((item, button) in buttons) button.isSelected = item == next
        }
        ui.bindButton(chooser, next.label + " · Choose section") { openChooser() }
        ViewCompat.setStateDescription(chooser, "Current section: ${next.label}")
        if (changed) requestLayout()
    }

    fun bindSettings(
        dirty: Boolean,
        saving: Boolean,
        message: String?,
        onBack: () -> Unit,
        onUndo: () -> Unit,
        onApply: () -> Unit,
        backWarning: Any? = null,
    ) {
        if (closed) return
        settingsBinding = SettingsBinding(
            ReverbHeaderAction("Back", onBack, enabled = !saving),
            if (dirty) ReverbHeaderAction("Undo", onUndo, enabled = !saving) else null,
            ReverbHeaderAction("Apply", onApply, enabled = dirty && !saving),
            message?.takeIf { it.isNotBlank() },
            backWarning,
        )
        if (saving) endSettingsBackPreview(animate = false)
        if (destination == MobileTab.Account) bindSettingsBar()
    }

    private fun bindSettingsBar() {
        val active = destination == MobileTab.Account && !closed
        val binding = settingsBinding.takeIf { active }
        toolbar.visibility = if (active) GONE else VISIBLE
        settingsBar.visibility = if (active) VISIBLE else GONE
        settingsBar.bind(ui.environment.theme, MobileTab.Account.label,
            binding?.back ?: ReverbHeaderAction("Back", {}, enabled = false),
            binding?.undo, binding?.apply ?: ReverbHeaderAction("Apply", {}, enabled = false))
        val message = binding?.message
        // Explicitly announce a Back attempt once, even if its text is unchanged.
        settingsMessage.accessibilityLiveRegion = if (binding?.backWarning != null)
            ACCESSIBILITY_LIVE_REGION_NONE else ACCESSIBILITY_LIVE_REGION_POLITE
        settingsMessage.visibility = if (message == null) GONE else VISIBLE
        settingsMessage.setText(message.orEmpty())
        updateSettingsCue()
    }

    @Suppress("DEPRECATION") // Match Reverb's explicit announcement on every fresh Back attempt.
    private fun updateSettingsCue() {
        val binding = settingsBinding?.takeIf { it.apply.enabled && settingsBar.isShown }
        val message = binding?.message
        val warning = binding?.backWarning
        val cue = warning ?: message
        if (lastCue == cue) return
        if (cue == null || message == null) {
            settingsBar.clearPendingCue()
        } else {
            if (!settingsBar.isAttachedToWindow) return
            settingsBar.showPendingCue()
            if (warning != null) settingsMessage.announceForAccessibility(message)
        }
        lastCue = cue
    }

    private fun canPreviewSettingsBack() = !closed && destination == MobileTab.Account &&
        settingsBinding?.back?.enabled == true && settingsBar.isShown &&
        isAttachedToWindow && hasWindowFocus()

    /** The current Settings surface follows the gesture without changing the route or draft. */
    fun startSettingsBackPreview(fromRight: Boolean, progress: Float) {
        if (!canPreviewSettingsBack()) return
        cancelSettingsBackReturn()
        // Rebase a new gesture on the current pose if it interrupts a return from the same edge.
        if (fromRight != settingsBackFromRight) renderSettingsBackPose(0f)
        settingsBackFromRight = fromRight
        settingsBackStart = settingsBackPose
        settingsBackActive = true
        updateSettingsBackPreview(progress)
    }

    fun updateSettingsBackPreview(progress: Float) {
        if (!settingsBackActive || !progress.isFinite()) return
        if (!canPreviewSettingsBack()) {
            endSettingsBackPreview(animate = false)
            return
        }
        val fraction = progress.coerceIn(0f, 1f)
        renderSettingsBackPose(settingsBackStart + (1f - settingsBackStart) * fraction)
    }

    fun endSettingsBackPreview(animate: Boolean) {
        if (animate && !settingsBackActive) return
        settingsBackActive = false
        cancelSettingsBackReturn()
        if (!animate || settingsBackPose == 0f || !canPreviewSettingsBack() || !ValueAnimator.areAnimatorsEnabled()) {
            renderSettingsBackPose(0f)
            return
        }
        val animation = ValueAnimator.ofFloat(settingsBackPose, 0f).apply {
            duration = 180L
            interpolator = DecelerateInterpolator()
            addUpdateListener { if (settingsBackReturn === it) renderSettingsBackPose(it.animatedValue as Float) }
            addListener(object : AnimatorListenerAdapter() {
                override fun onAnimationEnd(animation: Animator) {
                    if (settingsBackReturn === animation) settingsBackReturn = null
                }
            })
        }
        settingsBackReturn = animation
        animation.start()
    }

    private fun cancelSettingsBackReturn() {
        val previous = settingsBackReturn
        settingsBackReturn = null
        previous?.cancel()
    }

    private fun renderSettingsBackPose(progress: Float) {
        settingsBackPose = progress
        val direction = if (settingsBackFromRight) -1 else 1
        val offset = progress * dp(24) * direction
        for (view in settingsBackViews) view.translationX = offset
    }

    /** Preserve an unfinished chooser separately from the route it has not changed yet. */
    fun saveChooser(): Bundle? {
        pendingChooser?.let { return Bundle(it) }
        val current = modal?.takeUnless { it.isDismissalPending } ?: return null
        if (chooserWasScrolled()) cancelChooserPlacement()
        return chooserPlacement?.let(::Bundle) ?: Bundle().apply {
            putString("selected", destination.name)
            if (!current.body.isInTouchMode) {
                putString("focus", choices.entries.firstOrNull { it.value.isFocused }?.key?.name
                    ?: "cancel".takeIf { chooserCancel?.isFocused == true })
            }
            (chooserScrollRestore?.pendingPosition ?: current.body.mainRootDialogScrollPosition())
                ?.let { putInt("scroll", it) }
        }
    }

    fun restoreChooser(state: Bundle?) {
        pendingChooser = state?.let(::Bundle)
        requestLayout()
    }

    fun cancelChooserRestore() {
        pendingChooser = null
        removeCallbacks(restoreChooser)
        cancelChooserPlacement()
    }

    private fun cancelChooserPlacement() {
        chooserPlacement = null
        chooserInitialScroll = null
        releaseChooserPlacement?.invoke()
        chooserScrollRestore?.close()
        chooserScrollRestore = null
    }

    private fun chooserWasScrolled() = chooserInitialScroll?.let { (viewport, position, generation) ->
        viewport.state.value != position || viewport.accessibilityScrollGeneration != generation
    } == true

    private fun restoreChooserIfReady() {
        val state = pendingChooser ?: return
        if (!isAttachedToWindow || !isShown || !hasWindowFocus() || !isLaidOut || isLayoutRequested) return
        if (closed || state.getString("selected") != destination.name) {
            cancelChooserRestore()
            return
        }
        pendingChooser = null
        if (layoutMode == MainRootNavigationLayout.Chooser) openChooser(state)
    }

    /** Save only an actual keyboard navigation owner, separately from the selected route. */
    fun keyboardNavigationDestination(): MobileTab? {
        if (closed || !isShown || isInTouchMode) return null
        val focused = findFocus()?.takeIf { it.isShown } ?: return null
        return (barButtons.entries + railButtons.entries).firstOrNull { it.value === focused }?.key
            ?: MobileTab.Account.takeIf { focused === settings.accessibilityAction }
            ?: destination.takeIf { focused === chooser }
    }

    /** The replacement host's neutral focus is the only owner this restore may replace. */
    fun restoreNavigationFocus(tab: MobileTab, selected: MobileTab, fallback: View) {
        cancelNavigationFocusRestore()
        if (closed || !tab.available) return
        val focused = rootView.findFocus()
        if (focused != null && focused !== fallback) return
        navigationFocusRestore = NavigationFocusRestore(tab, selected, fallback)
        if (isAttachedToWindow) observeNavigationRestoreFocus()
        requestLayout()
    }

    fun cancelNavigationFocusRestore() {
        navigationFocusRestore = null
        navigationRestoreObserver?.takeIf { it.isAlive }?.removeOnGlobalFocusChangeListener(navigationRestoreFocusListener)
        navigationRestoreObserver = null
    }

    private fun observeNavigationRestoreFocus() {
        if (navigationFocusRestore == null || navigationRestoreObserver != null) return
        navigationRestoreObserver = rootView.viewTreeObserver.also {
            it.addOnGlobalFocusChangeListener(navigationRestoreFocusListener)
        }
    }

    private fun restoreNavigationFocusIfReady(childrenLaidOut: Boolean = false) {
        val pending = navigationFocusRestore ?: return
        val focused = rootView.findFocus()
        if (closed || focused != null && focused !== pending.fallback) {
            cancelNavigationFocusRestore()
            return
        }
        if (!isAttachedToWindow || !isShown || !hasWindowFocus()) return
        if (!childrenLaidOut && (!isLaidOut || isLayoutRequested)) return
        val target = when {
            layoutMode == MainRootNavigationLayout.Rail -> railButtons[pending.destination]
            pending.destination == MobileTab.Account -> settings.accessibilityAction
            layoutMode == MainRootNavigationLayout.Bar -> barButtons[pending.destination]
            layoutMode == MainRootNavigationLayout.Chooser -> chooser
            else -> null
        }
        cancelNavigationFocusRestore()
        if (target == null || !target.isShown || !target.isEnabled || !target.isFocusable ||
            !target.isLaidOut || target.width <= 0 || target.height <= 0 ||
            target.isInTouchMode && !target.isFocusableInTouchMode) return
        if (target.requestFocus()) target.requestRectangleOnScreen(Rect(0, 0, target.width, target.height), true)
    }

    override fun onAttachedToWindow() {
        super.onAttachedToWindow()
        observeNavigationRestoreFocus()
    }

    override fun onWindowFocusChanged(hasWindowFocus: Boolean) {
        super.onWindowFocusChanged(hasWindowFocus)
        if (!hasWindowFocus) {
            cancelNavigationFocusRestore()
            navigationFocusHandoff = null
            endSettingsBackPreview(animate = false)
        } else {
            restoreNavigationFocusIfReady()
            post(restoreChooser)
        }
    }

    override fun onDetachedFromWindow() {
        cancelNavigationFocusRestore()
        navigationFocusHandoff = null
        endSettingsBackPreview(animate = false)
        super.onDetachedFromWindow()
    }

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        val width = MeasureSpec.getSize(widthMeasureSpec) - paddingLeft - paddingRight
        val maxButtonWidth = barButtons.values.maxOf { it.preferredWidth(false) }
        val next = mainRootNavigationLayout(width, resources.displayMetrics.density, maxButtonWidth, primary.size)
        if (layoutMode != next) {
            val wasChooser = layoutMode == MainRootNavigationLayout.Chooser
            // The sheet can own window focus while its keyboard opener retains focus in this window.
            val closingFocusedChooser = wasChooser && modal != null && chooser.isFocused && !chooser.isInTouchMode
            // A resize changes the navigation's presentation, not the user's keyboard target.
            // Capture only a focused navigation control; an editor in the page keeps its focus.
            val focused = findFocus().takeIf { hasWindowFocus() || closingFocusedChooser }
            val focusedTab = (barButtons.entries + railButtons.entries)
                .firstOrNull { it.value === focused }?.key
                ?: MobileTab.Account.takeIf { focused === settings.accessibilityAction }
            val pendingDestination = navigationFocusHandoff?.takeIf {
                hasWindowFocus() && rootView.findFocus() === it.fallback
            }?.destination
            val focusDestination = pendingDestination ?: focusedTab ?: destination.takeIf { focused === chooser }
            val replacement = focusDestination?.let { tab ->
                when {
                    next == MainRootNavigationLayout.Rail -> railButtons[tab]
                    tab == MobileTab.Account -> settings.accessibilityAction
                    next == MainRootNavigationLayout.Bar -> barButtons[tab]
                    else -> chooser
                }
            }
            navigationFocusHandoff = null
            layoutMode = next
            rail.visibility = if (next == MainRootNavigationLayout.Rail) VISIBLE else GONE
            bottom.visibility = if (next == MainRootNavigationLayout.Rail) GONE else VISIBLE
            settings.visibility = if (next == MainRootNavigationLayout.Rail) INVISIBLE else VISIBLE
            chooser.visibility = if (next == MainRootNavigationLayout.Chooser) VISIBLE else GONE
            barButtons.values.forEach { it.visibility = if (next == MainRootNavigationLayout.Bar) VISIBLE else GONE }
            if (wasChooser) {
                cancelChooserRestore()
                modal?.close()
                modal = null
                chooserCancel = null
                choices.clear()
            }
            revealed = null
            if (replacement != null && replacement !== focused) {
                // Hiding the old control may make Android choose a temporary fallback.
                // A different focus owner before layout wins over this handoff.
                navigationFocusHandoff = NavigationFocusHandoff(
                    checkNotNull(focusDestination), replacement, rootView.findFocus(), closingFocusedChooser,
                )
            }
        }
        val density = resources.displayMetrics.density
        // Match the three pixel-rounded reservations in NativeCenteredTopBarLayout.
        val edge = (toolbarStyle.action.sizeDp * density).roundToInt() +
            (toolbarStyle.compactEdgeInsetDp * density).roundToInt() +
            (toolbarStyle.centeredPaddingDp * density).roundToInt()
        val paneWidth = width - if (next == MainRootNavigationLayout.Rail) rail.layoutParams.width else 0
        val titleWidth = title.maxIntrinsicTextWidth()
        val accountWidth = inlineCaption.maxIntrinsicTextWidth()
        val hasAccount = caption.getText().isNotEmpty()
        val inline = hasAccount && destination == MobileTab.Files && next == MainRootNavigationLayout.Rail &&
            MeasureSpec.getSize(heightMeasureSpec) < dp(480) && resources.configuration.fontScale <= 1f &&
            titleWidth + dp(16) + accountWidth <= paneWidth - 2 * edge &&
            maxOf(title.intrinsicTextHeight(titleWidth), inlineCaption.intrinsicTextHeight(accountWidth)) <= dp(48)
        inlineCaption.visibility = if (inline) VISIBLE else GONE
        caption.visibility = if (hasAccount && !inline) VISIBLE else GONE
        caption.setPaddingRelative(edge, 0, dp(16), dp(8))
        if (next == MainRootNavigationLayout.Rail) {
            for (button in railButtons.values) {
                button.layoutParams.height = maxOf(dp(64), button.intrinsicHeight(rail.layoutParams.width))
            }
        } else if (next == MainRootNavigationLayout.Bar) {
            for (button in barButtons.values) {
                button.layoutParams.height = maxOf(dp(48), button.intrinsicHeight(width / primary.size))
            }
        } else {
            chooser.layoutParams.height = maxOf(dp(64), chooser.intrinsicHeight(width.coerceAtLeast(0)))
        }
        // Feedback remains scrollable at large text sizes and with the keyboard open.
        if (feedbackScroll.visibility == VISIBLE) {
            feedback.measure(MeasureSpec.makeMeasureSpec(width.coerceAtLeast(0), MeasureSpec.AT_MOST), MeasureSpec.UNSPECIFIED)
            val limit = MeasureSpec.getSize(heightMeasureSpec) / 3
            feedbackScroll.layoutParams.height = minOf(feedback.measuredHeight, limit)
        }
        super.onMeasure(widthMeasureSpec, heightMeasureSpec)
    }

    override fun onLayout(changed: Boolean, left: Int, top: Int, right: Int, bottom: Int) {
        super.onLayout(changed, left, top, right, bottom)
        updateSettingsCue()
        if (layoutMode == MainRootNavigationLayout.Rail) {
            val viewport = rail.viewport
            if (revealed != destination || railViewportHeight != viewport.height || railContentHeight != railRows.height) {
                revealed = destination
                railViewportHeight = viewport.height
                railContentHeight = railRows.height
                // A height-only reflow keeps its focused row; do not scroll it away
                // merely because a different destination remains selected.
                val target = railButtons.values.firstOrNull { it.hasFocus() } ?: railButtons.getValue(destination)
                val y = viewport.scrollY
                when {
                    target.top < y -> viewport.scrollTo(0, target.top)
                    target.bottom > y + viewport.height -> viewport.scrollTo(0, target.bottom - viewport.height)
                }
            }
        }
        restoreNavigationFocusIfReady(childrenLaidOut = true)
        if (pendingChooser != null) post(restoreChooser)
        val handoff = navigationFocusHandoff ?: return
        navigationFocusHandoff = null
        if (closed || !isAttachedToWindow || (!hasWindowFocus() && !handoff.closingChooser) ||
            rootView.findFocus() !== handoff.fallback || !handoff.target.isShown) return
        if (handoff.target.requestFocus()) {
            // A focused but unselected destination may differ from the selected rail row.
            handoff.target.requestRectangleOnScreen(Rect(0, 0, handoff.target.width, handoff.target.height), true)
        }
    }

    private fun tabButton(tab: MobileTab, onInput: (() -> Unit)? = null, onClick: () -> Unit): NativeMaterialButtonView =
        ui.button(tab.label, tier = CenteralButtonTier.TEXT, onClick = onClick).apply {
            ViewCompat.setAccessibilityDelegate(this, object : AccessibilityDelegateCompat(mergedRowAccessibility) {
                override fun onInitializeAccessibilityNodeInfo(host: View, info: AccessibilityNodeInfoCompat) {
                    super.onInitializeAccessibilityNodeInfo(host, info)
                    info.roleDescription = host.context.getString(smallthingz.ui.R.string.tab)
                    info.isSelected = host.isSelected
                }

                override fun performAccessibilityAction(host: View, action: Int, args: Bundle?): Boolean {
                    val handled = super.performAccessibilityAction(host, action, args)
                    if (handled && (action == AccessibilityNodeInfoCompat.ACTION_FOCUS ||
                            action == AccessibilityNodeInfoCompat.ACTION_ACCESSIBILITY_FOCUS)) onInput?.invoke()
                    return handled
                }
            })
            bindTabPaint(this)
        }

    private fun bindTabPaint(button: NativeMaterialButtonView) {
        val selected = GradientDrawable().apply {
            cornerRadius = dp(16).toFloat()
            setColor(ui.environment.palette.surfaceContainerHigh)
        }
        button.background = StateListDrawable().apply { addState(intArrayOf(android.R.attr.state_selected), selected) }
    }

    private fun openChooser(saved: Bundle? = null) {
        if (closed || modal != null || layoutMode != MainRootNavigationLayout.Chooser || !isAttachedToWindow) return
        cancelChooserRestore()
        val restoreFocus = chooser.isFocused || !chooser.isInTouchMode
        modal = ui.dialog("Choose section", onDismiss = {
            cancelChooserRestore()
            modal = null
            chooserCancel = null
            choices.clear()
            chooser.post { if (!closed && modal == null && restoreFocus && chooser.isShown) chooser.requestFocus() }
        }, anchor = chooser) {
            val escape = View.OnKeyListener { _, code, event ->
                if (code != KeyEvent.KEYCODE_ESCAPE || !event.hasNoModifiers()) false else {
                    if (event.action == KeyEvent.ACTION_UP && !event.isCanceled) requestDismiss()
                    true
                }
            }
            var chosen = false
            for (tab in primary) {
                val button = tabButton(tab, ::cancelChooserPlacement) {
                    if (!chosen) {
                        cancelChooserPlacement()
                        chosen = true
                        requestDismiss()
                        onSelect(tab)
                    }
                }
                choices[tab] = button
                button.isSelected = tab == destination
                button.setOnKeyListener(escape)
                body.addView(button, LayoutParams(-1, maxOf(dp(48), button.intrinsicHeight(button.preferredWidth(false)))))
            }
            val cancel = ui.button("Cancel") {
                cancelChooserPlacement()
                requestDismiss()
            }
            chooserCancel = cancel
            ViewCompat.setAccessibilityDelegate(cancel, object : AccessibilityDelegateCompat(cancel.mergedRowAccessibility) {
                override fun performAccessibilityAction(host: View, action: Int, args: Bundle?): Boolean {
                    val handled = super.performAccessibilityAction(host, action, args)
                    if (handled && (action == AccessibilityNodeInfoCompat.ACTION_FOCUS ||
                            action == AccessibilityNodeInfoCompat.ACTION_ACCESSIBILITY_FOCUS)) cancelChooserPlacement()
                    return handled
                }
            })
            cancel.setOnKeyListener(escape)
            actions.addView(cancel, LayoutParams(-1, maxOf(dp(48), cancel.intrinsicHeight(cancel.preferredWidth(false)))))
            onKeyInput(::cancelChooserPlacement)
        }
        saved?.let { state ->
            chooserPlacement = state
            val current = checkNotNull(modal)
            val body = current.body
            val observer = body.viewTreeObserver
            val viewport = generateSequence(body.parent as? View) { it.parent as? View }
                .filterIsInstance<NativeVerticalViewport>().firstOrNull()
            chooserInitialScroll = viewport?.let {
                ChooserInitialScroll(it, it.state.value, it.accessibilityScrollGeneration)
            }
            val onFocus = ViewTreeObserver.OnWindowFocusChangeListener { focused -> if (focused) body.invalidate() }
            val listener = ViewTreeObserver.OnPreDrawListener {
                if (!body.hasWindowFocus() || !body.isLaidOut) return@OnPreDrawListener true
                releaseChooserPlacement?.invoke()
                if (modal !== current || chooserPlacement !== state || current.isDismissalPending) return@OnPreDrawListener true
                // A gesture made in the replacement window takes precedence over saved placement.
                val scrolled = chooserWasScrolled()
                cancelChooserPlacement()
                if (scrolled) return@OnPreDrawListener true
                val target = if (state.getString("focus") == "cancel") chooserCancel
                    else choices.entries.firstOrNull { it.key.name == state.getString("focus") }?.value
                if (target?.requestFocus() == true) {
                    target.requestRectangleOnScreen(Rect(0, 0, target.width, target.height), true)
                }
                if (state.containsKey("scroll")) chooserScrollRestore = body.restoreMainRootDialogScroll(state.getInt("scroll"))
                true
            }
            releaseChooserPlacement = {
                val tree = if (observer.isAlive) observer else body.viewTreeObserver
                if (tree.isAlive) {
                    tree.removeOnWindowFocusChangeListener(onFocus)
                    tree.removeOnPreDrawListener(listener)
                }
                releaseChooserPlacement = null
            }
            observer.addOnPreDrawListener(listener)
            observer.addOnWindowFocusChangeListener(onFocus)
            body.invalidate()
        }
    }

    private fun bindPalette() {
        val palette = ui.environment.palette
        (barButtons.values + railButtons.values + choices.values).forEach(::bindTabPaint)
        mark.bind(palette)
        toolbar.bindTitledToolbar(resources.displayMetrics.density, palette)
        bindSettingsBar()
        settings.bindToolbarAction(resources.displayMetrics.density, palette, true, NativeToolbarActionTone.NEUTRAL) {
            onSelect(MobileTab.Account)
        }
    }

    override fun close() {
        if (closed) return
        closed = true
        cancelChooserRestore()
        cancelNavigationFocusRestore()
        navigationFocusHandoff = null
        endSettingsBackPreview(animate = false)
        settingsBinding = null
        bindSettingsBar()
        modal?.close()
        modal = null
        chooserCancel = null
        choices.clear()
        paletteObserver.close()
    }
}
