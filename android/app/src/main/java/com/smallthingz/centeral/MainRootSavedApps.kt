package com.smallthingz.centeral

import com.smallthingz.centeral.nativeui.CenteralNativeUi
import org.json.JSONObject
import java.util.Collections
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
    return PersonalAppInventory.Available(Collections.unmodifiableList(result.sortedWith(compareBy({ it.name.lowercase() }, { it.id }))))
}

/** Immutable visible app inventory derived once from the exact accepted provider read. */
internal data class AppInventoryPresentation(
    val inventory: PersonalAppInventory,
    val deletable: Set<String>,
)

internal fun JSONObject.appInventoryPresentation(): AppInventoryPresentation {
    val inventory = personalAppInventory()
    val registrations = array("apps").groupingBy { it.optString("id") }.eachCount()
    val rows = (inventory as? PersonalAppInventory.Available)?.rows.orEmpty()
    val deletable = HashSet<String>()
    for (row in rows) if (registrations[row.id] == 1) deletable.add(row.id)
    return AppInventoryPresentation(inventory, Collections.unmodifiableSet(deletable))
}

/** Raw current response authority and its display-only projection share one IO read. */
internal data class DashboardPresentation(val raw: JSONObject, val apps: AppInventoryPresentation)

internal fun JSONObject.dashboardPresentation() = DashboardPresentation(this, appInventoryPresentation())

/** A retained presentation may skip redundant reconciliation, never action readiness. */
internal class AppInventoryBinding {
    private var last: AppInventoryPresentation? = null
    private var lastReady = false

    fun update(presentation: AppInventoryPresentation, ready: Boolean, render: () -> Unit) {
        if (lastReady == ready && (last === presentation || last == presentation)) return
        render()
        last = presentation
        lastReady = ready
    }

    fun clear() { last = null }
}

internal class MainRootSavedApps(private val ui: CenteralNativeUi) : AutoCloseable {
    private val surface = ui.group()
    private val rows = MainPageRows(ui, surface.pointerContent, surface = surface)
    val view = ui.column(sectionHeading(ui, "Apps"), surface)

    private val binding = AppInventoryBinding()
    private var currentRemove: ((String) -> Unit)? = null
    private var currentDeletable = emptySet<String>()

    fun bind(presentation: AppInventoryPresentation, ready: Boolean, remove: (String) -> Unit) {
        // Equal rows can skip rendering but their action must always use the latest owner.
        currentRemove = if (ready) remove else null
        currentDeletable = presentation.deletable
        binding.update(presentation, ready) {
            rows.render {
                when (val inventory = presentation.inventory) {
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
                            val deletable = id in presentation.deletable
                            entry(id, name, detail, MaterialRoundedIcon.FormatListBulleted,
                                actions = if (deletable) listOf(DashboardRowAction(ReverbIcon.Delete,
                                    "Delete saved data for $name", ready, destructive = true) { if (id in currentDeletable) currentRemove?.invoke(id) }) else emptyList())
                        }
                    }
                }
            }
        }
    }

    fun clearBinding() {
        currentRemove = null
        currentDeletable = emptySet()
        binding.clear()
    }

    override fun close() {
        clearBinding()
        ui.release(view)
    }
}
