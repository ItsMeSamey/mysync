package com.smallthingz.centeralsync

import android.net.Uri
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class DocumentIndexTest {
    private class CountingList<T>(private val values: List<T>) : AbstractList<T>() {
        var reads = 0
            private set
        override val size: Int get() = values.size
        override fun get(index: Int): T {
            reads++
            return values[index]
        }
    }

    @Test fun indexingReadsEachDocumentOnceAndLookupsKeepExactUris() {
        val documents = List(4096) { index ->
            Document(Uri.parse("content://test.documents/document/${index / 2}"),
                "folder-${index % 17}/file-$index.txt", index.toLong())
        }
        val source = CountingList(documents)
        val indexed = indexDocumentUris(source)
        assertEquals(documents.size, source.reads)
        assertEquals(documents.associate { it.path to it.uri }, indexed)
        repeat(3) {
            for (document in documents.asReversed()) {
                assertEquals(document.uri, indexed[document.path])
            }
        }
        assertNull(indexed["missing.txt"])
        assertEquals(documents.size, source.reads)
    }

    @Test fun duplicatePathsAreRejectedEvenWhenTheyShareAUri() {
        val first = Document(Uri.parse("content://test.documents/document/first"), "folder/file.txt", 1)
        for (uri in listOf(first.uri, Uri.parse("content://test.documents/document/second"))) {
            val failure = assertThrows(IllegalStateException::class.java) {
                indexDocumentUris(listOf(first, first.copy(uri = uri)))
            }
            assertEquals("Folder contains duplicate document names", failure.message)
        }
    }

    @Test fun emptyScanHasNoUploadDocument() {
        assertTrue(indexDocumentUris(emptyList()).isEmpty())
    }
}
