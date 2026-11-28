package com.smallthingz.centeralsync

import android.os.Bundle
import android.view.View
import android.view.ViewGroup
import android.view.accessibility.AccessibilityEvent
import android.view.accessibility.AccessibilityNodeInfo
import androidx.core.view.AccessibilityDelegateCompat
import androidx.core.view.ViewCompat
import androidx.core.view.accessibility.AccessibilityNodeInfoCompat
import androidx.core.view.accessibility.AccessibilityNodeProviderCompat

/** Observe accepted accessibility input only while deferred presentation work is owned. */
internal class SyncSetupFocusInput(
    private val observedActions: Set<Int>,
    private val onInput: () -> Unit,
) {
    constructor(onInput: () -> Unit) : this(inputActions, onInput)
    private data class Binding(val original: AccessibilityDelegateCompat?, val delegate: AccessibilityDelegateCompat)
    private val bindings = linkedMapOf<View, Binding>()

    fun bind(vararg roots: View?) {
        val current = linkedSetOf<View>()
        fun collect(view: View) {
            if (!current.add(view)) return
            if (view is ViewGroup) for (index in 0 until view.childCount) collect(view.getChildAt(index))
        }
        roots.filterNotNull().forEach(::collect)
        for (view in bindings.keys.toList()) if (view !in current) release(view)
        for (view in current) {
            val installed = bindings[view]
            if (installed != null && ViewCompat.getAccessibilityDelegate(view) === installed.delegate) continue
            val original = ViewCompat.getAccessibilityDelegate(view)
            val delegate = object : ForwardingDelegate(original ?: AccessibilityDelegateCompat()) {
                override fun performAccessibilityAction(host: View, action: Int, args: Bundle?): Boolean {
                    val accepted = super.performAccessibilityAction(host, action, args)
                    // A callback can retire this owner or install a newer deferred return.
                    if (accepted && action in observedActions && bindings[host]?.delegate === this) onInput()
                    return accepted
                }
            }
            bindings[view] = Binding(original, delegate)
            setDelegate(view, delegate)
        }
    }

    private fun release(view: View) {
        val binding = bindings.remove(view) ?: return
        if (ViewCompat.getAccessibilityDelegate(view) === binding.delegate) {
            setDelegate(view, binding.original)
        }
    }

    fun clear() {
        bindings.keys.toList().forEach(::release)
    }

    private fun setDelegate(view: View, delegate: AccessibilityDelegateCompat?) {
        // Compat promotes AUTO to YES. Preserve the value at this operation, including
        // legitimate importance changes made since the observer was first installed.
        val importance = view.importantForAccessibility
        try {
            ViewCompat.setAccessibilityDelegate(view, delegate)
        } finally {
            view.importantForAccessibility = importance
        }
    }

    private open class ForwardingDelegate(private val original: AccessibilityDelegateCompat) : AccessibilityDelegateCompat() {
        override fun dispatchPopulateAccessibilityEvent(host: View, event: AccessibilityEvent): Boolean =
            original.dispatchPopulateAccessibilityEvent(host, event)
        override fun onInitializeAccessibilityEvent(host: View, event: AccessibilityEvent) =
            original.onInitializeAccessibilityEvent(host, event)
        override fun onInitializeAccessibilityNodeInfo(host: View, info: AccessibilityNodeInfoCompat) =
            original.onInitializeAccessibilityNodeInfo(host, info)
        override fun onPopulateAccessibilityEvent(host: View, event: AccessibilityEvent) =
            original.onPopulateAccessibilityEvent(host, event)
        override fun onRequestSendAccessibilityEvent(host: ViewGroup, child: View, event: AccessibilityEvent): Boolean =
            original.onRequestSendAccessibilityEvent(host, child, event)
        override fun sendAccessibilityEvent(host: View, eventType: Int) = original.sendAccessibilityEvent(host, eventType)
        override fun sendAccessibilityEventUnchecked(host: View, event: AccessibilityEvent) =
            original.sendAccessibilityEventUnchecked(host, event)
        override fun getAccessibilityNodeProvider(host: View): AccessibilityNodeProviderCompat? =
            original.getAccessibilityNodeProvider(host)
        override fun performAccessibilityAction(host: View, action: Int, args: Bundle?): Boolean =
            original.performAccessibilityAction(host, action, args)
    }

    private companion object {
        val inputActions = setOf(
            AccessibilityNodeInfo.ACTION_FOCUS, AccessibilityNodeInfo.ACTION_ACCESSIBILITY_FOCUS,
            AccessibilityNodeInfo.ACTION_CLICK, AccessibilityNodeInfo.ACTION_LONG_CLICK,
            AccessibilityNodeInfo.ACTION_SET_TEXT, AccessibilityNodeInfo.ACTION_SET_SELECTION,
            AccessibilityNodeInfo.ACTION_SCROLL_FORWARD, AccessibilityNodeInfo.ACTION_SCROLL_BACKWARD,
            android.R.id.accessibilityActionScrollUp, android.R.id.accessibilityActionScrollDown,
            android.R.id.accessibilityActionScrollLeft, android.R.id.accessibilityActionScrollRight,
            android.R.id.accessibilityActionScrollToPosition,
            android.R.id.accessibilityActionShowOnScreen,
        )
    }
}
