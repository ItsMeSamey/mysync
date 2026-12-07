package com.smallthingz.centeral.desktop

import android.graphics.Color
import android.view.Gravity
import android.view.Surface
import android.view.SurfaceHolder
import android.view.View
import android.view.ViewGroup
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.ProgressBar
import com.smallthingz.centeral.nativeui.CenteralButtonTier
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.nativeui.CenteralTextTone
import kotlinx.coroutines.flow.StateFlow
import smallthingz.ui.components.ChoiceArrangement
import smallthingz.ui.components.NativeButtonTouchTarget
import smallthingz.ui.components.NativeChoice
import smallthingz.ui.components.NativeSegmentedChoice
import smallthingz.ui.gallery.GalleryActionRow
import smallthingz.ui.text.NativeTypographyRole
import java.util.Locale
import kotlin.math.roundToInt

internal enum class DesktopViewerPhase { Idle, Connecting, WaitingForFrame, Playing, Stopping, Stopped, Failed }

internal data class DesktopViewerState(
    val owner: DesktopStreamOwner,
    val remoteName: String,
    val phase: DesktopViewerPhase = DesktopViewerPhase.Idle,
    val width: Int = 16,
    val height: Int = 9,
    val codecLabel: String? = null,
    val error: String? = null,
    val controlGranted: Boolean = false,
    val controlActive: Boolean = false,
    val controlPending: Boolean = false,
    val controlStatus: String = "Control paused",
    val receiveToRenderMs: Double? = null,
    val requestedRoute: DesktopRoute = DesktopRoute.Direct,
    val activeRoute: DesktopRoute? = null,
    val controlConfirmationEpoch: Long? = null,
)

internal interface DesktopViewerController {
    val owner: DesktopStreamOwner
    val state: StateFlow<DesktopViewerState>
    val input: DesktopRemoteInput?
    fun start(expectedOwner: DesktopStreamOwner)
    fun attachSurface(expectedOwner: DesktopStreamOwner, surface: Surface)
    fun detachSurface(expectedOwner: DesktopStreamOwner, surface: Surface)
    fun stop(expectedOwner: DesktopStreamOwner)
    fun updateContext(currentOwner: DesktopStreamOwner?, visible: Boolean, controlGranted: Boolean)
    fun confirmCurrentPicture(expectedOwner: DesktopStreamOwner, recoveryEpoch: Long): Boolean = false
    suspend fun awaitStopped(timeoutMillis: Long): DesktopViewerCloseResult
}

/** Restore the selected chip from its owner on every mount, including after a palette change. */
internal class DesktopChoiceRow<T : Enum<T>>(
    private val ui: CenteralNativeUi,
    choices: List<T>,
    label: (T) -> String,
) : FrameLayout(ui.context) {
    private val values = choices.associateBy { it.name }
    private val options = choices.map { NativeChoice(it.name, label(it)) }
    private var selectedId: String? = null
    private var choicesEnabled = false
    private var onChoose: ((T) -> Unit)? = null
    private var row: NativeSegmentedChoice? = null
    private var paletteObserver: AutoCloseable? = null

    fun bind(selected: T, enabled: Boolean, choose: (T) -> Unit) {
        onChoose = choose
        choicesEnabled = enabled
        selectedId = selected.name
        row?.let {
            if (it.isEnabled != enabled) it.isEnabled = enabled
            if (it.selectedId != selectedId) it.bind(options, selectedId)
        }
    }

    override fun onAttachedToWindow() {
        super.onAttachedToWindow()
        val choices = NativeSegmentedChoice(context, ui.environment.palette.pageControls,
            gapDp = 8f, arrangement = ChoiceArrangement.Wrap, verticalGapDp = 4f,
            activateOnFocusNavigation = false)
        row = choices
        choices.isEnabled = choicesEnabled
        choices.onSelectionRequest = { id ->
            onChoose?.invoke(values.getValue(id))
            true
        }
        choices.bind(options, selectedId)
        addView(choices, LayoutParams(MATCH_PARENT, WRAP_CONTENT))
        paletteObserver = ui.observePalette { choices.applyPalette(ui.environment.palette.pageControls) }
    }

    override fun onDetachedFromWindow() {
        paletteObserver?.close()
        paletteObserver = null
        row?.let {
            removeView(it)
            it.close()
        }
        row = null
        super.onDetachedFromWindow()
    }
}

private fun View.dp(value: Int) = (value * resources.displayMetrics.density).roundToInt()
private fun View.show(shown: Boolean) { visibility = if (shown) View.VISIBLE else View.GONE }

/** The parent observes this controller while mounted and supplies the current account context. */
internal class DesktopWorkspace(
    private val ui: CenteralNativeUi,
    val controller: DesktopViewerController,
) : FrameLayout(ui.context) {
    private val owner = controller.owner
    private var touchMode = DesktopTouchMode.LeftClick
    private var keyboardError: String? = null
    private var currentOwner: DesktopStreamOwner? = null
    private var visible = false
    private var reportedError: String? = null
    private var mounted = false
    private var sceneAdmitted = false
    private var videoSize = 16 to 9
    private data class ViewerContext(val owner: DesktopStreamOwner?, val visible: Boolean, val controlGranted: Boolean)
    private var lastContext: ViewerContext? = null

    private var video: DesktopInputSurfaceView? = null
    private var callback: SurfaceHolder.Callback? = null
    private var attachedSurface: Surface? = null
    private var inputOwner: DesktopRemoteInput? = null
    private var inputBinding: DesktopInputBinding? = null

    private val unavailable = ui.text("This desktop session is no longer available.")
    private val title = ui.text("", NativeTypographyRole.HEADLINE_SMALL)
    private val status = ui.text("", tone = CenteralTextTone.MUTED)
    private val error = ui.text("", tone = CenteralTextTone.ERROR)
    private val header = ui.column(title, status, error)
    private val terminalBody = ui.column()
    private val terminalScroll = ui.scroll(terminalBody)
    private val modeChoices = DesktopChoiceRow(ui, DesktopTouchMode.entries) { it.label }
    private val progress = ProgressBar(context)
    private val picture = object : FrameLayout(context) {
        override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
            val width = MeasureSpec.getSize(widthMeasureSpec)
            val height = MeasureSpec.getSize(heightMeasureSpec)
            val ratio = videoSize.first.toFloat() / videoSize.second
            val w = minOf(width.toFloat(), height * ratio)
            video?.layoutParams?.apply {
                this.width = w.roundToInt()
                this.height = (w / ratio).roundToInt()
            }
            super.onMeasure(widthMeasureSpec, heightMeasureSpec)
        }
    }
    private val hint = ui.text("", NativeTypographyRole.BODY_SMALL)
    private val metrics = ui.text("", NativeTypographyRole.LABEL_LARGE)
    private val latency = ui.text("", NativeTypographyRole.BODY_SMALL, CenteralTextTone.MUTED)
    private val videoScroll = ui.scroll(ui.column(picture, hint, metrics, latency))
    private val viewport = object : FrameLayout(context) {
        override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
            val height = MeasureSpec.getSize(heightMeasureSpec).coerceIn(dp(96), dp(360))
            if (picture.layoutParams.height != height) {
                picture.layoutParams.height = height
                picture.requestLayout()
            }
            super.onMeasure(widthMeasureSpec, heightMeasureSpec)
        }
    }
    private val controlStatus = ui.text("", NativeTypographyRole.BODY_MEDIUM)
    private val start = NativeButtonTouchTarget(ui.button("View desktop") {})
    private val stop = NativeButtonTouchTarget(ui.button("Stop", tier = CenteralButtonTier.OUTLINED) {})
    private val control = NativeButtonTouchTarget(ui.button("Resume control") {})
    private val keyboard = NativeButtonTouchTarget(ui.button("Keyboard", tier = CenteralButtonTier.OUTLINED) {})
    private fun showKeyboard() {
        keyboardError = if (video?.showKeyboard() == true) null
            else "The keyboard could not open. Try again or use a connected keyboard."
        render()
    }
    private val actions = GalleryActionRow(context, gapDp = 12f, verticalGapDp = 4f).apply {
        addView(start)
        addView(stop)
        addView(control)
        addView(keyboard)
    }
    private val body = ui.column(header, modeChoices, viewport, controlStatus, actions)

    init {
        picture.setBackgroundColor(Color.BLACK)
        picture.addView(progress, LayoutParams(WRAP_CONTENT, WRAP_CONTENT, Gravity.CENTER))
        viewport.addView(videoScroll)
        viewport.layoutParams = LinearLayout.LayoutParams(MATCH_PARENT, 0, 1f)
        addView(body)
        addView(terminalScroll)
        addView(unavailable)
        listOf(status, error, controlStatus).forEach { it.accessibilityLiveRegion = ACCESSIBILITY_LIVE_REGION_POLITE }
    }

    fun bind(currentOwner: DesktopStreamOwner?, visible: Boolean, reportedError: String?) {
        mounted = true
        this.currentOwner = currentOwner
        this.visible = visible
        this.reportedError = reportedError
        render()
    }

    private fun render() {
        if (!mounted || !isAttachedToWindow) return
        val state = controller.state.value
        val current = currentOwner == owner && state.owner == owner
        sceneAdmitted = current && visible
        val nextContext = ViewerContext(currentOwner, visible, state.controlGranted)
        if (lastContext != nextContext) {
            lastContext = nextContext
            controller.updateContext(currentOwner, visible, state.controlGranted)
        }
        val playing = state.phase == DesktopViewerPhase.Playing
        if (!state.controlActive || !playing) keyboardError = null
        val terminal = state.phase == DesktopViewerPhase.Stopped || state.phase == DesktopViewerPhase.Failed
        val nextSize = state.width.coerceAtLeast(1) to state.height.coerceAtLeast(1)
        if (videoSize != nextSize) {
            videoSize = nextSize
            picture.requestLayout()
        }
        if (sceneAdmitted && !terminal) bindSurface() else releaseSurface()
        unavailable.show(!current)
        body.show(current && !terminal)
        terminalScroll.show(current && terminal)
        if (!current) return

        val headerParent = if (terminal) terminalBody else body
        if (header.parent !== headerParent) {
            (header.parent as ViewGroup).removeView(header)
            headerParent.addView(header, 0)
        }
        title.setText(state.remoteName.ifBlank { "Desktop" })
        val message = when (state.phase) {
            DesktopViewerPhase.Idle -> "Ready to request this desktop."
            DesktopViewerPhase.Connecting -> "Connecting to the desktop..."
            DesktopViewerPhase.WaitingForFrame -> "Waiting for video..."
            DesktopViewerPhase.Playing -> keyboardError ?: "Video is arriving"
            DesktopViewerPhase.Stopping -> "Closing the session..."
            DesktopViewerPhase.Stopped -> "Session ended"
            DesktopViewerPhase.Failed -> state.error ?: "The desktop is unavailable."
        }
        val failure = state.phase == DesktopViewerPhase.Failed
        val duplicateError = failure && state.error != null && state.error == reportedError
        val errorTone = failure || keyboardError != null
        status.show(!errorTone)
        error.show(errorTone && !duplicateError)
        if (!duplicateError) (if (errorTone) error else status).setText(message)
        if (terminal) return

        val waiting = state.phase == DesktopViewerPhase.Connecting || state.phase == DesktopViewerPhase.WaitingForFrame
        progress.show(waiting)
        val controls = playing && state.controlGranted
        modeChoices.show(controls)
        if (controls) modeChoices.bind(touchMode, current && visible) {
            touchMode = it
            render()
        }
        hint.show(controls)
        if (controls) hint.setText(when (touchMode) {
            DesktopTouchMode.LeftClick -> "Tap or drag the picture for left click."
            DesktopTouchMode.RightClick -> "Tap or drag the picture for right click. Choose Left click to return."
            DesktopTouchMode.Scroll -> "Drag the picture to scroll. Choose Left click to return."
        })
        metrics.show(playing)
        if (playing) metrics.setText("${state.width} x ${state.height}" + (state.codecLabel?.let { " | $it" } ?: ""))
        val ms = state.receiveToRenderMs?.takeIf { it.isFinite() && it >= 0 }
        latency.show(playing && ms != null)
        if (playing && ms != null) latency.setText(String.format(Locale.ROOT, "%.1f ms decoder-to-surface", ms))

        controlStatus.show(playing)
        if (playing) controlStatus.setText(if (state.controlGranted) {
            state.controlStatus + if (!state.controlActive && !state.controlPending && state.controlConfirmationEpoch != null)
                "\nConfirm the picture is current before resuming control." else ""
        } else "Viewing only")
        start.show(state.phase == DesktopViewerPhase.Idle)
        ui.bindButton(start.button, "View desktop", current && visible) { controller.start(owner) }
        stop.show(waiting || playing || state.phase == DesktopViewerPhase.Stopping)
        ui.bindButton(stop.button, "Stop", current && state.phase != DesktopViewerPhase.Stopping) {
            inputBinding?.pause("Session ending")
            controller.stop(owner)
        }
        control.show(controls)
        if (controls) {
            val confirmationEpoch = state.controlConfirmationEpoch
            val label = when {
                state.controlActive -> "Pause control"
                state.controlPending -> "Cancel control request"
                confirmationEpoch != null -> "Confirm picture and resume"
                else -> "Resume control"
            }
            ui.bindButton(control.button, label, current && visible && inputBinding != null) {
                if (state.controlActive) inputBinding?.pause()
                else if (state.controlPending) inputBinding?.pause("Control request cancelled")
                else if (confirmationEpoch == null || controller.confirmCurrentPicture(owner, confirmationEpoch)) {
                    inputBinding?.resume()
                }
            }
        }
        keyboard.show(controls && controller.input?.canCommitText == true)
        ui.bindButton(keyboard.button, "Keyboard", current && visible && state.controlActive, ::showKeyboard)
    }

    private fun bindSurface() {
        val view = video ?: DesktopInputSurfaceView(context).also { newView ->
            video = newView
            newView.contentDescription = "Remote desktop video"
            val listener = object : SurfaceHolder.Callback {
                override fun surfaceCreated(holder: SurfaceHolder) {
                    if (!sceneAdmitted || !isAttachedToWindow || video !== newView) return
                    attachedSurface = holder.surface
                    controller.attachSurface(owner, holder.surface)
                }

                override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) = Unit

                override fun surfaceDestroyed(holder: SurfaceHolder) {
                    if (video === newView) inputBinding?.pause("Desktop view is unavailable")
                    controller.detachSurface(owner, holder.surface)
                    if (attachedSurface === holder.surface) attachedSurface = null
                }
            }
            callback = listener
            newView.holder.addCallback(listener)
            picture.addView(newView, 0, LayoutParams(1, 1, Gravity.CENTER))
        }
        val input = controller.input
        view.bindInput(input)
        if (inputOwner !== input) {
            inputBinding?.close()
            inputOwner = input
            inputBinding = input?.let { DesktopInputBinding(view, it, touchMode = { touchMode }) { videoSize } }
        }
    }

    private fun releaseSurface() {
        val view = video ?: return
        view.bindInput(null)
        callback?.let(view.holder::removeCallback)
        controller.detachSurface(owner, attachedSurface ?: view.holder.surface)
        inputBinding?.close()
        inputBinding = null
        inputOwner = null
        attachedSurface = null
        callback = null
        video = null
        picture.removeView(view)
    }

    fun unmount() {
        mounted = false
        sceneAdmitted = false
        lastContext = null
        inputBinding?.close()
        inputBinding = null
        releaseSurface()
    }

    override fun onDetachedFromWindow() {
        unmount()
        super.onDetachedFromWindow()
    }
}

private val DesktopTouchMode.label: String
    get() = when (this) {
        DesktopTouchMode.LeftClick -> "Left click"
        DesktopTouchMode.RightClick -> "Right click"
        DesktopTouchMode.Scroll -> "Scroll"
    }
