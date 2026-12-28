package com.smallthingz.centeral

import android.app.Activity
import android.content.Context
import android.content.pm.PackageManager
import android.os.Bundle
import android.view.View
import java.security.MessageDigest
import smallthingz.ui.components.*

private val accountId = Regex("[a-f0-9]{64}")

internal data class FolderClient(val name: String, val uid: Int, val installed: Long, val signers: String) {
    val identity get() = "$name:$uid:$installed:$signers"
}

// The package comes from Activity.getCallingPackage or ContentProvider.getCallingPackage,
// never from intent extras. Reject shared UIDs and use the current APK signer set.
internal fun Context.folderClient(caller: String?, uid: Int? = null): FolderClient {
    val name = caller ?: throw SecurityException("Missing calling package")
    val pm = packageManager
    val flags = PackageManager.PackageInfoFlags.of(PackageManager.GET_SIGNING_CERTIFICATES.toLong())
    val info = try { pm.getPackageInfo(name, flags) }
        catch (_: PackageManager.NameNotFoundException) { throw SecurityException("Unknown caller") }
    val user = info.applicationInfo?.uid ?: throw SecurityException("Unknown UID")
    if (uid != null && uid != user || pm.getPackagesForUid(user)?.singleOrNull() != name ||
        info.sharedUserId != null) throw SecurityException("Unverified folder client")
    val certificates = info.signingInfo?.apkContentsSigners
    if (certificates.isNullOrEmpty()) throw SecurityException("Missing signing certificate")
    val sha = MessageDigest.getInstance("SHA-256")
    val signers = certificates.map { sha.digest(it.toByteArray()).toHexString() }.sorted().joinToString(",")
    return FolderClient(name, user, info.firstInstallTime, signers)
}

internal class FolderGrants(private val app: Context) {
    private val prefs = app.getSharedPreferences("folder-clients", Context.MODE_PRIVATE)

    data class Grant(val key: String, val manage: Boolean) {
        val account get() = key.substringBefore(':')
        val name get() = key.substringAfter(':').substringBefore(':')
    }

    fun all() = prefs.all.map { Grant(it.key, it.value == true) }.sortedBy { it.name }

    fun active(account: String) = all().any { grant ->
        grant.account == account && runCatching {
            grant.key == "$account:${app.folderClient(grant.name).identity}"
        }.getOrDefault(false)
    }

    fun allow(client: FolderClient, account: String, manage: Boolean) {
        require(accountId.matches(account))
        val key = "$account:${client.identity}"
        check(app.folderClient(client.name, client.uid) == client)
        val editor = prefs.edit()
        all().filter { it.account == account && it.name == client.name && it.key != key }
            .forEach { editor.remove(it.key) }
        if (!editor.putBoolean(key, manage).commit()) {
            prefs.edit().remove(key).apply()
            error("Could not save folder access")
        }
    }

    fun revoke(grant: Grant) = prefs.edit().remove(grant.key).commit()

    fun checkAccess(client: FolderClient, account: String?, manage: Boolean = false) {
        val key = "$account:${client.identity}"
        val scope = prefs.all[key] as? Boolean
        if (scope == null || manage && !scope || app.folderClient(client.name, client.uid) != client)
            denied(manage)
    }

    // Avoid starting an identity helper for unsolicited Binder requests.
    fun authorizedAccount(client: FolderClient, manage: Boolean): String {
        if (all().none { it.key == "${it.account}:${client.identity}" && (!manage || it.manage) }) denied(manage)
        return app.folderAccount().also { checkAccess(client, it, manage) }
    }

    private fun denied(manage: Boolean): Nothing =
        throw SecurityException(if (manage) "Folder management required" else "Folder access required")
}

class FolderAccess : Activity() {
    private val approval = Approval(this)
    private val manage by lazy { intent.getBooleanExtra("manage", false) }

    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        val client = runCatching { folderClient(callingPackage) }.getOrElse { finish(); return }
        val appearance = NativeUiAppearance.Default.sharpControls()
        val colors = appearance.resolveColorScheme(this, NativeThemeMode.SYSTEM.isDark(resources.configuration))
        setNativeContentView(View(this), colors, appearance)
        Thread {
            val account = runCatching { folderAccount() }.getOrNull()
            runOnUiThread {
                if (isFinishing || isDestroyed) return@runOnUiThread
                if (account == null) { setResult(RESULT_FIRST_USER); finish(); return@runOnUiThread }
                val extra = if (manage) " It can also list and stop this phone’s shares and ask you to share new folders." else ""
                approval.show("Centeral · ${account.take(12)}",
                    "Allow ${client.name} to access linked devices and edit shared files where permitted?$extra\n\nWith All files access, current and future linked devices can automatically read, change and delete files across this phone’s shared storage, including volume roots and removable drives. Existing restrictions remain.",
                    "Allow", cancel = ::finish) {
                    Thread {
                        val saved = runCatching {
                            check(folderAccount() == account)
                            FolderGrants(applicationContext).allow(client, account, manage)
                            Shares(applicationContext, account).defaults()
                        }.isSuccess
                        runOnUiThread {
                            setResult(if (saved) RESULT_OK else RESULT_FIRST_USER)
                            finish()
                        }
                    }.start()
                }
            }
        }.start()
    }

    override fun onDestroy() {
        approval.close()
        super.onDestroy()
    }
}
