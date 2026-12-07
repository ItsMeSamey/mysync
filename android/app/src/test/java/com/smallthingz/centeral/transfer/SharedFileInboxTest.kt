package com.smallthingz.centeral.transfer

import android.content.ClipData
import android.content.Intent
import android.net.Uri
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = android.app.Application::class, manifest = Config.NONE)
class SharedFileInboxTest {
    private val uri = Uri.parse("content://owned.documents/document/one%2Ffile")
    private val original = TransferOwner("a".repeat(64), 7, "b".repeat(64))
    private val recipient = TransferRecipient("c".repeat(64), "d".repeat(64))
    private val eligible = setOf(recipient)
    private fun input() = Intent(Intent.ACTION_SEND).setType("application/octet-stream")
        .putExtra(Intent.EXTRA_STREAM, uri).addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
    private fun binding(owner: TransferOwner = original, token: String? = null): String = JSONObject()
        .put("account", owner.accountId).put("generation", owner.accountGeneration).put("provider", owner.providerGeneration)
        .apply { if (token != null) put("token", token) }.toString()
    private fun claimed(binding: String, id: String) = JSONObject(binding).put("share_claim", id).toString()

    @Test fun oneMatchingContentFileUsesReadOnlyAndIgnoresCaptions() {
        val delivered = input().addFlags(Intent.FLAG_GRANT_WRITE_URI_PERMISSION or Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION or
            Intent.FLAG_GRANT_PREFIX_URI_PERMISSION).putExtra(Intent.EXTRA_TEXT, "https://ignored.invalid/caption")
            .putExtra(Intent.EXTRA_HTML_TEXT, "<img src='https://ignored.invalid/image'>")
        delivered.clipData = ClipData("Shared file", arrayOf("text/plain"),
            ClipData.Item("Ignored caption", "<b>Ignored</b>", null, uri))
        var checks = 0
        val source = SharedFileIntentParser.parse(delivered) { checked -> checks++; assertEquals(uri, checked); true }
        assertEquals(uri, source.uri)
        assertEquals(Intent.FLAG_GRANT_READ_URI_PERMISSION, source.flags)
        assertEquals(1, checks)
        assertFalse(source.toString().contains(uri.toString()))
        val clipOnly = Intent(Intent.ACTION_SEND).setType("text/plain").addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            .also { it.clipData = ClipData.newRawUri("Text file", uri) }
        assertEquals(uri, SharedFileIntentParser.parse(clipOnly) { true }.uri)
    }

    @Test fun malformedMultipleOrNonContentSharesNeverReachGrantCheck() {
        val other = Uri.parse("content://owned.documents/document/other")
        val invalid = listOf(
            Intent(Intent.ACTION_SEND).putExtra(Intent.EXTRA_TEXT, "https://not-a-file.invalid").addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION),
            input().setAction(Intent.ACTION_SEND_MULTIPLE),
            input().putExtra(Intent.EXTRA_STREAM, Intent()),
            input().putExtra(Intent.EXTRA_STREAM, Uri.parse("file:///private/not-shared")),
            input().putExtra(Intent.EXTRA_STREAM, Uri.parse("https://not-a-file.invalid/a")),
            input().putExtra(Intent.EXTRA_STREAM, Uri.parse("content:/missing-authority")),
            input().also { it.clipData = ClipData.newRawUri("Other", other) },
            input().also { it.clipData = ClipData.newRawUri("Files", uri).apply { addItem(ClipData.Item(other)) } },
            input().also { it.clipData = ClipData("Nested", arrayOf("application/octet-stream"), ClipData.Item(null, null, Intent(), uri)) },
            input().setData(other),
            input().setFlags(0),
        )
        for (intent in invalid) {
            var checks = 0
            val failure = assertThrows(IllegalArgumentException::class.java) {
                SharedFileIntentParser.parse(intent) { checks++; true }
            }
            assertEquals(0, checks)
            assertEquals("Share one file with temporary read access. No file was imported.", failure.message)
        }
    }

    @Test fun multipleStreamsMustMatchClipOrderAndDeclareTemporaryReadAccess() {
        val other = Uri.parse("content://owned.documents/document/other")
        val intent = Intent(Intent.ACTION_SEND_MULTIPLE).setType("image/*")
            .putParcelableArrayListExtra(Intent.EXTRA_STREAM, arrayListOf(uri, other))
            .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION)
        val clip = ClipData.newRawUri("Files", uri).apply { addItem(ClipData.Item(other)) }
        intent.clipData = clip
        val parsed = SharedFileIntentParser.parseMultiple(intent)
        assertEquals(listOf(uri, other), parsed.map { it.uri })
        assertTrue(parsed.all { it.flags == Intent.FLAG_GRANT_READ_URI_PERMISSION })
        val unreadable = assertThrows(IllegalArgumentException::class.java) {
            SharedFileIntentParser.parseMultiple(Intent(intent).setFlags(0))
        }
        assertTrue(unreadable.message!!.contains("did not grant read access"))
        intent.clipData = ClipData.newRawUri("Files", other).apply { addItem(ClipData.Item(uri)) }
        assertThrows(IllegalArgumentException::class.java) { SharedFileIntentParser.parseMultiple(intent) }
        intent.clipData = clip
        intent.removeExtra(Intent.EXTRA_STREAM)
        assertEquals(parsed, SharedFileIntentParser.parseMultiple(intent))
        val many = ArrayList((1..64).map { Uri.parse("content://owned.documents/document/file-$it") })
        intent.clipData = null
        intent.putParcelableArrayListExtra(Intent.EXTRA_STREAM, many)
        assertEquals(many, SharedFileIntentParser.parseMultiple(intent).map { it.uri })
    }

    @Test fun missingOrExpiredEffectiveReadAccessIsSanitized() {
        assertThrows(IllegalArgumentException::class.java) { SharedFileIntentParser.parse(input()) { false } }
        val failure = assertThrows(IllegalArgumentException::class.java) {
            SharedFileIntentParser.parse(input()) { throw SecurityException("private provider message $uri") }
        }
        assertFalse(failure.message!!.contains("private provider"))
        assertFalse(failure.message!!.contains(uri.toString()))
        assertNull(failure.cause)
    }

    @Test fun pendingPickerBlocksOtherActivityAndRestoresOnlyOriginalClaim() {
        val inbox = SharedFileInbox()
        val activity = inbox.createOwner(11)
        val other = inbox.createOwner(12)
        val saved = binding()
        val id = inbox.claimPicker(activity, SharePickerKind.Source, saved, original)
        inbox.updatePicker(activity, id, claimed(saved, id))
        assertThrows(IllegalStateException::class.java) { inbox.updatePicker(activity, id, claimed(saved, "foreign-claim")) }
        assertThrows(IllegalStateException::class.java) { inbox.receive(other, SharedFileSource(uri), original) }
        assertTrue(inbox.snapshot(other).busy)
        assertNull(inbox.snapshot(other).slot)
        assertEquals(claimed(saved, id), inbox.snapshot(activity).slot!!.binding)
        assertEquals(activity, inbox.restoreOwner(activity.token, 11))
        assertNull(inbox.restoreOwner(activity.token, 12))
        assertNull(SharedFileInbox().restoreOwner(activity.token, 11))
        assertEquals(claimed(saved, id), inbox.consumePicker(activity, id))
        assertEquals(SharedFilePhase.Dispatching, inbox.snapshot(activity).slot!!.phase)
        assertThrows(IllegalStateException::class.java) { inbox.consumePicker(activity, id) }
        assertFalse(inbox.complete(other, id))
        assertTrue(inbox.complete(activity, id))
        assertFalse(inbox.complete(activity, id))
        assertFalse(inbox.snapshot(other).busy)
        assertThrows(IllegalStateException::class.java) { inbox.claimPicker(activity, SharePickerKind.Source, claimed(saved, id), original) }
    }

    @Test fun destinationPreparationRetainsExactCleanupAfterActivityFinish() {
        val inbox = SharedFileInbox()
        val activity = inbox.createOwner(11)
        val other = inbox.createOwner(12)
        val id = inbox.claimPicker(activity, SharePickerKind.Destination, binding(), original, preparing = true)
        assertFalse(inbox.cancel(activity, id))
        inbox.finalDestroy(activity)
        assertTrue(inbox.snapshot(activity).finishing)
        assertTrue(inbox.snapshot(other).busy)
        val saved = claimed(binding(token = "original-native-reservation"), id)
        inbox.updatePicker(activity, id, saved)
        inbox.updatePicker(activity, id, saved)
        assertThrows(IllegalStateException::class.java) { inbox.updatePicker(activity, id, claimed(binding(token = "replacement-reservation"), id)) }
        assertEquals(saved, inbox.snapshot(activity).slot!!.binding)
        assertThrows(IllegalStateException::class.java) { inbox.consumePicker(activity, id) }
        assertEquals(saved, inbox.consumePicker(activity, id, forCleanup = true))
        assertFalse(inbox.cancel(activity, id))
        assertThrows(IllegalStateException::class.java) { inbox.receive(other, SharedFileSource(uri), original) }
        assertTrue(inbox.complete(activity, id))
        assertFalse(inbox.snapshot(activity).attached)
        assertFalse(inbox.snapshot(other).busy)
    }

    @Test fun pickerBindingCannotMoveToReplacementOwnerAndDriftOnlyAllowsCleanup() {
        val inbox = SharedFileInbox()
        val activity = inbox.createOwner(11)
        val id = inbox.claimPicker(activity, SharePickerKind.Destination, binding(), original, preparing = true)
        val replacement = original.copy(accountGeneration = 8)
        assertThrows(IllegalArgumentException::class.java) { inbox.updatePicker(activity, id, claimed(binding(replacement, "wrong-reservation"), id)) }
        assertEquals(claimed(binding(), id), inbox.snapshot(activity).slot!!.binding)
        inbox.observeTransferOwner(replacement)
        inbox.observeTransferOwner(original)
        assertTrue(inbox.snapshot(activity).slot!!.invalidated)
        assertThrows(IllegalStateException::class.java) { inbox.consumePicker(activity, id) }
        assertEquals(claimed(binding(), id), inbox.consumePicker(activity, id, forCleanup = true))
        assertTrue(inbox.complete(activity, id))
    }

    @Test fun loggedOutShareRequiresExplicitCurrentRecipientAndOneConsumption() {
        val inbox = SharedFileInbox()
        val activity = inbox.createOwner(11)
        val id = inbox.receive(activity, SharedFileSource(uri), null)
        inbox.observeTransferOwner(original)
        assertNull(inbox.snapshot(activity).slot!!.originalOwner)
        assertThrows(IllegalStateException::class.java) { inbox.consumeShare(activity, id, original, eligible) { true } }
        assertThrows(IllegalStateException::class.java) { inbox.selectRecipient(activity, id, original, recipient, emptySet()) }
        inbox.selectRecipient(activity, id, original, recipient, eligible)
        assertThrows(IllegalStateException::class.java) { inbox.consumeShare(activity, id, original, eligible) { false } }
        assertEquals(SharedFilePhase.Pending, inbox.snapshot(activity).slot!!.phase)
        val sent = inbox.consumeShare(activity, id, original, eligible) { true }
        assertEquals(original, sent.owner)
        assertEquals(recipient, sent.recipient)
        assertEquals(Intent.FLAG_GRANT_READ_URI_PERMISSION, sent.source.flags)
        assertThrows(IllegalStateException::class.java) { inbox.consumeShare(activity, id, original, eligible) { true } }
        assertFalse(inbox.cancel(activity, id))
        inbox.finalDestroy(activity)
        assertTrue(inbox.snapshot(activity).busy)
        assertTrue(inbox.complete(activity, id))
        assertFalse(inbox.snapshot(activity).busy)
    }

    @Test fun ownerChangeAndLateGrantCheckCannotRetargetShare() {
        val inbox = SharedFileInbox()
        val activity = inbox.createOwner(11)
        val id = inbox.receive(activity, SharedFileSource(uri), original)
        inbox.selectRecipient(activity, id, original, recipient, eligible)
        val replacement = original.copy(providerGeneration = "d".repeat(64))
        assertThrows(IllegalStateException::class.java) {
            inbox.consumeShare(activity, id, original, eligible) { inbox.observeTransferOwner(replacement); true }
        }
        val invalidatedRevision = inbox.snapshot(activity).revision
        inbox.observeTransferOwner(original)
        inbox.observeTransferOwner(replacement)
        assertEquals(invalidatedRevision, inbox.snapshot(activity).revision)
        assertThrows(IllegalStateException::class.java) { inbox.selectRecipient(activity, id, original, recipient, eligible) }
        assertEquals(original, inbox.snapshot(activity).slot!!.originalOwner)
        assertEquals(SharedFilePhase.Pending, inbox.snapshot(activity).slot!!.phase)
        assertTrue(inbox.cancel(activity, id))
    }

    @Test fun duplicateIntentDoesNotReplaceDraftAndSameUriMayBeExplicitlySharedLater() {
        val inbox = SharedFileInbox()
        val activity = inbox.createOwner(11)
        val other = inbox.createOwner(12)
        val id = inbox.receive(activity, SharedFileSource(uri), original)
        val before = inbox.snapshot(activity).slot
        assertThrows(IllegalStateException::class.java) { inbox.receive(activity, SharedFileSource(uri), original) }
        assertThrows(IllegalStateException::class.java) { inbox.receive(other, SharedFileSource(uri), original) }
        assertEquals(before, inbox.snapshot(activity).slot)
        assertFalse(inbox.cancel(other, id))
        assertTrue(inbox.cancel(activity, id))
        val next = inbox.receive(activity, SharedFileSource(uri), original)
        assertNotEquals(id, next)
        inbox.finalDestroy(activity)
        assertFalse(inbox.snapshot(other).busy)
        assertNull(inbox.restoreOwner(activity.token, 11))
    }

    @Test fun observersSeeOwnStateOnlyAndFailureCannotReplayDispatch() {
        val inbox = SharedFileInbox()
        val activity = inbox.createOwner(11)
        val other = inbox.createOwner(12)
        val own = mutableListOf<SharedFileSnapshot>()
        val foreign = mutableListOf<SharedFileSnapshot>()
        val first = inbox.subscribe(activity) { own += it }
        val second = inbox.subscribe(other) { foreign += it }
        val throwing = inbox.subscribe(activity) { throw IllegalStateException("Owned UI failed") }
        try {
            val initialRevision = inbox.snapshot(activity).revision
            val initialNotifications = own.size
            inbox.observeTransferOwner(original)
            inbox.observeTransferOwner(null)
            assertEquals(initialRevision, inbox.snapshot(activity).revision)
            assertEquals(initialNotifications, own.size)
            val id = inbox.receive(activity, SharedFileSource(uri), original)
            val pendingRevision = inbox.snapshot(activity).revision
            val pendingNotifications = own.size
            inbox.observeTransferOwner(original)
            inbox.observeTransferOwner(original)
            assertEquals(pendingRevision, inbox.snapshot(activity).revision)
            assertEquals(pendingNotifications, own.size)
            inbox.selectRecipient(activity, id, original, recipient, eligible)
            inbox.consumeShare(activity, id, original, eligible) { true }
            assertEquals(SharedFilePhase.Dispatching, own.last().slot!!.phase)
            assertTrue(foreign.last().busy)
            assertTrue(foreign.all { it.slot == null })
            assertTrue(own.zipWithNext().all { (a, b) -> a.revision < b.revision })
            assertThrows(IllegalStateException::class.java) { inbox.consumeShare(activity, id, original, eligible) { true } }
            assertTrue(inbox.complete(activity, id))
        } finally { first.close(); second.close(); throwing.close() }
    }
    @Test fun onlySuccessfulOriginalRetirementSettlesDestinationAndLateUpdatesCannotReviveIt() {
        val inbox = SharedFileInbox()
        val activity = inbox.createOwner(11)
        val value = org.json.JSONObject().put("account", original.accountId)
            .put("generation", original.accountGeneration).put("provider", original.providerGeneration).toString()
        val id = inbox.claimPicker(activity, SharePickerKind.Destination, value, original, preparing = true)
        val before = inbox.snapshot(activity).slot
        assertFalse(inbox.retiredDestination(original, id, TransferRuntimeRetirement(emptyList(), false, true)))
        assertFalse(inbox.retiredDestination(original, id, TransferRuntimeRetirement(emptyList(), true, false)))
        assertFalse(inbox.retiredDestination(original.copy(providerGeneration = "e".repeat(64)), id,
            TransferRuntimeRetirement(emptyList(), true, true)))
        assertEquals(before, inbox.snapshot(activity).slot)
        val joinedWithUnresolvedSession = TransferRuntimeRetirement(listOf("Session cleanup: owned close outcome unknown"), true, true)
        assertTrue(inbox.retiredDestination(original, id, joinedWithUnresolvedSession))
        assertEquals(listOf("Session cleanup: owned close outcome unknown"), joinedWithUnresolvedSession.errors)
        assertNull(inbox.snapshot(activity).slot)
        val replacement = original.copy(providerGeneration = "e".repeat(64))
        val next = inbox.receive(activity, SharedFileSource(uri), replacement)
        assertThrows(IllegalStateException::class.java) {
            inbox.updatePicker(activity, id, org.json.JSONObject(value).put("share_claim", id).put("token", "late-token").toString())
        }
        assertThrows(IllegalStateException::class.java) { inbox.consumePicker(activity, id, forCleanup = true) }
        assertFalse(inbox.retiredDestination(original, id, TransferRuntimeRetirement(emptyList(), true, true)))
        assertEquals(next, inbox.snapshot(activity).slot?.id)
        inbox.cancel(activity, next)
        val source = inbox.claimPicker(activity, SharePickerKind.Source, value, original)
        assertFalse(inbox.retiredDestination(original, id, TransferRuntimeRetirement(emptyList(), true, true)))
        assertEquals(source, inbox.snapshot(activity).slot?.id)
        inbox.cancel(activity, source)
        val sameOwnerNext = inbox.claimPicker(activity, SharePickerKind.Destination, value, original, preparing = true)
        assertEquals(sameOwnerNext, inbox.destinationClaim(original))
        assertFalse(inbox.retiredDestination(original, id, TransferRuntimeRetirement(emptyList(), true, true)))
        assertEquals(sameOwnerNext, inbox.snapshot(activity).slot?.id)
    }

}
