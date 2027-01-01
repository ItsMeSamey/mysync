// SPDX-License-Identifier: MIT
package com.smallthingz.mysync.client

import android.app.KeyguardManager
import android.content.ComponentName
import android.content.Context
import android.content.pm.PackageInfo
import android.content.pm.PackageManager
import android.os.Build
import android.os.PatternMatcher
import android.os.Process
import android.os.UserHandle
import android.os.UserManager
import android.provider.Settings
import android.view.inputmethod.InputMethodManager
import java.security.MessageDigest

/** Specialized client observation of the actual installed shared .ipc provider
 * and this app's selected IME. The provider independently derives its Binder
 * caller and active keyboard lease; these facts never authorize a peer. */
internal class KeyboardProviderTrust(private val trust:ProviderTrust) {
    companion object {
        private const val KEYBOARD="app.itsmesamey.mykb"
        private const val IME="dev.mykb.Keyboard"
        private const val KEYBOARD_SIGNER="3866bc43d3dd58bc0cfa9c716a93aaa6f34abdfaa7315a3b924079397d1decfe"
        private const val PROVIDER="app.itsmesamey.mysync"
        private const val AUTHORITY="$PROVIDER.ipc"
        private const val COMPONENT="com.smallthingz.centeral.CenteralProvider"
        private const val PERMISSION="$PROVIDER.permission.KEYBOARD_EVENTS"
        private const val GENERIC_PERMISSION="$PROVIDER.permission.USE_PROVIDER"
        private const val PATH_PERMISSION="$PROVIDER.permission.OWN_DATA"
        private const val RESOURCE_PATH="/resource-exchange/v1"
    }

    private fun selected(ctx:Context):Boolean {
        if(ctx.packageName!=KEYBOARD || ctx.isDeviceProtectedStorage ||
            ctx.getSystemService(UserManager::class.java)?.isUserUnlocked!=true ||
            ctx.getSystemService(KeyguardManager::class.java)?.isDeviceLocked!=false ||
            ctx.checkSelfPermission(PERMISSION)!=PackageManager.PERMISSION_GRANTED ||
            ctx.checkSelfPermission(PATH_PERMISSION)!=PackageManager.PERMISSION_GRANTED)return false
        if(Build.VERSION.SDK_INT<31 && ctx.packageManager.checkSignatures(KEYBOARD,PROVIDER)!=PackageManager.SIGNATURE_MATCH)return false
        val selected=Settings.Secure.getString(ctx.contentResolver,Settings.Secure.DEFAULT_INPUT_METHOD)
            ?.let(ComponentName::unflattenFromString) ?: return false
        if(selected!=ComponentName(KEYBOARD,IME))return false
        return ctx.getSystemService(InputMethodManager::class.java)?.enabledInputMethodList?.any {
            ComponentName(it.packageName,it.serviceName)==selected
        }==true
    }

    private fun ByteArray.hexDigest()=MessageDigest.getInstance("SHA-256").digest(this)
        .joinToString(""){(it.toInt() and 255).toString(16).padStart(2,'0')}

    @Suppress("DEPRECATION")
    private fun installation(pm:PackageManager,info:PackageInfo,name:String,uid:Int,signer:String):KeyboardInstallation? {
        val app=info.applicationInfo ?: return null
        val signers=if(Build.VERSION.SDK_INT>=28)info.signingInfo?.apkContentsSigners else info.signatures
        val actual=signers?.singleOrNull()?.toByteArray()?.hexDigest() ?: return null
        val path=app.sourceDir ?: return null
        val version=if(Build.VERSION.SDK_INT>=28)info.longVersionCode else info.versionCode.toLong()
        if(info.packageName!=name || app.packageName!=name || !app.enabled || app.uid!=uid ||
            uid<0 || info.sharedUserId!=null || UserHandle.getUserHandleForUid(uid)!=Process.myUserHandle() ||
            pm.getPackagesForUid(uid)?.singleOrNull()!=name || actual!=signer ||
            !path.startsWith("/") || '\u0000' in path || info.firstInstallTime<=0 ||
            info.lastUpdateTime<info.firstInstallTime || version<=0)return null
        // Never log/send APK paths or signing material. Compare a locally
        // observed installation, not just a stable package/UID/signer.
        val observed=listOf(name,uid.toString(),info.firstInstallTime.toString(),
            info.lastUpdateTime.toString(),version.toString(),path,actual)
            .joinToString("\u0000").toByteArray().hexDigest()
        return KeyboardInstallation(uid,info.firstInstallTime,info.lastUpdateTime,version,observed)
    }

    @Suppress("DEPRECATION")
    private fun observe(ctx:Context):KeyboardInstallations? {
        val pm=ctx.packageManager
        val trustedUid=trust.verifyProvider(ctx) ?: return null
        val provider=pm.resolveContentProvider(AUTHORITY,0) ?: return null
        val flags=if(Build.VERSION.SDK_INT>=28)PackageManager.GET_SIGNING_CERTIFICATES else PackageManager.GET_SIGNATURES
        val info=pm.getPackageInfo(PROVIDER,flags)
        val app=info.applicationInfo ?: return null
        val actual=provider.applicationInfo ?: return null
        val path=provider.pathPermissions?.singleOrNull { it.path==RESOURCE_PATH && it.type==PatternMatcher.PATTERN_LITERAL }
            ?: return null
        if(provider.authority!=AUTHORITY || provider.name!=COMPONENT || provider.packageName!=PROVIDER ||
            !provider.enabled || !provider.exported || provider.grantUriPermissions ||
            !provider.uriPermissionPatterns.isNullOrEmpty() || provider.readPermission!=GENERIC_PERMISSION ||
            provider.writePermission!=GENERIC_PERMISSION || path.readPermission!=PATH_PERMISSION ||
            path.writePermission!=PATH_PERMISSION || !actual.enabled || actual.packageName!=PROVIDER ||
            actual.uid!=trustedUid || actual.sourceDir!=app.sourceDir || trustedUid==Process.myUid())return null
        val installed=installation(pm,info,PROVIDER,trustedUid,trust.certificateSha256) ?: return null
        val keyboard=installation(pm,pm.getPackageInfo(KEYBOARD,flags),KEYBOARD,Process.myUid(),KEYBOARD_SIGNER) ?: return null
        return KeyboardInstallations(installed,keyboard)
    }

    fun capture(ctx:Context):KeyboardInstallations? = try {
        if(!selected(ctx))null else {
            val first=observe(ctx)
            first?.takeIf { it==observe(ctx) && selected(ctx) }
        }
    } catch (_:Exception) { null }
}
