package com.smallthingz.centeral

import android.app.Instrumentation
import android.os.Bundle
import android.os.SystemClock
import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.ViewConfiguration
import android.view.View
import android.view.ViewGroup
import androidx.activity.ComponentActivity
import androidx.compose.foundation.text.contextmenu.data.TextContextMenuKeys
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Rect
import androidx.compose.ui.platform.ViewRootForTest
import androidx.compose.ui.semantics.SemanticsActions
import androidx.compose.ui.semantics.SemanticsNode
import androidx.compose.ui.semantics.SemanticsProperties
import androidx.compose.ui.semantics.getOrNull
import androidx.compose.ui.text.TextLayoutResult
import java.util.concurrent.atomic.AtomicReference
import kotlinx.coroutines.launch

/** Called from the instrumentation worker, after launching the exact fixture Activity. */
internal fun Instrumentation.checkPhysicalOverview(activity: ComponentActivity, expectTrailingDisclosure: Boolean,
    onCapture: (String) -> Unit = {}): Bundle {
    check(activity.packageName == targetContext.packageName)
    val fixture = PhysicalOverviewFixture
    val collapsedStatusLabels = listOf(fixture.statuses[0], "Connected · Direct · local address",
        "Connected · Via relay", fixture.statuses[3])
    fun <T> main(action: () -> T): T {
        var result: Result<T>? = null
        runOnMainSync { result = runCatching(action) }
        return checkNotNull(result).getOrThrow()
    }
    fun waitFor(description: String, ready: () -> Boolean) {
        val deadline = SystemClock.uptimeMillis() + 8_000L
        do {
            if (main(ready)) return
            SystemClock.sleep(32)
        } while (SystemClock.uptimeMillis() < deadline)
        error("Overview fixture did not settle: $description")
    }
    fun roots(view: View): List<ViewRootForTest> = buildList {
        if (view is ViewRootForTest) add(view)
        if (view is ViewGroup) for (index in 0 until view.childCount) addAll(roots(view.getChildAt(index)))
    }
    fun nodes(): List<SemanticsNode> = buildList {
        fun visit(node: SemanticsNode) { add(node); node.children.forEach(::visit) }
        roots(activity.window.decorView).singleOrNull()?.let { visit(it.semanticsOwner.rootSemanticsNode) }
    }
    fun text(value: String) = nodes().firstOrNull { node ->
        node.config.getOrNull(SemanticsProperties.Text)?.any { it.text == value } == true
    }
    fun control(description: String) = nodes().singleOrNull { node ->
        node.config.getOrNull(SemanticsProperties.ContentDescription) == listOf(description)
    }
    fun details(name: String) = control("Details for $name")
    fun checkbox(name: String, id: String) = control("Select $name, ID ${id.take(12)}")
    fun focused(node: SemanticsNode) = node.config.getOrNull(SemanticsProperties.Focused) == true
    fun placed(node: SemanticsNode) = Rect(node.positionInRoot, androidx.compose.ui.geometry.Size(node.size.width.toFloat(), node.size.height.toFloat()))
    fun inside(rect: Rect, outer: Rect) = rect.width > 0f && rect.height > 0f &&
        rect.left >= outer.left - .5f && rect.top >= outer.top - .5f && rect.right <= outer.right + .5f && rect.bottom <= outer.bottom + .5f
    fun scroller() = nodes().single { it.config.contains(SemanticsActions.ScrollBy) && it.config.contains(SemanticsProperties.VerticalScrollAxisRange) }
    fun card(name: String): Rect {
        val title = checkNotNull(text(name))
        val layout = generateSequence(title.layoutInfo) { it.parentInfo }.first { it.parentInfo === scroller().layoutInfo }
        val coordinates = layout.coordinates
        check(coordinates.isAttached && coordinates.size.width == layout.width && coordinates.size.height == layout.height)
        val origin = coordinates.localToRoot(Offset.Zero)
        return Rect(origin.x, origin.y, origin.x + layout.width, origin.y + layout.height)
    }
    fun visible(node: SemanticsNode, target: Boolean = false): Boolean {
        val viewport = scroller().boundsInRoot
        val actual = placed(node)
        val drawn = node.boundsInRoot
        if (!inside(actual, viewport) || !inside(drawn, viewport) || drawn.height + .5f < actual.height || drawn.width + .5f < actual.width) return false
        if (!target) return true
        val touch = node.touchBoundsInRoot
        val minimum = 48f * activity.resources.displayMetrics.density
        return inside(touch, viewport) && touch.height + .5f >= minimum && touch.width + .5f >= minimum
    }
    fun scrollBy(pixels: Float) {
        val completion = AtomicReference<Result<Offset>?>()
        val job = main {
            val action = scroller().config[SemanticsActions.ScrollByOffset]
            checkNotNull(fixture.overviewScope).launch {
                completion.set(runCatching { action(Offset(0f, pixels)) })
            }
        }
        try {
            waitFor("overview scroll completion") { completion.get() != null }
            checkNotNull(completion.get()).getOrThrow()
        } finally {
            main { job.cancel() }
        }
    }
    fun reveal(description: String, node: () -> SemanticsNode?, target: Boolean = false) {
        waitFor("$description exists") { node() != null }
        repeat(6) {
            if (main { visible(checkNotNull(node()), target) }) return
            val delta = main {
                val viewport = scroller().boundsInRoot
                val bounds = placed(checkNotNull(node()))
                check(bounds.height <= viewport.height + .5f) { "$description cannot fit in the viewport" }
                val delta = if (bounds.top < viewport.top) kotlin.math.floor(bounds.top - viewport.top)
                    else kotlin.math.ceil(bounds.bottom - viewport.bottom)
                check(kotlin.math.abs(delta) >= 1f) { "$description is clipped despite its arranged bounds" }
                delta
            }
            scrollBy(delta)
        }
        waitFor("$description entirely visible") { visible(checkNotNull(node()), target) }
    }
    fun checkText(value: String, find: () -> SemanticsNode? = { text(value) }) {
        reveal(value, find)
        main {
            val node = checkNotNull(find())
            val lines = mutableListOf<TextLayoutResult>()
            check(checkNotNull(node.config[SemanticsActions.GetTextLayoutResult].action).invoke(lines))
            val layout = lines.single()
            check(layout.layoutInput.text.text == value)
            check(layout.getLineEnd(layout.lineCount - 1, visibleEnd = false) == value.length)
            for (line in 0 until layout.lineCount) {
                check(!layout.isLineEllipsized(line) && layout.getLineLeft(line) >= -.5f &&
                    layout.getLineRight(line) <= node.size.width + .5f && layout.getLineTop(line) >= -.5f &&
                    layout.getLineBottom(line) <= node.size.height + .5f) { "Clipped text in $value" }
            }
        }
    }
    fun expandedStudioText(value: String): SemanticsNode? {
        val expandedPeer = card(fixture.names[1])
        return nodes().singleOrNull { node ->
            inside(placed(node), expandedPeer) &&
                node.config.getOrNull(SemanticsProperties.Text)?.map { it.text } == listOf(value)
        }
    }
    data class GestureTarget(val nodeId: Int, val scrollPx: Int, val bounds: Rect, val viewport: Rect, val point: Offset)
    fun checkSelectedCopy(label: String, value: String) {
        val selection = fixture.selection
        fun sample(): GestureTarget? {
            if (!activity.hasWindowFocus()) return null
            val scroll = checkNotNull(fixture.overviewScroll)
            if (scroll.isScrollInProgress) return null
            val labelNode = expandedStudioText(label) ?: return null
            val node = expandedStudioText(value) ?: return null
            if (placed(labelNode).bottom > placed(node).top + .5f || !visible(node)) return null
            val lines = mutableListOf<TextLayoutResult>()
            check(checkNotNull(node.config[SemanticsActions.GetTextLayoutResult].action).invoke(lines))
            val layout = lines.single()
            check(layout.layoutInput.text.text == value)
            val root = roots(activity.window.decorView).single() as View
            val origin = IntArray(2).also(root::getLocationInWindow)
            val target = node.layoutInfo.coordinates.localToRoot(layout.getBoundingBox(0).center)
            val viewport = scroller().boundsInRoot
            if (!node.boundsInRoot.contains(target) || !viewport.contains(target)) return null
            return GestureTarget(node.id, scroll.value, node.boundsInRoot, viewport,
                target + Offset(origin[0].toFloat(), origin[1].toFloat()))
        }
        var last: GestureTarget? = null
        var stableSamples = 0
        waitFor("idle overview and stable visible $label glyph") {
            val current = sample()
            stableSamples = if (current != null && current == last) stableSamples + 1 else 0
            last = current
            stableSamples >= 2
        }
        val settled = checkNotNull(last)
        val down = SystemClock.uptimeMillis()
        val finger = MotionEvent.PointerProperties().apply { id = 0; toolType = MotionEvent.TOOL_TYPE_FINGER }
        val position = MotionEvent.PointerCoords().apply { x = settled.point.x; y = settled.point.y; pressure = 1f; size = 1f }
        fun touch(action: Int) = main {
            check(activity.hasWindowFocus())
            if (action == MotionEvent.ACTION_DOWN) {
                check(sample() == settled) { "The settled $label glyph moved before touch: $settled" }
                selection.reset()
            }
            val event = MotionEvent.obtain(down, SystemClock.uptimeMillis(), action, 1, arrayOf(finger),
                arrayOf(position), 0, 0, 1f, 1f, 0, 0, InputDevice.SOURCE_TOUCHSCREEN, 0)
            try { activity.dispatchTouchEvent(event) } finally { event.recycle() }
        }
        check(touch(MotionEvent.ACTION_DOWN)) { "Owned window declined $label finger DOWN at $settled" }
        val upHandled = try {
            SystemClock.sleep(ViewConfiguration.getLongPressTimeout() + 180L)
            touch(MotionEvent.ACTION_UP)
        } catch (failure: Throwable) {
            runCatching { touch(MotionEvent.ACTION_CANCEL) }
            throw failure
        }
        val heldMs = SystemClock.uptimeMillis() - down
        val copy = TextContextMenuKeys.CopyKey
        val selectAll = TextContextMenuKeys.SelectAllKey
        try {
            waitFor("selection offers Copy for $value") { selection.offered(copy) }
        } catch (failure: IllegalStateException) {
            val state = main { "menuRequests=${selection.menuRequests} isScrollInProgress=${fixture.overviewScroll?.isScrollInProgress} now=${sample()}" }
            throw IllegalStateException("$label gesture: $settled heldMs=$heldMs upHandled=$upHandled $state", failure)
        }
        main { if (selection.offered(selectAll)) selection.perform(selectAll) }
        waitFor("full selection offers Copy for $value") { selection.offered(copy) && !selection.offered(selectAll) }
        main { selection.perform(copy) }
        waitFor("selection writes to the fixture clipboard") { selection.writes > 0 }
        main { check(selection.writes == 1 && selection.copied == value) }
    }
    fun key(code: Int, requireHandling: Boolean) = main {
        check(activity.hasWindowFocus()) { "The fixture window does not own keyboard focus" }
        val now = SystemClock.uptimeMillis()
        val down = activity.dispatchKeyEvent(KeyEvent(now, now, KeyEvent.ACTION_DOWN, code, 0))
        val up = activity.dispatchKeyEvent(KeyEvent(now, SystemClock.uptimeMillis(), KeyEvent.ACTION_UP, code, 0))
        check(!requireHandling || down || up) { "Fixture did not handle key $code" }
    }

    waitFor("the owned fixture window focused") { activity.hasWindowFocus() && text(fixture.names[0]) != null }
    val ids = listOf(null, fixture.studio, fixture.travel, fixture.home)
    val observed = Bundle()
    val density = main { activity.resources.displayMetrics.density }
    val anchor = 20f * density
    main {
        val container = scroller()
        val range = container.config[SemanticsProperties.VerticalScrollAxisRange]
        val delta = card(fixture.names[0]).top - container.boundsInRoot.top - anchor
        val requested = range.value() + delta
        check(requested >= 0f && requested <= range.maxValue()) { "Fixture anchor would clamp" }
        if (kotlin.math.abs(delta) >= .5f) check(checkNotNull(container.config[SemanticsActions.ScrollBy].action).invoke(0f, delta))
    }
    waitFor("same collapsed card anchor") { kotlin.math.abs(card(fixture.names[0]).top - scroller().boundsInRoot.top - anchor) <= 1f }
    main {
        val viewport = scroller().boundsInRoot
        observed.putFloat("first_card_offset_dp", (card(fixture.names[0]).top - viewport.top) / density)
        observed.putFloat("viewport_width_dp", viewport.width / density)
        observed.putFloat("viewport_height_dp", viewport.height / density)
        val cards = fixture.names.map(::card)
        observed.putFloat("card_span_dp", (cards.last().bottom - cards.first().top) / density)
        cards.forEachIndexed { index, bounds ->
            observed.putFloat("row_${index}_height_dp", bounds.height / density)
            val checks = listOfNotNull(details(fixture.names[index]), ids[index]?.let { checkbox(fixture.names[index], it) })
            val labels = listOf(fixture.names[index], collapsedStatusLabels[index]) + if (index == 1) listOf(fixture.ip) else emptyList()
            val expectedControls = if (index == 0) 1 else 2
            observed.putBoolean("row_${index}_complete_at_anchor", inside(bounds, viewport) && checks.size == expectedControls &&
                checks.all { visible(it, target = true) } && labels.all { text(it)?.let { node -> visible(node) } == true })
        }
    }
    onCapture("overview-collapsed")
    fixture.names.forEachIndexed { index, name ->
        checkText(name)
        checkText(collapsedStatusLabels[index])
        if (index in 1..2) {
            main {
                val node = checkNotNull(text(collapsedStatusLabels[index]))
                check(node.config.getOrNull(SemanticsProperties.ContentDescription) == listOf(fixture.statuses[index]))
            }
        }
        if (index == 1) checkText(fixture.ip)
        reveal("Details for $name", { details(name) }, target = true)
        ids[index]?.let { id ->
            reveal("Selection for $name", { checkbox(name, id) }, target = true)
            main {
                val selected = checkNotNull(checkbox(name, id))
                check(selected.config.contains(SemanticsProperties.Disabled))
                check(selected.config[SemanticsProperties.ToggleableState] == if (index == 1)
                    androidx.compose.ui.state.ToggleableState.On else androidx.compose.ui.state.ToggleableState.Off)
            }
        }
        main {
            val title = checkNotNull(text(name))
            val toggle = checkNotNull(details(name))
            check(toggle.config.getOrNull(SemanticsProperties.StateDescription) == "Collapsed")
            if (expectTrailingDisclosure) {
                check(placed(toggle).left >= placed(title).right - .5f && placed(toggle).top < placed(title).bottom &&
                    placed(toggle).bottom > placed(title).top) { "Disclosure does not trail $name" }
                if (index == 1) check(kotlin.math.abs(placed(title).left - placed(checkNotNull(text(fixture.ip))).left) <= .5f)
            }
        }
    }
    main { check(text(fixture.hostname) == null && text("IP address") == null) }
    val peer = fixture.names[1]
    key(KeyEvent.KEYCODE_TAB, requireHandling = false)
    reveal("Studio disclosure before focus", { details(peer) }, target = true)
    val disclosure = main {
        val node = checkNotNull(details(peer))
        val platformTouchMode = activity.window.decorView.isInTouchMode
        val alreadyFocused = focused(node)
        val targetVisible = visible(node, target = true)
        val requested = checkNotNull(node.config[SemanticsActions.RequestFocus].action).invoke()
        val current = details(peer)
        val diagnostic = "id=${node.id} currentId=${current?.id} visible=$targetVisible " +
            "windowFocused=${activity.hasWindowFocus()} touchModeBefore=$platformTouchMode " +
            "touchModeAfter=${activity.window.decorView.isInTouchMode} " +
            "alreadyFocused=$alreadyFocused focusedNow=${current?.let(::focused)} requested=$requested"
        observed.putString("disclosure_focus_observation", diagnostic)
        check(requested) { "Fixture Compose keyboard RequestFocus did not succeed: $diagnostic" }
        node.id
    }
    waitFor("Studio disclosure keyboard focus") { details(peer)?.let { it.id == disclosure && focused(it) } == true }
    key(KeyEvent.KEYCODE_ENTER, requireHandling = true)
    waitFor("expanded Studio disclosure retaining focus") {
        details(peer)?.let { it.id == disclosure && focused(it) &&
            it.config.getOrNull(SemanticsProperties.StateDescription) == "Expanded" } == true && text("IP address") != null
    }
    main {
        val viewport = scroller().boundsInRoot
        val send = checkNotNull(text("Send files"))
        val address = checkNotNull(text("IP address"))
        val identity = checkNotNull(text("Device ID"))
        check(send.config.contains(SemanticsActions.OnClick) && !send.config.contains(SemanticsProperties.Disabled))
        check(placed(send).bottom <= placed(address).top + .5f && placed(address).bottom <= placed(identity).top + .5f)
        check(visible(send, target = true))
        observed.putFloat("expanded_card_anchor_dp", (card(peer).top - viewport.top) / density)
        observed.putBoolean("send_whole_at_expanded_anchor", true)
    }
    onCapture("overview-expanded")
    checkText(fixture.statuses[1])
    checkText("IP address") { expandedStudioText("IP address") }
    checkText(fixture.ip) { expandedStudioText(fixture.ip) }
    main { check(text(fixture.hostname) == null) }
    checkSelectedCopy("IP address", fixture.ip)
    key(KeyEvent.KEYCODE_TAB, requireHandling = false)
    reveal("Show hostname", { text("Show hostname") }, target = true)
    val hostnameToggle = main {
        val node = checkNotNull(text("Show hostname"))
        check(!node.config.contains(SemanticsProperties.Disabled) && node.config.contains(SemanticsActions.OnClick))
        check(node.config[SemanticsProperties.StateDescription] == "Collapsed")
        check(checkNotNull(node.config[SemanticsActions.RequestFocus].action).invoke())
        node.id
    }
    waitFor("hostname disclosure keyboard focus") {
        text("Show hostname")?.let { it.id == hostnameToggle && focused(it) } == true
    }
    key(KeyEvent.KEYCODE_ENTER, requireHandling = true)
    waitFor("full hostname revealed by keyboard") {
        text("Hide hostname")?.let { it.id == hostnameToggle && focused(it) &&
            it.config[SemanticsProperties.StateDescription] == "Expanded" } == true && text(fixture.hostname) != null
    }
    checkText("Device hostname") { expandedStudioText("Device hostname") }
    checkText(fixture.hostname) { expandedStudioText(fixture.hostname) }
    main { check(text("${fixture.ip} · ${fixture.hostname}") == null) }
    onCapture("overview-hostname-revealed")
    checkSelectedCopy("Device hostname", fixture.hostname)
    key(KeyEvent.KEYCODE_TAB, requireHandling = false)
    observed.putBoolean("exact_ip_and_hostname_copied_to_fixture_clipboard", true)
    main { fixture.deviceNames = false }
    waitFor("DNS disabled keeps only the IP address") {
        text(fixture.ip) != null && text(fixture.hostname) == null &&
            text("Hide hostname") == null && text("Show hostname") == null
    }
    main { fixture.deviceNames = true }
    waitFor("DNS restored with hostname collapsed") { text("Show hostname") != null && text(fixture.hostname) == null }
    main { fixture.routeCurrent = false }
    waitFor("route no longer installed") {
        text(fixture.ip) == null && text(fixture.hostname) == null && text("IP address") == null && text("Show hostname") == null
    }
    main { fixture.routeCurrent = true }
    waitFor("current route restored") { text(fixture.ip) != null && text("Show hostname") != null && text(fixture.hostname) == null }
    checkText(fixture.studio)
    for (label in listOf("Rename device", "Send files", "Network access", "Remove device")) {
        checkText(label)
        reveal(label, { text(label) }, target = true)
        main {
            val action = checkNotNull(text(label))
            check(action.config.contains(SemanticsActions.OnClick))
            check(action.config.contains(SemanticsProperties.Disabled) == (label == "Network access"))
        }
    }
    reveal("Studio disclosure before collapse", { details(peer) }, target = true)
    main {
        val node = checkNotNull(details(peer))
        check(checkNotNull(node.config[SemanticsActions.RequestFocus].action).invoke())
    }
    waitFor("same Studio disclosure regains keyboard focus") { details(peer)?.let { it.id == disclosure && focused(it) } == true }
    key(KeyEvent.KEYCODE_ENTER, requireHandling = true)
    waitFor("collapsed Studio disclosure retaining focus") {
        details(peer)?.let { it.id == disclosure && focused(it) &&
            it.config.getOrNull(SemanticsProperties.StateDescription) == "Collapsed" } == true &&
            text(fixture.ip) != null && text("IP address") == null && text("Show hostname") == null &&
            text(fixture.hostname) == null && text(fixture.studio) == null
    }
    check(fixture.prohibitedWork.get() == 0)
    observed.putBoolean("activity_dispatched_key_round_trip", true)
    observed.putBoolean("fixture_local_keyboard_mode", true)
    observed.putBoolean("trailing_disclosure_expected", expectTrailingDisclosure)
    observed.putInt("prohibited_work_count", fixture.prohibitedWork.get())
    observed.putFloat("font_scale", main { activity.resources.configuration.fontScale })
    return observed
}
