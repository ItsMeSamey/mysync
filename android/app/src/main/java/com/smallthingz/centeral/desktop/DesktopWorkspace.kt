package com.smallthingz.centeral.desktop

import android.view.Surface
import android.view.SurfaceHolder
import android.view.SurfaceView
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.FilterChip
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.setValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.key
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import java.util.Locale
import java.util.IdentityHashMap
import kotlinx.coroutines.flow.StateFlow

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

private class WorkspaceSurface {
    var active = true
    var view: SurfaceView? = null
    var surface: Surface? = null
    val callbacks = IdentityHashMap<SurfaceView, SurfaceHolder.Callback>()
    var inputOwner: DesktopRemoteInput? = null
    var inputBinding: DesktopInputBinding? = null
}

/** Feature content only: the main application owns navigation, insets and account lifecycle. */
@Composable
@OptIn(ExperimentalLayoutApi::class)
internal fun DesktopWorkspace(
    controller: DesktopViewerController,
    currentOwner: DesktopStreamOwner?,
    visible: Boolean,
    modifier: Modifier = Modifier,
    reportedError: String? = null,
) {
    val state by controller.state.collectAsState()
    val owner = controller.owner
    val current = currentOwner == owner && state.owner == owner
    val sceneAdmitted by rememberUpdatedState(current && visible)
    val videoSize by rememberUpdatedState(state.width.coerceAtLeast(1) to state.height.coerceAtLeast(1))
    val surface = remember(controller) { WorkspaceSurface() }
    var keyboardError by remember(controller) { mutableStateOf<String?>(null) }
    var touchMode by remember(controller) { mutableStateOf(DesktopTouchMode.LeftClick) }
    val selectedTouchMode by rememberUpdatedState(touchMode)
    LaunchedEffect(controller, currentOwner, visible, state.controlGranted) {
        controller.updateContext(currentOwner, visible, state.controlGranted)
    }
    LaunchedEffect(state.controlActive, state.phase) {
        if (!state.controlActive || state.phase != DesktopViewerPhase.Playing) keyboardError = null
    }
    DisposableEffect(controller) {
        onDispose {
            surface.active = false
            surface.inputBinding?.close()
            (surface.view as? DesktopInputSurfaceView)?.bindInput(null)
            surface.callbacks.forEach { (view, callback) -> view.holder.removeCallback(callback) }
            surface.callbacks.clear()
            surface.surface?.let { controller.detachSurface(owner, it) }
            surface.surface = null
            surface.view = null
        }
    }
    if (!current) {
        Text("This desktop session is no longer available.", modifier)
        return
    }
    val active = state.phase in setOf(
        DesktopViewerPhase.Connecting, DesktopViewerPhase.WaitingForFrame, DesktopViewerPhase.Playing,
    )
    val terminal = state.phase == DesktopViewerPhase.Failed || state.phase == DesktopViewerPhase.Stopped
    val duplicateError = state.phase == DesktopViewerPhase.Failed &&
        state.error != null && state.error == reportedError
    Column(
        if (terminal) modifier.fillMaxWidth().verticalScroll(rememberScrollState()) else modifier.fillMaxSize(),
        verticalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        Text(state.remoteName.ifBlank { "Desktop" }, style = MaterialTheme.typography.headlineSmall)
        if (!duplicateError) {
            Text(
                when {
                    state.phase == DesktopViewerPhase.Idle -> "Ready to request this desktop."
                    state.phase == DesktopViewerPhase.Connecting -> "Connecting to the desktop..."
                    state.phase == DesktopViewerPhase.WaitingForFrame -> "Waiting for video..."
                    state.phase == DesktopViewerPhase.Playing -> keyboardError ?: "Video is arriving"
                    state.phase == DesktopViewerPhase.Stopping -> "Closing the session..."
                    state.phase == DesktopViewerPhase.Stopped -> "Session ended"
                    else -> state.error ?: "The desktop is unavailable."
                },
                modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
                color = if (state.phase == DesktopViewerPhase.Failed || keyboardError != null) MaterialTheme.colorScheme.error
                    else MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        if (!terminal) {
            Column(Modifier.weight(1f).fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                if (state.phase == DesktopViewerPhase.Playing && state.controlGranted) {
                    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        DesktopTouchMode.entries.forEach { mode ->
                            FilterChip(
                                selected = touchMode == mode,
                                onClick = { touchMode = mode },
                                enabled = current && visible,
                                label = { Text(mode.label) },
                            )
                        }
                    }
                }
                BoxWithConstraints(Modifier.weight(1f).fillMaxWidth()) {
                    val viewportHeight = maxHeight.coerceIn(96.dp, 360.dp)
                    val pictureRatio = videoSize.first.toFloat() / videoSize.second
                    val pictureWidth = minOf(maxWidth, viewportHeight * pictureRatio)
                    val pictureHeight = pictureWidth / pictureRatio
                    Column(Modifier.fillMaxSize().verticalScroll(rememberScrollState()),
                        verticalArrangement = Arrangement.spacedBy(8.dp)) {
                        // Keep the Surface itself at the picture aspect ratio. The parent owns
                        // letterboxing; a SurfaceView background can obscure its video layer.
                        Box(
                            Modifier.fillMaxWidth().height(viewportHeight).background(Color.Black),
                            contentAlignment = Alignment.Center,
                        ) {
                            if (current && visible) key(owner, controller) {
                                AndroidView(
                                    factory = { context ->
                                        DesktopInputSurfaceView(context).also { view ->
                                            surface.inputBinding?.close()
                                            surface.inputBinding = null
                                            surface.inputOwner = null
                                            view.contentDescription = "Remote desktop video"
                                            surface.view = view
                                            val callback = object : SurfaceHolder.Callback {
                                                override fun surfaceCreated(holder: SurfaceHolder) {
                                                    if (!surface.active || !sceneAdmitted || surface.view !== view) return
                                                    surface.surface = holder.surface
                                                    controller.attachSurface(owner, holder.surface)
                                                }
                                                override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) = Unit
                                                override fun surfaceDestroyed(holder: SurfaceHolder) {
                                                    if (surface.view === view) {
                                                        surface.inputBinding?.pause("Desktop view is unavailable")
                                                    }
                                                    controller.detachSurface(owner, holder.surface)
                                                    if (surface.surface === holder.surface) surface.surface = null
                                                }
                                            }
                                            surface.callbacks[view] = callback
                                            view.holder.addCallback(callback)
                                        }
                                    },
                                    modifier = Modifier.width(pictureWidth).height(pictureHeight)
                                        .semantics { contentDescription = "Remote desktop video" },
                                    onReset = null,
                                    onRelease = { view ->
                                        view.bindInput(null)
                                        surface.callbacks.remove(view)?.let { view.holder.removeCallback(it) }
                                        controller.detachSurface(owner, view.holder.surface)
                                        if (surface.view === view) {
                                            surface.inputBinding?.close()
                                            surface.inputBinding = null
                                            surface.inputOwner = null
                                            surface.surface = null
                                            surface.view = null
                                        }
                                    },
                                    update = { view ->
                                        val input = controller.input
                                        view.bindInput(input)
                                        if (surface.inputOwner !== input) {
                                            surface.inputBinding?.close()
                                            surface.inputOwner = input
                                            surface.inputBinding = input?.let { DesktopInputBinding(view, it, touchMode = { selectedTouchMode }) { videoSize } }
                                        }
                                    },
                                )
                            }
                            if (current && state.phase in setOf(DesktopViewerPhase.Connecting, DesktopViewerPhase.WaitingForFrame)) {
                                CircularProgressIndicator(Modifier.padding(24.dp))
                            }
                        }
                        if (state.phase == DesktopViewerPhase.Playing) {
                            if (state.controlGranted) {
                                Text(
                                    when (touchMode) {
                                        DesktopTouchMode.LeftClick -> "Tap or drag the picture for left click."
                                        DesktopTouchMode.RightClick -> "Tap or drag the picture for right click. Choose Left click to return."
                                        DesktopTouchMode.Scroll -> "Drag the picture to scroll. Choose Left click to return."
                                    },
                                    style = MaterialTheme.typography.bodySmall,
                                )
                            }
                            Text(
                                "${state.width} x ${state.height}" + (state.codecLabel?.let { " | $it" } ?: ""),
                                style = MaterialTheme.typography.labelLarge,
                            )
                            state.receiveToRenderMs?.takeIf { it.isFinite() && it >= 0 }?.let {
                                Text(
                                    String.format(Locale.ROOT, "%.1f ms decoder-to-surface", it),
                                    style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                )
                            }
                        }
                    }
                }
            }
        }
        if (state.phase == DesktopViewerPhase.Playing) {
            Text(
                if (state.controlGranted) {
                    state.controlStatus + if (state.phase == DesktopViewerPhase.Playing &&
                        !state.controlActive && !state.controlPending && state.controlConfirmationEpoch != null
                    ) "\nConfirm the picture is current before resuming control." else ""
                } else "Viewing only",
                style = MaterialTheme.typography.bodyMedium,
                modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
            )
        }
        FlowRow(horizontalArrangement = Arrangement.spacedBy(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            when {
                state.phase == DesktopViewerPhase.Idle -> Button(
                    onClick = { controller.start(owner) },
                    enabled = current && visible,
                ) { Text("View desktop") }
                active || state.phase == DesktopViewerPhase.Stopping -> OutlinedButton(
                    onClick = {
                        surface.inputBinding?.pause("Session ending")
                        controller.stop(owner)
                    },
                    enabled = current && state.phase != DesktopViewerPhase.Stopping,
                ) { Text("Stop") }
            }
            if (state.phase == DesktopViewerPhase.Playing && state.controlGranted) {
                val confirmationEpoch = state.controlConfirmationEpoch
                Button(
                    onClick = {
                        if (state.controlActive) surface.inputBinding?.pause()
                        else if (state.controlPending) surface.inputBinding?.pause("Control request cancelled")
                        else if (confirmationEpoch == null || controller.confirmCurrentPicture(owner, confirmationEpoch)) {
                            surface.inputBinding?.resume()
                        }
                    },
                    enabled = current && visible && surface.inputBinding != null,
                ) {
                    Text(when {
                        state.controlActive -> "Pause control"
                        state.controlPending -> "Cancel control request"
                        confirmationEpoch != null -> "Confirm picture and resume"
                        else -> "Resume control"
                    })
                }
                if (controller.input?.canCommitText == true) {
                    OutlinedButton(
                        onClick = {
                            keyboardError = if ((surface.view as? DesktopInputSurfaceView)?.showKeyboard() == true) null
                                else "The keyboard could not open. Try again or use a connected keyboard."
                        },
                        enabled = current && visible && state.controlActive,
                    ) { Text("Keyboard") }
                }
            }
        }
    }
}

private val DesktopTouchMode.label: String
    get() = when (this) {
        DesktopTouchMode.LeftClick -> "Left click"
        DesktopTouchMode.RightClick -> "Right click"
        DesktopTouchMode.Scroll -> "Scroll"
    }
