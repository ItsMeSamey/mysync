package com.smallthingz.centeral.livefolder

import android.app.Application
import java.io.ByteArrayInputStream
import java.io.IOException
import java.io.File
import java.io.FileDescriptor
import java.io.RandomAccessFile
import org.junit.After
import java.security.MessageDigest
import java.util.concurrent.Callable
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

/** Explicit host-file test port. Robolectric's Os shadow does not implement fd identity,
 * exclusive/no-follow open or link counts. Byte IO, readonly channels, exclusive creation,
 * unlink and close below are actual host operations; post-unlink fd metadata is modeled from
 * the retained channel's original fileKey. This is not Android Os/SAF qualification. */
internal open class OwnedSafUploadStageIo : SafUploadStageIo {
    private data class Handle(val channel: java.nio.channels.FileChannel, val key: Any,
        val inode: Long, val path: java.nio.file.Path, var linked: Boolean = true)
    private val handles = mutableMapOf<FileDescriptor, Handle>()
    private val inodes = mutableMapOf<Any, Long>()
    private var nextInode = 1L
    private fun attrs(path: java.nio.file.Path): java.nio.file.attribute.BasicFileAttributes = try {
        java.nio.file.Files.readAttributes(path, java.nio.file.attribute.BasicFileAttributes::class.java,
            java.nio.file.LinkOption.NOFOLLOW_LINKS)
    } catch (_: java.nio.file.NoSuchFileException) {
        throw android.system.ErrnoException("owned-test-lstat", android.system.OsConstants.ENOENT)
    }
    private fun inode(key: Any) = inodes.getOrPut(key) { nextInode++ }
    private fun metadata(inode: Long, mode: Int, links: Long, size: Long) = android.system.StructStat(
        1, inode, mode, links, 1000, 1000, 0, size, 0, 0, 0, 4096, (size + 511) / 512)
    @Synchronized override fun open(path: String, flags: Int, mode: Int): FileDescriptor {
        val p = java.nio.file.Paths.get(path)
        check(flags and android.system.OsConstants.O_NOFOLLOW != 0)
        val write = flags and android.system.OsConstants.O_RDWR != 0
        val options = mutableSetOf<java.nio.file.OpenOption>(java.nio.file.StandardOpenOption.READ,
            java.nio.file.LinkOption.NOFOLLOW_LINKS)
        if (write) options += java.nio.file.StandardOpenOption.WRITE
        if (flags and android.system.OsConstants.O_CREAT != 0) {
            check(write && flags and android.system.OsConstants.O_EXCL != 0 && mode == 0x180)
            options += java.nio.file.StandardOpenOption.CREATE_NEW
        }
        val channel = java.nio.channels.FileChannel.open(p, options)
        try {
            val info = attrs(p); check(info.isRegularFile && !info.isSymbolicLink)
            val key = checkNotNull(info.fileKey())
            return FileDescriptor().also { handles[it] = Handle(channel, key, inode(key), p) }
        } catch (caught: Throwable) { channel.close(); throw caught }
    }
    @Synchronized override fun stat(fd: FileDescriptor): android.system.StructStat {
        val h = checkNotNull(handles[fd])
        check(h.channel.isOpen)
        if (h.linked) check(attrs(h.path).fileKey() == h.key)
        return metadata(h.inode, 0x8000 or 0x180, if (h.linked) 1 else 0, h.channel.size())
    }
    @Synchronized override fun stat(path: String): android.system.StructStat {
        val info = attrs(java.nio.file.Paths.get(path)); val key = checkNotNull(info.fileKey())
        val mode = when { info.isSymbolicLink -> 0xa000; info.isDirectory -> 0x4000; else -> 0x8000 }
        return metadata(inode(key), mode or 0x180, 1, info.size())
    }
    @Synchronized override fun write(fd: FileDescriptor, buffer: ByteArray, offset: Int, count: Int) =
        checkNotNull(handles[fd]).channel.write(java.nio.ByteBuffer.wrap(buffer, offset, count))
    @Synchronized override fun read(fd: FileDescriptor, buffer: ByteArray, offset: Int, count: Int, position: Long) =
        checkNotNull(handles[fd]).channel.read(java.nio.ByteBuffer.wrap(buffer, offset, count), position)
    @Synchronized override fun sync(fd: FileDescriptor) = checkNotNull(handles[fd]).channel.force(true)
    @Synchronized override fun close(fd: FileDescriptor) {
        checkNotNull(handles[fd]).channel.close(); handles.remove(fd)
    }
    @Synchronized override fun unlink(path: String) {
        val p = java.nio.file.Paths.get(path); val key = checkNotNull(attrs(p).fileKey())
        java.nio.file.Files.delete(p)
        handles.values.filter { it.path == p && it.key == key }.forEach { it.linked = false }
    }
    override fun syncDirectory(directory: File) {
        java.nio.channels.FileChannel.open(directory.toPath(), java.nio.file.StandardOpenOption.READ,
            java.nio.file.LinkOption.NOFOLLOW_LINKS).use { it.force(true) }
    }
    @Synchronized fun openHandles() = handles.size
}

/** Real owned threads with deterministic source ports. These do not qualify physical SAF, JNI,
 * provider error signalling, remote upload or lifecycle integration. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, manifest = Config.NONE)
class SafUploadSourceCaptureTest {
    private val claim = SafUploadSourceClaim(
        SafExportOwner("a".repeat(64), 1, "b".repeat(64), SHARED_FOLDERS_APP, "c".repeat(64), "d".repeat(32)),
        FolderRequesterTarget("e".repeat(64), "f".repeat(64),
            SafExportResource(SHARED_FOLDERS_APP, "shared-folder", "1".repeat(64)), "export", 1),
        "session", "picker")

    private val stages = mutableListOf<Pair<SafUploadSourceStage, StageJournal>>()
    private val modeledCloseDebts = mutableSetOf<SafUploadSourceStage>()
    private val owners = mutableMapOf<SafUploadSourceStage, SafUploadSourceCapture>()
    private val ports = mutableMapOf<SafUploadSourceStage, OwnedSafUploadStageIo>()
    private class StageJournal(override val claim: SafUploadSourceClaim) : SafUploadStageJournal {
        override val directory = java.nio.file.Files.createTempDirectory("owned-upload-stage-").toFile()
        private val channel = RandomAccessFile(File(directory, "owner.lock"), "rw").channel
        private val lock = channel.lock()
        val events = mutableListOf<String>()
        var closed = false
        override fun checkHeld() { check(!closed && lock.isValid) }
        override fun creating(leaf: String, maxBytes: Long) {
            checkHeld(); check(events.isEmpty()); check(leaf == "source-stage-${claim.pickerId}.tmp")
            check(maxBytes in 0..SAF_UPLOAD_MAX_BYTES.toLong()); events += "creating"
        }
        override fun detached() { checkHeld(); events += "detached" }
        override fun disposed() { checkHeld(); events += "disposed" }
        fun close() { lock.release(); channel.close(); closed = true; check(directory.deleteRecursively()) }
    }
    private fun stage(limit: Long, io: OwnedSafUploadStageIo = OwnedSafUploadStageIo()): SafUploadSourceStage {
        val journal = StageJournal(claim)
        return SafUploadSourceStage(journal, limit, io).also { stages += it to journal; ports[it] = io }
    }
    @After fun releaseOwnedFixtures() {
        // Never dispose a stage/directory merely because the test assertion failed.
        // Retain each original worker, request cancellation, then observe actual joins.
        var first: Throwable? = null
        for ((stage, journal) in stages) {
            var safe = false
            try {
                val owner = owners[stage]
                if (owner == null) {
                    safe = stage.dispose() // No worker was ever dispatched for this stage.
                } else {
                    owner.cancel()
                    val sourceClosed = joined(owner)
                    safe = disposed(owner)
                    if (!safe && stage in modeledCloseDebts) {
                        // This explicit port closes the real channel before its modeled
                        // ambiguous exception. Only its exact known-empty handles qualify.
                        safe = sourceClosed && checkNotNull(ports[stage]).openHandles() == 0
                    }
                }
                safe = safe && checkNotNull(ports[stage]).openHandles() == 0
                check(safe) { "Original source fixture remains retained; no directory deletion" }
            } catch (caught: Throwable) { if (first == null) first = caught }
            if (safe) try { journal.close() } catch (caught: Throwable) { if (first == null) first = caught }
        }
        first?.let { throw it }
    }
    private fun ownStart(original: SafUploadSourceClaim, opener: SafUploadInputOpener,
        stage: SafUploadSourceStage, limit: Long, deadline: Long, current: () -> Boolean,
        retain: (SafUploadSourceCapture) -> Unit): SafUploadSourceCapture =
        SafUploadSourceCapture.startOwned(original, opener, stage, limit, deadline, current) {
            check(owners.put(stage, it) == null); retain(it)
        }
    private fun disposed(owner: SafUploadSourceCapture): Boolean {
        val executor = Executors.newSingleThreadExecutor()
        try { return executor.submit(Callable { owner.disposeAfterJoined() }).get(3, TimeUnit.SECONDS) }
        finally { executor.shutdown(); assertTrue(executor.awaitTermination(3, TimeUnit.SECONDS)) }
    }

    private class Input(bytes: ByteArray, private val reliableError: Boolean = false,
        private val closeError: Boolean = false) : SafUploadInput {
        private val stream = ByteArrayInputStream(bytes)
        val closed = AtomicBoolean(false)
        var eofObserved = false
        var checkedAfterEof = false
        override fun read(buffer: ByteArray): Int = stream.read(buffer).also { if (it == -1) eofObserved = true }
        override fun checkError() {
            check(eofObserved); checkedAfterEof = true
            if (reliableError) throw IOException("Modeled reliable source error")
        }
        override fun close() {
            if (closeError) throw IOException("Modeled close debt")
            stream.close(); closed.set(true)
        }
    }

    private fun start(input: SafUploadInput, limit: Int, retain: (SafUploadSourceCapture) -> Unit = {}) =
        ownStart(claim, SafUploadInputOpener { input }, stage(limit.toLong()), limit.toLong(),
            System.nanoTime() + TimeUnit.SECONDS.toNanos(30), { true }, retain)

    private fun joined(owner: SafUploadSourceCapture, millis: Long = 2000): Boolean {
        val executor = Executors.newSingleThreadExecutor()
        try { return executor.submit(Callable { owner.awaitJoined(millis) }).get(3, TimeUnit.SECONDS) }
        finally { executor.shutdown(); assertTrue(executor.awaitTermination(3, TimeUnit.SECONDS)) }
    }
    private fun refusesResult(owner: SafUploadSourceCapture) {
        try { owner.result(); fail("Source must remain unavailable") }
        catch (_: IllegalStateException) { }
        catch (_: IOException) { }
    }
    private fun cleanup(primary: Throwable?, vararg actions: () -> Unit) {
        var failure = primary
        for (action in actions) try { action() }
        catch (caught: Throwable) {
            val prior = failure
            if (prior == null) failure = caught else if (prior !== caught) prior.addSuppressed(caught)
        }
        if (primary == null) failure?.let { throw it }
    }

    @Test fun capturesActualBytesThroughEofAndReturnedChunksCannotMutateCapture() {
        val length = 17 * 1024 * 1024 + 17
        var position = 0
        var eof = false
        var checked = false
        var closed = false
        var largestRead = 0
        val input = object : SafUploadInput {
            override fun read(buffer: ByteArray): Int {
                largestRead = maxOf(largestRead, buffer.size)
                if (position == length) { eof = true; return -1 }
                val count = minOf(buffer.size, length - position)
                for (i in 0 until count) buffer[i] = ((position + i) % 251).toByte()
                position += count
                return count
            }
            override fun checkError() { check(eof); checked = true }
            override fun close() { closed = true }
        }
        val owner = start(input, length)
        assertTrue(joined(owner)); assertTrue(closed); assertTrue(checked)
        assertTrue(largestRead <= 64 * 1024); assertFalse(owner.isDisposed())
        val value = owner.result()
        assertSame(claim, value.claim); assertEquals(length.toLong(), value.size)
        val digest = MessageDigest.getInstance("SHA-256")
        var offset = 0L
        while (offset < value.size) {
            val n = minOf(SAF_UPLOAD_CHUNK_BYTES.toLong(), value.size - offset).toInt()
            val chunk = value.chunk(offset, n)
            assertEquals(n, chunk.size)
            for (i in chunk.indices) if (chunk[i] != ((offset + i) % 251).toByte())
                fail("Captured byte mismatch at ${offset + i}")
            digest.update(chunk); offset += n
        }
        assertEquals(digest.digest().joinToString("") { "%02x".format(it.toInt() and 255) }, value.sha256)
        val first = value.chunk(65_500, 1000)
        first.fill(0)
        val again = value.chunk(65_500, 1000)
        for (i in again.indices) assertEquals(((65_500 + i) % 251).toByte(), again[i])
        val journal = stages.single().second
        assertEquals(listOf("creating", "detached"), journal.events)
        assertFalse(File(journal.directory, stages.single().first.leaf).exists())
        assertTrue(disposed(owner)); assertTrue(owner.isDisposed())
        try { value.chunk(0, 1); fail("retired stage must not serve bytes") } catch (_: IllegalStateException) {}
        owner.cancel(); refusesResult(owner)
    }

    @Test fun zeroSizeStillChecksEofAndOversizeAndReliableErrorNeverProduceSource() {
        val empty = Input(byteArrayOf())
        val zero = start(empty, 0)
        assertTrue(joined(zero)); assertEquals(0L, zero.result().size); assertTrue(empty.checkedAfterEof)
        assertFalse(zero.isDisposed()); assertTrue(disposed(zero))
        val oversize = Input(byteArrayOf(1, 2, 3))
        val bounded = start(oversize, 2)
        assertTrue(joined(bounded)); assertTrue(oversize.closed.get()); refusesResult(bounded)
        assertTrue(disposed(bounded))
        val error = Input(byteArrayOf(1), reliableError = true)
        val failed = start(error, 1)
        assertTrue(joined(failed)); assertTrue(error.checkedAfterEof); assertTrue(error.closed.get())
        refusesResult(failed); assertTrue(disposed(failed))

        // Both pre-detach failure windows retain their original empty stage and
        // never call the document opener; cleanup acts only on that same inode.
        for (failUnlink in listOf(true, false)) {
            val first = AtomicBoolean(true)
            val io = object : OwnedSafUploadStageIo() {
                override fun unlink(path: String) {
                    if (failUnlink && first.getAndSet(false)) throw IOException("Modeled unlink failure")
                    super.unlink(path)
                }
                override fun syncDirectory(directory: File) {
                    if (!failUnlink && first.getAndSet(false)) throw IOException("Modeled directory sync failure")
                    super.syncDirectory(directory)
                }
            }
            val heldStage = stage(1, io)
            val opened = AtomicBoolean(false)
            val original = ownStart(claim, SafUploadInputOpener {
                opened.set(true); Input(byteArrayOf(1))
            }, heldStage, 1, System.nanoTime() + TimeUnit.SECONDS.toNanos(30), { true }, {})
            assertTrue(joined(original)); assertFalse(opened.get()); refusesResult(original)
            assertFalse(original.isDisposed()); assertTrue(disposed(original))
            assertEquals(listOf("creating", "disposed"), stages.last().second.events)
        }
        val collision = stage(1)
        val collisionFile = File(stages.last().second.directory, collision.leaf)
        collisionFile.writeBytes(byteArrayOf(9, 8, 7))
        val collisionInput = Input(byteArrayOf(1))
        val rejected = ownStart(claim, SafUploadInputOpener { collisionInput },
            collision, 1, System.nanoTime() + TimeUnit.SECONDS.toNanos(30), { true }, {})
        assertTrue(joined(rejected)); assertFalse(disposed(rejected)); assertFalse(collisionInput.closed.get())
        assertArrayEquals(byteArrayOf(9, 8, 7), collisionFile.readBytes())
        // Only the test creator removes its collision, never the stage owner.
        check(collisionFile.delete()); collisionInput.close(); assertTrue(disposed(rejected))
    }

    @Test fun lateOpenAfterCancelIsClosedAndNeverPublishesBytes() {
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        val input = Input(byteArrayOf(1))
        val owner = ownStart(claim, SafUploadInputOpener {
            entered.countDown(); check(release.await(3, TimeUnit.SECONDS)); input
        }, stage(1), 1, System.nanoTime() + TimeUnit.SECONDS.toNanos(30), { true }, {})
        var primary: Throwable? = null
        try {
            assertTrue(entered.await(2, TimeUnit.SECONDS)); owner.cancel()
            assertFalse(joined(owner, 0)); assertFalse(disposed(owner))
        } catch (caught: Throwable) { primary = caught; throw caught }
        finally { cleanup(primary, { release.countDown() }, { assertTrue(joined(owner)) }) }
        assertTrue(input.closed.get()); refusesResult(owner); assertTrue(disposed(owner))
    }

    @Test fun retentionBeforeStartCannotBeMistakenForAJoinedWorker() {
        val input = Input(byteArrayOf(1))
        val owner = start(input, 1) { retained ->
            assertFalse(joined(retained, 0))
            retained.cancel()
        }
        assertTrue(joined(owner)); refusesResult(owner)
        // Cancellation before start performs no source open, so the unopened test port is ours.
        assertFalse(input.closed.get()); input.close(); assertTrue(disposed(owner))
        assertEquals(listOf("disposed"), stages.single().second.events)
    }

    @Test fun blockingCloseDoesNotBlockCancelOrInventJoinAndFailedCloseStaysRetained() {
        val closing = CountDownLatch(1)
        val release = CountDownLatch(1)
        val source = Input(byteArrayOf(1))
        val blocked = object : SafUploadInput {
            override fun read(buffer: ByteArray) = source.read(buffer)
            override fun checkError() = source.checkError()
            override fun close() {
                closing.countDown(); check(release.await(3, TimeUnit.SECONDS)); source.close()
            }
        }
        val owner = start(blocked, 1)
        val cancelExecutor = Executors.newSingleThreadExecutor()
        var primary: Throwable? = null
        try {
            assertTrue(closing.await(2, TimeUnit.SECONDS))
            cancelExecutor.submit(Callable { owner.cancel() }).get(1, TimeUnit.SECONDS)
            assertFalse(joined(owner, 0))
        } catch (caught: Throwable) { primary = caught; throw caught }
        finally {
            cleanup(primary, { release.countDown() }, { cancelExecutor.shutdown() },
                { assertTrue(joined(owner)) },
                { assertTrue(cancelExecutor.awaitTermination(3, TimeUnit.SECONDS)) })
        }
        assertTrue(source.closed.get()); refusesResult(owner); assertTrue(disposed(owner))
        val debt = start(Input(byteArrayOf(1), closeError = true), 1)
        assertFalse(joined(debt)); refusesResult(debt)
        assertTrue(disposed(debt)); assertTrue(debt.isDisposed())
        assertFalse(joined(debt)); refusesResult(debt) // Independent stage cleanup never forgives input-close debt.

        val syncStage = stage(1, object : OwnedSafUploadStageIo() {
            override fun sync(fd: FileDescriptor) { throw IOException("Modeled stage sync failure") }
        })
        val syncFailure = ownStart(claim, SafUploadInputOpener { Input(byteArrayOf(1)) },
            syncStage, 1, System.nanoTime() + TimeUnit.SECONDS.toNanos(30), { true }, {})
        assertTrue(joined(syncFailure)); refusesResult(syncFailure); assertTrue(disposed(syncFailure))

        val closedStage = stage(1, object : OwnedSafUploadStageIo() {
            private var first = true
            override fun close(fd: FileDescriptor) {
                super.close(fd)
                if (first) { first = false; throw IOException("Modeled ambiguous writer close after actual close") }
            }
        })
        modeledCloseDebts += closedStage
        val closeFailure = ownStart(claim, SafUploadInputOpener { Input(byteArrayOf(1)) },
            closedStage, 1, System.nanoTime() + TimeUnit.SECONDS.toNanos(30), { true }, {})
        assertTrue(joined(closeFailure)); refusesResult(closeFailure)
        assertFalse(disposed(closeFailure)); assertFalse(closeFailure.isDisposed())
        assertEquals(listOf("creating", "detached"), stages.last().second.events)
        // The failing port actually closed the writer before throwing; cleanup
        // must not retry that FD integer or turn uncertainty into a disposal proof.
    }

    @Test fun blockedFinalOwnerObservationCannotPreventCancellation() {
        val observing = AtomicBoolean(false)
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        val input = Input(byteArrayOf(1))
        val owner = ownStart(claim, SafUploadInputOpener { input }, stage(1), 1,
            System.nanoTime() + TimeUnit.SECONDS.toNanos(30), {
                if (observing.get()) { entered.countDown(); check(release.await(3, TimeUnit.SECONDS)) }
                true
            }, {})
        assertTrue(joined(owner)); observing.set(true)
        val executor = Executors.newFixedThreadPool(2)
        try {
            val result = executor.submit(Callable { refusesResult(owner) })
            assertTrue(entered.await(2, TimeUnit.SECONDS))
            executor.submit(Callable { owner.cancel() }).get(1, TimeUnit.SECONDS)
            release.countDown()
            result.get(3, TimeUnit.SECONDS)
            assertTrue(disposed(owner))
        } finally {
            release.countDown(); executor.shutdown()
            assertTrue(executor.awaitTermination(3, TimeUnit.SECONDS))
        }
        val stageClosing = CountDownLatch(1)
        val releaseStageClose = CountDownLatch(1)
        val retainedStage = stage(1, object : OwnedSafUploadStageIo() {
            private var closes = 0
            override fun close(fd: FileDescriptor) {
                if (++closes == 2) { stageClosing.countDown(); check(releaseStageClose.await(3, TimeUnit.SECONDS)) }
                super.close(fd)
            }
        })
        val held = ownStart(claim, SafUploadInputOpener { Input(byteArrayOf(1)) }, retainedStage, 1,
            System.nanoTime() + TimeUnit.SECONDS.toNanos(30), { true }, {})
        assertTrue(joined(held))
        val cleanupExecutor = Executors.newFixedThreadPool(2)
        val retirement = cleanupExecutor.submit(Callable { held.disposeAfterJoined() })
        var failure: Throwable? = null
        try {
            assertTrue(stageClosing.await(2, TimeUnit.SECONDS))
            cleanupExecutor.submit(Callable {
                assertFalse(held.isDisposed()) // Status must not wait on the stage IO monitor.
                held.cancel(); refusesResult(held)
            }).get(1, TimeUnit.SECONDS)
        } catch (caught: Throwable) { failure = caught; throw caught }
        finally {
            cleanup(failure, { releaseStageClose.countDown() },
                { assertTrue(retirement.get(3, TimeUnit.SECONDS)) },
                { cleanupExecutor.shutdown() },
                { assertTrue(cleanupExecutor.awaitTermination(3, TimeUnit.SECONDS)) })
        }

    }
}
