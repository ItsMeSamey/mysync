package com.smallthingz.centeral

import android.content.*
import android.net.Uri
import android.os.Bundle
import android.os.Binder
import android.content.pm.PackageManager
import android.os.ParcelFileDescriptor
import android.system.Os
import android.system.OsConstants.SHUT_RDWR
import java.io.*
import java.util.concurrent.TimeUnit.SECONDS
import java.util.concurrent.atomic.AtomicBoolean

private const val LIMIT = 3 * 1024 * 1024
private val hexId = Regex("[0-9a-f]{64}")

internal fun Context.verifiedMyPass(caller: String?, uid: Int): Boolean {
    if (caller != BuildConfig.MYPASS_CLIENT) return false
    val pm = packageManager
    return pm.getPackagesForUid(uid)?.singleOrNull() == caller &&
        pm.getPackageUid(caller, PackageManager.PackageInfoFlags.of(0)) == uid &&
        pm.checkSignatures(packageName, caller) == PackageManager.SIGNATURE_MATCH
}

class Passwords : ContentProvider() {
    private val busy = AtomicBoolean()
    override fun onCreate() = true

    private fun authorized(): Context {
        val app = requireNotNull(context)
        app.enforceCallingPermission("${app.packageName}.permission.SYNC", "MyPass only")
        if (!app.verifiedMyPass(callingPackage, Binder.getCallingUid())) throw SecurityException("MyPass only")
        return app
    }

    override fun call(method: String, arg: String?, extras: Bundle?): Bundle? {
        val app = authorized()
        require(arg == null && extras == null)
        if (method == "unlockedSession") {
            val token = Binder.clearCallingIdentity()
            val bytes = try { PeerService.unlockedNonce() } finally { Binder.restoreCallingIdentity(token) }
            return bytes?.let { Bundle().apply { putByteArray("nonce", it) } }
        }
        require(method == "identity" || method == "probeArm" || method == "probeClear")
        val account = runCatching { app.launch("passwords", "--identity").reply(byteArrayOf(), 6, 65) }
            .getOrDefault("")
        if (method != "identity") {
            require(hexId.matches(account))
            val mode = if (method == "probeArm") "--probe-arm" else "--probe-clear"
            app.launch("passwords", mode, account).reply(byteArrayOf(), 18, 0)
            return Bundle().apply { putBoolean("ok", true) }
        }
        return Bundle().apply { if (hexId.matches(account)) putString("account", account) }
    }

    override fun openFile(uri: Uri, mode: String): ParcelFileDescriptor {
        val app = authorized()
        val account = uri.lastPathSegment ?: throw FileNotFoundException()
        val probe = uri.toString() == "content://${app.packageName}.passwords/probe/$account"
        if (mode != "rw" || !hexId.matches(account) ||
            !probe && uri.toString() != "content://${app.packageName}.passwords/sync/$account")
            throw FileNotFoundException()
        if (!busy.compareAndSet(false, true)) throw FileNotFoundException("Sync busy")
        val pair = try { ParcelFileDescriptor.createSocketPair() }
            catch (e: IOException) { busy.set(false); throw FileNotFoundException() }
        Thread {
            try { pair[1].use { serve(app, account, it, probe) } }
            catch (_: IOException) { /* Remote side disconnected. */ }
            finally { busy.set(false) }
        }.start()
        return pair[0]
    }

    private fun serve(app: Context, account: String, socket: ParcelFileDescriptor, probe: Boolean) {
        val fd = socket.fileDescriptor
        val out = DataOutputStream(FileOutputStream(fd))
        val child = runCatching {
            if (probe) app.launch("passwords", "--probe-reply", account)
            else app.launch("passwords", account)
        }.getOrNull()
        if (child == null) { out.write(0); return }
        val timer = deadlines.schedule({
            child.destroyForcibly()
            runCatching { Os.shutdown(fd, SHUT_RDWR) }
        }, 62, SECONDS)
        val success = try {
            val source = DataInputStream(child.inputStream)
            val client = DataInputStream(FileInputStream(fd))
            val buffer = ByteArray(16384)
            fun transfer(input: InputStream, output: OutputStream, length: Int) {
                var left = length
                while (left > 0) {
                    val count = input.read(buffer, 0, minOf(buffer.size, left))
                    check(count > 0)
                    output.write(buffer, 0, count)
                    left -= count
                }
            }
            transfer(source, out, 64)
            var total = 0
            var slots = 0
            while (true) {
                val length = source.readInt()
                if (length == 0) break
                check(length in 1..LIMIT && ++slots <= 128)
                total += length
                check(total <= 32 * 1024 * 1024)
                out.writeInt(length)
                transfer(source, out, 64 + length)
            }
            out.writeInt(0)
            out.flush()
            val size = client.readInt()
            check(size in 1..LIMIT)
            DataOutputStream(child.outputStream).use {
                it.writeInt(size)
                transfer(client, it, size)
            }
            child.waitFor(30, SECONDS) && child.exitValue() == 0
        } catch (_: Exception) { false }
        finally {
            timer.cancel(false)
            if (child.isAlive) child.destroyForcibly()
            child.inputStream.close()
        }
        out.write(if (success) 1 else 0)
    }

    override fun getType(uri: Uri) = null
    override fun query(uri: Uri, p: Array<out String>?, where: String?, a: Array<out String>?, order: String?) = null
    override fun insert(uri: Uri, values: ContentValues?) = null
    override fun update(uri: Uri, values: ContentValues?, where: String?, args: Array<out String>?) = 0
    override fun delete(uri: Uri, where: String?, args: Array<out String>?) = 0
}
