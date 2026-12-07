package com.smallthingz.centeral

import android.app.Application
import android.view.View
import android.widget.FrameLayout
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import org.robolectric.annotation.LooperMode
import org.robolectric.shadows.ShadowDialog
import smallthingz.ui.components.NativeActionSheet
import smallthingz.ui.components.NativeChip
import smallthingz.ui.components.NativeLabeledTextField

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, qualifiers = "w480dp-h800dp-port-mdpi")
@LooperMode(LooperMode.Mode.PAUSED)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class NativeLocalGroupDialogsTest {
    private val account = "a".repeat(64)
    private val peer = "b".repeat(64)

    @Test
    fun groupNameKeepsSelectionOnThemeChangeAndInterruptedCreationRequiresRefresh() {
        NativeLocalUiFixture(480, 800, 1f).use { fixture ->
            fixture.mount(FrameLayout(fixture.activity))
            var creates = 0
            var refreshes = 0
            var dismissals = 0
            fun CreatePermissionGroupDialog.bind() = bind(account, 7, 11, false, null,
                { assertEquals("Team notes", it); creates++; true }, { refreshes++ }, { dismissals++ })
            val submitted = CreatePermissionGroupDialog(fixture.ui).use { editor ->
                editor.bind()
                val sheet = fixture.activeSheet()
                val input = sheet.nativeLocalDescendants().filterIsInstance<NativeLabeledTextField>().single().editor
                input.setText("Team notes")
                input.setSelection(4)
                fixture.ui.setDark(true)
                val retained = sheet.nativeLocalDescendants().filterIsInstance<NativeLabeledTextField>().single().editor
                assertSame(input, retained)
                assertEquals("Team notes", retained.text.toString())
                assertEquals(4, retained.selectionStart)
                assertTrue(sheet.nativeLocalButton("Create group").performClick())
                assertEquals(1, creates)
                assertFalse(sheet.nativeLocalButton("Creating...").isEnabled)
                assertFalse(sheet.nativeLocalButton("Cancel").isEnabled)
                editor.saveState()
            }
            assertEquals(0, dismissals)

            CreatePermissionGroupDialog(fixture.ui, submitted).use { restored ->
                restored.bind()
                val sheet = fixture.activeSheet()
                val input = sheet.nativeLocalDescendants().filterIsInstance<NativeLabeledTextField>().single().editor
                assertEquals("Team notes", input.text.toString())
                assertFalse(input.isEnabled)
                assertTrue(sheet.nativeLocalActions().none { it.nativeLocalLabel() == "Create group" })
                assertTrue(sheet.nativeLocalParagraphs().any { it.getText().startsWith("Creation could not be confirmed.") })
                assertTrue(sheet.nativeLocalButton("View groups").performClick())
                assertEquals(1, refreshes)
                assertEquals(1, dismissals)
                assertEquals(1, creates)
            }
        }
    }

    @Test
    fun restoredRoleReviewRetainsChoiceButRejectsChangedGroupScope() {
        NativeLocalUiFixture(480, 800, 1f).use { fixture ->
            fixture.mount(FrameLayout(fixture.activity))
            var applied = 0
            var dismissals = 0
            fun snapshot(groupName: String) = JSONObject().put("local_public_key", account)
                .put("people", JSONArray().put(JSONObject().put("public_key", peer)
                    .put("status", "connected").put("display_name", "Mira")))
                .put("groups", JSONArray().put(JSONObject().put("id", "group-a").put("name", groupName)
                    .put("members", JSONArray()
                        .put(JSONObject().put("public_key", account).put("role", "admin"))
                        .put(JSONObject().put("public_key", peer).put("role", "spectator")))
                    .put("resources", JSONArray())))
            fun GroupPermissionsDialog.bind(snapshot: JSONObject) = bind(snapshot, "group-a", account,
                7, 11, false, null, { applied++; true }, {}, { dismissals++ })
            val draft = GroupPermissionsDialog(fixture.ui).use { dialog ->
                dialog.bind(snapshot("Team"))
                val group = fixture.activeSheet()
                val change = group.nativeLocalActions().single { it.contentDescription == "Change access for Mira" }
                assertTrue(change.performClick())
                val review = fixture.activeSheet("Change group access")
                val role = review.nativeLocalDescendants().filterIsInstance<NativeChip>()
                    .single { it.text.startsWith("Read & write") }
                assertTrue(role.performClick())
                assertTrue(role.isChecked)
                assertTrue(review.nativeLocalButton("Apply change").isEnabled)
                dialog.saveState()
            }
            assertEquals(0, dismissals)

            GroupPermissionsDialog(fixture.ui, draft).use { restored ->
                restored.bind(snapshot("Changed team"))
                val review = fixture.activeSheet("Change group access")
                val role = review.nativeLocalDescendants().filterIsInstance<NativeChip>()
                    .single { it.text.startsWith("Read & write") }
                assertTrue(role.isChecked)
                assertTrue(review.nativeLocalParagraphs().any {
                    it.getText() == "This group's people or resources changed. Review the current group before applying."
                })
                val apply = review.nativeLocalButton("Apply change")
                assertFalse(apply.isEnabled)
                assertFalse(apply.performClick())
                assertEquals(0, applied)
            }
        }
    }

    private fun NativeLocalUiFixture.activeSheet(title: String? = null): View {
        repeat(90) {
            val sheet = ShadowDialog.getShownDialogs().filterIsInstance<NativeActionSheet>().lastOrNull { it.isShowing }
            val decor = sheet?.window?.decorView
            if (decor != null) layout(decor)
            advanceFrame()
            if (sheet != null && decor != null && sheet.acceptsContentActions &&
                (title == null || decor.nativeLocalParagraphs().any { it.getText() == title })) return decor
        }
        error("Native group dialog never accepted input for ${title ?: "its first sheet"}")
    }

    private fun View.nativeLocalButton(label: String) =
        nativeLocalActions().single { it.nativeLocalLabel() == label }
}
