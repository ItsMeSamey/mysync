package com.smallthingz.centeral

import android.os.Bundle
import android.view.View
import androidx.activity.ComponentActivity
import androidx.core.view.ViewCompat
import com.smallthingz.centeral.nativeui.CenteralButtonTier
import com.smallthingz.centeral.nativeui.CenteralNativeDialog
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.nativeui.CenteralTextTone
import org.json.JSONObject
import smallthingz.ui.text.NativeTypographyRole

internal class MainRootPeople(
    private val activity: ComponentActivity,
    private val ui: CenteralNativeUi,
    savedState: Bundle? = null,
) : AutoCloseable {
    private val rows = MainPageRows(ui)
    val view: View get() = rows.column
    private var pendingState = savedState
    private var owner: String? = null
    private var generation = 0L
    private var displayedAccount: String? = null
    private var navigation: PeopleDetailNavigation? = null
    private var personId: String? = null
    private var personIdentityExpanded = false
    private var detailGroupId: String? = null
    private var accessGroupId: String? = null
    private var creating = false
    private val hiddenIncoming = mutableSetOf<String>()
    private val expandedOutgoing = mutableSetOf<String>()
    private var detailDialog: CenteralNativeDialog? = null
    private var detailRoute: Pair<String, String>? = null
    private data class DetailScroll(val route: Pair<String, String>, val position: Int)
    private var pendingDetailScroll: DetailScroll? = null
    private var detailScrollRestore: MainRootDialogScrollRestore? = null
    private var detailRows: MainPageRows? = null
    private var permissionDialog: GroupPermissionsDialog? = null
    private var createDialog: CreatePermissionGroupDialog? = null
    private var accessState: Bundle? = null
    private var createState: Bundle? = null
    private var renderPage: (() -> Unit)? = null
    private var closed = false
    private val attachment = object : View.OnAttachStateChangeListener {
        override fun onViewAttachedToWindow(v: View) {
            v.post { if (v.isAttachedToWindow && !closed) renderPage?.invoke() }
        }

        override fun onViewDetachedFromWindow(v: View) {
            val position = currentDetailScroll()
            permissionDialog?.let { accessState = it.saveState() }
            createDialog?.let { createState = it.saveState() }
            closeDialogs()
            pendingDetailScroll = position
        }
    }

    init {
        view.addOnAttachStateChangeListener(attachment)
    }

    fun bind(
        snapshot: JSONObject,
        accountId: String,
        accountGeneration: Long,
        revision: Long,
        mutationError: String?,
        onPermissionChange: (GroupPermissionCommand) -> Boolean,
        onCreateGroup: (String) -> Boolean,
        onRefresh: () -> Unit,
        mutationsEnabled: Boolean,
        responsesEnabled: Boolean,
        connectionReviewOpen: Boolean,
        onConnect: () -> Unit,
        onRespond: (String, Boolean) -> Unit,
        onDisconnect: (String) -> Unit,
        onCancelRequest: (String, String) -> Unit,
        onDeleteGroup: (String) -> Unit,
    ) {
        if (closed) return
        val account = snapshot.optString("local_public_key")
        if (owner != accountId || generation != accountGeneration || displayedAccount != account) {
            closeDialogs()
            rows.render {}
            owner = accountId
            generation = accountGeneration
            displayedAccount = account
            navigation = PeopleDetailNavigation(accountId, accountGeneration)
            personId = null
            detailGroupId = null
            accessGroupId = null
            creating = false
            accessState = null
            createState = null
            personIdentityExpanded = false
            hiddenIncoming.clear()
            expandedOutgoing.clear()
            pendingState?.takeIf {
                it.getString("owner") == accountId && it.getLong("generation") == accountGeneration &&
                    it.getString("displayed") == account
            }?.let { state ->
                state.getString("person")?.let { navigation?.open(snapshot, accountGeneration, it) }
                personIdentityExpanded = state.getBoolean("identity")
                detailGroupId = state.getString("details")
                accessGroupId = state.getString("access")
                creating = state.getBoolean("create")
                accessState = state.getBundle("accessEditor")
                createState = state.getBundle("createEditor")
                val kind = state.getString("detailScrollKind")
                val id = state.getString("detailScrollId")
                if (kind != null && id != null && state.containsKey("detailScrollY")) {
                    pendingDetailScroll = DetailScroll(kind to id, state.getInt("detailScrollY"))
                }
                state.getStringArrayList("hiddenIncoming")?.let(hiddenIncoming::addAll)
                state.getStringArrayList("expandedOutgoing")?.let(expandedOutgoing::addAll)
            }
            pendingState = null
        }

        val groups = snapshot.array("groups")
        val people = snapshot.array("people")
        val labels = connectionListLabels(people)
        val (incoming, outgoing) = snapshot.array("connection_requests").partition { it.optBoolean("incoming") }
        val keys = people.groupingBy { it.optString("public_key") }.eachCount()
        val membershipsByPerson = mutableMapOf<String, Int>()
        if (people.isNotEmpty()) {
            val counted = HashSet<String>()
            for (group in groups) {
                counted.clear()
                for (member in group.array("members")) {
                    val key = member.optString("public_key")
                    if (key in keys && counted.add(key)) {
                        membershipsByPerson[key] = (membershipsByPerson[key] ?: 0) + 1
                    }
                }
            }
        }
        val groupIds = groups.groupingBy { it.optString("id") }.eachCount()
        fun requestIdentity(request: JSONObject): String {
            val id = request.optString("id")
            return "${id.length}:$id" + request.optString("public_key")
        }
        hiddenIncoming.retainAll(incoming.map(::requestIdentity).toSet())
        expandedOutgoing.retainAll(outgoing.map(::requestIdentity).toSet())
        personId = navigation?.reconcile(snapshot, accountGeneration)

        renderPage = {
            rows.render {
                label("sharing", "A connection alone does not grant access.", NativeTypographyRole.BODY_LARGE)
                action("connect", "Connect another account", mutationsEnabled, CenteralButtonTier.FILLED, onClick = onConnect)
                if (incoming.isNotEmpty()) {
                    heading("requests", "Requests")
                    if (!responsesEnabled) label("updating", "Updating requests before another response.")
                }
                for (request in incoming) {
                    val id = request.optString("id")
                    val key = requestIdentity(request)
                    group("request:$key") {
                        heading("title", "Connection request")
                        val message = request.connectionRequestMessage() ?: "Review this account before accepting."
                        if (message.isNotBlank()) label("message", message)
                        identity("Account ID", request.optString("public_key"), key !in hiddenIncoming) {
                            if (!hiddenIncoming.remove(key)) hiddenIncoming.add(key)
                            renderPage?.invoke()
                        }
                        actionRow("responses") {
                            action("decline", "Decline", responsesEnabled) { onRespond(id, false) }
                            action("accept", "Accept", responsesEnabled, CenteralButtonTier.FILLED) { onRespond(id, true) }
                        }
                    }
                }
                if (people.isEmpty() && outgoing.isEmpty()) {
                    label("empty", "No people yet. Connect to another account to get started.", NativeTypographyRole.BODY_LARGE)
                }
                people.forEachIndexed { index, person ->
                    val key = person.optString("public_key")
                    val memberships = membershipsByPerson[key] ?: 0
                    val memberLabel = if (memberships == 1) "1 configured group" else "$memberships configured groups"
                    val title = labels[index]
                    val enabled = key.isNotBlank() && keys[key] == 1
                    val card = group("person:$key") {
                        label("name", title, NativeTypographyRole.TITLE_SMALL, CenteralTextTone.DEFAULT)
                        label("status", person.connectionRelationshipLabel())
                        label("memberships", memberLabel)
                        label("details", "Details", NativeTypographyRole.LABEL_LARGE, CenteralTextTone.DEFAULT)
                    }
                    card.isFocusable = true
                    ViewCompat.setScreenReaderFocusable(card, true)
                    card.contentDescription = "View $title"
                    card.setOnClickListener {
                        if (closed || !card.isAttachedToWindow || !card.isShown || !card.isEnabled) return@setOnClickListener
                        if (navigation?.open(snapshot, accountGeneration, key) == true) {
                            personId = key
                            personIdentityExpanded = false
                            renderPage?.invoke()
                        }
                    }
                    card.isEnabled = enabled
                }
                for (request in outgoing) {
                    val publicKey = request.optString("public_key")
                    val requestId = request.optString("id")
                    val key = requestIdentity(request)
                    group("outgoing:$key") {
                        heading("title", "Waiting for approval")
                        label("status", "Connection request pending")
                        identity("Account ID", publicKey, key in expandedOutgoing) {
                            if (!expandedOutgoing.remove(key)) expandedOutgoing.add(key)
                            renderPage?.invoke()
                        }
                        action("cancel", "Cancel request", mutationsEnabled && snapshot.connectionRemoveTarget(publicKey, requestId) != null) {
                            onCancelRequest(publicKey, requestId)
                        }
                    }
                }
                actionRow("groupsHeader") {
                    heading("groups", "Groups")
                    action("create", "Create group", mutationsEnabled) {
                        creating = true
                        renderPage?.invoke()
                    }
                }
                if (groups.isEmpty()) label("emptyGroups", "No groups yet.", NativeTypographyRole.BODY_LARGE)
                for (group in groups) {
                    val id = group.optString("id")
                    val name = group.optString("name")
                    val count = group.optJSONArray("members")?.length() ?: 0
                    val canDelete = groupDeleteAllowed(account, group.array("members").map {
                        it.optString("public_key") to it.optString("role")
                    })
                    val countLabel = if (count == 1) "1 member" else "$count members"
                    group("group:$id") {
                        heading("title", name)
                        label("members", if (canDelete) countLabel else "$countLabel\nOnly group admins can delete this group.")
                        actionRow("groupActions", minimumCellDp = 84) {
                            action("details", "Details", id.isNotBlank() && groupIds[id] == 1,
                                description = "View details for $name") {
                                detailGroupId = id
                                renderPage?.invoke()
                            }
                            if (snapshot.permissionGroup(id) != null) {
                                action("access", "Access", description = "View access for $name") {
                                    accessGroupId = id
                                    renderPage?.invoke()
                                }
                            }
                            action("delete", "Delete", mutationsEnabled && canDelete) { onDeleteGroup(id) }
                        }
                    }
                }
            }
            if (view.isAttachedToWindow && !activity.isFinishing && !activity.isDestroyed) {
                val access = accessGroupId
                if (access == null) {
                    permissionDialog?.close()
                    permissionDialog = null
                    accessState = null
                }
                if (!creating) {
                    createDialog?.close()
                    createDialog = null
                    createState = null
                }
                val person = personId
                val group = detailGroupId
                when {
                    access != null -> {
                        closeDetail()
                        val dialog = permissionDialog ?: GroupPermissionsDialog(ui, accessState).also {
                            permissionDialog = it
                            accessState = null
                        }
                        dialog.bind(snapshot, access, accountId, accountGeneration, revision, !mutationsEnabled, mutationError,
                            onPermissionChange, onRefresh) {
                            accessGroupId = null
                            renderPage?.invoke()
                        }
                    }
                    creating -> {
                        closeDetail()
                        val dialog = createDialog ?: CreatePermissionGroupDialog(ui, createState).also {
                            createDialog = it
                            createState = null
                        }
                        dialog.bind(accountId, accountGeneration, revision, !mutationsEnabled, mutationError, onCreateGroup, onRefresh) {
                            creating = false
                            renderPage?.invoke()
                        }
                    }
                    group != null -> {
                        showDetail("group" to group, "Group details", onDismiss = { detailGroupId = null }) {
                            bindGroupDetails(groups.singleOrNull { it.optString("id") == group })
                        }
                    }
                    person != null && !connectionReviewOpen -> {
                        val index = people.indexOfFirst { it.optString("public_key") == person }
                        showDetail("person" to person, "Connection details", onDismiss = {
                            navigation?.dismiss()
                            personId = null
                            personIdentityExpanded = false
                        }) {
                            bindPersonDetails(
                                snapshot, people.singleOrNull { it.optString("public_key") == person }, labels.getOrNull(index),
                                person, mutationsEnabled && snapshot.connectionRemoveTarget(person) != null,
                                onAccess = {
                                    accessGroupId = it
                                    renderPage?.invoke()
                                },
                                onRemove = {
                                    // The root owns the removal review. End this sheet before its callback opens another.
                                    closeDetail()
                                    onDisconnect(person)
                                    view.post { if (view.isAttachedToWindow && !closed) renderPage?.invoke() }
                                },
                            )
                        }
                    }
                    else -> closeDetail()
                }
            }
        }
        renderPage?.invoke()
    }

    private fun showDetail(
        route: Pair<String, String>,
        title: String,
        onDismiss: () -> Unit,
        content: MainPageRows.() -> Unit,
    ) {
        val restore = pendingDetailScroll?.takeIf { it.route == route }
        if (detailRoute != route) {
            closeDetail()
            detailRoute = route
            val trigger = view.findFocus()
            detailDialog = ui.dialog(title, anchor = trigger ?: view, onDismiss = {
                closeDetail()
                onDismiss()
                trigger?.postOnAnimation {
                    if (!closed && detailRoute == null && trigger.isAttachedToWindow && trigger.isShown && trigger.isEnabled &&
                        (view.findFocus() == null || view.findFocus() === trigger)) trigger.requestFocus()
                }
            }) {
                detailRows = MainPageRows(ui, body)
                actions.addView(ui.button("Close", tier = CenteralButtonTier.TEXT) { requestDismiss() })
            }
        }
        detailRows?.render(content)
        if (restore != null) {
            pendingDetailScroll = null
            detailScrollRestore = detailDialog?.body?.restoreMainRootDialogScroll(restore.position)
        }
    }

    private fun MainPageRows.bindPersonDetails(
        snapshot: JSONObject, person: JSONObject?, title: String?, publicKey: String, removeEnabled: Boolean,
        onAccess: (String) -> Unit, onRemove: () -> Unit,
    ) {
        if (person == null) {
            label("unavailable", "This connection is no longer available in the current account view.")
            return
        }
        label("title", title ?: "Person details", NativeTypographyRole.BODY_LARGE, CenteralTextTone.DEFAULT)
        label("relationship", person.connectionRelationshipLabel(), NativeTypographyRole.BODY_LARGE)
        heading("sharing", "Configured sharing")
        label("sharingHint", "Group memberships and saved rules. A connection alone does not grant access.")
        val memberships = snapshot.array("groups").filter { group -> group.array("members").any { it.optString("public_key") == publicKey } }
        if (memberships.isEmpty()) label("emptyGroups", "No group memberships in this account view.")
        for (membership in memberships) {
            val id = membership.optString("id")
            val name = membership.optString("name")
            val member = membership.array("members").singleOrNull { it.optString("public_key") == publicKey }
            val role = when (member?.optString("role")) {
                "admin" -> "Admin"
                "member" -> "Member"
                "spectator" -> "Spectator"
                else -> "Role unavailable"
            }
            group("membership:$id") {
                heading("name", name.ifBlank { "Unnamed group" })
                label("resources", "$role · ${membership.array("resources").size} configured resources")
                if (snapshot.permissionGroup(id) != null) {
                    action("access", "Review group access", description = "Review configured access for $name") { onAccess(id) }
                }
            }
        }
        widget("beforeIdentity") { ui.divider() }
        action("identity", if (personIdentityExpanded) "Hide identity" else "Identity details", expanded = personIdentityExpanded) {
            personIdentityExpanded = !personIdentityExpanded
            renderPage?.invoke()
        }
        if (personIdentityExpanded) {
            label("identityLabel", "Account ID", NativeTypographyRole.LABEL_LARGE)
            selectedText("identityValue", publicKey, showFocusOutline = true)
        }
        widget("beforeRemove") { ui.divider() }
        action("remove", "Remove connection…", removeEnabled, onClick = onRemove)
    }

    private fun MainPageRows.bindGroupDetails(group: JSONObject?) {
        if (group == null) {
            label("unavailable", "This group is no longer available in the current account view.")
            return
        }
        heading("title", group.optString("name"))
        label("idLabel", "Group ID", NativeTypographyRole.LABEL_LARGE)
        selectedText("id", group.optString("id"))
        heading("members", "Members")
        val members = group.array("members")
        if (members.isEmpty()) label("noMembers", "No members.")
        for (member in members) {
            val key = member.optString("public_key")
            selectedText("member:$key", key)
            label("role:$key", when (val role = member.optString("role")) {
                "admin" -> "Admin"
                "member" -> "Member"
                "spectator" -> "Spectator"
                else -> role.ifBlank { "Role unavailable" }
            }, NativeTypographyRole.BODY_LARGE)
        }
        heading("shared", "Shared resources")
        val resources = group.array("resources")
        if (resources.isEmpty()) label("noResources", "No shared resources.")
        for (resource in resources) {
            val appId = resource.optString("app_id")
            val resourceId = resource.optString("resource_id")
            selectedText("resource:${appId.length}:$appId$resourceId", "App ID\n$appId\nResource ID\n$resourceId")
        }
    }

    private fun currentDetailScroll(): DetailScroll? {
        val route = detailRoute ?: return pendingDetailScroll
        val y = detailScrollRestore?.pendingPosition ?: detailDialog?.body?.mainRootDialogScrollPosition()
        return y?.let { DetailScroll(route, it) }
    }

    private fun closeDetail() {
        detailScrollRestore?.close()
        detailScrollRestore = null
        pendingDetailScroll = null
        detailDialog?.close()
        detailDialog = null
        detailRows = null
        detailRoute = null
    }

    private fun closeDialogs() {
        closeDetail()
        permissionDialog?.close()
        permissionDialog = null
        createDialog?.close()
        createDialog = null
    }

    fun saveState(): Bundle = pendingState ?: Bundle().apply {
        putString("owner", owner)
        putLong("generation", generation)
        putString("displayed", displayedAccount)
        putString("person", personId)
        putBoolean("identity", personIdentityExpanded)
        putString("details", detailGroupId)
        putString("access", accessGroupId)
        putBoolean("create", creating)
        putBundle("accessEditor", permissionDialog?.saveState() ?: accessState)
        putBundle("createEditor", createDialog?.saveState() ?: createState)
        currentDetailScroll()?.let {
            putString("detailScrollKind", it.route.first)
            putString("detailScrollId", it.route.second)
            putInt("detailScrollY", it.position)
        }
        putStringArrayList("hiddenIncoming", ArrayList(hiddenIncoming))
        putStringArrayList("expandedOutgoing", ArrayList(expandedOutgoing))
    }

    override fun close() {
        if (closed) return
        closed = true
        view.removeOnAttachStateChangeListener(attachment)
        closeDialogs()
        renderPage = null
        rows.render {}
        ui.release(view)
    }
}
