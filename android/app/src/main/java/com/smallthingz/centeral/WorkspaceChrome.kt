package com.smallthingz.centeral

import android.animation.Animator
import android.animation.AnimatorListenerAdapter
import android.animation.ValueAnimator
import android.view.View
import android.view.animation.DecelerateInterpolator
import android.widget.FrameLayout
import android.widget.LinearLayout
import androidx.core.view.ViewCompat
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import smallthingz.ui.components.NativeToolbarActionTone
import smallthingz.ui.reverb.ReverbHeaderAction
import smallthingz.ui.reverb.ReverbScreenTransition
import smallthingz.ui.reverb.ReverbSettingsTopBar
import smallthingz.ui.reverb.ReverbTitledTopBarLayout
import smallthingz.ui.reverb.ReverbToolbarActionView
import smallthingz.ui.reverb.onboarding.ReverbOnboardingScreenLayout
import smallthingz.ui.text.NativeTypographyRole
import kotlin.math.roundToInt

internal enum class MobileTab(val label: String) {
    Overview("MySync"),
    Account("Settings"),
}

internal val mobileDestinations = MobileTab.entries

internal fun mobileDestination(value: String?): MobileTab =
    mobileDestinations.firstOrNull {
        it.name.equals(value, ignoreCase = true) || it.label.equals(value, ignoreCase = true)
    } ?: MobileTab.Overview

/** One root dashboard and one Settings destination, using the shared Reverb header. */
internal class WorkspaceChrome(
    private val ui: CenteralNativeUi,
    private val onSelect: (MobileTab) -> Unit,
) : LinearLayout(ui.context), AutoCloseable {
    private fun dp(value: Int) = (value * resources.displayMetrics.density).roundToInt()
    private val mark = CenteralMark(context, ui.environment.palette)
    private val title = ui.text(MobileTab.Overview.label, NativeTypographyRole.TITLE_LARGE)
    private val toolbarStyle = ui.environment.appearance.toolbars
    private val settings = ReverbToolbarActionView(context, resources.displayMetrics.density,
        ui.environment.palette, inputRoot = { this }, label = MobileTab.Account.label, rolePresent = true)
    private val toolbar = ReverbTitledTopBarLayout(context, resources.displayMetrics.density,
        ui.environment.palette, mark, title, settings, toolbarStyle)
    private val settingsBar = ReverbSettingsTopBar(context, ui.environment.theme, this)
    private val settingsMessage = ui.text("", NativeTypographyRole.BODY_MEDIUM).apply {
        accessibilityLiveRegion = ACCESSIBILITY_LIVE_REGION_POLITE
        setPaddingRelative(dp(16), 0, dp(16), dp(4))
    }
    private val progress = ReverbOnboardingScreenLayout.createLoading(context, ui.environment, ui.scope)
    val notices: LinearLayout = ui.column(gapDp = 4)
    val feedback = ui.column(gapDp = 4)
    private val feedbackScroll = ui.scroll(feedback)
    val page = FrameLayout(context)
    private val transition = ReverbScreenTransition(page)
    private var destination = MobileTab.Overview
    private var focusSettingsAfterBind = false
    private var closed = false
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
    private val paletteObserver: AutoCloseable

    init {
        orientation = VERTICAL
        ViewCompat.setAccessibilityHeading(title, true)
        settings.bindStyle(toolbarStyle.action)
        addView(toolbar, LayoutParams(-1, -2))
        addView(settingsBar, LayoutParams(-1, -2))
        addView(settingsMessage, LayoutParams(-1, -2))
        addView(progress, LayoutParams(dp(24), dp(24)).apply {
            gravity = android.view.Gravity.CENTER_HORIZONTAL
        })
        progress.visibility = GONE
        progress.accessibilityLiveRegion = ACCESSIBILITY_LIVE_REGION_POLITE
        feedback.accessibilityLiveRegion = ACCESSIBILITY_LIVE_REGION_POLITE
        addView(notices, LayoutParams(-1, -2))
        addView(feedbackScroll, LayoutParams(-1, -2))
        addView(page, LayoutParams(-1, 0, 1f))
        bindPalette()
        paletteObserver = ui.observePalette(::bindPalette)
    }

    fun showFeedback(visible: Boolean) {
        feedbackScroll.visibility = if (visible) VISIBLE else GONE
    }

    fun bind(tab: MobileTab, working: String?) {
        val changed = destination != tab
        // Keyboard-activated toolbar navigation carries focus only when the outgoing
        // toolbar owns it. Touch and current page controls are never forcibly focused.
        val focusHome = changed && destination == MobileTab.Account && settingsBar.hasFocus()
        focusSettingsAfterBind = changed && tab == MobileTab.Account && settings.accessibilityAction.isFocused
        if (changed && destination == MobileTab.Account) {
            endSettingsBackPreview(animate = false)
            settingsBinding = null
        }
        destination = tab
        if (changed) bindSettingsBar()
        if (focusHome) settings.accessibilityAction.requestFocus()
        progress.contentDescription = working
        progress.visibility = if (working == null) GONE else VISIBLE
        progress.setPresentationActive(working != null && isShown && hasWindowFocus())
        transition.transitionTo(tab)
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
        if (destination == MobileTab.Account) {
            bindSettingsBar()
            if (focusSettingsAfterBind) {
                focusSettingsAfterBind = false
                // Reverb owns the actual Back/Undo and Apply focus targets.
                settingsBar.requestFocus(View.FOCUS_FORWARD)
            }
        }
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


    override fun onWindowFocusChanged(hasWindowFocus: Boolean) {
        super.onWindowFocusChanged(hasWindowFocus)
        progress.setPresentationActive(hasWindowFocus && progress.visibility == VISIBLE)
        if (!hasWindowFocus) {
            focusSettingsAfterBind = false
            transition.cancel()
            endSettingsBackPreview(animate = false)
        }
    }

    override fun onDetachedFromWindow() {
        progress.setPresentationActive(false)
        transition.cancel()
        endSettingsBackPreview(animate = false)
        super.onDetachedFromWindow()
    }

    private fun bindPalette() {
        val palette = ui.environment.palette
        mark.bind(palette)
        toolbar.bindTitledToolbar(resources.displayMetrics.density, palette)
        bindSettingsBar()
        val glyph = requireNotNull(context.getDrawable(R.drawable.ic_nav_account)).mutate()
        glyph.setTint(palette.onSurface)
        settings.setGlyph(glyph, palette.onSurface)
        settings.bindToolbarAction(resources.displayMetrics.density, palette, true, NativeToolbarActionTone.NEUTRAL) {
            onSelect(MobileTab.Account)
        }
        ReverbOnboardingScreenLayout.bindLoading(progress, ui.environment)
    }

    override fun close() {
        if (closed) return
        closed = true
        transition.close()
        progress.setPresentationActive(false)
        endSettingsBackPreview(animate = false)
        settingsBinding = null
        bindSettingsBar()
        paletteObserver.close()
    }
}
