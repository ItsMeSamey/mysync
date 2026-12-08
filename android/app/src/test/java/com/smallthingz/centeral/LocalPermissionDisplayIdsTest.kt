package com.smallthingz.centeral

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class LocalPermissionDisplayIdsTest {
    private val head = "1234567890"
    private val tail = "abcdefghij"
    private val apple = "\uD83C\uDF4E"
    private val linearB = "\uD800\uDC00"

    @Test fun clipsBothEndsAtWholeCharacterBoundaries() {
        val id = head.dropLast(1) + apple + "-middle-" + linearB + tail.drop(1)
        assertEquals("\"123456789...bcdefghij\"", sharingShortIds(listOf(id)).getValue(id))
    }

    @Test fun newlyCollidingPreviewsShowEachOriginalId() {
        val atHead = listOf(apple, linearB).map { head.dropLast(1) + it + "-middle-" + tail }
        val atTail = listOf(apple, linearB).map { head + "-middle-" + it + tail.drop(1) }
        val ids = atHead + atTail
        val captions = sharingShortIds(ids + ids.first())
        assertEquals(ids, captions.keys.toList())
        for (id in ids) assertEquals("\"$id\"", captions.getValue(id))
    }

    @Test fun aShortIdMatchingAnElisionRemainsDistinct() {
        val short = head.dropLast(1) + "..." + tail
        val long = head.dropLast(1) + apple + "middle" + tail
        val captions = sharingShortIds(listOf(short, long))
        assertEquals("\"$short\"", captions.getValue(short))
        assertEquals("\"$long\"", captions.getValue(long))
    }

    @Test fun retainsWholePairsAndTheExistingLengthLimit() {
        val prefix = "12345678" + apple
        val suffix = linearB + "abcdefgh"
        val limit = prefix + "abcd" + suffix
        assertEquals(24, limit.length)
        assertEquals("\"$limit\"", sharingShortIds(listOf(limit)).getValue(limit))
        val longer = prefix + "abcde" + suffix
        assertEquals("\"$prefix...$suffix\"", sharingShortIds(listOf(longer)).getValue(longer))
    }

    @Test fun everyCutOfAValidIdProducesEncodableText() {
        for (length in 23..45) {
            for (offset in 0 until length - 1) {
                val id = "a".repeat(offset) + apple + "b".repeat(length - offset - 2)
                val caption = sharingShortIds(listOf(id)).getValue(id)
                assertTrue("length=$length offset=$offset", Charsets.UTF_8.newEncoder().canEncode(caption))
            }
        }
    }

    @Test fun collisionFallbackStillEscapesDisplayCharacters() {
        val left = head + "\"left\n" + tail
        val right = head + "\\right" + tail
        val captions = sharingShortIds(listOf(left, right))
        assertEquals("\"$head\\\"left\\u000a$tail\"", captions.getValue(left))
        assertEquals("\"$head\\\\right$tail\"", captions.getValue(right))
    }
}
