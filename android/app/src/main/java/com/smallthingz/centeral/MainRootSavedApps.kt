package com.smallthingz.centeral

import android.graphics.Typeface
import android.os.Bundle
import android.view.View
import com.smallthingz.centeral.nativeui.CenteralButtonTier
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.nativeui.CenteralTextTone
import org.json.JSONObject
import smallthingz.ui.text.NativeTypographyRole

internal class MainRootSavedApps(private val ui: CenteralNativeUi, saved: Bundle?) : AutoCloseable {
    private val rows = MainPageRows(ui)
    val view: View get() = rows.column
    private val expanded = saved?.getStringArrayList("expanded")?.toMutableSet() ?: mutableSetOf()
    private var renderPage: (() -> Unit)? = null
    private var closed = false

    fun bind(
        snapshot: JSONObject,
        mutationsEnabled: Boolean,
        removalsEnabled: Boolean,
        onManage: (BuiltInIntegration) -> Unit,
        onDelete: (String) -> Unit,
        onClose: (String, String) -> Unit,
    ) {
        if (closed) return
        val registrations = snapshot.array("apps")
        expanded.retainAll(registrations.map { it.optString("id") }.toSet())
        val resources = snapshot.array("resources").groupBy { it.optJSONObject("key")?.optString("app_id") }
        val tunnels = snapshot.array("tunnels").filterNot { it.optString("owner_app") == BuildConfig.BUILTIN_TUNNELS_APP_ID }
        renderPage = {
            rows.render {
                heading("appsHeading", "Saved integrations", NativeTypographyRole.TITLE_LARGE)
                label("appsIntro", "Registered with this account. Sharing rules control access for other accounts.",
                    NativeTypographyRole.BODY_MEDIUM)
                if (registrations.isEmpty()) group("emptyApps") {
                    heading("title", "No registered integrations")
                    label("hint", "Connect a supported client to see its saved resources here.")
                }
                for (app in registrations) {
                    val id = app.optString("id")
                    val name = app.displayName("Registered integration")
                    val builtin = builtInIntegration(id)
                    val appResources = resources[id].orEmpty()
                    val count = when (appResources.size) {
                        0 -> "No resources"
                        1 -> "1 resource"
                        else -> "${appResources.size} resources"
                    }
                    val open = id in expanded
                    group("app" to id) {
                        heading("title", name)
                        label("count", if (builtin == null) count else "Built-in service · $count")
                        action("details", if (open) "Hide details" else "Details",
                            description = "Details for $name", expanded = open) {
                            if (!expanded.remove(id)) expanded.add(id)
                            renderPage?.invoke()
                        }
                        if (open) {
                            widget("divider") { ui.divider() }
                            if (builtin != null) {
                                val destination = when (builtin) {
                                    BuiltInIntegration.FolderSync, BuiltInIntegration.FileSending -> "Manage in Files"
                                    BuiltInIntegration.Tunnels, BuiltInIntegration.Internet -> "Manage in Network"
                                }
                                action("manage", destination, mutationsEnabled) { if (mutationsEnabled) onManage(builtin) }
                            }
                            label("idLabel", "Application ID", NativeTypographyRole.LABEL_SMALL)
                            selectedText("id", id)
                            for (resource in appResources) resourceDetails(resource)
                            if (builtin == null) {
                                action("remove", "Remove saved integration data…", removalsEnabled, CenteralButtonTier.ERROR_TEXT) {
                                    if (removalsEnabled) onDelete(id)
                                }
                            }
                        }
                    }
                }

                heading("servicesHeading", "Services from integrations", NativeTypographyRole.TITLE_LARGE)
                if (tunnels.isEmpty()) label("emptyTunnels", "Apps have not exposed any services.")
                for (tunnel in tunnels) {
                    val owner = tunnel.optString("owner_app")
                    val id = tunnel.optString("id")
                    group(Triple("tunnel", owner, id)) {
                        heading("title", tunnel.optString("display_name"))
                        label("summary", tunnel.serviceSummary())
                        action("close", "Close", mutationsEnabled) { if (mutationsEnabled) onClose(owner, id) }
                    }
                }
            }
        }
        renderPage?.invoke()
    }

    private fun MainPageRows.resourceDetails(resource: JSONObject) {
        val id = resource.optJSONObject("key")?.optString("resource_id").orEmpty()
        val kind = when (resource.optString("kind")) {
            "key_value" -> "Shared database"
            "hyperdrive", "blob_store" -> "Shared files"
            "append_only_log" -> "Shared log"
            else -> "Shared data"
        }
        widget("resourceDivider:$id") { ui.divider() }
        label("resourceName:$id", resource.displayName("Unnamed resource"), NativeTypographyRole.BODY_MEDIUM,
            CenteralTextTone.DEFAULT)
        label("resourceKind:$id", kind)
        label("resourceLabel:$id", "Resource ID", NativeTypographyRole.LABEL_SMALL)
        widget("resourceId:$id") { ui.selectableText(id, CenteralTextTone.MUTED).apply { typeface = Typeface.MONOSPACE } }
    }

    private fun JSONObject.displayName(fallback: String) =
        optString("display_name").takeUnless { it.isBlank() || it == "null" } ?: fallback

    private fun JSONObject.serviceSummary(): String {
        val allowed = optJSONArray("allowed")?.dashboardObjects().orEmpty().joinToString { target ->
            when (target.optString("type")) {
                "device" -> "your device"
                "account_device" -> "Account ${target.optString("public_key").take(12)} · Device ${target.optString("device_id").take(12)}"
                "group" -> target.optString("group_id")
                else -> target.optString("public_key").take(12)
            }
        }.ifBlank { "No external access" }
        return "${optString("transport").uppercase()} · ${optString("host")}:${optInt("port")}\nAccess: $allowed"
    }

    fun saveState() = Bundle().apply {
        putStringArrayList("expanded", ArrayList(expanded))
    }

    override fun close() {
        if (closed) return
        closed = true
        renderPage = null
        expanded.clear()
        rows.render {}
        ui.release(view)
    }
}
