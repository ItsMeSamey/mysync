package com.smallthingz.centeral

import app.smallthingz.trash.SharedTrash
import java.nio.file.Files
import java.nio.file.FileAlreadyExistsException
import java.util.concurrent.TimeUnit
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class TrashTest {
    @get:Rule val tmp = TemporaryFolder()

    @Test fun duplicateNamesRestoreAndExpiry() {
        val root = tmp.newFolder().canonicalFile
        val file = root.resolve("letter.txt")
        file.writeText("one")
        val first = SharedTrash.put(root,file,100)
        file.writeText("two")
        val other = SharedTrash.put(root,file,200)
        val items = SharedTrash.items(root)
        val entry = items.single { it.id == first }
        assertEquals("one",SharedTrash.restore(entry).readText())
        val second = items.single { it.id == other }
        assertThrows(FileAlreadyExistsException::class.java) { SharedTrash.restore(second) }
        assertEquals("one",file.readText())
        assertEquals("two",second.file.readText())
        val limit = TimeUnit.DAYS.toMillis(30)
        assertFalse(SharedTrash.expired(second,limit+199))
        assertTrue(SharedTrash.expired(second,limit+200))
        SharedTrash.delete(second)
        assertTrue(SharedTrash.items(root).isEmpty())
    }

    @Test fun noLinksOrEscapingMetadata() {
        val root = tmp.newFolder().canonicalFile
        val folder = root.resolve("folder").apply { mkdir() }
        val sibling = root.resolve("safe").apply { writeText("ok") }
        val link = folder.resolve("link")
        Files.createSymbolicLink(link.toPath(),sibling.toPath())
        assertThrows(IllegalArgumentException::class.java) { SharedTrash.put(root,link) }
        assertThrows(IllegalArgumentException::class.java) { SharedTrash.put(root,root) }
        val id = SharedTrash.put(root,folder)
        SharedTrash.delete(SharedTrash.items(root).single())
        assertEquals("ok",sibling.readText())
        val forged = root.resolve(".MyFM-Trash/$id")
        forged.resolve("data").mkdirs()
        forged.resolve("data/bad").writeText("bad")
        forged.resolve("info.json").writeText("""{"path":"../bad","time":1}""")
        assertTrue(SharedTrash.items(root).isEmpty())
    }

    @Test fun virtualTrashWithoutWritableVolumes() {
        val shares = Shares(RuntimeEnvironment.getApplication(), ACCOUNT)
        val trash = JSONObject().put("id","trash")
        assertEquals("Trash",(shares.answer(trash.put("op","stat")) as JSONObject).getString("name"))
        assertEquals("[]",shares.answer(trash.put("op","list")).toString())
        assertFalse((shares.answer(trash.put("op","restore")) as JSONObject).getBoolean("ok"))
    }
}
