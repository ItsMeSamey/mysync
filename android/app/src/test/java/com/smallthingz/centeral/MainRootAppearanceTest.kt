package com.smallthingz.centeral

import androidx.lifecycle.SavedStateHandle
import org.junit.Assert.*
import org.junit.Test

class MainRootAppearanceTest {
    /** Models the memory update, preference notification and disk receipt as separate events. */
    private class Preferences {
        var memory = ThemeMode.System
        var time = 100L
        var writes = 0
        private var pending: (() -> Unit)? = null
        private var durableResult: ((Boolean) -> Unit)? = null
        val store: MainAppearanceStore = MainAppearanceStore({ memory }) { mode, current, complete ->
            check(pending == null && durableResult == null)
            pending = {
                if (!current()) complete(null)
                else {
                    writes++
                    memory = mode
                    preferenceChanged()
                    durableResult = { complete(it) }
                }
            }
        }

        private fun preferenceChanged() = store.externalChange()

        fun owner(saved: SavedStateHandle? = null) = MainRootAppearance(store, { time }, saved)

        fun startWrite() {
            val start = checkNotNull(pending)
            pending = null
            start()
        }

        fun finishWrite(success: Boolean) {
            val complete = checkNotNull(durableResult)
            durableResult = null
            complete(success)
        }

        fun external(mode: ThemeMode) {
            memory = mode
            preferenceChanged()
        }
    }

    @Test
    fun ordinaryNavigationDoesNotArmBackConfirmation() {
        val prefs = Preferences()
        val owner = prefs.owner()
        owner.edit(ThemeMode.Dark)
        repeat(2) {
            assertFalse(owner.leave(fromBack = false))
            assertTrue(owner.dirty)
            assertEquals(ThemeMode.Dark, owner.mode)
            assertNull(owner.backWarning)
            assertEquals("Apply or Undo appearance changes before changing sections, or press Back twice to discard.",
                owner.message)
            assertEquals(0, prefs.writes)
            prefs.time += 100
        }
        assertFalse("Navigation must not count as the first Back", owner.leave())
        assertNotNull(owner.backWarning)
        assertEquals("Press Back again to discard appearance changes.", owner.message)
        prefs.time += 100
        assertTrue("Two subsequent explicit Back presses still confirm discard", owner.leave())
        assertFalse(owner.dirty)
        assertEquals(ThemeMode.System, owner.mode)
        assertEquals(0, prefs.writes)
    }

    @Test
    fun ordinaryNavigationDisarmsAnOlderBackConfirmation() {
        val prefs = Preferences()
        val owner = prefs.owner()
        owner.edit(ThemeMode.Dark)
        assertFalse(owner.leave())
        val firstWarning = checkNotNull(owner.backWarning)
        prefs.time += 100
        assertFalse("Ordinary navigation must not consume an armed Back", owner.leave(fromBack = false))
        assertTrue(owner.dirty)
        assertEquals(ThemeMode.Dark, owner.mode)
        assertNull(owner.backWarning)
        assertEquals("Apply or Undo appearance changes before changing sections, or press Back twice to discard.",
            owner.message)
        prefs.time += 100
        assertFalse("Back after a different navigation attempt must start a fresh pair", owner.leave())
        assertNotSame(firstWarning, checkNotNull(owner.backWarning))
        assertTrue(owner.dirty)
        assertEquals(ThemeMode.Dark, owner.mode)
        prefs.time += 100
        assertTrue(owner.leave())
        assertFalse(owner.dirty)
        assertEquals(ThemeMode.System, owner.mode)
        assertNull(owner.message)
        assertEquals(0, prefs.writes)
    }

    @Test
    fun ordinaryNavigationPreservesCleanAndPendingApplyRules() {
        val prefs = Preferences()
        val owner = prefs.owner()
        assertTrue("Clean destination selection remains immediate", owner.leave(fromBack = false))
        assertNull(owner.message)
        assertNull(owner.backWarning)
        owner.edit(ThemeMode.Dark)
        owner.apply()
        assertTrue(owner.saving)
        assertFalse(owner.leave(fromBack = false))
        assertTrue(owner.saving && owner.dirty)
        assertEquals(ThemeMode.Dark, owner.mode)
        assertNull(owner.message)
        assertNull(owner.backWarning)
        assertEquals(0, prefs.writes)
        prefs.startWrite()
        assertFalse(owner.leave(fromBack = false))
        assertTrue(owner.saving)
        assertNull(owner.message)
        assertNull(owner.backWarning)
        prefs.finishWrite(true)
        assertFalse(owner.saving)
        assertFalse(owner.dirty)
        assertEquals(ThemeMode.Dark, owner.mode)
        assertEquals(1L, owner.successfulApplyRevision)
        assertEquals("Appearance saved.", owner.message)
        assertTrue(owner.leave(fromBack = false))
        assertEquals(1, prefs.writes)
    }


    @Test
    fun backRequiresTwoPressesInTimeOnTheSameRevision() {
        val prefs = Preferences()
        val owner = prefs.owner()
        assertTrue(owner.leave())
        owner.edit(ThemeMode.Dark)
        assertFalse(owner.leave())
        assertNotNull(owner.message)
        prefs.time += 100
        owner.edit(ThemeMode.Light)
        owner.edit(ThemeMode.Dark)
        assertNull(owner.message)
        assertFalse(owner.leave())
        prefs.time += 2_001
        assertFalse(owner.leave())
        assertEquals(ThemeMode.Dark, owner.mode)
        prefs.time += 2_000
        assertTrue(owner.leave())
        assertEquals(ThemeMode.System, owner.mode)
        assertFalse(owner.dirty)
        assertNull(owner.message)
        assertEquals(0, prefs.writes)
    }

    @Test
    fun eachRejectedBackPublishesAFreshCueWithoutChangingTheDraft() {
        val prefs = Preferences()
        val owner = prefs.owner()
        owner.observe {}.use {
            owner.edit(ThemeMode.Dark)
            assertNull(owner.backWarning)
            assertFalse(owner.leave())
            val first = checkNotNull(owner.backWarning)
            val message = owner.message

            prefs.time += 2_001
            assertFalse(owner.leave())
            assertNotSame(first, checkNotNull(owner.backWarning))
            assertEquals(message, owner.message)
            assertEquals(ThemeMode.Dark, owner.mode)
            assertTrue(owner.dirty)
            assertEquals(0, prefs.writes)

            prefs.time += 1
            assertTrue(owner.leave())
            assertNull(owner.backWarning)
            assertNull(owner.message)
            assertEquals(ThemeMode.System, owner.mode)
        }
    }

    @Test
    fun undoReturnsToLatestCommittedAppearanceAndDisarmsBack() {
        val prefs = Preferences()
        val owner = prefs.owner()
        owner.edit(ThemeMode.Dark)
        assertFalse(owner.leave())
        prefs.external(ThemeMode.Light)
        assertTrue(owner.dirty)
        assertEquals(ThemeMode.Dark, owner.mode)
        owner.undo()
        assertEquals(ThemeMode.Light, owner.mode)
        assertFalse(owner.dirty)
        assertNull(owner.message)
        owner.edit(ThemeMode.Dark)
        assertFalse(owner.leave())
        owner.discard()
        assertTrue(owner.leave())
        assertEquals(ThemeMode.Light, owner.mode)
        assertEquals(0, prefs.writes)
    }

    @Test
    fun failedMemoryWriteNeverPublishesAndDoneCanRetry() {
        val prefs = Preferences()
        val owner = prefs.owner()
        owner.edit(ThemeMode.Dark)
        owner.apply()
        owner.apply()
        owner.edit(ThemeMode.Light)
        owner.undo()
        assertTrue(owner.saving)
        assertFalse(owner.leave())
        prefs.startWrite()
        assertEquals(ThemeMode.Dark, prefs.memory)
        val replacement = prefs.owner()
        assertEquals(ThemeMode.System, replacement.mode)
        prefs.finishWrite(false)
        // A delayed notification can still report the attempted in-memory value.
        prefs.store.externalChange()
        assertEquals(ThemeMode.System, replacement.mode)
        assertEquals(ThemeMode.System, prefs.owner().mode)
        assertEquals(ThemeMode.Dark, owner.mode)
        assertTrue(owner.dirty)
        assertFalse(owner.saving)
        assertNotNull(owner.message)
        assertEquals(0L, owner.successfulApplyRevision)

        owner.apply()
        prefs.startWrite()
        assertEquals(ThemeMode.System, replacement.mode)
        prefs.finishWrite(true)
        assertEquals(ThemeMode.Dark, replacement.mode)
        assertEquals(1L, owner.successfulApplyRevision)
        assertEquals(0L, replacement.successfulApplyRevision)
        assertEquals("Appearance saved.", owner.message)
        assertFalse(owner.saving)
        assertFalse(owner.dirty)
        assertTrue(owner.leave())
        assertEquals(2, prefs.writes)
    }

    @Test
    fun discardBeforeDispatchCancelsTheWriteAndRetiresItsFeedback() {
        val prefs = Preferences()
        val owner = prefs.owner()
        owner.edit(ThemeMode.Light)
        owner.apply()
        owner.discard()
        assertFalse(owner.saving)
        assertEquals(ThemeMode.System, owner.mode)
        owner.edit(ThemeMode.Dark)
        owner.apply()
        prefs.startWrite() // Cancelled request checks its generation before touching preferences.
        assertTrue(owner.saving)
        assertNull(owner.message)
        assertEquals(0, prefs.writes)
        assertEquals(0L, owner.successfulApplyRevision)
        prefs.startWrite()
        prefs.finishWrite(true)
        assertFalse(owner.saving)
        assertFalse(owner.dirty)
        assertEquals(ThemeMode.Dark, owner.mode)
        assertEquals(1, prefs.writes)
    }

    @Test
    fun enteredCommitPublishesGloballyWithoutFinishingANewerSave() {
        val prefs = Preferences()
        val owner = prefs.owner()
        val other = prefs.owner()
        owner.edit(ThemeMode.Light)
        owner.apply()
        prefs.startWrite()
        owner.discard()
        owner.edit(ThemeMode.Dark)
        owner.apply()
        prefs.finishWrite(true)
        assertEquals(0L, owner.successfulApplyRevision)
        assertEquals(ThemeMode.Light, other.mode)
        assertTrue(owner.saving)
        assertTrue(owner.dirty)
        assertEquals(ThemeMode.Dark, owner.mode)
        assertNull(owner.message)
        prefs.startWrite()
        prefs.finishWrite(false)
        assertFalse(owner.saving)
        assertTrue(owner.dirty)
        owner.undo()
        assertEquals(ThemeMode.Light, owner.mode)
    }

    @Test
    fun anExternalWriteDuringDoneKeepsTheDraftForReview() {
        val prefs = Preferences()
        val owner = prefs.owner()
        owner.edit(ThemeMode.Dark)
        owner.apply()
        prefs.startWrite()
        prefs.external(ThemeMode.Light)
        prefs.finishWrite(true)
        assertTrue(owner.dirty)
        assertFalse(owner.saving)
        assertEquals(ThemeMode.Dark, owner.mode)
        assertEquals(ThemeMode.Light, prefs.owner().mode)
        owner.undo()
        assertEquals(ThemeMode.Light, owner.mode)
    }

    @Test
    fun backHintExpiresWithTheWindowWhileItsPreviewSurvives() {
        val prefs = Preferences()
        val owner = prefs.owner()
        val first = owner.observe {}
        owner.edit(ThemeMode.Dark)
        assertFalse(owner.leave())
        first.close()
        val replacement = owner.observe {}
        assertNull(owner.message)
        assertEquals(ThemeMode.Dark, owner.mode)
        assertFalse(owner.leave())
        replacement.close()
    }

    @Test
    fun windowInterruptionPreservesTheDraftAndPendingSaveResult() {
        val prefs = Preferences()
        val owner = prefs.owner()
        owner.observe {}.use {
            owner.edit(ThemeMode.Dark)
            assertFalse(owner.leave())
            owner.windowInactive()
            assertNull(owner.message)
            assertNull(owner.backWarning)
            assertTrue(owner.dirty)
            assertEquals(ThemeMode.Dark, owner.mode)
            owner.apply()
            owner.windowInactive()
            assertTrue(owner.saving)
            assertEquals(ThemeMode.Dark, owner.mode)
            prefs.startWrite()
            prefs.finishWrite(false)
            val failure = owner.message
            assertNotNull(failure)
            owner.windowInactive()
            assertEquals(failure, owner.message)
            assertTrue(owner.dirty)
            assertEquals(ThemeMode.Dark, owner.mode)
        }
    }

    @Test
    fun replacementObserverGetsLivePreviewAndTheDurableCompletion() {
        val prefs = Preferences()
        val owner = prefs.owner()
        val first = mutableListOf<ThemeMode>()
        val old = owner.observe { first += owner.mode }
        owner.edit(ThemeMode.Dark)
        val atApply = owner.successfulApplyRevision
        assertEquals(0L, atApply)
        owner.apply()
        old.close()
        val seen = mutableListOf<Triple<ThemeMode, Boolean, Boolean>>()
        val current = owner.observe { seen += Triple(owner.mode, owner.dirty, owner.saving) }
        assertEquals(Triple(ThemeMode.Dark, true, true), seen.single())
        val retiredEvents = first.toList()
        prefs.startWrite()
        prefs.finishWrite(true)
        assertEquals(Triple(ThemeMode.Dark, false, false), seen.last())
        assertEquals(atApply + 1, owner.successfulApplyRevision)
        assertEquals(retiredEvents, first)
        current.close()

        // The next window can compare its saved admission revision on its first notification.
        val revisions = mutableListOf<Long>()
        val next = owner.observe { revisions += owner.successfulApplyRevision }
        assertEquals(listOf(atApply + 1), revisions)
        owner.edit(ThemeMode.Light)
        owner.apply()
        prefs.startWrite()
        assertEquals(atApply + 1, revisions.last())
        prefs.finishWrite(true)
        assertEquals(atApply + 2, revisions.last())
        next.close()
    }

    @Test
    fun restoredDraftRequiresItsBaselineAndNeverReplaysDoneOrBack() {
        val prefs = Preferences()
        val saved = SavedStateHandle()
        fun restored() = SavedStateHandle(saved.keys().associateWith { saved.get<Any?>(it) })
        val first = prefs.owner(saved)
        first.edit(ThemeMode.Dark)
        assertFalse(first.leave())
        val revived = prefs.owner(restored())
        assertEquals(ThemeMode.Dark, revived.mode)
        assertTrue(revived.dirty)
        assertFalse(revived.leave())

        first.apply()
        val beforeReceipt = prefs.owner(restored())
        assertFalse(beforeReceipt.saving)
        assertEquals(ThemeMode.Dark, beforeReceipt.mode)
        val changedPreferences = Preferences()
        changedPreferences.external(ThemeMode.Light)
        val changed = changedPreferences.owner(restored())
        assertFalse(changed.dirty)
        assertFalse(changed.saving)
        assertEquals(ThemeMode.Light, changed.mode)
        assertEquals(0, changedPreferences.writes)
        assertEquals(0, prefs.writes)
    }
}
