package com.smallthingz.centeralsync

import com.ibm.icu.lang.UCharacter
import com.ibm.icu.text.Normalizer2
import com.ibm.icu.util.VersionInfo
import java.util.Locale
import org.junit.Assert.assertEquals
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

class ManifestPathIndexTest {
    private val live = Entry("a".repeat(64), 1, 1, false, "ab", 1)
    private val deleted = Entry("", 0, 2, true, "ab", 0)
    private val nfc = Normalizer2.getNFCInstance()
    private val aliases = listOf(
        "ASCII" to "ascii",
        "\u0130" to "i\u0307",
        "Cafe\u0301" to "CAF\u00C9",
        "\u0338\u039F\u03A3\u0301" to "\u0338\u03BF\u03C3\u0301",
        "\u1100\u1161\u11A8" to "\uAC01",
        "\uD801\uDDD2\u0307" to "\uD801\uDDC9",
        "\u1C89" to "\u1C8A",
        "\uA7CE" to "\uA7CF",
    )

    private fun canonical(path: String): String {
        if (path.all { it <= '\u007F' }) return path.lowercase(Locale.ROOT)
        return UCharacter.toLowerCase(Locale.ROOT, nfc.normalize(path).replace('\u03A3', '\u03C3'))
    }

    // Frozen Unicode 17 validator. Recompute each raw prefix independently.
    private fun frozenValidate(entries: Map<String, Entry>) {
        val livePaths = entries.filterValues { !it.deleted }.keys
        val folded = livePaths.map(::canonical)
        val liveNames = folded.toSet()
        require(liveNames.size == folded.size) { "Manifest contains paths that alias on another platform" }
        val spellings = mutableMapOf<String, String>()
        for (path in livePaths) {
            val parts = path.split('/')
            for (length in 1 until parts.size) {
                val parent = parts.take(length).joinToString("/")
                val identity = canonical(parent)
                require(identity !in liveNames) { "Manifest contains a file and its descendant: $path" }
                val previous = spellings.put(identity, parent)
                require(previous == null || previous == parent) { "Manifest contains aliased parent folders: $parent" }
            }
        }
    }

    private fun assertEquivalent(entries: Map<String, Entry>) {
        fun outcome(validate: (Map<String, Entry>) -> Unit) = try {
            validate(entries)
            null
        } catch (failure: IllegalArgumentException) {
            failure.javaClass to failure.message
        }
        val deletions = entries.mapValues { it.value.deleted }
        assertEquals(deletions.toString(), outcome(::frozenValidate), outcome(::validateManifest))
    }

    @Test fun slashSeparatesIndependentUnicode17Identities() {
        assertEquals(VersionInfo.getInstance(17, 0, 0, 0), UCharacter.getUnicodeVersion())
        assertTrue(nfc.isInert('/'.code))
        val segments = aliases.flatMap { listOf(it.first, it.second) } + listOf(
            "", "\u0301\u0327", "\u03C2", "J\u030C", "\u01F0",
            "\u2215", "\u2044", "\uFF0F", "\u2100", "\uD800", "\uDC00",
        )
        for (left in segments) {
            for (right in segments) {
                assertEquals(canonical(left) + "/" + canonical(right), canonical("$left/$right"))
            }
        }
    }

    @Test fun everyParentUsesItsOwnRawAndCanonicalOffsets() {
        val parts = aliases.map { it.first }
        val folder = parts.joinToString("/")
        val child = "$folder/first"
        assertEquivalent(linkedMapOf(child to live, "$folder/second" to live, "$folder/sub/third" to live))
        for ((index, alias) in aliases.withIndex()) {
            assertEquals(canonical(alias.first), canonical(alias.second))
            val alternate = (parts.take(index) + alias.second).joinToString("/")
            val sibling = "$alternate/other"
            assertEquivalent(linkedMapOf(child to live, alternate to live))
            assertEquivalent(linkedMapOf(child to live, sibling to live))
            assertEquivalent(linkedMapOf(sibling to live, child to live))
        }
        assertEquivalent(linkedMapOf("J\u030C/a" to live, "\u01F0/b" to live,
            "\u039F\u03A3/a" to live, "\u03BF\u03C2/b" to live, "a/b" to live, "a\uFF0Fb/c" to live))
    }

    @Test fun competingErrorsMatchInInputOrderWithEveryTombstoneMask() {
        val paths = listOf("Dir/a", "dir/deep/leaf", "Dir/deep", "Flat", "FLAT")
        for (start in paths.indices) {
            val rotated = paths.drop(start) + paths.take(start)
            for (order in listOf(rotated, rotated.reversed())) {
                for (mask in 0 until (1 shl paths.size)) {
                    val entries = linkedMapOf<String, Entry>()
                    for ((index, path) in order.withIndex()) {
                        entries[path] = if ((mask and (1 shl index)) == 0) live else deleted
                    }
                    assertEquivalent(entries)
                }
            }
        }
    }

    @Test fun rawBoundariesMatchBeforeSerializersValidatePathSyntax() {
        for (path in listOf("/A", "A//\u0130/", "A/", "\uD800/\uDC00/leaf")) {
            assertEquivalent(mapOf(path to live))
            assertEquivalent(linkedMapOf(path to live, "$path/child" to live))
            for (slash in path.indices.filter { path[it] == '/' }) {
                assertEquivalent(linkedMapOf(path to live, path.substring(0, slash) to live))
            }
        }
    }

    @Test fun malformedSiblingAliasesPreserveOffsetsAndTombstones() {
        val siblings = listOf("/\u0130//first", "/i\u0307//second")
        for (order in listOf(siblings, siblings.reversed())) {
            for (mask in 0 until 4) {
                val entries = linkedMapOf<String, Entry>()
                for ((index, path) in order.withIndex()) {
                    entries[path] = if ((mask and (1 shl index)) == 0) live else deleted
                }
                assertEquivalent(entries)
            }
        }
    }

    @Test fun emptyParentsKeepExplicitBoundaryOutcomes() {
        val validators = listOf<(Map<String, Entry>) -> Unit>(::frozenValidate, ::validateManifest)
        for (validate in validators) {
            validate(linkedMapOf("//x" to live, "//y" to live))
            assertEquals("Manifest contains a file and its descendant: /",
                assertThrows(IllegalArgumentException::class.java) {
                    validate(linkedMapOf("" to live, "/" to live))
                }.message)
            assertEquals("Manifest contains paths that alias on another platform",
                assertThrows(IllegalArgumentException::class.java) {
                    validate(linkedMapOf("/Dir/a" to live, "/dir/b" to live,
                        "A//FILE" to live, "a//file" to live))
                }.message)
        }
    }
}
