package com.smallthingz.centeral.nativeui

import android.content.Context
import android.graphics.Color
import android.graphics.drawable.GradientDrawable
import android.os.Build
import android.os.Bundle
import android.text.Editable
import android.text.InputType
import android.text.TextUtils
import android.text.TextWatcher
import android.util.TypedValue
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.view.WindowManager
import android.view.accessibility.AccessibilityNodeInfo
import android.view.inputmethod.InputMethodManager
import android.widget.LinearLayout
import android.widget.TextView
import androidx.activity.ComponentActivity
import com.smallthingz.centeral.R
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.lifecycle.DefaultLifecycleObserver
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleOwner
import java.util.IdentityHashMap
import kotlin.math.roundToInt
import kotlinx.coroutines.CoroutineScope
import smallthingz.ui.MotionDurationScale
import smallthingz.ui.components.NativeActionSheetStyle
import smallthingz.ui.components.NativeButtonColorRole
import smallthingz.ui.components.NativeButtonPalette
import smallthingz.ui.components.NativeButtonTouchTarget
import smallthingz.ui.components.NativeCircularProgress
import smallthingz.ui.components.NativeColorScheme
import smallthingz.ui.components.NativeDarkSurfacePreset
import smallthingz.ui.components.NativeGroupLayout
import smallthingz.ui.components.NativeHorizontalSeparator
import smallthingz.ui.components.NativeLabeledTextField
import smallthingz.ui.components.NativeLabeledTextFieldStyle
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.components.NativeMaterialSwitchView
import smallthingz.ui.components.NativeModalWindowRuntime
import smallthingz.ui.components.NativeScreenSpacing
import smallthingz.ui.components.NativeStatusBarProtection
import smallthingz.ui.components.NativeText
import smallthingz.ui.components.NativeTextStyle
import smallthingz.ui.components.NativeToggleRow
import smallthingz.ui.components.NativeWindowInsetsBinding
import smallthingz.ui.reverb.ReverbDesign
import smallthingz.ui.reverb.ReverbEnvironment
import smallthingz.ui.text.NativeTypographyRole
import smallthingz.ui.text.TextStyle
import smallthingz.ui.text.view.ParagraphView
import smallthingz.ui.util.closePreservingPrimaryFailure

internal enum class CenteralTextTone {
    DEFAULT, MUTED, ERROR, SHARING_SUPPORTING;

    fun color(palette: NativeColorScheme, dark: Boolean): Int = when (this) {
        DEFAULT -> palette.ink
        MUTED -> palette.muted
        ERROR -> palette.error
        // The original Centeral theme fixes the AlertDialog supporting ink in both modes.
        SHARING_SUPPORTING -> if (dark) 0xFFA3B9B7.toInt() else 0xFF526567.toInt()
    }
}

// Stock Centeral uses an untextured Material AlertDialog, whose title inherits headlineSmall.
internal object SharingReviewSheet {

    fun dimAmount(context: Context): Float {
        // The retained activity uses Theme.Material.NoActionBar in both palette modes. Its
        // AlertDialog inherits platform window dimming, not a Material bottom-sheet scrim.
        val theme = context.resources.newTheme()
        theme.applyStyle(android.R.style.Theme_Material_NoActionBar, true)
        val dialogTheme = TypedValue()
        if (theme.resolveAttribute(android.R.attr.dialogTheme, dialogTheme, true) && dialogTheme.resourceId != 0) {
            theme.applyStyle(dialogTheme.resourceId, true)
        }
        val attrs = theme.obtainStyledAttributes(R.styleable.CenteralSharingReviewDim)
        return try {
            // PhoneWindow defaults to dimming floating windows unless the theme overrides it.
            val floating = attrs.getBoolean(R.styleable.CenteralSharingReviewDim_android_windowIsFloating, false)
            if (attrs.getBoolean(R.styleable.CenteralSharingReviewDim_android_backgroundDimEnabled, floating))
                attrs.getFloat(R.styleable.CenteralSharingReviewDim_android_backgroundDimAmount, 0.5f).coerceIn(0f, 1f)
            else 0f
        } finally {
            attrs.recycle()
        }
    }

    // Use the preset only for surface paint, never its dark color resolver. Both stock
    // palettes have a flat fill with no exterior stroke; their actual colors are set below.
    val flatSurface = NativeDarkSurfacePreset.Amoled.copy(
        backgroundGrain = 0f, foregroundGrain = 0f, borderWidthDp = 0f,
    )

    val appearance = ReverbDesign.appearance.let { base ->
        base.copy(
            modals = base.modals.copy(sheet = base.modals.sheet.copy(
                titleRole = NativeTypographyRole.HEADLINE_SMALL,
                maxWidthDp = 560f, // BasicAlertDialog's upper bound, not the generic sheet's 640dp.
                actionsGapDp = 0f, // Both review buttons are inside the bounded body, not the outer action slot.
            )),
            backdrops = base.backdrops.copy(windowGrainSeed = null),
        )
    }
}

internal enum class CenteralButtonTier { FILLED, OUTLINED, TEXT, ERROR_TEXT, TEXT_SMALL_CORNERS }

// The stock sharing dialog inherits Centeral's colors, not the system accent or window grain.
private fun resolveSharingActionPalette(palette: NativeColorScheme, dark: Boolean) = NativeButtonPalette(
    accent = if (dark) 0xFF76D3CC.toInt() else 0xFF087E82.toInt(),
    onAccent = if (dark) 0xFF172D30.toInt() else Color.WHITE,
    content = if (dark) 0xFFE7F0EF.toInt() else 0xFF172D30.toInt(),
    muted = CenteralTextTone.SHARING_SUPPORTING.color(palette, dark),
    quietSurface = palette.buttonPalette.quietSurface,
    tonalSurface = palette.buttonPalette.tonalSurface,
    onTonal = palette.buttonPalette.onTonal,
    errorSurface = palette.buttonPalette.errorSurface,
    onError = palette.buttonPalette.onError,
    raisedSurface = palette.buttonPalette.raisedSurface,
)

internal fun NativeMaterialButtonView.decorateMergedAccessibility(
    onFocusHandled: (() -> Unit)? = null,
    updateNode: (AccessibilityNodeInfo) -> Unit = {},
) {
    val row = mergedRowAccessibility
    accessibilityDelegate = object : View.AccessibilityDelegate() {
        override fun onInitializeAccessibilityNodeInfo(host: View, info: AccessibilityNodeInfo) {
            row.onInitializeAccessibilityNodeInfo(host, info)
            updateNode(info)
        }

        override fun performAccessibilityAction(host: View, action: Int, args: Bundle?): Boolean {
            val handled = row.performAccessibilityAction(host, action, args)
            if (handled && (action == AccessibilityNodeInfo.ACTION_FOCUS ||
                    action == AccessibilityNodeInfo.ACTION_ACCESSIBILITY_FOCUS)) onFocusHandled?.invoke()
            return handled
        }
    }
}

/** Main-thread owner for the activity window and its retained Kotlin-UI widgets. */
internal class CenteralNativeUi(val activity: ComponentActivity, dark: Boolean) : AutoCloseable {
    val context: Context get() = activity
    var environment = ReverbEnvironment(context, dark)
        private set
    private val runtime = NativeModalWindowRuntime(context)
    val scope: CoroutineScope get() = runtime.scope

    private var darkTheme = dark
    private var sharingActionPalette = resolveSharingActionPalette(environment.palette, dark)

    private var closed = false
    private var windowBinding: WindowBinding? = null
    private val backdrop = ReverbDesign.windowBackdrop(environment.palette)
    private val controls = IdentityHashMap<View, Control>()
    private val paletteObservers = LinkedHashMap<Any, () -> Unit>()
    private val dialogs = mutableListOf<CenteralNativeDialog>()

    private val windowLifecycle = object : DefaultLifecycleObserver {
        override fun onStart(owner: LifecycleOwner) = runtime.setStarted(true)
        override fun onStop(owner: LifecycleOwner) = runtime.setStarted(false)
        override fun onDestroy(owner: LifecycleOwner) = close()
    }

    init {
        check(activity.lifecycle.currentState != Lifecycle.State.DESTROYED)
        activity.lifecycle.addObserver(windowLifecycle)
    }

    fun bindWindow(root: View, onInsets: (WindowInsetsCompat) -> Unit = {}) {
        checkOpen()
        val existing = windowBinding
        if (existing?.root === root) {
            existing.onInsets = onInsets
            existing.latest?.let(onInsets)
            return
        }
        check(existing == null) { "CenteralNativeUi already owns an activity content root" }
        val window = activity.window
        WindowCompat.setDecorFitsSystemWindows(window, false)
        @Suppress("DEPRECATION")
        run {
            window.statusBarColor = Color.TRANSPARENT
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) window.navigationBarColor = Color.TRANSPARENT
            window.setSoftInputMode(WindowManager.LayoutParams.SOFT_INPUT_ADJUST_RESIZE)
        }
        if (Build.VERSION.SDK_INT >= 29) root.isForceDarkAllowed = false
        window.setBackgroundDrawable(backdrop)
        // Reverb pairs a fixed, contrasting status surface with fixed status icon polarity.
        val protection = ReverbDesign.statusBarProtection(context)
        protection.applyWindowAppearance(window)
        windowBinding = WindowBinding(root, protection, onInsets)
        applyNavigationAppearance(root)
    }

    fun setDark(dark: Boolean) {
        checkOpen()
        if (darkTheme == dark) return
        darkTheme = dark
        val next = environment.withPalette(ReverbDesign.appearance.resolveColorScheme(context, dark))
        environment = next
        sharingActionPalette = resolveSharingActionPalette(next.palette, dark)
        ReverbDesign.bindWindowBackdrop(backdrop, next.palette)
        windowBinding?.root?.let(::applyNavigationAppearance)
        for ((view, control) in controls.toMap()) {
            if (environment !== next || closed) return
            if (controls[view] === control) control.rebind(next)
        }
        for (dialog in dialogs.toList()) {
            if (environment !== next || closed) return
            dialog.bindTheme(next.theme)
        }
        for ((key, observer) in paletteObservers.toMap()) {
            if (environment !== next || closed) return
            if (paletteObservers[key] === observer) observer()
        }
    }

    fun observePalette(onChanged: () -> Unit): AutoCloseable {
        checkOpen()
        val key = Any()
        paletteObservers[key] = onChanged
        return AutoCloseable { paletteObservers.remove(key) }
    }

    fun column(vararg children: View, gapDp: Int = NativeScreenSpacing.CONTROL_GAP_DP): LinearLayout =
        linearLayout(LinearLayout.VERTICAL, children, gapDp)

    fun row(vararg children: View, gapDp: Int = NativeScreenSpacing.CONTROL_GAP_DP): LinearLayout =
        linearLayout(LinearLayout.HORIZONTAL, children, gapDp)

    fun scroll(content: View, initialScrollPosition: Int = 0): CenteralNativeScroll {
        checkOpen()
        return track(CenteralNativeScroll(content, initialScrollPosition, environment),
            dispose = CenteralNativeScroll::close, rebind = CenteralNativeScroll::bindTheme)
    }

    fun text(
        text: String,
        role: NativeTypographyRole = NativeTypographyRole.BODY_LARGE,
        tone: CenteralTextTone = CenteralTextTone.DEFAULT,
        style: TextStyle? = null,
    ): ParagraphView = track(environment.paragraph(context, text, role, tone.color(environment.palette, darkTheme))) { view, next ->
        val color = tone.color(next.palette, darkTheme)
        if (style == null) {
            next.bindParagraphStyle(view, role, color)
        } else {
            view.setTypography(style, next.textDensity, next.sharedFontResolver)
            view.animateTextColor(color)
        }
    }

    fun selectableText(text: String, tone: CenteralTextTone = CenteralTextTone.DEFAULT): TextView {
        val metrics = NativeTypographyRole.BODY_LARGE.style
        val view = NativeText(context, environment.palette.settingsControls,
            NativeTextStyle(metrics.fontSizeSp, metrics.lineHeightSp, metrics.fontWeight)).apply {
            this.text = text
            setTextIsSelectable(true)
        }
        return track(view, rebind = { label, next ->
            label.applyPalette(next.palette.settingsControls)
            label.setTextColor(tone.color(next.palette, darkTheme))
        })
    }

    fun divider(sharingReview: Boolean = false): View = track(NativeHorizontalSeparator(context)) { view, next ->
        // Stock sharing uses CenteralTheme's outlineVariant, not the platform accent palette.
        view.setColor(when {
            !sharingReview -> next.palette.outlineVariant
            darkTheme -> 0xFF30464B.toInt()
            else -> 0xFFD6E0DD.toInt()
        })
    }

    fun button(label: String, enabled: Boolean = true, onClick: () -> Unit): NativeMaterialButtonView =
        button(label, enabled, CenteralButtonTier.FILLED, onClick)

    fun button(
        label: String,
        enabled: Boolean = true,
        tier: CenteralButtonTier,
        onClick: () -> Unit,
    ): NativeMaterialButtonView = createButton(label, enabled, tier, separateTouchTarget = false, onClick = onClick)

    fun buttonTouchTarget(
        label: String, enabled: Boolean, tier: CenteralButtonTier, onClick: () -> Unit,
    ): NativeButtonTouchTarget =
        NativeButtonTouchTarget(createButton(label, enabled, tier, separateTouchTarget = true, onClick = onClick))

    fun sharingReviewSheetStyle(): NativeActionSheetStyle {
        // The sheet recipe reads its fill from background; stock AlertDialog reads surfaceContainerHigh.
        val colors = environment.palette.copy(
            background = if (darkTheme) 0xFF1D3036.toInt() else Color.WHITE,
            onSurface = sharingActionPalette.content,
            onSurfaceVariant = sharingActionPalette.muted,
            scrim = Color.BLACK,
            surfacePreset = SharingReviewSheet.flatSurface,
        )
        val density = environment.textDensity
        val style = SharingReviewSheet.appearance.actionSheetStyle(density, environment.sharedFontResolver, colors)
        // Stock leaves 16dp below the title. The bounded body already supplies a reclaimable
        // top inset. Subtract its rounded pixels so fractional display densities stay exact.
        val gapPx = dp(16f) - dp(NativeScreenSpacing.CONTROL_GAP_DP.toFloat())
        return style.copy(recipe = style.recipe.copy(
            bodyGapDp = gapPx / density.density, scrimAlpha = SharingReviewSheet.dimAmount(context),
        ))
    }

    fun sharingProgress(): NativeCircularProgress = track(
        NativeCircularProgress(context, sharingActionPalette.accent, runtime.frames, scope,
            { scope.coroutineContext[MotionDurationScale]?.scaleFactor ?: 1f }, strokeWidthDp = 4f),
    ) { indicator, _ -> indicator.setColor(sharingActionPalette.accent) }

    fun sharingActionTarget(
        label: String, enabled: Boolean, tier: CenteralButtonTier, onClick: () -> Unit,
    ): NativeButtonTouchTarget {
        require(tier == CenteralButtonTier.FILLED || tier == CenteralButtonTier.TEXT ||
            tier == CenteralButtonTier.TEXT_SMALL_CORNERS)
        return NativeButtonTouchTarget(createButton(label, enabled, tier,
            separateTouchTarget = true, sharingAction = true, onClick = onClick))
    }

    private fun createButton(
        label: String, enabled: Boolean, tier: CenteralButtonTier, separateTouchTarget: Boolean,
        sharingAction: Boolean = false, onClick: () -> Unit,
    ): NativeMaterialButtonView {
        checkOpen()
        val recipes = environment.appearance.buttons
        val baseRecipe = when (tier) {
            CenteralButtonTier.FILLED -> recipes.filled
            CenteralButtonTier.OUTLINED -> recipes.text.copy(surface = recipes.filled.surface)
            CenteralButtonTier.TEXT_SMALL_CORNERS -> recipes.text.copy(surface = recipes.text.surface.copy(radiusDp = 8f))
            CenteralButtonTier.TEXT, CenteralButtonTier.ERROR_TEXT -> recipes.text
        }
        // A bare button owns its full hit area. A touch target can leave the surface at its natural height.
        val recipe = when {
            sharingAction -> baseRecipe.copy(disabledPaint = baseRecipe.disabledPaint.copy(
                content = NativeButtonColorRole.MUTED,
                containerOpacity = if (tier == CenteralButtonTier.FILLED) 0.1f else null,
            ))
            separateTouchTarget -> baseRecipe
            else -> baseRecipe.copy(surface = baseRecipe.surface.copy(
                minimumHeightDp = maxOf(baseRecipe.surface.minimumHeightDp, baseRecipe.minimumTouchTargetDp),
            ))
        }
        val view = NativeMaterialButtonView(context, recipe, environment.textDensity,
            environment.sharedFontResolver, onClick = {})
        val outline = if (tier == CenteralButtonTier.OUTLINED) GradientDrawable().also {
            it.cornerRadius = dp(recipe.surface.radiusDp ?: 20f).toFloat()
            it.setColor(Color.TRANSPARENT)
            view.background = it
        } else null
        val control = ButtonControl(view, label, enabled, onClick, outline, tier, sharingAction)
        controls[view] = control
        control.rebind(environment)
        return view
    }

    fun bindButton(view: NativeMaterialButtonView, label: String, enabled: Boolean = true, onClick: () -> Unit) {
        val control = requireNotNull(controls[view] as? ButtonControl) { "Button belongs to a different owner" }
        control.label = label
        control.enabled = enabled
        control.onClick = onClick
        control.rebind(environment)
    }

    fun field(label: String, value: String, onChanged: (String) -> Unit): NativeLabeledTextField {
        checkOpen()
        val palette = environment.palette
        val view = NativeLabeledTextField(context, palette.settingsControls, label,
            NativeLabeledTextFieldStyle(errorColor = palette.error))
        view.editor.inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_CAP_SENTENCES
        view.editor.setSingleLine(true)
        val control = FieldControl(view)
        controls[view] = control
        control.bind(value, onChanged)
        return view
    }

    fun bindField(view: NativeLabeledTextField, value: String, onChanged: (String) -> Unit) {
        val control = requireNotNull(controls[view] as? FieldControl) { "Field belongs to a different owner" }
        control.bind(value, onChanged)
    }

    fun toggle(
        label: String,
        checked: Boolean,
        enabled: Boolean = true,
        onChanged: (Boolean) -> Unit,
    ): NativeToggleRow {
        checkOpen()
        val control = ToggleControl(checked, enabled, onChanged,
            environment.paragraph(context, label, NativeTypographyRole.BODY_LARGE, environment.palette.ink))
        controls[control.view] = control
        control.rebind(environment)
        return control.view
    }

    fun bindToggle(view: NativeToggleRow, checked: Boolean, enabled: Boolean = true, onChanged: (Boolean) -> Unit) {
        val control = requireNotNull(controls[view] as? ToggleControl) { "Toggle belongs to a different owner" }
        control.checked = checked
        control.enabled = enabled
        control.onChanged = onChanged
        control.rebind(environment)
    }

    internal fun dashboardRow(): com.smallthingz.centeral.DashboardNativeRow =
        track(com.smallthingz.centeral.DashboardNativeRow(this)) { row, _ -> row.bindDashboardPalette() }

    fun group(vararg children: View): NativeGroupLayout {
        checkOpen()
        val recipe = environment.appearance.groupSurfaces.settingsGroup
        val view = recipe.create(context)
        children.forEach { view.addRow(it) }
        return track(view, rebind = { group, next -> recipe.bind(group, next.palette) })
    }

    fun dialog(
        title: String,
        onDismiss: () -> Unit,
        anchor: View? = null,
        pinHeader: Boolean = false,
        content: CenteralNativeDialog.() -> Unit,
    ): CenteralNativeDialog = dialog(title, onDismiss, anchor, pinHeader, null, content = content)

    fun dialog(
        title: String, onDismiss: () -> Unit, anchor: View?, pinHeader: Boolean,
        sheetStyle: (() -> NativeActionSheetStyle)?, bodyToActionsGapDp: Int = 0, content: CenteralNativeDialog.() -> Unit,
    ): CenteralNativeDialog {
        checkOpen()
        val launchAnchor = requireNotNull(anchor ?: dialogs.lastOrNull()?.body ?: windowBinding?.root) {
            "Bind the activity content root before opening a dialog"
        }
        require(launchAnchor.isAttachedToWindow) { "Attach the activity or parent sheet before opening a dialog" }
        val parent = dialogs.lastOrNull { it.contains(launchAnchor) }
        val handle = CenteralNativeDialog(this, launchAnchor, parent, title, onDismiss, pinHeader, sheetStyle)
        dialogs.add(handle)
        try {
            handle.content()
            handle.show(bodyToActionsGapDp)
        } catch (failure: Throwable) {
            throw checkNotNull(closePreservingPrimaryFailure(failure, handle::close))
        }
        return handle
    }

    internal fun isTopDialog(dialog: CenteralNativeDialog): Boolean = !closed && dialogs.lastOrNull() === dialog

    internal fun removeDialog(dialog: CenteralNativeDialog) {
        dialogs.remove(dialog)
        var failure: Throwable? = null
        for (child in dialogs.toList().asReversed()) {
            if (child.parentDialog === dialog) {
                failure = closePreservingPrimaryFailure(failure, child::close)
            }
        }
        failure?.let { throw it }
    }

    /** Retire resources for a subtree that the route will not mount again. */
    fun release(view: View) {
        var failure: Throwable? = null
        if (view is ViewGroup) {
            val children = List(view.childCount) { view.getChildAt(it) }
            for (child in children) failure = closePreservingPrimaryFailure(failure) { release(child) }
        }
        controls.remove(view)?.let { failure = closePreservingPrimaryFailure(failure, it::close) }
        failure?.let { throw it }
    }

    override fun close() {
        if (closed) return
        closed = true
        activity.lifecycle.removeObserver(windowLifecycle)
        paletteObservers.clear()
        var failure: Throwable? = null
        for (dialog in dialogs.toList().asReversed()) {
            failure = closePreservingPrimaryFailure(failure, dialog::close)
        }
        for (view in controls.keys.toList()) {
            failure = closePreservingPrimaryFailure(failure) { controls.remove(view)?.close() }
        }
        failure = closePreservingPrimaryFailure(failure) { windowBinding?.close() }
        windowBinding = null
        failure = closePreservingPrimaryFailure(failure, runtime::close)
        failure?.let { throw it }
    }

    internal fun dp(value: Float): Int = (value * environment.textDensity.density).roundToInt()

    private fun checkOpen() = check(!closed) { "CenteralNativeUi is closed" }

    @Suppress("DEPRECATION")
    private fun applyNavigationAppearance(root: View) {
        val window = activity.window
        val themedNavigation = Build.VERSION.SDK_INT >= Build.VERSION_CODES.O_MR1
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.P) {
            // Reverb still owns the status foreground; only navigation follows the legacy policy.
            val color = if (themedNavigation) environment.palette.background else Color.BLACK
            if (window.navigationBarColor != color) window.navigationBarColor = color
        }
        WindowCompat.getInsetsController(window, root).isAppearanceLightNavigationBars = themedNavigation && !darkTheme
    }

    private fun linearLayout(orientation: Int, views: Array<out View>, gapDp: Int): LinearLayout {
        checkOpen()
        require(gapDp >= 0)
        val gap = dp(gapDp.toFloat())
        return LinearLayout(context).apply {
            this.orientation = orientation
            if (orientation == LinearLayout.HORIZONTAL) gravity = Gravity.CENTER_VERTICAL
            views.forEachIndexed { index, view ->
                val vertical = orientation == LinearLayout.VERTICAL
                val params = LinearLayout.LayoutParams(if (vertical) MATCH_PARENT else WRAP_CONTENT, WRAP_CONTENT)
                if (index > 0) {
                    if (vertical) params.topMargin = gap else params.marginStart = gap
                }
                addView(view, params)
            }
        }
    }

    private fun <V : View> track(
        view: V,
        dispose: (V) -> Unit = {},
        rebind: (V, ReverbEnvironment) -> Unit,
    ): V {
        checkOpen()
        controls[view] = object : Control {
            override fun rebind(next: ReverbEnvironment) = rebind(view, next)
            override fun close() = dispose(view)
        }
        rebind(view, environment)
        return view
    }

    private interface Control : AutoCloseable {
        fun rebind(next: ReverbEnvironment)
        override fun close() = Unit
    }

    private inner class ButtonControl(
        private val view: NativeMaterialButtonView,
        var label: String,
        var enabled: Boolean,
        var onClick: () -> Unit,
        private val outline: GradientDrawable?,
        private val tier: CenteralButtonTier,
        private val sharingAction: Boolean,
    ) : Control {
        private var outlineWidth = -1
        private var outlineColor = 0

        override fun rebind(next: ReverbEnvironment) {
            val palette = next.palette
            if (outline != null) {
                val width = dp(1f).coerceAtLeast(1)
                val color = if (enabled) palette.outline else palette.outlineVariant
                if (outlineWidth != width || outlineColor != color) {
                    outline.setStroke(width, color)
                    outlineWidth = width
                    outlineColor = color
                }
            }
            // The text recipe uses accent for its enabled label and indication. Removal
            // calls for error itself, not the destructive recipe's on-error-container ink.
            val colors = when {
                sharingAction -> sharingActionPalette
                tier == CenteralButtonTier.ERROR_TEXT && enabled -> palette.buttonPalette.copy(accent = palette.error)
                else -> palette.buttonPalette
            }
            view.bind(label, enabled, colors) {
                if (!closed && enabled && controls[view] === this) onClick()
            }
        }

        override fun close() {
            onClick = {}
            view.close()
        }
    }

    private inner class FieldControl(private val view: NativeLabeledTextField) : Control, TextWatcher {
        private var onChanged: (String) -> Unit = {}
        private var ownerUpdate = false

        init {
            view.editor.addTextChangedListener(this)
        }

        fun bind(value: String, onChanged: (String) -> Unit) {
            this.onChanged = onChanged
            if (TextUtils.equals(view.editor.text, value)) return
            ownerUpdate = true
            try {
                view.editor.setTextKeepState(value)
            } finally {
                ownerUpdate = false
            }
        }

        override fun beforeTextChanged(text: CharSequence?, start: Int, count: Int, after: Int) = Unit
        override fun onTextChanged(text: CharSequence?, start: Int, before: Int, count: Int) = Unit
        override fun afterTextChanged(text: Editable?) {
            if (!closed && !ownerUpdate) onChanged(text?.toString().orEmpty())
        }

        override fun rebind(next: ReverbEnvironment) {
            view.applyStyle(NativeLabeledTextFieldStyle(errorColor = next.palette.error))
            view.applyPalette(next.palette.settingsControls)
        }

        override fun close() {
            onChanged = {}
            val editor = view.editor
            editor.removeTextChangedListener(this)
            val token = editor.windowToken.takeIf { editor.hasFocus() && editor.hasWindowFocus() }
            view.setEditorEnabled(false)
            editor.clearFocus()
            if (token != null) context.getSystemService(InputMethodManager::class.java)
                ?.hideSoftInputFromWindow(token, 0)
        }
    }

    private inner class ToggleControl(
        var checked: Boolean,
        var enabled: Boolean,
        var onChanged: (Boolean) -> Unit,
        private val title: ParagraphView,
    ) : Control {
        val view = NativeToggleRow(context, title, null, NativeMaterialSwitchView(context, environment.palette),
            onChanged = ::requestChange)

        private fun requestChange(value: Boolean) {
            if (!closed && enabled && controls[view] === this) onChanged(value)
        }

        override fun rebind(next: ReverbEnvironment) {
            next.bindParagraphStyle(title, NativeTypographyRole.BODY_LARGE, next.palette.ink)
            view.bindToggle(checked, enabled, next.palette, next.textDensity.density)
        }

        override fun close() {
            onChanged = {}
            view.close()
        }
    }

    private class WindowBinding(
        val root: View,
        private val protection: NativeStatusBarProtection,
        var onInsets: (WindowInsetsCompat) -> Unit,
    ) : AutoCloseable {
        var latest: WindowInsetsCompat? = null
            private set
        private val previousForeground = root.foreground
        private val binding = NativeWindowInsetsBinding(root) { insets ->
            latest = insets
            protection.updateInsets(insets)
            this.onInsets(insets)
        }

        init {
            root.foreground = protection
        }

        override fun close() {
            binding.close()
            if (root.foreground === protection) root.foreground = previousForeground
            onInsets = {}
            latest = null
        }
    }
}
