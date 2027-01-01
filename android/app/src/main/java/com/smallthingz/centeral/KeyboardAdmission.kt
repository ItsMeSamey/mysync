package com.smallthingz.centeral

import android.app.KeyguardManager
import android.content.ComponentName
import android.content.Context
import android.content.pm.PackageManager
import android.os.Build
import android.os.Process
import android.os.UserHandle
import android.os.UserManager
import android.provider.Settings
import android.view.inputmethod.InputMethodManager

internal const val KEYBOARD_PACKAGE = "app.itsmesamey.mykb"
internal const val KEYBOARD_PERMISSION = "app.itsmesamey.mysync.permission.KEYBOARD_EVENTS"
internal const val KEYBOARD_PROVIDER_PACKAGE = "app.itsmesamey.mysync"
// One reviewed public MyKB signer, distinct from Centeral's APK signer.
// Gradle derives the manifest knownCerts from this exact constant.
internal const val KEYBOARD_SIGNER_SHA256 = "3866bc43d3dd58bc0cfa9c716a93aaa6f34abdfaa7315a3b924079397d1decfe"

internal fun isPinnedKeyboardPrincipal(principal: LocalPackagePrincipal, signer: String): Boolean =
    principal.packageName == KEYBOARD_PACKAGE && localPermissionHex(signer, 64) &&
        principal.signerSha256 == setOf(signer)

internal fun isExactKeyboardRule(rule: LocalConnectionRule): Boolean =
    rule.target.type == "device" && rule.protocols == setOf("mykb.sync") &&
        rule.tunnelIds == setOf("mykb", "mykb-wake") && rule.allowIncoming && rule.allowOutgoing

internal fun keyboardRule(device: String): LocalConnectionRule =
    LocalConnectionRule(LocalConnectionTarget("device", deviceId = device),
        setOf("mykb.sync"), setOf("mykb", "mykb-wake"), true, true)

internal data class SelectedKeyboard(val principal: LocalPackagePrincipal, val component: ComponentName)

/** All facts come from the actual current Android user/PackageManager, not
 * caller extras or a stored package name. Unknown/locked/ambiguous fails closed. */
internal fun verifiedSelectedKeyboard(app: Context): SelectedKeyboard? {
    return try {
    if (app.packageName != KEYBOARD_PROVIDER_PACKAGE ||
        app.getSystemService(UserManager::class.java)?.isUserUnlocked != true ||
        app.getSystemService(KeyguardManager::class.java)?.isDeviceLocked != false) return null
    val selected = Settings.Secure.getString(app.contentResolver, Settings.Secure.DEFAULT_INPUT_METHOD)
        ?.let(ComponentName::unflattenFromString) ?: return null
    if (selected.packageName != KEYBOARD_PACKAGE) return null
    val manager = app.packageManager
    if (manager.checkPermission(KEYBOARD_PERMISSION, KEYBOARD_PACKAGE) != PackageManager.PERMISSION_GRANTED) return null
    // knownSigner was added in API31. Older platforms must independently
    // establish an actual same-signer signature grant; an approved other
    // signer never becomes authorized through a weaker permission path.
    if (Build.VERSION.SDK_INT < 31 &&
        manager.checkSignatures(app.packageName, KEYBOARD_PACKAGE) != PackageManager.SIGNATURE_MATCH) return null
    val principal = installedLocalPackage(app, KEYBOARD_PACKAGE)
    if (!isPinnedKeyboardPrincipal(principal, KEYBOARD_SIGNER_SHA256) ||
        UserHandle.getUserHandleForUid(principal.uid) != Process.myUserHandle() ||
        manager.getPackagesForUid(principal.uid)?.singleOrNull() != KEYBOARD_PACKAGE) return null
    val enabled = app.getSystemService(InputMethodManager::class.java)?.enabledInputMethodList ?: return null
    if (enabled.none { ComponentName(it.packageName, it.serviceName) == selected }) return null
    SelectedKeyboard(principal, selected)
    } catch (_: Exception) { null }
}

/** Original Binder adapter; testable without invoking native or reading secrets. */
internal fun <T> dispatchKeyboardCaller(
    method: String, arg: String?, hasExtras: Boolean, callingPackage: String?, callerUid: Int,
    enforcePermission: () -> Unit, selected: () -> SelectedKeyboard?, action: (SelectedKeyboard) -> T,
): T {
    if (method !in setOf("wake", "open") || arg != null || hasExtras ||
        callingPackage != KEYBOARD_PACKAGE || callerUid < 0) throw SecurityException("Selected keyboard only")
    enforcePermission()
    val actual = selected() ?: throw SecurityException("Selected keyboard only")
    if (actual.principal.packageName != callingPackage || actual.principal.uid != callerUid)
        throw SecurityException("Selected keyboard only")
    return action(actual)
}
