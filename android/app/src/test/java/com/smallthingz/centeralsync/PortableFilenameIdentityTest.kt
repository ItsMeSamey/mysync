package com.smallthingz.centeralsync

import android.app.Application
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

// Android JSONStringer has a different JVM signature from the host JSON library.
// Exercise the real encoders on both supported Android test runtimes.
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [28, 35], application = Application::class, manifest = Config.NONE)
class PortableFilenameIdentityTest {
    private val hash = "a".repeat(64)
    private val origin = "0123456789abcdef0123456789abcdef"
    private val live = Entry(hash, 1, 123, false, origin, 1, "$hash-32768")
    private val deleted = Entry("", 0, 124, true, origin, 0)
    private val unicode17Aliases = listOf(
        "\u1C89" to "\u1C8A",
        // U+105D2 + U+0307 and U+105C9: Todhri canonical composition.
        "\uD801\uDDD2\u0307" to "\uD801\uDDC9",
    )

    private fun encodedSeparately(entries: Map<String, Entry>): JSONObject {
        val encoded = JSONObject()
        for ((path, entry) in entries) {
            encoded.put(path, manifestJson(mapOf(path to entry)).getJSONObject("entries").getJSONObject(path))
        }
        return JSONObject().put("entries", encoded)
    }

    private fun rejects(entries: Map<String, Entry>, message: String) {
        entries.keys.forEach(::validatePath)
        entries.values.forEach(::validateEntry)
        assertEquals(message, assertThrows(IllegalArgumentException::class.java) { validateManifest(entries) }.message)
        assertEquals(message, assertThrows(IllegalArgumentException::class.java) { manifestJson(entries) }.message)
        assertEquals(message, assertThrows(IllegalArgumentException::class.java) { manifestText(entries) }.message)
        val encoded = encodedSeparately(entries)
        // JSONObject key iteration can choose the other raw parent spelling.
        val parsedFailure = assertThrows(IllegalArgumentException::class.java) { parseManifest(encoded.toString()) }
        assertEquals(message.substringBefore(":"), parsedFailure.message.orEmpty().substringBefore(":"))
    }

    private fun roundTrip(entries: Map<String, Entry>) {
        validateManifest(entries)
        assertEquals(entries, parseManifest(manifestJson(entries).toString()))
        assertEquals(entries, parseManifest(manifestText(entries)))
    }

    @Test fun unicode17FilenameAndFolderAliasesAreRejected() {
        for ((first, second) in unicode17Aliases) {
            rejects(linkedMapOf(first to live, second to live),
                "Manifest contains paths that alias on another platform")
            rejects(linkedMapOf("$first/a.txt" to live, "$second/b.txt" to live),
                "Manifest contains aliased parent folders: $second")
            rejects(linkedMapOf(first to live, "$second/child.txt" to live),
                "Manifest contains a file and its descendant: $second/child.txt")
        }
    }

    @Test fun unicode17TombstonesRetainRenameHistory() {
        for ((first, second) in unicode17Aliases) {
            roundTrip(linkedMapOf(first to deleted, second to live))
            roundTrip(linkedMapOf(second to deleted, first to live))
            roundTrip(linkedMapOf(first to deleted, second to deleted))
            roundTrip(linkedMapOf("$first/old.txt" to deleted, "$second/new.txt" to live))
        }
    }

    @Test fun caseAndNormalizationContractPreservesDistinctSpellings() {
        for ((first, second) in listOf(
            "ASCII_Name-0123.txt" to "ascii_name-0123.TXT",
            "CAF\u00C9" to "cafe\u0301", "\u039F\u03A3" to "\u03BF\u03C3",
            "A\u03A3\u0301" to "a\u03C3\u0301", "\u1E9E" to "\u00DF",
            "\u0130" to "i\u0307", "I\u0307" to "\u0130",
            "\u1100\u1161\u11A8" to "\uAC01",
        )) {
            rejects(linkedMapOf(first to live, second to live),
                "Manifest contains paths that alias on another platform")
        }
        for ((first, second) in listOf(
            "\u03BF\u03C3" to "\u03BF\u03C2", "\u039F\u03A3" to "\u03BF\u03C2",
            "\u00DF" to "ss", "strasse" to "stra\u00DFe",
            // NFC happens before lowercasing, with no second normalization pass.
            "J\u030C" to "\u01F0", "A" to "\uFF21",
            "A/B" to "A\u2215B", "A/B" to "A\u2044B", "A/B" to "A\uFF0FB",
        )) roundTrip(linkedMapOf(first to live, second to live))
        for (control in (0..31) + 127) {
            assertThrows(IllegalArgumentException::class.java) { validatePath("a${control.toChar()}b") }
        }
    }

    @Test fun aliasValidationKeepsExistingErrorPrecedence() {
        for ((first, second) in unicode17Aliases) {
            // Full-path aliases are checked before directory-spelling conflicts.
            val combined = linkedMapOf("Dir/a" to live, "dir/b" to live, first to live, second to live)
            assertEquals("Manifest contains paths that alias on another platform",
                assertThrows(IllegalArgumentException::class.java) { validateManifest(combined) }.message)

            // Serializers check aliases first; the parser validates all metadata first.
            val malformed = linkedMapOf(first to live.copy(size = -1), second to live.copy(size = -1))
            for (serialize in listOf<(Map<String, Entry>) -> Any>(::manifestJson, ::manifestText)) {
                assertEquals("Manifest contains paths that alias on another platform",
                    assertThrows(IllegalArgumentException::class.java) { serialize(malformed) }.message)
            }
            val encoded = encodedSeparately(linkedMapOf(first to live, second to live))
            for (path in listOf(first, second)) encoded.getJSONObject("entries").getJSONObject(path).put("size", -1)
            assertEquals("Invalid manifest entry size or timestamp",
                assertThrows(IllegalArgumentException::class.java) { parseManifest(encoded.toString()) }.message)
        }
    }
}
