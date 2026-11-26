package com.smallthingz.centeral

import android.app.Instrumentation
import android.os.Bundle
import android.os.SystemClock
import android.view.KeyEvent
import android.view.View
import android.view.accessibility.AccessibilityNodeInfo
import androidx.core.view.accessibility.AccessibilityNodeInfoCompat
import kotlin.math.abs
import smallthingz.ui.components.NativeGroupLayout
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.components.NativeToggleRow

/** Called from the instrumentation worker, after launching the owned fixture Activity. */
internal fun Instrumentation.checkPhysicalOverview(
    activity: PhysicalLayoutActivity,
    expectTrailingDisclosure: Boolean,
    onCapture: (String) -> Unit = {},
): Bundle {
    check(activity.packageName == targetContext.packageName)
    val fixture = checkNotNull(activity.overview)
    val viewport = fixture.view.viewport
    val overview = fixture.devices.view
    val density = activity.resources.displayMetrics.density
    val collapsedStatuses = listOf(
        fixture.statuses[0], "Connected · Direct · local address", "Connected · Via relay", fixture.statuses[3],
    )
    fun text(value: String, root: View = overview): View? =
        root.physicalViews().singleOrNull { it.physicalText() == value }
    fun details(name: String): NativeMaterialButtonView? =
        overview.physicalViews().filterIsInstance<NativeMaterialButtonView>()
            .singleOrNull { it.contentDescription == "Details for $name" }
    fun selection(name: String, id: String): NativeToggleRow? =
        overview.physicalViews().filterIsInstance<NativeToggleRow>()
            .singleOrNull { it.contentDescription == "Select $name, ID ${id.take(12)}" }
    fun card(name: String): NativeGroupLayout = generateSequence<View>(checkNotNull(details(name))) { it.parent as? View }
        .filterIsInstance<NativeGroupLayout>().first()
    fun button(label: String, root: View = overview): NativeMaterialButtonView? =
        root.physicalViews().filterIsInstance<NativeMaterialButtonView>().singleOrNull { it.label.getText() == label }
    fun studioText(value: String): View? = text(value, card(fixture.names[1]))
    fun hasText(value: String): Boolean = overview.physicalViews().any { it.physicalText() == value }
    fun state(view: View): String? {
        val info = view.createAccessibilityNodeInfo() ?: return null
        try {
            return AccessibilityNodeInfoCompat.wrap(info).stateDescription?.toString()
        } finally {
            @Suppress("DEPRECATION")
            info.recycle()
        }
    }
    fun visible(view: View, target: Boolean = false): Boolean = view.physicalWholeWithin(viewport, target)
    fun reveal(description: String, find: () -> View?, target: Boolean = false) {
        waitForPhysicalLayout("$description exists") { find() != null }
        repeat(6) {
            if (physicalMain {
                val view = checkNotNull(find())
                if (visible(view, target)) return@physicalMain true
                val window = viewport.physicalVisibleBounds()
                val bounds = view.physicalBounds()
                check(bounds.height() <= window.height()) { "$description cannot fit in the viewport: $bounds in $window" }
                val delta = when {
                    bounds.top < window.top -> bounds.top - window.top
                    bounds.bottom > window.bottom -> bounds.bottom - window.bottom
                    else -> 0
                }
                if (delta != 0) viewport.scrollBy(0, delta)
                false
            }) return
        }
        waitForPhysicalLayout("$description entirely visible") { find()?.let { visible(it, target) } == true }
    }
    fun checkText(value: String, find: () -> View? = { text(value) }) {
        reveal(value, find)
        waitForPhysicalLayout("full text layout of $value") { find()?.physicalTextFits(value) == true }
    }
    fun key(code: Int, requireHandling: Boolean = true) = physicalMain {
        check(activity.hasWindowFocus()) { "The fixture window does not own keyboard focus" }
        val now = SystemClock.uptimeMillis()
        val down = activity.dispatchKeyEvent(KeyEvent(now, now, KeyEvent.ACTION_DOWN, code, 0))
        val up = activity.dispatchKeyEvent(KeyEvent(now, SystemClock.uptimeMillis(), KeyEvent.ACTION_UP, code, 0))
        check(!requireHandling || down || up) { "Fixture did not handle key $code" }
    }
    fun focus(description: String, find: () -> View?): View {
        reveal(description, find, target = true)
        val view = physicalMain {
            val target = checkNotNull(find())
            val touchMode = target.isInTouchMode
            check(activity.hasWindowFocus() && target.requestFocusFromTouch()) {
                "Native focus request failed for $description (touch mode $touchMode, current focus ${activity.currentFocus})"
            }
            target
        }
        waitForPhysicalLayout("$description owns keyboard focus") { find() === view && view.isFocused }
        return view
    }

    waitForPhysicalLayout("the owned fixture window focused") { activity.hasWindowFocus() && text(fixture.names[0]) != null }
    val observed = Bundle()
    val ids = listOf(null, fixture.studio, fixture.travel, fixture.home)
    val anchor = activity.physicalDp(20)
    physicalMain {
        val delta = card(fixture.names[0]).physicalBounds().top - viewport.physicalVisibleBounds().top - anchor
        viewport.scrollBy(0, delta)
    }
    waitForPhysicalLayout("same collapsed card anchor") {
        abs(card(fixture.names[0]).physicalBounds().top - viewport.physicalVisibleBounds().top - anchor) <= 1
    }
    physicalMain {
        val window = viewport.physicalVisibleBounds()
        val cards = fixture.names.map(::card)
        observed.putFloat("first_card_offset_dp", (cards.first().physicalBounds().top - window.top) / density)
        observed.putFloat("viewport_width_dp", window.width() / density)
        observed.putFloat("viewport_height_dp", window.height() / density)
        observed.putFloat("card_span_dp", (cards.last().physicalBounds().bottom - cards.first().physicalBounds().top) / density)
        cards.forEachIndexed { index, group ->
            val name = fixture.names[index]
            val controls = listOfNotNull(details(name), ids[index]?.let { selection(name, it) })
            val labels = listOf(name, collapsedStatuses[index]) + if (index == 1) listOf(fixture.ip) else emptyList()
            observed.putFloat("row_${index}_height_dp", group.height / density)
            observed.putBoolean("row_${index}_complete_at_anchor", visible(group) &&
                controls.size == (if (index == 0) 1 else 2) && controls.all { visible(it, target = true) } &&
                labels.all { value -> text(value, group)?.let { visible(it) && it.physicalTextFits(value) } == true })
        }
    }
    onCapture("overview-collapsed")
    fixture.names.forEachIndexed { index, name ->
        checkText(name)
        checkText(collapsedStatuses[index]) { text(collapsedStatuses[index], card(name)) }
        if (index in 1..2) {
            physicalMain {
                val status = checkNotNull(text(collapsedStatuses[index], card(name)))
                val node = checkNotNull(status.createAccessibilityNodeInfo())
                try {
                    check(node.contentDescription?.toString() == fixture.statuses[index])
                } finally {
                    @Suppress("DEPRECATION")
                    node.recycle()
                }
            }
        }
        if (index == 1) checkText(fixture.ip) { studioText(fixture.ip) }
        reveal("Details for $name", { details(name) }, target = true)
        ids[index]?.let { id ->
            reveal("Selection for $name", { selection(name, id) }, target = true)
            physicalMain {
                val toggle = checkNotNull(selection(name, id))
                val node = checkNotNull(toggle.createAccessibilityNodeInfo())
                try {
                    check(node.isCheckable && !node.isEnabled && node.isChecked == (index == 1))
                    check(node.contentDescription?.toString() == toggle.contentDescription?.toString())
                } finally {
                    @Suppress("DEPRECATION")
                    node.recycle()
                }
            }
        }
        physicalMain {
            val title = checkNotNull(text(name))
            val toggle = checkNotNull(details(name))
            // Use the placed geometry because the two controls need not be visible after a scroll to selection.
            val titleBounds = title.physicalBounds()
            val toggleBounds = toggle.physicalBounds()
            check(toggle.isEnabled && toggle.isClickable)
            if (expectTrailingDisclosure) {
                val trails = if (toggle.layoutDirection == View.LAYOUT_DIRECTION_RTL) toggleBounds.right <= titleBounds.left
                    else toggleBounds.left >= titleBounds.right
                check(trails && toggleBounds.top < titleBounds.bottom && toggleBounds.bottom > titleBounds.top) {
                    "Disclosure does not trail $name: $titleBounds, $toggleBounds"
                }
                if (index == 1) {
                    val address = checkNotNull(studioText(fixture.ip))
                    fun textStart(view: View): Int {
                        val bounds = view.physicalBounds()
                        return if (view.layoutDirection == View.LAYOUT_DIRECTION_RTL) bounds.right - view.paddingRight
                            else bounds.left + view.paddingLeft
                    }
                    check(abs(textStart(title) - textStart(address)) <= 1)
                }
            }
        }
        reveal("Details state for $name", { details(name) }, target = true)
        physicalMain { check(state(checkNotNull(details(name))) == "Collapsed") }
    }
    physicalMain { check(!hasText(fixture.hostname) && !hasText("IP address")) }

    val peer = fixture.names[1]
    key(KeyEvent.KEYCODE_TAB, requireHandling = false)
    val disclosure = focus("Studio disclosure") { details(peer) }
    physicalMain {
        observed.putString("disclosure_focus_observation",
            "windowFocused=${activity.hasWindowFocus()} touchMode=${disclosure.isInTouchMode} focused=${disclosure.isFocused}")
    }
    key(KeyEvent.KEYCODE_ENTER)
    waitForPhysicalLayout("expanded Studio disclosure retaining focus") {
        details(peer) === disclosure && disclosure.isFocused && state(disclosure) == "Expanded" && studioText("IP address") != null
    }
    waitForPhysicalLayout("complete Send files target after expansion") {
        button("Send files", card(peer))?.let { visible(it, target = true) } == true
    }
    physicalMain {
        val send = checkNotNull(button("Send files", card(peer)))
        val address = checkNotNull(studioText("IP address"))
        val identity = checkNotNull(studioText("Device ID"))
        check(send.isEnabled && send.isClickable)
        check(send.physicalBounds().bottom <= address.physicalBounds().top &&
            address.physicalBounds().bottom <= identity.physicalBounds().top)
        observed.putFloat("expanded_card_anchor_dp", (card(peer).physicalBounds().top - viewport.physicalVisibleBounds().top) / density)
        observed.putBoolean("send_whole_at_expanded_anchor", true)
    }
    onCapture("overview-expanded")

    checkText(fixture.statuses[1]) { studioText(fixture.statuses[1]) }
    checkText("IP address") { studioText("IP address") }
    checkText(fixture.ip) { studioText(fixture.ip) }
    physicalMain { check(!hasText(fixture.hostname)) }
    checkPhysicalSelectedCopy(activity, viewport, "IP address", fixture.ip, ::studioText)
    key(KeyEvent.KEYCODE_TAB, requireHandling = false)
    val hostnameToggle = focus("Show hostname") { button("Show hostname") }
    physicalMain { check(hostnameToggle.isEnabled && hostnameToggle.isClickable && state(hostnameToggle) == "Collapsed") }
    key(KeyEvent.KEYCODE_ENTER)
    waitForPhysicalLayout("full hostname revealed by keyboard") {
        button("Hide hostname") === hostnameToggle && hostnameToggle.isFocused &&
            state(hostnameToggle) == "Expanded" && studioText(fixture.hostname) != null
    }
    checkText("Device hostname") { studioText("Device hostname") }
    checkText(fixture.hostname) { studioText(fixture.hostname) }
    physicalMain { check(!hasText("${fixture.ip} · ${fixture.hostname}")) }
    onCapture("overview-hostname-revealed")
    checkPhysicalSelectedCopy(activity, viewport, "Device hostname", fixture.hostname, ::studioText)
    key(KeyEvent.KEYCODE_TAB, requireHandling = false)
    observed.putBoolean("exact_ip_and_hostname_copied_to_fixture_clipboard", true)

    physicalMain { fixture.setDeviceNames(false) }
    waitForPhysicalLayout("DNS disabled keeps only the IP address") {
        studioText(fixture.ip) != null && !hasText(fixture.hostname) &&
            button("Hide hostname") == null && button("Show hostname") == null
    }
    physicalMain { fixture.setDeviceNames(true) }
    waitForPhysicalLayout("DNS restored with hostname collapsed") { button("Show hostname") != null && !hasText(fixture.hostname) }
    physicalMain { fixture.setRouteCurrent(false) }
    waitForPhysicalLayout("route no longer installed") {
        studioText(fixture.ip) == null && !hasText(fixture.hostname) &&
            !hasText("IP address") && button("Show hostname") == null
    }
    physicalMain { fixture.setRouteCurrent(true) }
    waitForPhysicalLayout("current route restored") {
        studioText(fixture.ip) != null && button("Show hostname") != null && !hasText(fixture.hostname)
    }

    checkText(fixture.studio) { studioText(fixture.studio) }
    for (label in listOf("Rename device", "Send files", "Network access", "Remove device")) {
        checkText(label) { studioText(label) }
        reveal(label, { button(label, card(peer)) }, target = true)
        physicalMain {
            val action = checkNotNull(button(label, card(peer)))
            val node = checkNotNull(action.createAccessibilityNodeInfo())
            try {
                val enabled = label != "Network access"
                check(node.className == "android.widget.Button" && node.isEnabled == enabled)
                check(node.actionList.any { it.id == AccessibilityNodeInfo.ACTION_CLICK } == enabled)
            } finally {
                @Suppress("DEPRECATION")
                node.recycle()
            }
        }
    }
    check(focus("Studio disclosure before collapse") { details(peer) } === disclosure)
    key(KeyEvent.KEYCODE_ENTER)
    waitForPhysicalLayout("collapsed Studio disclosure retaining focus") {
        details(peer) === disclosure && disclosure.isFocused && state(disclosure) == "Collapsed" &&
            studioText(fixture.ip) != null && !hasText("IP address") && button("Show hostname") == null &&
            !hasText(fixture.hostname) && !hasText(fixture.studio)
    }
    check(activity.guard.prohibitedWork.get() == 0)
    observed.putBoolean("activity_dispatched_key_round_trip", true)
    observed.putBoolean("fixture_local_keyboard_mode", false)
    observed.putBoolean("native_keyboard_focus", true)
    observed.putBoolean("trailing_disclosure_expected", expectTrailingDisclosure)
    observed.putInt("prohibited_work_count", activity.guard.prohibitedWork.get())
    observed.putFloat("font_scale", activity.resources.configuration.fontScale)
    return observed
}
