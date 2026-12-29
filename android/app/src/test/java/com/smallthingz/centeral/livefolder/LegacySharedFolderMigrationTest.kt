package com.smallthingz.centeral.livefolder

import android.net.Uri
import android.provider.DocumentsContract
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class LegacySharedFolderMigrationTest {
    private val account = "a".repeat(64)
    private val other = "b".repeat(64)
    private val id = "01234567-89ab-cdef-0123-456789abcdef"
    private val tree = DocumentsContract.buildTreeDocumentUri("test.documents", "original")
    private val otherTree = DocumentsContract.buildTreeDocumentUri("test.documents", "other")
    private fun row(write: Boolean, tree: Uri = this.tree) = JSONObject().put("tree", tree.toString())
        .put("name", "Original").put("writable", write).toString()
    private fun plan(write: Boolean, grants: List<LegacySharedFolderMigration.Grant>,
        existing: List<SafExportRecord> = emptyList()) =
        LegacySharedFolderMigration.plan(account, mapOf("$account:$id" to row(write)), grants, existing).single()

    @Test fun exactRetainedReadAndWriteGrantDoesNotRequireAnotherPicker() {
        val grant = LegacySharedFolderMigration.Grant(tree, true, true)
        val ready = plan(true, listOf(grant))
        assertEquals(LegacySharedFolderMigration.Status.Ready, ready.status)
        assertTrue(ready.candidate.previouslyWritable)
        assertTrue(ready.candidate.retainedRead)
        assertTrue(ready.candidate.retainedWrite)
        assertEquals(id.replace("-", ""), ready.candidate.id)
        assertEquals(tree.toString(), ready.candidate.tree)
        // READ-only historic review never silently inherits broader OS WRITE.
        assertFalse(plan(false, listOf(grant)).candidate.retainedWrite)
    }

    @Test fun wrongAccountOrDifferentUriNeverCreateAuthorityAndMissingWriteIsExplicit() {
        val grant = LegacySharedFolderMigration.Grant(tree, true, true)
        assertTrue(LegacySharedFolderMigration.plan(account, mapOf("$other:$id" to row(true)), listOf(grant), emptyList()).isEmpty())
        val missing = plan(true, listOf(LegacySharedFolderMigration.Grant(otherTree, true, true)))
        assertEquals(LegacySharedFolderMigration.Status.NeedReadGrant, missing.status)
        assertFalse(missing.candidate.retainedWrite)
        val readOnly = plan(true, listOf(LegacySharedFolderMigration.Grant(tree, true, false)))
        assertEquals(LegacySharedFolderMigration.Status.Ready, readOnly.status)
        assertTrue(readOnly.candidate.previouslyWritable)
        assertFalse(readOnly.candidate.retainedWrite)
    }

    @Test fun automaticVolumeAndInvalidUriAreNotExplicitSafShares() {
        val volume = JSONObject(row(true)).put("tree", "volume:primary").put("binding", "legacy-binding").put("whole", true).toString()
        val malformed = JSONObject(row(true)).put("tree", "content://test.documents/other/original").toString()
        assertTrue(LegacySharedFolderMigration.plan(account, mapOf("$account:$id" to volume), emptyList(), emptyList()).isEmpty())
        assertTrue(LegacySharedFolderMigration.plan(account, mapOf("$account:$id" to malformed), emptyList(), emptyList()).isEmpty())
    }

    @Test fun existingExactOriginalReservationIsNeverDuplicated() {
        val owner = SafExportOwner(account, 1, other, "shared-folders", "c".repeat(64), "d".repeat(32))
        val root = SafExportRecord(id.replace("-", ""), 1, owner, SafExportResource(owner.app, "resource", "e".repeat(64)),
            tree.toString(), "Original", "f".repeat(32), 1, SafExportPhase.Reserved, null)
        val grant = LegacySharedFolderMigration.Grant(tree, true, true)
        assertEquals(LegacySharedFolderMigration.Status.ExistingRoot, plan(true, listOf(grant), listOf(root)).status)
        assertEquals(LegacySharedFolderMigration.Status.ExistingRoot,
            plan(true, listOf(grant), listOf(root.copy(id = "e".repeat(32)))).status)
        assertEquals(LegacySharedFolderMigration.Status.ExistingConflict,
            plan(true, listOf(grant), listOf(root.copy(tree = otherTree.toString()))).status)
    }

    @Test fun duplicateLegacyRowsDoNotPlanTwoExportsForOneTree() {
        val grant = LegacySharedFolderMigration.Grant(tree, true, true)
        val duplicateId = "11234567-89ab-cdef-0123-456789abcdef"
        val rows = LegacySharedFolderMigration.plan(account, mapOf("$account:$duplicateId" to row(true),
            "$account:$id" to row(false)), listOf(grant), emptyList())
        assertEquals(listOf(LegacySharedFolderMigration.Status.Ready, LegacySharedFolderMigration.Status.ExistingConflict),
            rows.map { it.status })
        assertFalse(rows.first().candidate.retainedWrite)
        assertTrue(rows.last().candidate.retainedWrite)
    }

    @Test fun exactOwnDeviceReadScopeIsAutomaticButDifferentAudienceNeedsReview() {
        val own = LegacySharedFolderMigration.Effective(account,true,false)
        val external = LegacySharedFolderMigration.Effective(other,true,false)
        fun decision(actual: String = account,groups: Int = 0,connected: List<String> = emptyList(),
            current: Boolean = true,prospective: Boolean = true,exact: Boolean = true,
            effective: List<LegacySharedFolderMigration.Effective> = listOf(own)) =
            LegacySharedFolderMigration.sameScope(account,actual,groups,connected,current,prospective,exact,effective)
        assertTrue(decision())
        assertFalse(decision(actual=other))
        assertFalse(decision(groups=1))
        assertFalse(decision(connected=listOf(other)))
        assertFalse(decision(current=false))
        assertFalse(decision(prospective=false))
        assertFalse(decision(exact=false))
        assertFalse(decision(effective=listOf(own,external)))
        assertFalse(decision(effective=listOf(own.copy(write=true))))
        assertFalse(decision(effective=emptyList()))
    }

    @Test fun explicitStoppedOldShareIsNotRepublishedEvenWithRetainedRead() {
        val grant=LegacySharedFolderMigration.Grant(tree,true,true)
        val stopped=LegacySharedFolderMigration.StopKey(account,id.replace("-",""),tree.toString())
        val rows=LegacySharedFolderMigration.plan(account,mapOf("$account:$id" to row(true)),listOf(grant),emptyList(),setOf(stopped))
        assertEquals(LegacySharedFolderMigration.Status.Stopped,rows.single().status)
        val unrelated=stopped.copy(account=other)
        assertEquals(LegacySharedFolderMigration.Status.Ready,
            LegacySharedFolderMigration.plan(account,mapOf("$account:$id" to row(true)),listOf(grant),emptyList(),setOf(unrelated)).single().status)
    }

    @Test fun validOldUnicodeOrMultilineDisplayLabelDoesNotDropExactGrant() {
        val original="é".repeat(150)+"\nfolder"
        val grant=LegacySharedFolderMigration.Grant(tree,true,false)
        val facts=JSONObject(row(false)).put("name",original)
        val result=LegacySharedFolderMigration.plan(account,mapOf("$account:$id" to facts.toString()),listOf(grant),emptyList()).single()
        assertEquals(LegacySharedFolderMigration.Status.Ready,result.status)
        assertEquals(original,result.candidate.originalLabel)
        assertEquals(tree.toString(),result.candidate.tree)
        assertTrue(result.candidate.label.toByteArray(Charsets.UTF_8).size<=255)
        assertFalse(result.candidate.label.any(Char::isISOControl))
        val short="One\nTwo"
        val second=LegacySharedFolderMigration.plan(account,mapOf("$account:$id" to facts.put("name",short).toString()),listOf(grant),emptyList()).single()
        assertEquals(short,second.candidate.originalLabel)
        assertEquals("One�Two",second.candidate.label)
    }

    @Test fun equivalentEncodedRootCannotCreateDuplicateButStillRequiresExactUriGrant() {
        val alternate=Uri.parse("content://test.documents/tree/%6Friginal")
        assertNotEquals(tree,alternate)
        assertEquals(DocumentsContract.getTreeDocumentId(tree),DocumentsContract.getTreeDocumentId(alternate))
        val secondId="21234567-89ab-cdef-0123-456789abcdef"
        val rows=mapOf("$account:$id" to row(false),"$account:$secondId" to row(false,alternate))
        val firstGrant=LegacySharedFolderMigration.Grant(tree,true,false)
        val secondGrant=LegacySharedFolderMigration.Grant(alternate,true,false)
        val planned=LegacySharedFolderMigration.plan(account,rows,listOf(firstGrant,secondGrant),emptyList())
        assertEquals(listOf(LegacySharedFolderMigration.Status.Ready,LegacySharedFolderMigration.Status.ExistingConflict),planned.map { it.status })
        val validSecond=LegacySharedFolderMigration.plan(account,rows,listOf(secondGrant),emptyList())
        assertEquals(listOf(LegacySharedFolderMigration.Status.NeedReadGrant,LegacySharedFolderMigration.Status.Ready),validSecond.map { it.status })
        val onlyAlternate=LegacySharedFolderMigration.plan(account,mapOf("$account:$secondId" to row(false,alternate)),listOf(firstGrant),emptyList())
        assertEquals(LegacySharedFolderMigration.Status.NeedReadGrant,onlyAlternate.single().status)
    }
}
