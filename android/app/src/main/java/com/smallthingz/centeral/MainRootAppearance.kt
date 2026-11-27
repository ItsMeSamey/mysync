package com.smallthingz.centeral

import android.content.Context
import android.content.SharedPreferences
import android.os.SystemClock
import androidx.activity.ComponentActivity
import androidx.lifecycle.SavedStateHandle
import androidx.lifecycle.ViewModel
import androidx.lifecycle.ViewModelProvider
import androidx.lifecycle.createSavedStateHandle
import androidx.lifecycle.viewmodel.initializer
import androidx.lifecycle.viewmodel.viewModelFactory
import java.util.ArrayDeque
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/** Main-thread publication. A root can retire its own subscription during a notification. */
private class AppearanceObservers {
    private val callbacks = linkedMapOf<Any, () -> Unit>()

    fun add(callback: () -> Unit): AutoCloseable {
        val key = Any()
        callbacks[key] = callback
        return AutoCloseable { callbacks.remove(key) }
    }

    fun notifyChanged() {
        callbacks.keys.toList().forEach { callbacks[it]?.invoke() }
    }

    val empty: Boolean get() = callbacks.isEmpty()

    fun clear() = callbacks.clear()
}

/** Shared by activities using the same preferences. Only confirmed writes update the baseline. */
internal class MainAppearanceStore(
    private val read: () -> ThemeMode,
    private val write: (mode: ThemeMode, isCurrent: () -> Boolean, complete: (Boolean?) -> Unit) -> Unit,
) {
    private class Request(val mode: ThemeMode, val isCurrent: () -> Boolean, val complete: (Boolean) -> Unit)
    private val requests = ArrayDeque<Request>()
    private val observers = AppearanceObservers()
    private var failedMemoryValue: ThemeMode? = null

    var committed: ThemeMode = read()
        private set

    fun observe(onChanged: () -> Unit): AutoCloseable = observers.add(onChanged)

    fun externalChange() {
        // SharedPreferences may expose a write in memory before its disk receipt arrives.
        if (requests.isEmpty()) publishRead(read())
    }

    private fun publishRead(value: ThemeMode) {
        if (value == failedMemoryValue) return
        failedMemoryValue = null
        if (committed != value) {
            committed = value
            observers.notifyChanged()
        }
    }

    fun save(mode: ThemeMode, isCurrent: () -> Boolean, complete: (Boolean) -> Unit) {
        requests.addLast(Request(mode, isCurrent, complete))
        if (requests.size == 1) startNext()
    }

    private fun startNext() {
        val request = requests.peekFirst() ?: return
        if (!request.isCurrent()) {
            finish(request, null)
            return
        }
        write(request.mode, request.isCurrent) { result -> finish(request, result) }
    }

    private fun finish(request: Request, receipt: Boolean?) {
        if (request !== requests.peekFirst()) return
        val latest = read()
        if (receipt == false && latest == request.mode) failedMemoryValue = latest
        if (receipt == true) failedMemoryValue = null
        publishRead(latest)
        request.complete(receipt == true && latest == request.mode)
        requests.removeFirst()
        if (requests.isEmpty()) externalChange() else startNext()
    }
}

internal class MainRootAppearance(
    private val store: MainAppearanceStore,
    private val now: () -> Long,
    private val saved: SavedStateHandle? = null,
) : ViewModel() {
    private class Attempt {
        @Volatile var active = true
    }

    private val observers = AppearanceObservers()
    private var baseline = store.committed
    private var draft = saved?.takeIf { it.get<String>(BASELINE) == baseline.name }?.let { state ->
        val name = state.get<String>(DRAFT)
        ThemeMode.entries.firstOrNull { it.name == name && it != baseline }
    }
    private var attempt: Attempt? = null
    private var revision = 0L
    private var backRevision = 0L
    private var firstBackAt: Long? = null
    private var closed = false
    private val subscription = store.observe(::committedChanged)

    val mode: ThemeMode get() = draft ?: baseline
    val dirty: Boolean get() = mode != baseline
    val saving: Boolean get() = attempt != null
    var successfulApplyRevision: Long = 0L
        private set
    var message: String? = null
        private set
    /** Identity of one rejected Back, independent of the persistent warning text. */
    var backWarning: Any? = null
        private set

    init {
        rememberDraft()
    }

    fun observe(onChanged: () -> Unit): AutoCloseable {
        if (closed) return AutoCloseable {}
        val subscription = observers.add(onChanged)
        onChanged()
        return AutoCloseable {
            subscription.close()
            // Keep the preview across recreation. Back consent belongs to the visible window.
            if (observers.empty) windowInactive()
        }
    }

    /** A Back confirmation belongs to one uninterrupted visible-window interaction. */
    fun windowInactive() {
        if (firstBackAt == null) return
        firstBackAt = null
        backWarning = null
        message = null
        observers.notifyChanged()
    }

    private fun rememberDraft() {
        val state = saved ?: return
        state[BASELINE] = baseline.name
        state[DRAFT] = draft?.name
    }

    private fun changed() {
        revision++
        firstBackAt = null
        backWarning = null
        rememberDraft()
        observers.notifyChanged()
    }

    private fun committedChanged() {
        baseline = store.committed
        if (baseline == draft) draft = null
        message = null
        changed()
    }

    fun edit(mode: ThemeMode) {
        if (closed || saving || this.mode == mode) return
        draft = mode.takeIf { it != baseline }
        message = null
        changed()
    }

    fun undo() {
        if (!closed && !saving && dirty) discard()
    }

    fun apply() {
        if (closed || saving || !dirty) return
        val selected = mode
        val pending = Attempt()
        attempt = pending
        message = null
        changed()
        store.save(selected, { pending.active }) { success ->
            if (attempt !== pending) return@save
            attempt = null
            if (success) {
                draft = null
                successfulApplyRevision++
            }
            message = if (success) "Appearance saved." else "Appearance could not be saved. Try again."
            changed()
        }
    }

    /** Only explicit Back can arm or consume the two-press discard confirmation. */
    fun leave(fromBack: Boolean = true): Boolean {
        if (closed || saving) return false
        if (!dirty) return true
        if (!fromBack) {
            firstBackAt = null
            backWarning = null
            message = "Apply or Undo appearance changes before changing sections, or press Back twice to discard."
            observers.notifyChanged()
            return false
        }
        val time = now()
        val previous = firstBackAt
        if (previous != null && backRevision == revision && time >= previous && time - previous <= 2_000L) {
            discard()
            return true
        }
        backRevision = revision
        firstBackAt = time
        message = "Press Back again to discard appearance changes."
        backWarning = Any()
        observers.notifyChanged()
        return false
    }

    fun discard() {
        if (closed || (draft == null && !saving && message == null)) return
        attempt?.active = false
        attempt = null
        draft = null
        message = null
        changed()
    }

    override fun onCleared() {
        closed = true
        attempt?.active = false
        attempt = null
        firstBackAt = null
        backWarning = null
        subscription.close()
        observers.clear()
    }

    companion object {
        private const val KEY = "appearance_theme"
        private const val BASELINE = "appearance.baseline"
        private const val DRAFT = "appearance.draft"

        private val stores = mutableMapOf<SharedPreferences, MainAppearanceStore>()
        // SharedPreferences weakly references its listeners.
        private val preferenceListener = SharedPreferences.OnSharedPreferenceChangeListener { preferences, key ->
            if (key == null || key == KEY) stores[preferences]?.externalChange()
        }
        private val scope by lazy { CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate) }

        fun get(activity: ComponentActivity): MainRootAppearance {
            val factory = viewModelFactory {
                initializer {
                    val preferences = activity.getPreferences(Context.MODE_PRIVATE)
                    val store = stores.getOrPut(preferences) {
                        val reader = {
                            val name = try { preferences.getString(KEY, null) } catch (_: ClassCastException) { null }
                            ThemeMode.entries.firstOrNull { it.name == name } ?: ThemeMode.System
                        }
                        MainAppearanceStore(reader) { mode, isCurrent, complete ->
                            scope.launch {
                                val result = withContext(Dispatchers.IO) {
                                    if (!isCurrent()) null else try {
                                        preferences.edit().putString(KEY, mode.name).commit()
                                    } catch (_: RuntimeException) {
                                        false
                                    }
                                }
                                complete(result)
                            }
                        }.also {
                            preferences.registerOnSharedPreferenceChangeListener(preferenceListener)
                            it.externalChange()
                        }
                    }
                    MainRootAppearance(store, SystemClock::uptimeMillis, createSavedStateHandle())
                }
            }
            return ViewModelProvider(activity, factory)[MainRootAppearance::class.java]
        }
    }
}
