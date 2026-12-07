package com.smallthingz.centeral

import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], manifest = Config.NONE)
class ConnectionListLabelsTest {
    private fun person(key: String, name: Any? = null): JSONObject = JSONObject().put("public_key", key).also {
        if (name != null) it.put("display_name", name)
    }

    @Test fun missingAndDuplicateNamesGainDistinctListIdentitiesWithoutChangingFullKeys() {
        val people = listOf(person("a".repeat(64)), person("b".repeat(64), JSONObject.NULL),
            person("c".repeat(64), " "), person("d".repeat(64), "Work"), person("e".repeat(64), "work"))
        val before = people.map(JSONObject::toString)
        assertEquals(listOf("Account · aaaaaaaa…aaaa", "Account · bbbbbbbb…bbbb", "Account · cccccccc…cccc",
            "Work · dddddddd…dddd", "work · eeeeeeee…eeee"), connectionListLabels(people))
        assertEquals(before, people.map(JSONObject::toString))
        people.take(3).forEach { assertEquals(it.getString("public_key"), it.connectionDisplayName().replace("\u200B", "")) }
    }

    @Test fun collidingShortIdentitiesExpandWhileUniqueNamesStayIntact() {
        val first = "12345678" + "a".repeat(52) + "abcd"
        val second = "12345678" + "b".repeat(52) + "abcd"
        val people = listOf(person(first), person(second), person("f".repeat(64), "Renée 李"))
        assertEquals(listOf("Account · 12345678aaaa…abcd", "Account · 12345678bbbb…abcd", "Renée 李"),
            connectionListLabels(people))
        assertEquals(first, people.first().connectionDisplayName().replace("\u200B", ""))
        assertEquals(first, people.first().getString("public_key"))
    }
}
