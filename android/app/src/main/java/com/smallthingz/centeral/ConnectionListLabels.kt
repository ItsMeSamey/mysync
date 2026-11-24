package com.smallthingz.centeral

import java.util.Locale
import org.json.JSONObject

/** List labels only. Full identities remain in details and mutation targets. */
internal fun connectionListLabels(people: List<JSONObject>): List<String> {
    val names = people.map { (it.opt("display_name") as? String)?.takeIf(String::isNotBlank) }
    val counts = names.filterNotNull().groupingBy { it.trim().lowercase(Locale.ROOT) }.eachCount()
    val keys = people.map { (it.opt("public_key") as? String).orEmpty() }
    val validKeys = keys.filter { it.length == 64 && it.all { ch -> ch in '0'..'9' || ch.lowercaseChar() in 'a'..'f' } }
    fun discriminator(key: String): String {
        if (key !in validKeys) return key.ifBlank { "Identity unavailable" }
        for (prefix in 8..56 step 4) {
            val short = key.take(prefix) + "…" + key.takeLast(4)
            if (validKeys.none { other -> !other.equals(key, ignoreCase = true) &&
                (other.take(prefix) + "…" + other.takeLast(4)).equals(short, ignoreCase = true) }) return short
        }
        return key
    }
    return names.mapIndexed { index, name ->
        if (name != null && counts[name.trim().lowercase(Locale.ROOT)] == 1) name
        else "${name ?: "Account"} · ${discriminator(keys[index])}"
    }
}
