package com.smallthingz.centeral

import android.util.JsonReader
import android.util.JsonToken
import java.io.StringReader
import java.nio.ByteBuffer
import java.security.MessageDigest

/** Mirror the exact dedicated MyFM local transport schema, not a general SDK
 * request. Native StreamV2 separately validates the actual reviewed route. */
internal data class MyFmUploadProfile(
    val maxFileBytes: Long, val maxReceivingBytes: Long,
    val maxOperations: Int, val maxChunkBytes: Int,
) {
    init {
        require(maxFileBytes in 1L..67108864L && maxReceivingBytes == 67108864L &&
            maxOperations == 8 && maxChunkBytes in setOf(8192, 32768, 65503))
    }
}

private fun folderId(value: String): Boolean = value.length in 1..128 &&
    value.all { it in 'a'..'z' || it in 'A'..'Z' || it in '0'..'9' || it == '_' || it == '-' }

internal data class MyFmUploadApproval(
    val account: String, val device: String, val peerAccount: String, val peerDevice: String,
    val app: String, val resource: String, val publicKey: String,
    val export: String, val revision: Long, val profile: MyFmUploadProfile,
) {
    init {
        require(listOf(account, device, peerAccount, peerDevice, publicKey).all { localPermissionHex(it, 64) })
        require(app == "centeral.shared-folders" && resource.length in 1..1024 &&
            folderId(export) && revision > 0)
    }
}

internal data class MyFmUploadGrantFacts(val approval: MyFmUploadApproval, val rootIdentity: String) {
    init { require(localPermissionHex(rootIdentity, 64)) }
}

internal data class MyFmUploadBinding(
    val approval: MyFmUploadApproval, val rootIdentity: String,
    val provider: String, val registrationRevision: String,
    val session: String, val protocol: String,
) {
    init {
        require(localPermissionHex(rootIdentity, 64) && localPermissionHex(provider, 32) && registrationRevision.length in 1..256 &&
            folderId(session) && protocol == MYFM_UPLOAD_PROTOCOL)
    }
}

internal data class MyFmUploadRetirementReceipt(
    val grant: String, val lease: String, val attempt: String,
    val binding: MyFmUploadBinding,
    val admissionStopped: Boolean, val workerJoined: Boolean,
    val stagingRetired: Boolean, val recoveryRequired: Boolean, val recoveryDurable: Boolean,
) {
    init {
        require(listOf(grant, lease, attempt).all { localPermissionHex(it, 64) } &&
            grant != binding.rootIdentity && attempt != grant && attempt != binding.rootIdentity)
    }
}

/** Exact native owner settlement receipt; ordinary class avoids generated
 * copy and diagnostics containing original private tokens. */
internal class MyFmUploadNativeJoinReceipt internal constructor(
    val serial:Long,val serviceInstance:String,val androidGeneration:String,val accountGeneration:Long,
    val fgsNonce:String,val admissionStopped:Boolean,val nativeWorkersJoined:Boolean,
    val allAcksSettled:Boolean,val endpointDetached:Boolean,internal val originalWire:String,
) {
    init {
        require(serial>0 && accountGeneration>0 && localPermissionHex(serviceInstance,32) &&
            localPermissionHex(androidGeneration,64) && localPermissionHex(fgsNonce,64))
        require(!endpointDetached || (admissionStopped && nativeWorkersJoined && allAcksSettled))
    }
    fun fullyJoined()=admissionStopped && nativeWorkersJoined && allAcksSettled && endpointDetached
}
internal class MyFmUploadSessionSettlement internal constructor(
    val attempt:String,val session:String,val grant:String,val rootIdentity:String,
    val lease:String?,val ackDigest:String?,val recoveryRequired:Boolean,val nativeWorkersJoined:Boolean,
    internal val originalWire:String,
) {
    init {
        require(listOf(attempt,grant,rootIdentity).all{localPermissionHex(it,64)} &&
            setOf(attempt,grant,rootIdentity).size==3 && folderId(session) &&
            (lease==null || localPermissionHex(lease,64)) &&
            (ackDigest==null || localPermissionHex(ackDigest,64)) && nativeWorkersJoined)
        require(lease==null || ackDigest!=null)
        require(!recoveryRequired || ackDigest!=null)
    }
}

internal object MyFmUploadWire {
    private fun read(reader: JsonReader, depth: Int): Map<String, Any?> {
        require(depth <= 8)
        val result = LinkedHashMap<String, Any?>()
        reader.beginObject()
        while (reader.hasNext()) {
            val key = reader.nextName()
            require(key !in result && result.size < 32)
            result[key] = when (reader.peek()) {
                JsonToken.BEGIN_OBJECT -> read(reader, depth + 1)
                JsonToken.STRING -> reader.nextString()
                JsonToken.NUMBER -> reader.nextString().let { raw ->
                    raw.toLong().also { require(it.toString() == raw) }
                }
                JsonToken.BOOLEAN -> reader.nextBoolean()
                JsonToken.NULL -> { reader.nextNull(); null }
                else -> error("Invalid typed folder object")
            }
        }
        reader.endObject()
        return result
    }
    private fun decode(bytes: ByteArray): Map<String, Any?> {
        require(bytes.size in 1..8192)
        return JsonReader(StringReader(bytes.decodeToString(throwOnInvalidSequence = true))).use { reader ->
            reader.isLenient = false
            val result = read(reader, 0)
            require(reader.peek() == JsonToken.END_DOCUMENT)
            result
        }
    }
    private fun Map<String, Any?>.exact(vararg fields: String) { require(keys == fields.toSet()) }
    private fun Map<String, Any?>.text(field: String) = get(field) as? String ?: error("Invalid typed folder identity")
    private fun Map<String, Any?>.number(field: String) = get(field) as? Long ?: error("Invalid typed folder number")
    private fun Map<String, Any?>.flag(field: String) = get(field) as? Boolean ?: error("Invalid typed folder flag")
    @Suppress("UNCHECKED_CAST")
    private fun Map<String, Any?>.obj(field: String) = get(field) as? Map<String, Any?> ?: error("Invalid typed folder object")
    private fun Long.intExact(): Int { require(this in 0..Int.MAX_VALUE); return toInt() }
    private val approvalFields = arrayOf("account", "device", "peer_account", "peer_device", "app",
        "resource", "public_key", "export", "revision", "profile")
    private fun approval(o: Map<String, Any?>, checkFields: Boolean = true): MyFmUploadApproval {
        if (checkFields) o.exact(*approvalFields)
        val p = o.obj("profile")
        p.exact("kind", "limits")
        require(p.text("kind") == "stream_v2")
        val l = p.obj("limits")
        l.exact("max_file_bytes", "max_receiving_bytes", "max_operations", "max_chunk_bytes")
        return MyFmUploadApproval(o.text("account"), o.text("device"), o.text("peer_account"), o.text("peer_device"),
            o.text("app"), o.text("resource"), o.text("public_key"), o.text("export"), o.number("revision"),
            MyFmUploadProfile(l.number("max_file_bytes"), l.number("max_receiving_bytes"),
                l.number("max_operations").intExact(), l.number("max_chunk_bytes").intExact()))
    }
    /** Native-owned roster review observation; token is retained in the
     * private target object, never shown or exported to MyFM. */
    fun reviewedTargets(bytes: ByteArray): List<MyFmUploadReviewTargetFacts> {
        require(bytes.size in 2..262144)
        return JsonReader(StringReader(bytes.decodeToString(throwOnInvalidSequence = true))).use { reader ->
            reader.isLenient = false
            val targets = ArrayList<MyFmUploadReviewTargetFacts>()
            reader.beginArray()
            while (reader.hasNext()) {
                require(targets.size < 256)
                val o = read(reader, 0)
                o.exact("account", "device", "label", "review_token")
                targets.add(MyFmUploadReviewTargetFacts(o.text("account"), o.text("device"), o.text("label"), o.text("review_token")))
            }
            reader.endArray()
            require(reader.peek() == JsonToken.END_DOCUMENT &&
                targets.map { it.device }.distinct().size == targets.size &&
                targets.map { it.reviewToken }.distinct().size == targets.size)
            targets
        }
    }

    /** Dedicated own-peer native review output. No root identity exists until
     * actual MyFM local review; this strict shape cannot be a runtime grant. */
    fun reviewRequest(bytes: ByteArray): MyFmUploadApproval = approval(decode(bytes)).also {
        require(it.peerAccount == it.account && it.device != it.peerDevice)
    }

    private fun reviewJson(value: MyFmUploadApproval): org.json.JSONObject {
        require(value.peerAccount == value.account && value.device != value.peerDevice)
        return org.json.JSONObject().put("account", value.account).put("device", value.device)
            .put("peer_account", value.peerAccount).put("peer_device", value.peerDevice)
            .put("app", value.app).put("resource", value.resource).put("public_key", value.publicKey)
            .put("export", value.export).put("revision", value.revision)
            .put("profile",profileJson(value.profile))
    }

    private fun profileJson(profile:MyFmUploadProfile)=org.json.JSONObject().put("kind","stream_v2")
        .put("limits",org.json.JSONObject().put("max_file_bytes",profile.maxFileBytes)
            .put("max_receiving_bytes",profile.maxReceivingBytes).put("max_operations",profile.maxOperations)
            .put("max_chunk_bytes",profile.maxChunkBytes))
    fun profileForNative(profile:MyFmUploadProfile):String=profileJson(profile).toString()
    private fun observedJson(value:MyFmUploadObservedRoot):org.json.JSONObject {
        val principal=value.endpoint.principal
        require(principal.packageName==MYFM_UPLOAD_PACKAGE && principal.uid>0 &&
            principal.signerSha256==setOf(MYFM_UPLOAD_SIGNER_SHA256))
        return org.json.JSONObject().put("draft",value.expected.draft).put("grant",value.expected.grant)
            .put("approval",reviewJson(value.actual.approval)).put("root_identity",value.actual.rootIdentity)
            .put("package",principal.packageName).put("signer",MYFM_UPLOAD_SIGNER_SHA256).put("uid",principal.uid)
            .put("install_epoch",value.endpoint.installEpoch)
    }
    fun observedForNative(value:MyFmUploadObservedRoot):String=observedJson(value).toString()
    fun observedListForNative(values:List<MyFmUploadObservedRoot>):String {
        require(values.size<=16 && values.map{it.expected.draft}.distinct().size==values.size)
        return org.json.JSONArray().also{array->values.forEach{array.put(observedJson(it))}}.toString()
    }
    fun ownerJoinReceipt(raw:String):MyFmUploadNativeJoinReceipt {
        val o=decode(raw.encodeToByteArray())
        o.exact("owner_attempt_serial","service_instance","android_generation","account_generation","fgs_nonce",
            "admission_stopped","native_workers_joined","all_acks_settled","endpoint_detached")
        return MyFmUploadNativeJoinReceipt(o.number("owner_attempt_serial"),o.text("service_instance"),
            o.text("android_generation"),o.number("account_generation"),o.text("fgs_nonce"),o.flag("admission_stopped"),
            o.flag("native_workers_joined"),o.flag("all_acks_settled"),o.flag("endpoint_detached"),raw)
    }
    fun sessionSettlement(raw:String):MyFmUploadSessionSettlement? {
        if(raw=="null")return null
        val o=decode(raw.encodeToByteArray())
        o.exact("attempt","session","grant","root_identity","lease","ack_digest","recovery_required","native_workers_joined")
        fun nullable(key:String):String?=if(o[key]==null)null else o.text(key)
        return MyFmUploadSessionSettlement(o.text("attempt"),o.text("session"),o.text("grant"),o.text("root_identity"),
            nullable("lease"),nullable("ack_digest"),o.flag("recovery_required"),o.flag("native_workers_joined"),raw)
    }
    fun nativeEvent(raw:ByteArray):MyFmUploadHostEvent? {
        if(raw.isEmpty())return null
        require(raw.size<=262145)
        val b=ByteBuffer.wrap(raw)
        fun take(n:Int):ByteArray {require(n>=0 && n<=b.remaining());return ByteArray(n).also{b.get(it)}}
        fun hex32():String=take(32).joinToString(""){(it.toInt() and 255).toString(16).padStart(2,'0')}
        val result=when(b.get().toInt()){
            1->{val attempt=hex32();val grant=hex32();val size=b.int
                require(size in 1..8192)
                MyFmUploadHostEvent.Open(attempt,grant,take(size))}
            2->{val attempt=hex32();val request=b.long;val sequence=b.long;val fingerprint=hex32()
                val metadata=b.int;val chunk=b.int
                require(request>0 && sequence>0 && metadata in 1..8192 && chunk in 0..65503)
                val command=take(metadata)
                MyFmUploadHostEvent.Work(attempt,MyFmNativeUploadCommand(request,sequence,fingerprint,command,
                    if(chunk==0)null else take(chunk)))}
            3->MyFmUploadHostEvent.Retire(hex32())
            4->MyFmUploadHostEvent.RetireSetup(hex32())
            5->MyFmUploadHostEvent.Observe(observationWork(take(b.remaining())))
            else->error("Invalid native original event")
        }
        require(!b.hasRemaining())
        return result
    }

    fun reviewRequestBytes(value: MyFmUploadApproval): ByteArray =
        reviewJson(value).toString().encodeToByteArray().also { check(reviewRequest(it) == value) }

    /** Exact registration-only receipt from native persistent publication
     * owner, never accepted as a caller-supplied authorization. */
    fun registrationReceipt(bytes: ByteArray): MyFmUploadRegistrationReceipt {
        val o = decode(bytes)
        o.exact("draft", "grant", "root_identity", "approval", "published")
        val approved = approval(o.obj("approval")).also {
            require(it.peerAccount == it.account && it.device != it.peerDevice)
        }
        return MyFmUploadRegistrationReceipt(o.text("draft"), o.text("grant"), o.text("root_identity"),
            approved, o.flag("published"))
    }

    fun registrationReceiptBytes(value: MyFmUploadRegistrationReceipt): ByteArray =
        org.json.JSONObject().put("draft", value.draft).put("grant", value.grant)
            .put("root_identity", value.rootIdentity).put("approval", reviewJson(value.approval))
            .put("published", value.published).toString().encodeToByteArray()
            .also { check(registrationReceipt(it) == value) }

    fun withdrawalReceipt(bytes:ByteArray):MyFmUploadWithdrawalReceipt {
        val o=decode(bytes)
        o.exact("draft","grant","root_identity","approval","offer_withdrawn","native_admission_stopped","native_sessions_joined")
        val approved=approval(o.obj("approval")).also{require(it.peerAccount==it.account && it.device!=it.peerDevice)}
        return MyFmUploadWithdrawalReceipt(o.text("draft"),o.text("grant"),o.text("root_identity"),approved,
            o.flag("offer_withdrawn"),o.flag("native_admission_stopped"),o.flag("native_sessions_joined"))
    }
    fun withdrawalReceiptBytes(value:MyFmUploadWithdrawalReceipt):ByteArray =
        org.json.JSONObject().put("draft",value.draft).put("grant",value.grant)
            .put("root_identity",value.rootIdentity).put("approval",reviewJson(value.approval))
            .put("offer_withdrawn",value.offerWithdrawn).put("native_admission_stopped",value.nativeAdmissionStopped)
            .put("native_sessions_joined",value.nativeSessionsJoined).toString().encodeToByteArray()
            .also{check(withdrawalReceipt(it)==value)}

    /** Exact private native retained observation DTO. Root expectation list
     * is bounded and no raw path/peer/generic request accepted. */
    fun observationWork(bytes:ByteArray):MyFmUploadObservationWork {
        require(bytes.size in 1..131072)
        return JsonReader(StringReader(bytes.decodeToString(throwOnInvalidSequence=true))).use { reader ->
            reader.isLenient=false
            var ticket:String?=null
            var kind:MyFmUploadObservationKind?=null
            var roots:List<MyFmUploadRootExpectation>?=null
            val fields=HashSet<String>()
            reader.beginObject()
            while(reader.hasNext()){
                val field=reader.nextName()
                require(fields.add(field))
                when(field){
                    "ticket" -> {require(reader.peek()==JsonToken.STRING);ticket=reader.nextString()}
                    "kind" -> {
                        require(reader.peek()==JsonToken.STRING)
                        kind=when(reader.nextString()){
                            "discovery"->MyFmUploadObservationKind.Discovery
                            "requested"->MyFmUploadObservationKind.Requested
                            else->error("Unsupported original folder observation")
                        }
                    }
                    "roots" -> {
                        val values=ArrayList<MyFmUploadRootExpectation>()
                        reader.beginArray()
                        while(reader.hasNext()){
                            require(values.size<16)
                            val o=read(reader,1)
                            o.exact("draft","grant","approval","root_identity")
                            values.add(MyFmUploadRootExpectation(o.text("draft"),o.text("grant"),
                                approval(o.obj("approval")),o.text("root_identity")))
                        }
                        reader.endArray();roots=values
                    }
                    else->error("Unsupported original folder observation")
                }
            }
            reader.endObject()
            require(fields==setOf("ticket","kind","roots") && reader.peek()==JsonToken.END_DOCUMENT)
            MyFmUploadObservationWork(checkNotNull(ticket),checkNotNull(kind),checkNotNull(roots))
        }
    }

    fun grantFacts(bytes: ByteArray): MyFmUploadGrantFacts {
        val o = decode(bytes)
        o.exact(*approvalFields, "root_identity")
        return MyFmUploadGrantFacts(approval(o, false), o.text("root_identity"))
    }
    private fun binding(o: Map<String, Any?>): MyFmUploadBinding {
        o.exact(*approvalFields, "provider", "registration_revision", "session", "protocol", "root_identity")
        return MyFmUploadBinding(approval(o, false), o.text("root_identity"), o.text("provider"),
            o.text("registration_revision"), o.text("session"), o.text("protocol"))
    }
    fun binding(bytes: ByteArray): MyFmUploadBinding = binding(decode(bytes))

    // Exact native/MyFM domain, original SDK request id (not local Binder seq).
    fun fingerprint(requestId: Long, command: ByteArray, chunk: ByteArray?): String {
        require(requestId > 0 && command.size in 1..8192 && (chunk == null || chunk.size in 1..65503))
        val digest = MessageDigest.getInstance("SHA-256")
        fun number(value: Long) = ByteBuffer.allocate(8).putLong(value).array()
        digest.update("centeral-myfm-original-upload-command-v1".encodeToByteArray())
        digest.update(number(requestId))
        digest.update(number(command.size.toLong())); digest.update(command)
        digest.update(number(chunk?.size?.toLong() ?: 0L))
        if (chunk != null) digest.update(chunk)
        return digest.digest().joinToString("") { (it.toInt() and 255).toString(16).padStart(2, '0') }
    }

    fun retirement(bytes: ByteArray): MyFmUploadRetirementReceipt {
        val o = decode(bytes)
        o.exact("grant", "lease", "attempt", "binding", "admission_stopped", "worker_joined",
            "staging_retired", "recovery_required", "recovery_durable")
        return MyFmUploadRetirementReceipt(o.text("grant"), o.text("lease"), o.text("attempt"), binding(o.obj("binding")),
            o.flag("admission_stopped"), o.flag("worker_joined"), o.flag("staging_retired"),
            o.flag("recovery_required"), o.flag("recovery_durable"))
    }
}
