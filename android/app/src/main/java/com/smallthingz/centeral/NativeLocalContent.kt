package com.smallthingz.centeral

import android.content.Context
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.TextView
import androidx.core.view.ViewCompat
import com.smallthingz.centeral.nativeui.CenteralButtonTier
import com.smallthingz.centeral.nativeui.CenteralTextTone
import com.smallthingz.centeral.nativeui.CenteralNativeDialog
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import smallthingz.ui.common.NativeSurfaceInputAdmission
import smallthingz.ui.components.NativeActionSheetStyle
import smallthingz.ui.components.NativeButtonTouchTarget
import smallthingz.ui.components.NativeChoiceSemantics
import smallthingz.ui.components.NativeChip
import smallthingz.ui.components.NativeLabeledTextField
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.components.NativeToggleRow
import smallthingz.ui.reverb.onboarding.ReverbOnboardingScreenLayout
import smallthingz.ui.text.NativeTypographyRole
import smallthingz.ui.text.TextStyle
import smallthingz.ui.text.view.ParagraphView

internal typealias LocalButtonTargetFactory =
    (String, Boolean, CenteralButtonTier, () -> Unit) -> NativeButtonTouchTarget

/** Retains control instances, text selection and focus across binds of a review's visible rows. */
internal class NativeLocalContent(
    private val ui: CenteralNativeUi,
    val view: LinearLayout = ui.column(),
    private val gapDp: Int = 8,
    private val wrapContentGravity: Int? = null,
    private val createTarget: LocalButtonTargetFactory? = null,
) : AutoCloseable {
    private data class RowKey(val kind: String, val id: Any, val occurrence: Int)
    private data class TextKey(val id: Any, val role: NativeTypographyRole, val tone: CenteralTextTone, val style: TextStyle?)
    private class Row(
        val view: View,
        val section: NativeLocalContent? = null,
        val cleanup: AutoCloseable? = null,
    )

    private val rows = mutableMapOf<RowKey, Row>()
    private val order = mutableListOf<RowKey>()
    var onInteraction: (() -> Unit)? = null

    private val occurrences = mutableMapOf<Pair<String, Any>, Int>()

    fun render(content: NativeLocalContent.() -> Unit) {
        order.clear()
        occurrences.clear()
        content()
        val visible = order.toSet()
        val retired = rows.keys.filterNot { it in visible }
        retired.forEach { release(rows.remove(it)!!) }
        order.forEachIndexed { index, key ->
            val child = rows.getValue(key).view
            if (view.getChildAt(index) !== child) {
                val oldIndex = view.indexOfChild(child)
                if (oldIndex >= 0) view.removeViewAt(oldIndex)
                view.addView(child, index, child.layoutParams ?: rowLayoutParams(child))
            }
            val params = child.layoutParams as LinearLayout.LayoutParams
            val gap = if (index == 0) 0 else dp(gapDp)
            if (params.topMargin != gap) {
                params.topMargin = gap
                child.layoutParams = params
            }
        }
    }

    private fun rowLayoutParams(child: View): LinearLayout.LayoutParams {
        if (wrapContentGravity != null && (child is ParagraphView || child is NativeButtonTouchTarget)) {
            return LinearLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                gravity = wrapContentGravity
            }
        }
        return LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT)
    }

    private fun retain(kind: String, id: Any, create: () -> Row): Row {
        val bucket = kind to id
        val occurrence = occurrences.getOrDefault(bucket, 0)
        occurrences[bucket] = occurrence + 1
        val key = RowKey(kind, id, occurrence)
        order += key
        return rows.getOrPut(key, create)
    }

    private fun dp(value: Int) = (value * view.resources.displayMetrics.density + .5f).toInt()

    fun section(key: Any, grouped: Boolean = false, content: NativeLocalContent.() -> Unit) {
        val row = retain(if (grouped) "card" else "section", key) {
            val section = NativeLocalContent(ui, gapDp = if (grouped) 6 else gapDp).apply {
                onInteraction = { this@NativeLocalContent.onInteraction?.invoke() }
            }
            val surface = if (grouped) {
                section.view.setPaddingRelative(dp(12), dp(12), dp(12), dp(12))
                ui.group(section.view)
            } else section.view
            Row(surface, section)
        }
        checkNotNull(row.section).render(content)
    }

    fun text(value: String, role: NativeTypographyRole = NativeTypographyRole.BODY_MEDIUM,
        key: Any = value, muted: Boolean = false, error: Boolean = false, style: TextStyle? = null,
    ): ParagraphView {
        val tone = when {
            error -> CenteralTextTone.ERROR
            muted -> CenteralTextTone.MUTED
            else -> CenteralTextTone.DEFAULT
        }
        return tonedText(value, role, tone, style, key)
    }

    fun tonedText(value: String, role: NativeTypographyRole, tone: CenteralTextTone,
        style: TextStyle? = null, key: Any = value,
    ): ParagraphView {
        val label = retain("text", TextKey(key, role, tone, style)) { Row(ui.text(value, role, tone, style)) }.view as ParagraphView
        label.setText(value)
        ViewCompat.setAccessibilityHeading(label, role == NativeTypographyRole.TITLE_LARGE ||
            role == NativeTypographyRole.TITLE_MEDIUM || role == NativeTypographyRole.TITLE_SMALL)
        return label
    }

    fun title(value: String, key: Any = value) = text(value, NativeTypographyRole.TITLE_SMALL, key)
    fun small(value: String, key: Any = value) = text(value, NativeTypographyRole.BODY_SMALL, key, muted = true)
    fun error(value: String) = text(value, error = true)

    fun action(
        label: String, enabled: Boolean = true, key: Any = label, accessibilityLabel: String? = null,
        tier: CenteralButtonTier = CenteralButtonTier.TEXT, onClick: () -> Unit,
    ): NativeMaterialButtonView {
        val activate = {
            onClick()
            onInteraction?.invoke()
            Unit
        }
        val slot = retain("action", key to tier) {
            val target = when {
                createTarget != null -> createTarget.invoke(label, enabled, tier, activate)
                wrapContentGravity == null -> ButtonSlot(ui.context, ui.button(label, enabled, tier, activate))
                else -> ui.buttonTouchTarget(label, enabled, tier, activate)
            }
            Row(target)
        }.view
        val button = if (slot is NativeButtonTouchTarget) slot.button else (slot as ButtonSlot).button
        ui.bindButton(button, label, enabled, activate)
        button.contentDescription = accessibilityLabel
        return button
    }

    fun toggle(
        label: String, checked: Boolean, enabled: Boolean, key: Any = label,
        accessibilityLabel: String? = null, expanded: Boolean? = null, onChanged: (Boolean) -> Unit,
    ): NativeToggleRow {
        val change: (Boolean) -> Unit = {
            onChanged(it)
            onInteraction?.invoke()
        }
        val row = retain("toggle", key to label) { Row(ui.toggle(label, checked, enabled, change)) }.view as NativeToggleRow
        row.contentDescription = accessibilityLabel
        ViewCompat.setStateDescription(row, expanded?.let { if (it) "Expanded" else "Collapsed" })
        ui.bindToggle(row, checked, enabled, change)
        return row
    }

    fun radio(label: String, checked: Boolean, enabled: Boolean, key: Any, choose: () -> Unit) {
        val palette = ui.environment.palette.pageControls
        val choice = retain("radio", key) {
            val chip = NativeChip(ui.context, palette, semantics = NativeChoiceSemantics.RADIO).apply {
                setSingleLine(false)
                maxLines = Int.MAX_VALUE
            }
            Row(chip, cleanup = ui.observePalette { chip.applyPalette(ui.environment.palette.pageControls) })
        }.view as NativeChip
        choice.bind(label, checked, enabled)
        choice.onActivationRequest = {
            val admitted = choice.isAttachedToWindow && choice.isShown &&
                generateSequence(choice.parent as? View) { it.parent as? View }
                    .filterIsInstance<NativeSurfaceInputAdmission>()
                    .all { it.admitsSurfaceInput(choice) }
            if (admitted && !choice.isChecked) {
                choose()
                onInteraction?.invoke()
            }
            admitted
        }
    }

    fun field(label: String, value: String, enabled: Boolean, error: String?, onChanged: (String) -> Unit) {
        val change: (String) -> Unit = {
            onChanged(it)
            onInteraction?.invoke()
        }
        val field = retain("field", label) {
            Row(ui.field(label, value, change).apply {
                editor.id = View.generateViewId()
                editor.setSingleLine(true)
            })
        }.view as NativeLabeledTextField
        ui.bindField(field, value, change)
        field.setEditorEnabled(enabled)
        field.setError(error)
    }

    fun selectableIdentity(label: String, value: String) {
        text(label, NativeTypographyRole.LABEL_MEDIUM)
        val identity = retain("identity", label) { Row(ui.selectableText(value)) }.view as TextView
        if (identity.text.toString() != value) identity.text = value
    }

    fun divider(key: Any, sharingReview: Boolean = false) {
        retain(if (sharingReview) "sharing-separator" else "separator", key) { Row(ui.divider(sharingReview)) }
    }

    fun progress(diameterDp: Int = 24, decorative: Boolean = true) =
        progressRow("progress", diameterDp, decorative) {
            val spinner = ReverbOnboardingScreenLayout.createLoading(ui.context, ui.environment, ui.scope)
            Row(spinner, cleanup = ui.observePalette {
                ReverbOnboardingScreenLayout.bindLoading(spinner, ui.environment)
            })
        }

    fun sharingProgress() = progressRow("sharing progress", 40, decorative = false) {
        Row(ui.sharingProgress())
    }

    private fun progressRow(kind: String, diameterDp: Int, decorative: Boolean, create: () -> Row) {
        retain(kind, diameterDp to decorative) {
            create().also { row ->
                if (decorative) row.view.importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
                val diameter = dp(diameterDp)
                row.view.layoutParams = LinearLayout.LayoutParams(diameter, diameter)
            }
        }
    }

    private class ButtonSlot(context: Context, val button: NativeMaterialButtonView) : FrameLayout(context) {
        init {
            importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_NO
            addView(button, LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT))
        }

        override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
            super.onMeasure(widthMeasureSpec, heightMeasureSpec)
            val minimum = (resources.displayMetrics.density * button.minimumTouchTargetDp + .5f).toInt()
            if (button.measuredHeight >= minimum) return
            val height = resolveSize(minimum, heightMeasureSpec)
            button.measure(MeasureSpec.makeMeasureSpec(measuredWidth, MeasureSpec.EXACTLY),
                MeasureSpec.makeMeasureSpec(height, MeasureSpec.EXACTLY))
            setMeasuredDimension(measuredWidth, height)
        }
    }

    private fun release(row: Row) {
        row.section?.close()
        view.removeView(row.view)
        row.cleanup?.close()
        (row.view as? NativeChip)?.close()
        ui.release(row.view)
    }

    override fun close() {
        onInteraction = null
        rows.values.forEach(::release)
        rows.clear()
        order.clear()
        occurrences.clear()
    }
}

internal class NativeLocalModal(
    ui: CenteralNativeUi,
    title: String,
    anchor: View? = null,
    wrapContentWidth: Boolean = false,
    pinHeader: Boolean = false,
    createActionTarget: LocalButtonTargetFactory? = null,
    sheetStyle: (() -> NativeActionSheetStyle)? = null,
    bodyToActionsGapDp: Int = 0,
    stackedActionGapDp: Int = 6,
    onDismiss: () -> Unit,
) : AutoCloseable {
    private val handle: CenteralNativeDialog =
        ui.dialog(title, onDismiss, anchor, pinHeader, sheetStyle, bodyToActionsGapDp) {}
    val body = NativeLocalContent(ui, handle.body, gapDp = 10,
        wrapContentGravity = if (wrapContentWidth) Gravity.START else null, createTarget = createActionTarget)
    val actions = NativeLocalContent(ui, handle.actions, gapDp = stackedActionGapDp,
        wrapContentGravity = if (wrapContentWidth) Gravity.END else null, createTarget = createActionTarget)

    fun setMinimumMeasuredBodyHeight(measure: () -> Int) {
        handle.minimumMeasuredBodyHeight = measure
        handle.body.requestLayout()
    }

    fun setTitle(title: String) = handle.setTitle(title)

    val isDismissalPending: Boolean get() = handle.isDismissalPending

    fun requestDismiss() = handle.requestDismiss()

    fun setDismissalAllowed(allowed: Boolean) = handle.setDismissalAllowed(allowed)

    override fun close() {
        body.close()
        actions.close()
        handle.close()
    }
}
