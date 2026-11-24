package com.smallthingz.centeral

import android.content.Context
import android.util.AtomicFile
import com.smallthingz.centeral.transfer.syncPrivateDirectory
import com.smallthingz.centeral.transfer.transferPrivateRoot
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.io.ByteArrayOutputStream
import java.nio.file.Files
import java.nio.file.LinkOption
import java.nio.file.NoSuchFileException
import java.nio.file.attribute.BasicFileAttributes

/** App-private, excluded-from-backup permission journal; no resource or session data is deleted. */
internal class LocalIntegrationStore(
    context: Context,
    private val syncDirectory: (File) -> Unit = ::syncPrivateDirectory,
) : LocalPermissionPersistence {
    private val file = AtomicFile(File(transferPrivateRoot(context), "local-integration-permissions-v1.json"))

    override fun load(): LocalPermissionState {
        if (provenAbsent(file.baseFile) && provenAbsent(File(file.baseFile.path + ".bak"))) {
            check(provenAbsent(File(file.baseFile.path + ".new"))) { "An unfinished initial permission save needs recovery." }
            return LocalPermissionState()
        }
        val bytes =
            file.openRead().use { input ->
                val bytes = ByteArrayOutputStream()
                val buffer = ByteArray(8192)
                while (true) {
                    val count = input.read(buffer)
                    if (count < 0) break
                    check(bytes.size() + count <= LOCAL_PERMISSION_MAX_BYTES) { "Integration permissions exceed the supported size." }
                    bytes.write(buffer, 0, count)
                }
                bytes.toByteArray()
            }
        val text = Charsets.UTF_8.newDecoder().onMalformedInput(java.nio.charset.CodingErrorAction.REPORT)
            .onUnmappableCharacter(java.nio.charset.CodingErrorAction.REPORT).decode(java.nio.ByteBuffer.wrap(bytes)).toString()
        return LocalPermissionCodec.decode(text)
    }

    override fun save(state: LocalPermissionState) {
        val bytes = LocalPermissionCodec.encode(state).toByteArray(Charsets.UTF_8)
        check(bytes.size <= LOCAL_PERMISSION_MAX_BYTES) { "Integration permissions exceed the supported size." }
        val stream = file.startWrite()
        try {
            stream.write(bytes)
            stream.fd.sync()
            file.finishWrite(stream)
        } catch (failure: Exception) {
            file.failWrite(stream)
            throw failure
        }
        // finishWrite has committed the base and may have removed its backup. A later
        // directory-sync error is unconfirmed durability, not an abortable AtomicFile write.
        syncDirectory(checkNotNull(file.baseFile.parentFile))
        // Android's AtomicFile can report rename failure by logging. Verify the actual saved value.
        check(load() == state) { "Integration permission save was not confirmed. Reopen and review its status." }
    }
}

private fun provenAbsent(file: File): Boolean = try {
    Files.readAttributes(file.toPath(), BasicFileAttributes::class.java, LinkOption.NOFOLLOW_LINKS)
    false
} catch (_: NoSuchFileException) {
    true
}

private const val LOCAL_PERMISSION_MAX_BYTES = 4 * 1024 * 1024

internal object LocalPermissionCodec {
    fun encode(state: LocalPermissionState): String {
        state.validate()
        return JSONObject().put("version", 4).put("next_revision", state.nextRevision)
            .put("entries", JSONArray(state.entries.map { entry ->
                JSONObject().put("policy", policy(entry.policy)).put("pending", entry.pending)
                    .put("applied_provider_generation", entry.appliedProviderGeneration ?: JSONObject.NULL)
                    .put("before_connection_reduction", entry.beforeConnectionReduction?.let(::policy) ?: JSONObject.NULL)
            })).put("requests", JSONArray(state.requests.map { request ->
                JSONObject().put("principal", principal(request.principal)).put("account_id", request.accountId)
                    .put("operation", request.operation)
                    .put("requested_connections", JSONArray(request.requestedConnections.map { it.json() }))
                    .put("requested_publications", JSONArray(request.requestedPublications.map { it.json() }))
            })).toString()
    }

    fun decode(text: String): LocalPermissionState {
        val root = JSONObject(text).keysExactly("version", "next_revision", "entries", "requests")
        val version = root.exactLong("version")
        check(version in 1L..4L) { "Unsupported integration permission version." }
        val entries = root.getJSONArray("entries").objects().map { row ->
            val fields = arrayOf("policy", "pending", "applied_provider_generation")
            row.keysExactly(*(if (version == 4L) fields + "before_connection_reduction" else fields))
            val generation = row.get("applied_provider_generation").let { if (it == JSONObject.NULL) null else it as? String ?: error("Invalid Provider generation") }
            val beforeReduction = if (version == 4L && !row.isNull("before_connection_reduction"))
                parsePolicy(row.getJSONObject("before_connection_reduction")) else null
            LocalGrantEntry(parsePolicy(row.getJSONObject("policy")), row.exactBoolean("pending"), generation, beforeReduction)
        }
        val requests = root.getJSONArray("requests").objects().map { row ->
            if (version == 1L) row.keysExactly("principal", "account_id", "operation")
            else row.keysExactly("principal", "account_id", "operation", "requested_connections", "requested_publications")
            LocalAccessRequest(parsePrincipal(row.getJSONObject("principal")), row.exactString("account_id"), row.exactString("operation"),
                if (version == 1L) emptyList() else row.getJSONArray("requested_connections").objects().map { LocalConnectionRule.parse(it) },
                if (version == 1L) emptyList() else row.getJSONArray("requested_publications").objects().map { LocalPublicationRule.parse(it) })
        }
        return LocalPermissionState(root.exactLong("next_revision"), entries, requests).also { it.validate() }
    }

    /** Internal native sidecar. Never parsed from ContentProvider extras. */
    fun policy(value: LocalIntegrationGrant): JSONObject = JSONObject()
        .put("schema_version", value.schemaVersion).put("package_name", value.principal.packageName).put("uid", value.principal.uid)
        .put("signer_sha256", JSONArray(value.principal.signerSha256.sorted())).put("account_id", value.accountId)
        .put("revision", value.revision).put("status", if (value.revoked) "revoked" else "active")
        .put("scopes", JSONArray(value.scopes.map { it.wire }.sorted())).put("resources", JSONArray(value.resources.map { resource ->
            JSONObject().put("resource_id", resource.resourceId).put("expected_public_key", resource.expectedPublicKey)
                .put("read", resource.read).put("write", resource.write).put("share", resource.share)
        })).apply {
            if (value.schemaVersion >= 2) {
                put("connection_rules", JSONArray(value.connectionRules.map { it.json() }))
                put("publication_rules", JSONArray(value.publicationRules.map { it.json() }))
            }
            if (value.schemaVersion == 3) put("sharing_approvals", JSONArray(value.sharingApprovals.map { it.json() }))
        }

    private fun parsePolicy(row: JSONObject): LocalIntegrationGrant {
        val version = row.exactLong("schema_version")
        check(version in 1L..3L)
        val fields = arrayOf("schema_version", "package_name", "uid", "signer_sha256", "account_id", "revision", "status", "scopes", "resources")
        val connectionFields = if (version == 1L) fields else fields + arrayOf("connection_rules", "publication_rules")
        row.keysExactly(*(if (version == 3L || row.has("sharing_approvals")) connectionFields + "sharing_approvals" else connectionFields))
        val principal = LocalPackagePrincipal(row.exactString("package_name"), row.exactUid(), row.getJSONArray("signer_sha256").uniqueStrings())
        val revoked = when (row.exactString("status")) { "active" -> false; "revoked" -> true; else -> error("Unknown permission status") }
        val scopes = row.getJSONArray("scopes").uniqueStrings().map { wire ->
            LocalIntegrationScope.entries.singleOrNull { it.wire == wire } ?: error("Unknown integration permission scope")
        }.toSet()
        val resources = row.getJSONArray("resources").objects().map { resource ->
            resource.keysExactly("resource_id", "expected_public_key", "read", "write", "share")
            LocalResourceGrant(resource.exactString("resource_id"), resource.exactString("expected_public_key"),
                resource.exactBoolean("read"), resource.exactBoolean("write"), resource.exactBoolean("share"))
        }
        return LocalIntegrationGrant(principal, row.exactString("account_id"), row.exactLong("revision"), revoked, scopes, resources,
            if (version == 1L) emptyList() else row.getJSONArray("connection_rules").objects().map { LocalConnectionRule.parse(it) },
            if (version == 1L) emptyList() else row.getJSONArray("publication_rules").objects().map { LocalPublicationRule.parse(it) }, version.toInt(),
            if (!row.has("sharing_approvals")) emptyList() else row.getJSONArray("sharing_approvals").objects().map { LocalSharingApproval.parse(it) })
    }

    private fun principal(value: LocalPackagePrincipal): JSONObject = JSONObject().put("package_name", value.packageName)
        .put("uid", value.uid).put("signer_sha256", JSONArray(value.signerSha256.sorted()))

    private fun parsePrincipal(row: JSONObject): LocalPackagePrincipal {
        row.keysExactly("package_name", "uid", "signer_sha256")
        return LocalPackagePrincipal(row.exactString("package_name"), row.exactUid(), row.getJSONArray("signer_sha256").uniqueStrings())
    }
}

private fun JSONObject.keysExactly(vararg expected: String): JSONObject {
    check(keys().asSequence().toSet() == expected.toSet()) { "Unknown or missing permission field" }
    return this
}
private fun JSONObject.exactString(name: String): String = get(name) as? String ?: error("Invalid permission string")
private fun JSONObject.exactBoolean(name: String): Boolean = get(name) as? Boolean ?: error("Invalid permission flag")
private fun JSONObject.exactLong(name: String): Long = when (val value = get(name)) {
    is Long -> value
    is Int -> value.toLong()
    else -> error("Invalid permission revision")
}
private fun JSONObject.exactUid(): Int = exactLong("uid").also { require(it in 0..Int.MAX_VALUE.toLong()) }.toInt()
private fun JSONArray.objects(): List<JSONObject> = (0 until length()).map { getJSONObject(it) }
private fun JSONArray.uniqueStrings(): Set<String> = (0 until length()).map { get(it) as? String ?: error("Invalid permission list value") }
    .also { require(it.distinct().size == it.size) }.toSet()
