package com.smallthingz.centeral.sharedfolders

import android.os.Bundle
import android.view.accessibility.AccessibilityNodeInfo
import androidx.core.view.accessibility.AccessibilityNodeInfoCompat
import smallthingz.ui.components.NativeToggleRow
import android.view.View
import android.view.ViewGroup
import android.widget.LinearLayout
import com.smallthingz.centeral.nativeui.CenteralButtonTier
import com.smallthingz.centeral.nativeui.CenteralNativeScroll
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.nativeui.CenteralTextTone
import com.smallthingz.centeral.transfer.FilesTabInputEpoch
import smallthingz.ui.components.NativeLabeledTextField
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.gallery.GalleryActionRow
import smallthingz.ui.text.NativeTypographyRole

private data class SharedFolderReturnFocus(val context: SharedFoldersContext, val controlId: String, val input: Any)
private data class SharedFolderReviewFocus(val owner: SharedFoldersOwner, val draftId: String, val input: Any)
private data class SharedFolderPolicyFocus(val owner: SharedFoldersOwner, val export: SharedFolderExport, val input: Any)
private data class SharedFolderPolicyReturn(val owner: SharedFoldersOwner, val controlId: String, val input: Any)
private data class SharedFolderUploadOrigin(val catalogOwner: SharedFoldersOwner, val export: SharedFolderExport,
    val operationId: String? = null, val uploadOwner: SharedFoldersOwner? = null)
private data class SharedFolderUploadEntryFocus(val origin: SharedFolderUploadOrigin, val input: Any)
private data class SharedFolderUploadActionFocus(val owner: SharedFoldersOwner, val export: SharedFolderExport,
    val operationId: String, val input: Any)
private data class SharedFolderUploadReturnFocus(val origin: SharedFolderUploadOrigin, val input: Any)
internal fun sharedFolderControlId(action: String, export: SharedFolderExport): String =
    action + listOf(export.accountId, export.deviceId, export.appId, export.exportId, export.exportRevision.toString(), export.resourceBinding)
        .joinToString(separator = "") { ":${it.length}:$it" }

internal class SharedFoldersWorkspaceView(
    private val ui: CenteralNativeUi,
    snapshot: SharedFoldersSnapshot,
    private val inputEpoch: FilesTabInputEpoch?,
    onIntent: (SharedFoldersIntent) -> Unit,
    savedState: Bundle? = null,
) : LinearLayout(ui.context), AutoCloseable {
    private var current = snapshot
    private var send = onIntent
    private var parentColumn: ViewGroup = this
    private var generation = 0L
    private var closed = false
    private var bodyScroll: CenteralNativeScroll? = null
    private val positions = mutableMapOf<Any, Int>()
    private var displayedKey: Any? = null
    private data class Slot(val parent: ViewGroup, val type: String, val key: Any)
    private val mounted = mutableMapOf<Slot, View>()
    private val used = mutableSetOf<Slot>()
    private val occurrences = mutableMapOf<Slot, Int>()
    private val cursors = mutableMapOf<ViewGroup, Int>()
    private val contents = mutableMapOf<View, LinearLayout>()
    private var restoredFocus: String? = null
    private var restoredEpoch: Any? = null
    private var restoreIme = false

    private var details: SharedFolderExport? = null
    private var localDetails = false
    private var policyHelp = false
    internal var previewDetails: String? = null
    internal var uploadDetails: String? = null
    internal var newName = ""
    private var editor: NativeLabeledTextField? = null
    private val focused get() = findFocus()?.tag as? String
    private val keyboard get() = hasWindowFocus() && !isInTouchMode
    private var registration: AutoCloseable? = null

    private var pendingReturn: SharedFolderReturnFocus? = null
    private var pendingReviewFocus: SharedFolderReviewFocus? = null
    private var pendingPolicyFocus: SharedFolderPolicyFocus? = null
    private var pendingPolicyReturn: SharedFolderPolicyReturn? = null
    private var policyEntryOwner: SharedFoldersOwner? = null
    private var uploadOrigin: SharedFolderUploadOrigin? = null
    private var pendingUploadEntry: SharedFolderUploadEntryFocus? = null
    private var pendingUploadAction: SharedFolderUploadActionFocus? = null
    private var pendingUploadReturn: SharedFolderUploadReturnFocus? = null

    init {
        orientation = VERTICAL
        if (savedState != null) restoreState(savedState)
        redraw()
        val start = savedState?.takeIf { matches(it) }?.getInt("selectionStart", -1) ?: -1
        val end = savedState?.getInt("selectionEnd", -1) ?: -1
        editor?.editor?.let { input ->
            if (start >= 0 && end >= 0) input.setSelection(start.coerceAtMost(input.length()), end.coerceAtMost(input.length()))
        }
    }

    private fun <T : View> mount(type: String, key: Any?, create: () -> T): T {
        val parent = parentColumn
        val index = cursors.getOrDefault(parent, 0)
        val base = Slot(parent, type, key ?: index)
        val occurrence = occurrences.getOrDefault(base, 0)
        occurrences[base] = occurrence + 1
        val slot = if (occurrence == 0) base else base.copy(key = base.key to occurrence)
        used.add(slot)
        @Suppress("UNCHECKED_CAST")
        val child = mounted.getOrPut(slot, create) as T
        if (parent.getChildAt(index) !== child) {
            if (child.parent === parent && (child.hasFocus() || hasAccessibilityFocus(child))) {
                if (parent is LinearLayout) {
                    val params = child.layoutParams as LayoutParams
                    params.topMargin = if (index == 0) 0 else (8 * resources.displayMetrics.density + 0.5f).toInt()
                }
                // Keep the focused subtree attached while moving preceding siblings past it.
                while (parent.getChildAt(index) !== child) parent.bringChildToFront(parent.getChildAt(index))
            } else {
                if (child.parent === parent) parent.removeView(child)
                if (parent is LinearLayout) {
                    val params = child.layoutParams as? LayoutParams ?: LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT)
                    params.topMargin = if (index == 0) 0 else (8 * resources.displayMetrics.density + 0.5f).toInt()
                    parent.addView(child, index, params)
                } else parent.addView(child, index)
            }
        }
        cursors[parent] = index + 1
        return child
    }

    private fun hasAccessibilityFocus(view: View): Boolean {
        if (view.isAccessibilityFocused) return true
        if (view is ViewGroup) {
            for (index in 0 until view.childCount) {
                if (hasAccessibilityFocus(view.getChildAt(index))) return true
            }
        }
        return false
    }

    private fun finishRender() {
        for (slot in mounted.keys.filter { it !in used }.asReversed()) {
            val child = mounted.remove(slot) ?: continue
            slot.parent.removeView(child)
            contents.remove(child)
            ui.release(child)
        }
        occurrences.clear()
        used.clear()
        cursors.clear()
    }

    override fun onAttachedToWindow() {
        super.onAttachedToWindow()
        if (!closed) registration = inputEpoch?.observe(::keyFinished, ::cancelFocus)
    }

    override fun onDetachedFromWindow() {
        registration?.close()
        registration = null
        cancelFocus()
        super.onDetachedFromWindow()
    }

    fun bind(snapshot: SharedFoldersSnapshot, onIntent: (SharedFoldersIntent) -> Unit) {
        check(!closed)
        send = onIntent
        if (current == snapshot) return
        val old = current.page
        val next = snapshot.page
        if (current.context != snapshot.context) details = null
        if (current.context.owner != snapshot.context.owner) positions.clear()
        if (current.context.owner != snapshot.context.owner || (old as? SharedFoldersPage.Review)?.draftId != (next as? SharedFoldersPage.Review)?.draftId) localDetails = false
        if (current.context.owner != snapshot.context.owner || (old as? SharedFoldersPage.Access)?.share?.export != (next as? SharedFoldersPage.Access)?.share?.export) policyHelp = false
        val sameUpload = old is SharedFoldersPage.Upload && next is SharedFoldersPage.Upload &&
            current.context.owner == snapshot.context.owner && old.share.export == next.share.export &&
            old.work.operationId == next.work.operationId
        if (!sameUpload) uploadDetails = null
        if (!sameUpload || (old as? SharedFoldersPage.Upload)?.directory?.handle != (next as? SharedFoldersPage.Upload)?.directory?.handle) newName = ""
        val preview = when (next) {
            is SharedFoldersPage.Review -> next.policyPreview
            is SharedFoldersPage.Access -> next.preview
            else -> null
        }
        if (current.context.owner != snapshot.context.owner || previewDetails != preview?.previewId) previewDetails = null
        val sameDraft = current.context.owner == snapshot.context.owner && old is SharedFoldersPage.Review &&
            next is SharedFoldersPage.Review && old.draftId == next.draftId
        current = snapshot
        redraw(keepDraft = sameDraft)
    }

    private fun scrollKey(): Any = current.context.owner to when (val page = current.page) {
        is SharedFoldersPage.Overview -> "overview"
        is SharedFoldersPage.Review -> page.draftId to page.stage
        is SharedFoldersPage.Access -> page.share.export
        is SharedFoldersPage.Browse -> Triple(page.share.export, page.requesterOperationId, page.directory.handle)
        is SharedFoldersPage.Upload -> Triple(page.share.export, page.work.operationId, page.directory.handle)
    }

    internal fun redraw(keepDraft: Boolean = false) {
        if (closed) return
        val key = scrollKey()
        val focus = if (keyboard && displayedKey == key) focused else null
        val epoch = inputEpoch?.current
        displayedKey?.let { previous -> bodyScroll?.let { positions[previous] = it.saveScrollPosition() } }
        val newScrollScope = key != displayedKey
        if (newScrollScope) {
            restoredFocus = if (displayedKey == null) restoredFocus else null
            if (!keepDraft) retireChildren()
        }
        displayedKey = key
        generation++
        bodyScroll = null
        editor = null
        render(current)
        finishRender()
        if (newScrollScope && keepDraft) bodyScroll?.scrollToPosition(positions[key] ?: 0)
        if (findFocus() == null && focus != null && epoch != null) afterLayout {
            if (keyboard && inputEpoch?.current === epoch) tagged(focus)?.takeIf { it.isEnabled }?.requestFocus()
        }
    }

    private fun tagged(id: String): View? = findViewWithTag(id)

    private fun afterLayout(action: () -> Unit) {
        val version = generation
        postOnAnimation { if (!closed && generation == version && isAttachedToWindow && isShown) action() }
    }

    internal fun label(text: String, role: NativeTypographyRole = NativeTypographyRole.BODY_LARGE, heading: Boolean = false, id: String? = null, error: Boolean = false) {
        val tone = if (error) CenteralTextTone.ERROR else CenteralTextTone.DEFAULT
        mount("text:$role:$tone", id) { ui.text(text, role, tone) }.apply {
            setText(text)
            tag = id
            if (id == "shared:upload-no-overwrite") (layoutParams as LayoutParams).topMargin = 0
            androidx.core.view.ViewCompat.setAccessibilityHeading(this, heading)
        }
    }

    internal fun button(label: String, enabled: Boolean = true, id: String? = null, description: String? = null, tier: CenteralButtonTier = CenteralButtonTier.FILLED, click: () -> Unit) {
        val version = generation
        val activate = {
            if (enabled && !closed && generation == version && isAttachedToWindow && isShown) click()
        }
        val control = mount("button:$tier", id ?: label) { ui.button(label, enabled, tier, activate) }
        ui.bindButton(control, label, enabled, activate)
        control.tag = id
        if (description != null) control.contentDescription = description
        if (id != null && (pendingReturn?.controlId == id || pendingPolicyReturn?.controlId == id ||
            pendingUploadReturn?.let { sharedFolderControlId("check-additions", it.origin.export) == id } == true))
            restore(id, enabled)
    }

    private fun entrySummary(entry: SharedFolderEntry, renderAction: () -> Unit) {
        val parent = parentColumn
        val row = mount("entry", entry.handle) { SharedFolderEntryLayout(context) }
        parentColumn = row
        try {
            val summary = mount("summary", entry.handle) { ui.column() }
            parentColumn = summary
            label(entry.name, NativeTypographyRole.TITLE_SMALL)
            label(if (entry.directory) "Folder" else entry.size?.let { "$it bytes" } ?: "File")
            parentColumn = row
            renderAction()
        } finally {
            parentColumn = parent
        }
    }

    internal fun actionRow(key: String, content: () -> Unit) {
        val parent = parentColumn
        parentColumn = mount("actions", key) { GalleryActionRow(context) }
        try { content() } finally { parentColumn = parent }
    }

    /** Preserve the policy checkbox role alongside the native control's action and checked state. */
    private fun bindCheckboxRole(toggle: NativeToggleRow) {
        val original = toggle.mergedRowAccessibility
        fun checkbox(info: AccessibilityNodeInfo) {
            info.className = android.widget.CheckBox::class.java.name
            AccessibilityNodeInfoCompat.wrap(info).roleDescription = null
        }
        toggle.accessibilityDelegate = object : View.AccessibilityDelegate() {
            override fun onInitializeAccessibilityNodeInfo(host: View, info: AccessibilityNodeInfo) {
                original.onInitializeAccessibilityNodeInfo(host, info)
                checkbox(info)
            }
            override fun performAccessibilityAction(host: View, action: Int, args: Bundle?) =
                original.performAccessibilityAction(host, action, args)
        }
        original.roleView.accessibilityDelegate = object : View.AccessibilityDelegate() {
            override fun onInitializeAccessibilityNodeInfo(host: View, info: AccessibilityNodeInfo) {
                super.onInitializeAccessibilityNodeInfo(host, info)
                checkbox(info)
            }
        }
    }

    private fun group(key: Any, content: () -> Unit) {
        val parent = parentColumn
        val card = mount("group", key) {
            val nested = ui.column()
            val inset = (12 * resources.displayMetrics.density + 0.5f).toInt()
            nested.setPadding(inset, inset, inset, inset)
            ui.group(nested).also { contents[it] = nested }
        }
        parentColumn = contents.getValue(card)
        try { content() } finally { parentColumn = parent }
    }

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        val scroll = bodyScroll
        val params = scroll?.layoutParams as? LayoutParams
        val upload = current.page as? SharedFoldersPage.Upload
        val wrap = upload?.work?.state == SharedUploadState.Confirmation &&
            MeasureSpec.getSize(widthMeasureSpec) >= 600 * resources.displayMetrics.density &&
            resources.configuration.fontScale <= 1f
        if (scroll != null && params != null) {
            scroll.viewport.isFillViewport = !wrap
            params.height = 0
            params.weight = 1f
        }
        // Let labels wrap at their real width, then enlarge only undersized native targets.
        val buttons = mounted.values.filterIsInstance<NativeMaterialButtonView>().filter { it.parent !is SharedFolderEntryLayout }
        for (button in buttons) {
            if (button.layoutParams.height != LayoutParams.WRAP_CONTENT) {
                button.layoutParams.height = LayoutParams.WRAP_CONTENT
                button.forceLayout()
                (button.parent as? View)?.forceLayout()
            }
        }
        super.onMeasure(widthMeasureSpec, heightMeasureSpec)
        var enlarged = false
        for (button in buttons) {
            val minimum = (button.minimumTouchTargetDp * resources.displayMetrics.density + 0.5f).toInt()
            if (button.measuredHeight < minimum) {
                button.layoutParams.height = minimum
                button.forceLayout()
                var ancestor = button.parent as? View
                while (ancestor != null && ancestor !== this) {
                    ancestor.forceLayout()
                    ancestor = ancestor.parent as? View
                }
                enlarged = true
            }
        }
        if (enlarged) super.onMeasure(widthMeasureSpec, heightMeasureSpec)
        if (wrap && scroll != null && params != null) {
            val natural = scroll.viewport.getChildAt(0).measuredHeight
            if (natural < scroll.measuredHeight) {
                params.height = natural
                params.weight = 0f
                super.onMeasure(widthMeasureSpec, heightMeasureSpec)
            }
        }
    }

    internal fun scrollBody(content: () -> Unit) {
        val parent = parentColumn
        val scroll = mount("scroll", "body") {
            val nested = ui.column()
            ui.scroll(nested, positions[displayedKey] ?: 0).also {
                contents[it] = nested
                it.layoutParams = LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f)
            }
        }
        bodyScroll = scroll
        parentColumn = contents.getValue(scroll)
        try { content() } finally { parentColumn = parent }
    }

    internal fun filenameField(enabled: Boolean, changed: (String) -> Unit) {
        val version = generation
        val onChanged: (String) -> Unit = { name ->
            if (enabled && version == generation && !closed && isAttachedToWindow && isShown) {
                changed(name)
                editor?.setError(filenameError(name))
            }
        }
        val field = mount("field", "shared:upload-name") { ui.field("New filename", newName, onChanged) }
        ui.bindField(field, newName, onChanged)
        editor = field
        field.editor.tag = "shared:upload-name"
        field.setEditorEnabled(enabled)
        field.setError(filenameError(newName))
    }

    private fun filenameError(name: String) = if (name.isNotEmpty() && !com.smallthingz.centeral.livefolder.uploadNameValid(name))
        "Use a single filename without path separators or reserved characters." else null

    internal fun updateChooseButton(snapshot: SharedFoldersSnapshot, prepare: () -> SharedFoldersIntent, emit: (SharedFoldersIntent) -> Unit) {
        val choose = tagged("shared:upload-choose") as? NativeMaterialButtonView ?: return
        val version = generation
        ui.bindButton(choose, "Choose file...", snapshot.accepts(prepare())) {
            if (generation == version && !closed && isAttachedToWindow && isShown) emit(prepare())
        }
    }

    private fun retireChildren() {
        mounted.clear()
        contents.clear()
        occurrences.clear()
        used.clear()
        cursors.clear()
        while (childCount > 0) {
            val child = getChildAt(childCount - 1)
            removeView(child)
            ui.release(child)
        }
    }

    override fun close() {
        closed = true
        registration?.close()
        registration = null
        cancelFocus()
        retireChildren()
    }
    private fun stateKey(): ArrayList<String> {
        val owner = current.context.owner
        val key = arrayListOf(owner.accountId, owner.accountGeneration.toString(), owner.deviceId,
            owner.providerGeneration, owner.appId, owner.runtimeNonce)
        when (val page = current.page) {
            is SharedFoldersPage.Overview -> key.add("overview")
            is SharedFoldersPage.Access -> key.add(sharedFolderControlId("access", page.share.export))
            is SharedFoldersPage.Review -> key.addAll(listOf("review", page.draftId, page.stage.name))
            is SharedFoldersPage.Browse -> key.addAll(listOf(sharedFolderControlId("browse", page.share.export),
                page.requesterOperationId.orEmpty(), page.directory.handle))
            is SharedFoldersPage.Upload -> key.addAll(listOf(sharedFolderControlId("upload", page.share.export),
                page.work.operationId, page.directory.handle))
        }
        return key
    }

    private fun matches(state: Bundle) = state.getStringArrayList("scope") == stateKey()

    fun save(): Bundle = Bundle().apply {
        putStringArrayList("scope", stateKey())
        putInt("scroll", bodyScroll?.saveScrollPosition() ?: 0)
        putString("details", details?.let { sharedFolderControlId("details", it) })
        putBoolean("draftDetails", localDetails)
        putBoolean("policyHelp", policyHelp)
        putString("previewDetails", previewDetails)
        putString("uploadDetails", uploadDetails)
        putString("filename", newName)
        editor?.editor?.let {
            putInt("selectionStart", it.selectionStart)
            putInt("selectionEnd", it.selectionEnd)
        }
        val editing = editor?.editor?.hasFocus() == true
        if (keyboard || editing) putString("focused", focused)
        if (editing) {
            val insets = androidx.core.view.ViewCompat.getRootWindowInsets(this@SharedFoldersWorkspaceView)
            putBoolean("ime", insets?.isVisible(androidx.core.view.WindowInsetsCompat.Type.ime()) == true)
        }
    }

    private fun restoreState(state: Bundle) {
        if (!matches(state)) return
        positions[scrollKey()] = state.getInt("scroll").coerceAtLeast(0)
        localDetails = state.getBoolean("draftDetails")
        policyHelp = state.getBoolean("policyHelp")
        previewDetails = state.getString("previewDetails")
        uploadDetails = state.getString("uploadDetails")
        newName = state.getString("filename").orEmpty()
        val rows = when (val page = current.page) {
            is SharedFoldersPage.Browse -> listOf(page.share)
            is SharedFoldersPage.Overview -> listOf(page.own, page.available).flatMap {
                (it as? SharedFolderListing.Ready<SharedFolderRow>)?.entries.orEmpty()
            }
            else -> emptyList()
        }
        details = rows.firstOrNull { sharedFolderControlId("details", it.export) == state.getString("details") }?.export
        restoredFocus = state.getString("focused")
        restoredEpoch = inputEpoch?.current
        restoreIme = state.getBoolean("ime") && restoredFocus == "shared:upload-name"
    }

    override fun onWindowFocusChanged(hasWindowFocus: Boolean) {
        super.onWindowFocusChanged(hasWindowFocus)
        val id = restoredFocus ?: return
        if (hasWindowFocus) postOnAnimation {
            if (!closed && isAttachedToWindow && isShown && this.hasWindowFocus() && restoredFocus == id &&
                restoredEpoch === inputEpoch?.current && (restoreIme || !isInTouchMode)) {
                val target = tagged(id)
                if (target != null && target.isEnabled && target.requestFocus() && restoreIme) {
                    androidx.core.view.WindowInsetsControllerCompat(ui.activity.window, target)
                        .show(androidx.core.view.WindowInsetsCompat.Type.ime())
                }
            }
            restoredFocus = null
        }
    }

    fun onBack(): Boolean {
        if (closed || !isAttachedToWindow || !isShown) return false
        val intent = when (val page = current.page) {
            is SharedFoldersPage.Access -> SharedFoldersIntent.ClosePolicy(current.context, page.share.export)
            is SharedFoldersPage.Browse -> {
                // Back on an open requester dispatches cancellation. Leave it to the explicit button.
                if (page.copy != null) SharedFoldersIntent.DismissCopy(current.context, page.share.export, page.copy.operationId)
                else {
                    if (page.status != SharedFolderBrowseStatus.Closed) return false
                    SharedFoldersIntent.Back(current.context, page.share.export)
                }
            }
            is SharedFoldersPage.Upload -> SharedFoldersIntent.DismissUpload(current.context, page.share.export, page.work.operationId)
            else -> return false
        }
        if (!current.accepts(intent)) return false
        send(intent)
        return true
    }

    private fun keyFinished() {
        pendingReviewFocus?.let { pending ->
            val page = current.page as? SharedFoldersPage.Review
            pendingReviewFocus = if (current.context.owner == pending.owner && page?.draftId == pending.draftId &&
                keyboard &&
                inputEpoch?.current === pending.input) pending else null
        }
        pendingPolicyFocus?.let { pending ->
            val page = current.page as? SharedFoldersPage.Access
            if (current.context.owner != pending.owner || page?.share?.export != pending.export ||
                inputEpoch?.current !== pending.input || !hasWindowFocus() || isInTouchMode) pendingPolicyFocus = null
        }
        pendingPolicyReturn?.let { pending -> if (inputEpoch?.current !== pending.input) pendingPolicyReturn = null }
        pendingUploadEntry?.let { if (inputEpoch?.current !== it.input || !hasWindowFocus() || isInTouchMode) pendingUploadEntry = null }
        pendingUploadAction?.let { if (inputEpoch?.current !== it.input || !hasWindowFocus() || isInTouchMode) pendingUploadAction = null }
        pendingUploadReturn?.let { if (inputEpoch?.current !== it.input || !hasWindowFocus() || isInTouchMode) pendingUploadReturn = null }
        pendingReturn?.let { pending ->
            pendingReturn = if (current.context == pending.context && keyboard && inputEpoch != null &&
                focused in setOf("shared:back", "shared:cancel-draft", pending.controlId)) pending.copy(input = inputEpoch.current)
            else null
        }
    }

    private fun cancelFocus() {
        restoredFocus = null
        pendingReturn = null
        pendingReviewFocus = null
        pendingPolicyFocus = null
        pendingPolicyReturn = null
        pendingUploadEntry = null
        pendingUploadAction = null
        pendingUploadReturn = null
    }
    private fun returnFocusTo(id: String) {
        pendingReturn = if (inputEpoch != null && keyboard)
            SharedFolderReturnFocus(current.context, id, inputEpoch.current) else null
    }
    private fun restore(id: String, enabled: Boolean) {
        afterLayout {
            val pending = pendingReturn
            pendingUploadReturn?.takeIf { sharedFolderControlId("check-additions", it.origin.export) == id }?.let { upload ->
                pendingUploadReturn = null
                val check = SharedFoldersIntent.CheckFileAdditions(current.context, upload.origin.export)
                if (enabled && isAttachedToWindow && current.context.owner == upload.origin.catalogOwner &&
                    inputEpoch?.current === upload.input && current.accepts(check) && hasWindowFocus() &&
                    !isInTouchMode) tagged(id)?.requestFocus()
            }
            pendingPolicyReturn?.takeIf { it.controlId == id }?.let { policy ->
                pendingPolicyReturn = null
                if (enabled && isAttachedToWindow && current.context.owner == policy.owner && inputEpoch?.current === policy.input &&
                    keyboard) tagged(id)?.requestFocus()
            }
            if (pending?.controlId == id) {
                pendingReturn = null
                if (enabled && isAttachedToWindow && current.context == pending.context && inputEpoch?.current === pending.input &&
                    keyboard) tagged(id)?.requestFocus()
            }
        }
    }
    private fun render(snapshot: SharedFoldersSnapshot) {
        val emit: (SharedFoldersIntent) -> Unit = { intent -> if (current.accepts(intent)) send(intent) }
        label("Shared folders", NativeTypographyRole.TITLE_LARGE)
        label("Account: ${snapshot.context.owner.accountId.take(12)}", NativeTypographyRole.BODY_SMALL)
        if (snapshot.availability != SharedFoldersAvailability.Ready) {
            label("New folder actions are unavailable while this work finishes.")
            // Retained cleanup stays visible after admission is lost.
        }
        if (snapshot.currentOwner != snapshot.context.owner) {
            label(SharedFolderFailure.AccountChanged.message, error = true)
        }
        when (val page = snapshot.page) {
            is SharedFoldersPage.Overview -> scrollBody {
                label("Browse current files from another device, or share a folder from this device.")
                page.catalogWork?.let { work ->
                    label(if (work.closing) "Closing the folder list..." else if (work.needsCleanup)
                        "The folder list needs cleanup before it can be refreshed." else "Opening the folder list...")
                    val action = if (work.needsCleanup) SharedFoldersIntent.FinishCatalogCleanup(snapshot.context, work.operationId)
                        else SharedFoldersIntent.CancelCatalog(snapshot.context, work.operationId)
                    if (snapshot.accepts(action)) button(if (work.needsCleanup) "Finish cleanup" else "Cancel", tier = CenteralButtonTier.TEXT, click = { emit(action) })
                }
                actionRow("overview") {
                    button("Share folder...", enabled = snapshot.accepts(SharedFoldersIntent.SelectFolder(snapshot.context)), id = "shared:select", click = { emit(SharedFoldersIntent.SelectFolder(snapshot.context)) })
                    button("Refresh", tier = CenteralButtonTier.TEXT, enabled = snapshot.accepts(SharedFoldersIntent.Refresh(snapshot.context)), id = "shared:refresh", click = { emit(SharedFoldersIntent.Refresh(snapshot.context)) })
                }
                label("Shared from this device", NativeTypographyRole.TITLE_MEDIUM)
                if (SharedFoldersCapability.Start !in snapshot.capabilities) {
                    label("Sharing a new folder is unavailable until the current work is ready.")
                }
                SharedListing(page.own, "No folders are shared from this device.") { row ->
                    SharedFolderCard(row, details == row.export, { details = if (details == row.export) null else row.export; redraw() }) {
                        if (row.ownerState == SharedFolderOwnerState.Sharing) {
                            val manage = SharedFoldersIntent.ManageAccess(snapshot.context, row.export)
                            button("Manage access", tier = CenteralButtonTier.OUTLINED, enabled = snapshot.accepts(manage), id = sharedFolderControlId("manage", row.export), click = { policyEntryOwner = snapshot.context.owner; emit(manage) })
                        }
                        if (row.ownerState in setOf(SharedFolderOwnerState.Sharing, SharedFolderOwnerState.Starting, SharedFolderOwnerState.ReviewPending)) {
                            val action = SharedFoldersIntent.Stop(snapshot.context, row.export)
                            button(if (row.ownerState == SharedFolderOwnerState.Sharing) "Stop sharing" else "Cancel sharing", tier = CenteralButtonTier.OUTLINED, enabled = snapshot.accepts(action), id = sharedFolderControlId("stop", row.export), click = { emit(action) })
                        }
                        val cleanup = SharedFoldersIntent.FinishSharingCleanup(snapshot.context, row.export)
                        if (snapshot.accepts(cleanup)) {
                            button("Finish cleanup", tier = CenteralButtonTier.OUTLINED, id = sharedFolderControlId("cleanup", row.export), click = { emit(cleanup) })
                        }
                    }
                }
                label("Available to you", NativeTypographyRole.TITLE_MEDIUM)
                SharedListing(page.available, "No shared folders are available in this list.") { row ->
                    val action = SharedFoldersIntent.Browse(snapshot.context, row.export)
                    SharedFolderCard(row, details == row.export, { details = if (details == row.export) null else row.export; redraw() }) {
                        button("Browse", tier = CenteralButtonTier.OUTLINED, enabled = snapshot.accepts(action), id = sharedFolderControlId("browse", row.export), click = { emit(action) })
                        if (SharedFoldersCapability.CheckAdditions in snapshot.capabilities) {
                            val check = SharedFoldersIntent.CheckFileAdditions(snapshot.context, row.export)
                            val checkId = sharedFolderControlId("check-additions", row.export)
                            button("Check file additions", tier = CenteralButtonTier.OUTLINED, enabled = snapshot.accepts(check), id = checkId, click = {
                                if (current.accepts(check)) {
                                    val origin = SharedFolderUploadOrigin(snapshot.context.owner, row.export)
                                    uploadOrigin = origin
                                    pendingUploadEntry = if (focused == checkId && inputEpoch != null && keyboard)
                                        SharedFolderUploadEntryFocus(origin, inputEpoch.current) else null
                                    emit(check)
                                }
                            })
                        }
                    }
                    if (!row.browseAllowed && row.unavailableReason == null) label("Browsing is not currently available.")
                }
            }
            is SharedFoldersPage.Upload -> {

                afterLayout {
                    val origin = uploadOrigin
                    if (origin != null && origin.export == page.share.export &&
                        origin.catalogOwner.copy(runtimeNonce = current.context.owner.runtimeNonce) == current.context.owner &&
                        (origin.operationId == null || origin.operationId == page.work.operationId && origin.uploadOwner == current.context.owner)) {
                        uploadOrigin = origin.copy(operationId = page.work.operationId, uploadOwner = current.context.owner)
                    }
                    val entry = pendingUploadEntry
                    val action = pendingUploadAction
                    if (entry != null || action != null) {

                        fun consumeFocusIntention() {
                            if (pendingUploadEntry === entry) pendingUploadEntry = null
                            if (pendingUploadAction === action) pendingUploadAction = null
                        }
                        val live = current.page as? SharedFoldersPage.Upload
                        val exactEntry = entry != null && uploadOrigin?.let {
                            it.catalogOwner == entry.origin.catalogOwner && it.export == entry.origin.export &&
                                it.operationId == page.work.operationId && it.uploadOwner == current.context.owner
                        } == true
                        val exactAction = action != null && action.owner == current.context.owner &&
                            action.export == page.share.export && action.operationId == page.work.operationId
                        val input = if (exactAction) action?.input else if (exactEntry) entry?.input else null
                        val safeAction = if (live?.work?.canDismiss == true)
                            SharedFoldersIntent.DismissUpload(current.context, page.share.export, page.work.operationId)
                        else SharedFoldersIntent.CancelUpload(current.context, page.share.export, page.work.operationId)
                        if (live == null || live.work.operationId != page.work.operationId || live.share.export != page.share.export ||
                            input == null || inputEpoch?.current !== input || !hasWindowFocus() || isInTouchMode) {
                            consumeFocusIntention()
                        } else if (current.accepts(safeAction)) {
                            consumeFocusIntention(); tagged(if (live.work.canDismiss) "shared:upload-dismiss" else "shared:upload-cancel")?.requestFocus()
                        }
                    }
                }
                val uploadEmit: (SharedFoldersIntent) -> Unit = { intent ->
                    if (current.accepts(intent)) {
                        if (intent is SharedFoldersIntent.ConfirmUpload) {
                            pendingUploadAction = if (focused == "shared:upload-confirm" && inputEpoch != null &&
                                keyboard)
                                SharedFolderUploadActionFocus(current.context.owner, page.share.export, page.work.operationId, inputEpoch.current) else null
                        }
                        if (intent is SharedFoldersIntent.DismissUpload) {
                            val origin = uploadOrigin?.takeIf { it.operationId == page.work.operationId &&
                                it.uploadOwner == current.context.owner && it.export == page.share.export }
                            pendingUploadReturn = if (origin != null && focused == "shared:upload-dismiss" && inputEpoch != null &&
                                keyboard)
                                SharedFolderUploadReturnFocus(origin, inputEpoch.current) else null
                        }
                        emit(intent)
                    }
                }
                SharedFolderUploadScreen(page, snapshot, uploadEmit)
            }
            is SharedFoldersPage.Review -> {

                afterLayout {
                    if (page.stage == SharedFolderReviewStage.Confirmation && !page.busy) {

                        val pending = pendingReviewFocus
                        pendingReviewFocus = null
                        if (pending != null && pending.owner == current.context.owner && pending.draftId == page.draftId &&
                            inputEpoch?.current === pending.input && current.accepts(SharedFoldersIntent.CancelDraft(current.context, page.draftId)) &&
                            keyboard) tagged("shared:cancel-draft")?.requestFocus()
                    }
                }
                scrollBody {
                    label(when (page.stage) {
                        SharedFolderReviewStage.Recipients -> "Choose who can read this folder"
                        SharedFolderReviewStage.Confirmation -> "Review folder sharing"
                        SharedFolderReviewStage.Cleanup -> "Finishing folder cleanup"
                        else -> "Share a folder"
                    }, NativeTypographyRole.TITLE_MEDIUM)
                    label(page.folderName, NativeTypographyRole.TITLE_LARGE)
                    label("Read-only")
                    label("This share cannot accept edits.")
                    when (page.stage) {
                        SharedFolderReviewStage.Picker -> label("Choose a folder in the folder picker. Returning here does not choose another folder.")
                        SharedFolderReviewStage.Preparing -> label("Preparing the selected folder...")
                        SharedFolderReviewStage.Recipients -> {
                            val own = SharedFoldersIntent.SelectRecipient(snapshot.context, page.draftId, null)
                            button(if (page.selectedGroupId == null) "Selected: My linked devices" else "My linked devices", tier = CenteralButtonTier.OUTLINED, enabled = snapshot.accepts(own), id = "shared:recipient:own", click = { emit(own) })
                            label("Choose access for your linked devices and, optionally, one existing group.")
                            page.groups.forEach { group ->
                                val choose = SharedFoldersIntent.SelectRecipient(snapshot.context, page.draftId, group.id)
                                button(if (page.selectedGroupId == group.id) "Selected: ${group.name}" else group.name, tier = CenteralButtonTier.OUTLINED, enabled = snapshot.accepts(choose), id = "shared:recipient:${group.id}", click = { emit(choose) })
                                if (localDetails) label("Group: ${group.id}", NativeTypographyRole.BODY_SMALL)
                                group.members.forEach { label(it.label, NativeTypographyRole.BODY_SMALL) }
                            }
                            label("Group roles stay unchanged. Review checks this group's current membership before Start.")
                            if (page.policyChoices.isNotEmpty()) {
                                label("Folder read access", NativeTypographyRole.TITLE_SMALL)
                                page.policyChoices.forEach { choice ->
                                    val select = SharedFoldersIntent.SelectDraftPolicyRead(snapshot.context, page.draftId, choice.accountId, !choice.read)
                                    button("${if (choice.read) "Read allowed" else "No read access"}: ${choice.name ?: "Account ${choice.accountId.take(12)}"}", tier = CenteralButtonTier.OUTLINED, enabled = snapshot.accepts(select), id = "shared:policy-draft:${choice.accountId}", click = { emit(select) })
                                }
                                label("Writing is unavailable. These choices apply only to this folder.")
                                label("Account and group rules add together. Turning off one rule does not remove access granted by another. Turn off folder reading to deny all reads.")
                            }
                        }
                        SharedFolderReviewStage.Confirmation, SharedFolderReviewStage.Starting -> {
                            if (page.policyPreview != null) {
                                SharedFolderPolicyAudience(page.policyPreview)
                            } else {
                                label("Shared with", NativeTypographyRole.TITLE_SMALL)
                                label("Your linked devices")
                                if (page.linkedDevices.isEmpty()) label("No linked devices were listed in this review.")
                                page.linkedDevices.forEach { label(it) }
                                if (page.recipients.isEmpty()) label("No group access is included.")
                                page.recipients.forEach { recipient ->
                                    label(recipient.label)
                                    recipient.groupId?.let { label("Group: $it", NativeTypographyRole.BODY_SMALL) }
                                }
                                if (page.connectedAccounts.isNotEmpty()) {
                                    label("Currently connected group accounts")
                                    page.connectedAccounts.forEach { label(it, NativeTypographyRole.BODY_SMALL) }
                                }
                                if (!page.remoteDeviceInventoryComplete)
                                    label("Connected accounts are not a complete list of the group's devices. Offline members may connect later.")
                                label("Start uses this review. If access changes, review the folder again; it will not silently add recipients.")
                            }
                        }
                        SharedFolderReviewStage.Cleanup -> label("This folder has not finished closing. Keep its cleanup here before sharing it again.")
                    }
                    if (page.policyPreview == null && page.stage != SharedFolderReviewStage.Recipients) {
                        label("From this device: ${snapshot.context.owner.deviceId}")
                        label("Account: ${snapshot.context.owner.accountId}")
                    }
                    button(if (localDetails) "Hide selected folder details" else "Selected folder details", tier = CenteralButtonTier.TEXT, id = "shared:local-folder-details", click = { localDetails = !localDetails; redraw() })
                    if (localDetails) {
                        label("Local folder: ${page.localLocation}", NativeTypographyRole.BODY_SMALL)
                        if (page.policyPreview != null || page.stage == SharedFolderReviewStage.Recipients) {
                            label("From this device: ${snapshot.context.owner.deviceId}")
                            label("Account: ${snapshot.context.owner.accountId}")
                        }
                        if (page.stage == SharedFolderReviewStage.Recipients) page.groups.forEach { group ->
                            label("Group: ${group.id}", NativeTypographyRole.BODY_SMALL)
                            group.members.forEach { label("Account: ${it.accountId}", NativeTypographyRole.BODY_SMALL) }
                        }
                    }
                    page.failure?.let { label("This folder could not finish the requested step. Finish cleanup before trying again.", error = true) }
                    if (page.busy) label(if (page.starting) "Starting sharing..." else "Finishing the requested step...")
                }
                // Confirmation and cancellation stay outside the recipient/audience scroll at large text sizes.
                actionRow("draft") {
                    val cancel = SharedFoldersIntent.CancelDraft(snapshot.context, page.draftId)
                    button(if (page.stage == SharedFolderReviewStage.Cleanup) "Finish cleanup" else "Cancel", tier = CenteralButtonTier.TEXT, enabled = snapshot.accepts(cancel), id = "shared:cancel-draft", click = { returnFocusTo("shared:select"); emit(cancel) })
                    if (page.stage == SharedFolderReviewStage.Recipients) {
                        val review = SharedFoldersIntent.ReviewRecipients(snapshot.context, page.draftId)
                        button("Review access", enabled = snapshot.accepts(review), id = "shared:review", click = {
                            pendingReviewFocus = if (focused == "shared:review" && inputEpoch != null && hasWindowFocus() &&
                                !isInTouchMode) SharedFolderReviewFocus(snapshot.context.owner, page.draftId, inputEpoch.current) else null
                            emit(review)
                        })
                    } else if (page.stage in setOf(SharedFolderReviewStage.Confirmation, SharedFolderReviewStage.Starting)) {
                        val start = SharedFoldersIntent.Start(snapshot.context, page.draftId)
                        button("Start sharing", enabled = snapshot.accepts(start), id = "shared:start", click = { emit(start) })
                    }
                }
            }
            is SharedFoldersPage.Access -> {

                afterLayout {
                    if (page.canApply && !page.busy) {

                        val pending = pendingPolicyFocus;pendingPolicyFocus = null
                        if (pending != null && pending.owner == current.context.owner && pending.export == page.share.export &&
                            inputEpoch?.current === pending.input && keyboard) tagged("shared:policy-close")?.requestFocus()
                    }
                }
                scrollBody {
                    label("Manage folder access", NativeTypographyRole.TITLE_MEDIUM)
                    label(page.share.name, NativeTypographyRole.TITLE_LARGE)
                    label("Folder permissions / Read-only", NativeTypographyRole.TITLE_SMALL, heading = true)
                    val firstAudienceChoice = page.choices.firstOrNull { it.accountId != POLICY_READ_CEILING }?.accountId
                    page.choices.forEach { choice ->
                        if (choice.accountId == firstAudienceChoice) {
                            label("Accounts and groups", NativeTypographyRole.TITLE_SMALL, heading = true)
                            label("Any selected rule may allow access.", NativeTypographyRole.BODY_SMALL)
                        }
                        val select = page.policyRevision?.let { SharedFoldersIntent.SelectPolicyRead(snapshot.context, page.share.export, it, choice.accountId, !choice.read) }
                        val version = generation
                        val name = choice.name ?: "Account ${choice.accountId.take(12)}"
                        val enabled = select != null && snapshot.accepts(select)
                        val change: (Boolean) -> Unit = {
                            if (enabled && version == generation && !closed && isAttachedToWindow && isShown) select?.let(emit)
                        }
                        val toggle = mount("policy-toggle", choice.accountId to name) {
                            ui.toggle(name, choice.read, enabled, change).also(::bindCheckboxRole)
                        }
                        toggle.tag = "shared:policy-account:${choice.accountId}"
                        ui.bindToggle(toggle, choice.read, enabled, change)
                        if (choice.accountId == POLICY_READ_CEILING) label("Off denies all folder reads.", NativeTypographyRole.BODY_SMALL)
                        if (choice.unavailable) label("This rule is no longer available. You may remove it.")
                        if (choice.retainedWrite) label("An existing request for write access is retained until this rule is turned off. Writing remains unavailable.")
                    }
                    page.preview?.let { SharedFolderPolicyAudience(it) }
                    button(if (policyHelp) "Hide access explanation" else "How access rules combine", tier = CenteralButtonTier.TEXT, id = "shared:policy-help", click = { policyHelp = !policyHelp; redraw() })
                    if (policyHelp) label("These rules apply only to this folder; group roles stay unchanged. Group rules follow current and future membership. Removing one rule does not remove access through another. Device and resource permissions still limit access. Writing remains unavailable.", NativeTypographyRole.BODY_SMALL)
                    if (page.busy) label("Checking or applying folder access...")
                    if (page.failed) label("Folder access could not be confirmed. Refresh it before reviewing again.", error = true)
                    label("Preview does not change access. Apply uses the exact preview and will not silently add people if access changes.")
                }
                // Keep the consequence beside the fixed decision, independent of audience scrolling.
                // The slot is always present; the existing action row remains its own stable sibling.
                if (page.canApply) label("Applying access changes ends current folder transfers. Copies already saved remain on their devices.", NativeTypographyRole.BODY_SMALL)
                actionRow("policy") {
                    val close = SharedFoldersIntent.ClosePolicy(snapshot.context, page.share.export)
                    button(if (page.busy) "Back" else "Cancel", tier = CenteralButtonTier.TEXT, enabled = snapshot.accepts(close), id = "shared:policy-close", click = {
                        val owner = policyEntryOwner
                        pendingPolicyReturn = if (owner != null && inputEpoch != null && keyboard)
                            SharedFolderPolicyReturn(owner, sharedFolderControlId("manage", page.share.export), inputEpoch.current) else null
                        emit(close)
                    })
                    val refresh = SharedFoldersIntent.RefreshPolicy(snapshot.context, page.share.export)
                    button("Refresh access", tier = CenteralButtonTier.TEXT, enabled = snapshot.accepts(refresh), id = "shared:policy-refresh", click = { emit(refresh) })
                    val revision = page.policyRevision
                    if (page.canApply && revision != null) {
                        val apply = SharedFoldersIntent.ApplyPolicy(snapshot.context, page.share.export, revision)
                        button("Apply access", enabled = snapshot.accepts(apply), id = "shared:policy-apply", click = { emit(apply) })
                    } else {
                        val preview = revision?.let { SharedFoldersIntent.PreviewPolicy(snapshot.context, page.share.export, it) }
                        button("Preview access", enabled = preview != null && snapshot.accepts(preview), id = "shared:policy-preview", click = {
                            pendingPolicyFocus = if (focused == "shared:policy-preview" && inputEpoch != null && keyboard)
                                SharedFolderPolicyFocus(snapshot.context.owner, page.share.export, inputEpoch.current) else null
                            preview?.let(emit)
                        })
                    }
                }
            }
            is SharedFoldersPage.Browse -> {
                val back = SharedFoldersIntent.Back(snapshot.context, page.share.export)
                button("Back to shared folders", tier = CenteralButtonTier.TEXT, enabled = snapshot.accepts(back), id = "shared:back", click = {
                    returnFocusTo(sharedFolderControlId("browse", page.share.export))
                    emit(back)
                })
                if (page.status == SharedFolderBrowseStatus.Closing) label("Closing this folder...")
                if (page.status == SharedFolderBrowseStatus.Uncertain && page.copy == null) {
                    label("This folder needs cleanup before you can open another one.")
                    page.requesterOperationId?.let { original ->
                        val cleanup = SharedFoldersIntent.FinishBrowsingCleanup(snapshot.context, page.share.export, original)
                        button("Finish cleanup", tier = CenteralButtonTier.OUTLINED, enabled = snapshot.accepts(cleanup), click = { emit(cleanup) })
                    }
                }
                // Copy progress and Cancel stay above the directory scroll, including long listings.
                page.copy?.let { copy -> SharedCopyCard(copy, page.share.export, snapshot, emit) }

                scrollBody {
                    // Long names must not consume the listing or hide fixed copy actions.
                    page.copy?.let { copy ->
                        label(copy.fileName, NativeTypographyRole.BODY_SMALL)
                        label("Destination: ${copy.destinationLabel}", NativeTypographyRole.BODY_SMALL)
                    }
                    label(page.share.name, NativeTypographyRole.TITLE_MEDIUM)
                    label("From ${sharedDeviceLabel(page.share)} | Read-only", NativeTypographyRole.BODY_MEDIUM)
                    label(page.directory.name, NativeTypographyRole.TITLE_SMALL)
                    button(if (details == page.share.export) "Hide details" else "Details", id = sharedFolderControlId("details", page.share.export),
                        tier = CenteralButtonTier.TEXT, click = { details = if (details == page.share.export) null else page.share.export; redraw() })
                    if (details == page.share.export) {
                        SharedFolderIdentity(page.share.export)
                        label("Directory: ${page.directory.handle}")
                        page.copy?.let {
                            label("File: ${it.fileName}")
                            label("Destination: ${it.destinationLabel}")
                            label("Selected file: ${it.fileHandle}")
                        }
                    }
                    actionRow("directory") {
                        page.parent?.let { parent ->
                            val up = SharedFoldersIntent.ListDirectory(snapshot.context, page.share.export, parent.handle)
                            button("Up to ${parent.name}", tier = CenteralButtonTier.TEXT, enabled = snapshot.accepts(up), click = { emit(up) })
                        }
                        val refresh = SharedFoldersIntent.ListDirectory(snapshot.context, page.share.export, page.directory.handle)
                        button("Refresh folder", tier = CenteralButtonTier.TEXT, enabled = snapshot.accepts(refresh), click = { emit(refresh) })
                    }
                    SharedListing(page.entries, "This folder is empty.", "Loading folder contents...") { entry ->
                        group(entry.handle) {
                            entrySummary(entry) {
                                val action = if (entry.directory) SharedFoldersIntent.ListDirectory(snapshot.context, page.share.export, entry.handle)
                                    else SharedFoldersIntent.ChooseCopyDestination(snapshot.context, page.share.export, page.directory.handle, entry.handle)
                                button(if (entry.directory) "Open folder" else "Save copy...", tier = CenteralButtonTier.OUTLINED,
                                    enabled = snapshot.accepts(action), id = "shared:item:${entry.handle}",
                                    description = "${if (entry.directory) "Open folder" else "Save copy of"} ${entry.name}; item ${entry.handle}", click = { emit(action) })
                            }
                        }
                    }
                    page.nextCursor?.let { cursor ->
                        val more = SharedFoldersIntent.ListDirectory(snapshot.context, page.share.export, page.directory.handle, cursor)
                        button("Load more", tier = CenteralButtonTier.TEXT, enabled = snapshot.accepts(more), click = { emit(more) })
                    }
                }
            }
        }
    }

    private fun sharedDeviceLabel(row: SharedFolderRow) = row.deviceName?.takeIf { it.isNotBlank() } ?: "Device: ${row.export.deviceId.take(12)}"

    private fun <T> SharedListing(listing: SharedFolderListing<T>, empty: String, loading: String = "Loading folders...", row: (T) -> Unit) {
        when (listing) {
            SharedFolderListing.Loading -> label(loading)
            is SharedFolderListing.Failed -> label(listing.reason.message, error = true)
            is SharedFolderListing.Ready -> if (listing.entries.isEmpty()) label(empty) else listing.entries.forEach { row(it) }
        }
    }

    private fun SharedFolderCard(row: SharedFolderRow, expanded: Boolean, onDetails: () -> Unit, actions: () -> Unit) {
        group(row.export) {
            label(row.name, NativeTypographyRole.TITLE_SMALL)
            label("Read-only")
            label("${sharedDeviceLabel(row)} | ${row.accessContext}")
            row.ownerState?.let { label(it.label, NativeTypographyRole.BODY_MEDIUM) }
            row.unavailableReason?.let { label(it.message, error = true) }
            actionRow("share") {
                button(if (expanded) "Hide details" else "Details", tier = CenteralButtonTier.TEXT, id = sharedFolderControlId("details", row.export), click = onDetails)
                actions()
            }
            if (expanded) {
                SharedFolderIdentity(row.export)
                label("Opening this folder does not start synchronization.")
            }
        }
    }

    internal fun SharedFolderIdentity(export: SharedFolderExport) {
        label("Account: ${export.accountId}")
        label("Device: ${export.deviceId}")
        label("Export: ${export.exportId} (revision ${export.exportRevision})")
        label("Application: ${export.appId}")
    }

    private fun SharedCopyCard(copy: SharedFolderCopy, export: SharedFolderExport, snapshot: SharedFoldersSnapshot, emit: (SharedFoldersIntent) -> Unit) {
        group(copy.operationId) {
            label(when (copy.state) {
                SharedCopyState.Copying -> if (copy.copiedBytes != null && copy.totalBytes != null)
                    "Copying: ${copy.copiedBytes} of ${copy.totalBytes} bytes" else "Copying..."
                SharedCopyState.Cancelling -> "Cancelling copy..."
                SharedCopyState.IoPending -> "Finishing file cleanup..."
                SharedCopyState.ProviderPending -> "Closing the connection..."
                SharedCopyState.Uncertain -> "The copy may not have finished. Check its status before trying again."
                SharedCopyState.ChoosingDestination -> "Choose where to save this copy"
                SharedCopyState.Saved -> "Saved"
                SharedCopyState.Cancelled -> "Cancelled"
                SharedCopyState.Failed -> "Copy failed"
            })
            if (copy.state == SharedCopyState.Copying || copy.state == SharedCopyState.ChoosingDestination) {
                val cancel = SharedFoldersIntent.CancelCopy(snapshot.context, export, copy.operationId)
                button("Cancel copy", tier = CenteralButtonTier.TEXT, click = { emit(cancel) })
            }
            if (copy.state == SharedCopyState.Uncertain) {
                val reconcile = SharedFoldersIntent.ReconcileCopy(snapshot.context, export, copy.operationId)
                button("Check copy status", tier = CenteralButtonTier.TEXT, click = { emit(reconcile) })
            }
            val dismiss = SharedFoldersIntent.DismissCopy(snapshot.context, export, copy.operationId)
            if (snapshot.accepts(dismiss)) {
                button("Done", tier = CenteralButtonTier.TEXT, click = { emit(dismiss) })
            }
        }
    }
}

/** Reflow the same two children so resizing preserves keyboard and accessibility focus. */
private class SharedFolderEntryLayout(context: android.content.Context) : ViewGroup(context) {
    private val density get() = resources.displayMetrics.density
    private fun dp(value: Int) = (value * density + 0.5f).toInt()
    private var inline = false

    override fun generateDefaultLayoutParams() = LayoutParams(LayoutParams.WRAP_CONTENT, LayoutParams.WRAP_CONTENT)

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        val summary = getChildAt(0)
        val action = getChildAt(1) as NativeMaterialButtonView
        val width = MeasureSpec.getSize(widthMeasureSpec)
        val actionWidth = action.preferredWidth(false).coerceAtLeast(dp(48)).coerceAtMost(width)
        val actionHeight = action.intrinsicHeight(actionWidth).coerceAtLeast(dp(48))
        action.measure(MeasureSpec.makeMeasureSpec(actionWidth, MeasureSpec.EXACTLY),
            MeasureSpec.makeMeasureSpec(actionHeight, MeasureSpec.EXACTLY))
        inline = width >= dp(600) && resources.configuration.fontScale <= 1f &&
            width - actionWidth - dp(12) >= dp(240)
        val summaryWidth = if (inline) width - actionWidth - dp(12) else width
        summary.measure(MeasureSpec.makeMeasureSpec(summaryWidth, MeasureSpec.EXACTLY),
            MeasureSpec.makeMeasureSpec(0, MeasureSpec.UNSPECIFIED))
        val height = if (inline) maxOf(summary.measuredHeight, actionHeight) else summary.measuredHeight + dp(6) + actionHeight
        setMeasuredDimension(resolveSize(width, widthMeasureSpec), resolveSize(height, heightMeasureSpec))
    }

    override fun onLayout(changed: Boolean, left: Int, top: Int, right: Int, bottom: Int) {
        val summary = getChildAt(0)
        val action = getChildAt(1)
        val rtl = layoutDirection == LAYOUT_DIRECTION_RTL
        val sx = if (rtl) width - summary.measuredWidth else 0
        val sy = if (inline) (height - summary.measuredHeight) / 2 else 0
        val ax = if (inline != rtl) width - action.measuredWidth else 0
        val ay = if (inline) (height - action.measuredHeight) / 2 else summary.measuredHeight + dp(6)
        summary.layout(sx, sy, sx + summary.measuredWidth, sy + summary.measuredHeight)
        action.layout(ax, ay, ax + action.measuredWidth, ay + action.measuredHeight)
    }
}

internal fun SharedFoldersScreen(ui: CenteralNativeUi, snapshot: SharedFoldersSnapshot, onIntent: (SharedFoldersIntent) -> Unit) =
    SharedFoldersWorkspaceView(ui, snapshot, null, onIntent)
