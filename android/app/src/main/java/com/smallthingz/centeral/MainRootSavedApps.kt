package com.smallthingz.centeral

import com.smallthingz.centeral.nativeui.CenteralNativeUi
import org.json.JSONObject
import smallthingz.ui.icons.MaterialRoundedIcon
import smallthingz.ui.reverb.ReverbIcon

/**
 * Read the same account-owned data inventory as the desktop app. This is not
 * an approval queue or a list of Android installations. The service projection
 * excludes transport/foreign resources and can include apps absent locally.
 */
internal data class PersonalAppInventoryRow(val id: String, val name: String, val itemCount: Int)

internal sealed interface PersonalAppInventory {
    data class Available(val rows: List<PersonalAppInventoryRow>) : PersonalAppInventory
    data class Unavailable(val detail: String) : PersonalAppInventory
}

internal fun JSONObject.personalAppInventory(): PersonalAppInventory {
    fun unavailable(detail: String) = PersonalAppInventory.Unavailable(detail)
    val source = optJSONArray("personal_apps")
        ?: return unavailable("Provider did not supply an app inventory")
    val ids = HashSet<String>(source.length())
    val result = ArrayList<PersonalAppInventoryRow>(source.length())
    for (index in 0 until source.length()) {
        val app = source.optJSONObject(index)
            ?: return unavailable("Invalid app inventory entry ${index + 1}")
        val id = (app.opt("id") as? String)?.takeIf(String::isNotBlank)
            ?: return unavailable("Missing app ID in inventory entry ${index + 1}")
        if (!ids.add(id)) return unavailable("Duplicate app ID: $id")
        val name = (app.opt("display_name") as? String)?.takeIf(String::isNotBlank) ?: id
        val resources = app.optJSONArray("resources")
            ?: return unavailable("Missing resource list for $name")
        if (resources.length() == 0) return unavailable("Invalid empty resource list for $name")
        // A malformed projection must not look like an empty inventory or an app
        // with fewer saved items. Content stays entirely inside the provider.
        for (item in 0 until resources.length()) {
            val resource = resources.optJSONObject(item)
                ?: return unavailable("Invalid resource ${item + 1} for $name")
            if (resource.opt("display_name") !is String ||
                (resource.opt("kind") as? String).isNullOrBlank())
                return unavailable("Invalid resource ${item + 1} for $name")
        }
        result += PersonalAppInventoryRow(id, name, resources.length())
    }
    return PersonalAppInventory.Available(result.sortedWith(compareBy({ it.name.lowercase() }, { it.id })))
}

internal class MainRootSavedApps(private val ui: CenteralNativeUi) : AutoCloseable {
    private val surface = ui.group()
    private val rows = MainPageRows(ui, surface.pointerContent, surface = surface)
    val view = ui.column(sectionHeading(ui, "Apps"), surface)

    fun bind(snapshot: JSONObject, ready: Boolean, remove: (String) -> Unit) {
        val inventory = snapshot.personalAppInventory()
        val registrations = snapshot.array("apps").groupingBy { it.optString("id") }.eachCount()
        rows.render {
            when (inventory) {
                is PersonalAppInventory.Unavailable -> group("unavailable") {
                    label("detail", inventory.detail)
                }
                is PersonalAppInventory.Available -> {
                    if (inventory.rows.isEmpty()) group("empty") {
                        label("detail", "No saved app data")
                    }
                    else for ((id, name, count) in inventory.rows) {
                        val detail = if (count == 1) "1 item" else "$count items"
                        // Replicated inventory exists even without a registered app row;
                        // no permission or fake registration is needed to display it.
                        // Explicit saved-data deletion still uses the existing exact review.
                        val deletable = registrations[id] == 1
                        entry(id, name, detail, MaterialRoundedIcon.FormatListBulleted,
                            actions = if (deletable) listOf(DashboardRowAction(ReverbIcon.Delete,
                                "Delete saved data for $name", ready, destructive = true) { remove(id) }) else emptyList())
                    }
                }
            }
        }
    }

    override fun close() = ui.release(view)
}
