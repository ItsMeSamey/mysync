package com.smallthingz.centeral.managedsync

import android.view.View
import androidx.core.view.ViewCompat
import com.smallthingz.centeral.PermissionRole
import com.smallthingz.centeral.nativeui.CenteralNativeDialog
import com.smallthingz.centeral.nativeui.CenteralNativeUi

internal fun managedFolderSharingDialog(
    ui: CenteralNativeUi,
    access: ManagedFolderAccess,
    review: ManagedFolderAccessReview?,
    busy: Boolean,
    appName: (String) -> String,
    initialDetails: Boolean,
    onDetails: (Boolean) -> Unit,
    onDismiss: () -> Unit,
    model: ManagedFoldersUiModel,
    admitted: () -> Boolean,
): CenteralNativeDialog {
    val folder = access.folder
    val title = if (review == null) "Folder group access" else if (review.revoke) "Remove group access?" else "Share this folder?"
    return ui.dialog(title, onDismiss) {
        fun line(value: String) { body.addView(ui.text(value)) }
        line(folder.localName)
        line(appName(folder.request.appId))
        if (review == null) {
            line("Review configured group access to this whole app folder. Other or direct access may still apply. Sync direction does not change anyone's permissions.")
            if (access.groups.isEmpty()) line("No groups are listed. Manage groups in People before sharing this folder.")
            access.groups.forEach { group ->
                val count = access.count(group)
                val name = group.name.ifBlank { "Unnamed group" }
                line("$name · ${when (count) { 0 -> "Not shared"; 3 -> "Shared"; else -> "Sharing needs attention" }}")
                if (group.name.isBlank() || access.groups.count { it.name == group.name } > 1)
                    body.addView(ui.selectableText("Group ID: ${group.id}"))
                if (group.isAdmin(access.binding.account)) {
                    if (count < 3) body.addView(ui.button(if (count == 0) "Review sharing" else "Review sharing repair", !busy) {
                        if (admitted()) model.reviewGroupAccess(access, group.id, false)
                    })
                    if (count > 0) body.addView(ui.button("Review removal", !busy) {
                        if (admitted()) model.reviewGroupAccess(access, group.id, true)
                    })
                } else line("Only a current group admin can change this access.")
            }
        } else {
            line(review.group.name.ifBlank { "Unnamed group" })
            line("Current group: ${review.group.members.count { it.role == PermissionRole.ReadOnly }} read only, " +
                "${review.group.members.count { it.role == PermissionRole.ReadWrite }} read & write, " +
                "${review.group.members.count { it.role == PermissionRole.Admin }} admin.")
            line("Group members")
            review.group.members.forEach { body.addView(ui.selectableText("${it.publicKey}\n${it.role.label}: ${it.role.description}")) }
            line(if (review.revoke) "Remove this group's access to the whole folder. Local and remote files are not deleted; other grants remain."
                else "Share the whole folder with this group. Current and future group members inherit access according to their group roles.")
            line("Access to the folder's files, manifest and entries changes together. Local sync direction and Android folder access stay unchanged.")
        }
        val verification = ui.column()
        fun detail(value: String) { verification.addView(ui.selectableText(value)) }
        detail("Account: ${access.binding.account}\nApplication: ${folder.request.appId}\nFolder request revision: ${folder.request.revision}")
        review?.let { detail("Group ID: ${it.group.id}\nAccess revision: ${it.revision}") }
        folder.request.intent.expectedBundle.forEach { detail("${it.displayName}\n${it.key.resourceId}\n${it.publicKey}") }
        val disclosure = ui.button("Verification details") {}
        fun show(expanded: Boolean) {
            verification.visibility = if (expanded) View.VISIBLE else View.GONE
            ViewCompat.setStateDescription(disclosure, if (expanded) "Expanded" else "Collapsed")
            ui.bindButton(disclosure, if (expanded) "Hide verification details" else "Verification details") {
                onDetails(!expanded)
                show(!expanded)
            }
        }
        show(initialDetails)
        body.addView(disclosure)
        body.addView(verification)
        val confirm = if (review == null) "Refresh access" else if (review.revoke) "Remove group access" else "Share folder"
        actions.addView(ui.button(confirm, !busy) {
            if (admitted()) {
                if (review == null) model.reviewFolderAccess(folder) else model.confirmFolderAccess(review)
            }
        })
        actions.addView(ui.button(if (review == null) "Close" else "Cancel", !busy, onDismiss))
    }
}
