package com.smallthingz.centeral

import com.smallthingz.centeral.nativeui.CenteralNativeUi
import org.json.JSONObject

internal class MainRootSavedApps(private val ui: CenteralNativeUi) : AutoCloseable {
    private val rows = MainPageRows(ui, gapDp = 6)
    val view get() = rows.column

    fun bind(snapshot: JSONObject, ready: Boolean, remove: (String) -> Unit) {
        val apps = snapshot.array("apps").mapNotNull { app ->
            val id = app.optString("id")
            if (id.isBlank() || builtInIntegration(id) != null) return@mapNotNull null
            id to (app.optString("display_name").takeUnless { it.isBlank() || it == "null" } ?: id)
        }.sortedBy { it.second.lowercase() }
        rows.render {
            heading("heading", "Apps")
            if (apps.isEmpty()) label("empty", "No registered apps")
            for ((id, name) in apps) item(id, name, id.takeUnless { it == name }.orEmpty(), ready) { remove(id) }
        }
    }

    override fun close() = ui.release(view)
}
