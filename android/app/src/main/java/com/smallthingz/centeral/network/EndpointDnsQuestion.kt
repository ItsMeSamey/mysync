package com.smallthingz.centeral.network

/** Bounded raw-message correlation for the ordinary upstream, not a recursive resolver.
 * Every account's reserved namespace stays local, including malformed identity labels. */
internal class EndpointDnsQuestion private constructor(
    private val original: ByteArray,
    private val id: Int,
    private val key: Key,
    val deviceNamespace: Boolean,
) {
    private data class Key(val labels: List<List<Int>>, val type: Int, val dnsClass: Int)
    companion object {
        const val MAX_MESSAGE = 4096
        const val MAX_SYSTEM_PROXY_ANSWER = 8192
        private val reserved = listOf("centeral", "internal").map { label -> label.map { it.code } }
        fun ordinary(bytes: ByteArray): EndpointDnsQuestion {
            return parse(bytes).also {
                require(!it.deviceNamespace) { "Device names must use the original local Endpoint authority" }
            }
        }
        fun parse(bytes: ByteArray): EndpointDnsQuestion {
            require(bytes.size in 12..MAX_MESSAGE) { "Unsupported DNS query size" }
            val reader = Reader(bytes)
            val id = reader.u16()
            val flags = reader.u16()
            require(flags and 0xf80f == 0 && flags and 0x0040 == 0) { "A standard DNS question is required" }
            require(reader.u16() == 1 && reader.u16() == 0 && reader.u16() == 0)
            val additional = reader.u16()
            require(additional in 0..1)
            val key = reader.question()
            require(key.dnsClass == 1 && key.type != 0)
            if (additional == 1) {
                require(reader.name().isEmpty() && reader.u16() == 41)
                reader.u16() // EDNS advertised payload size; the actual message bound remains fixed.
                val ttl = reader.u32()
                require((ttl ushr 16) and 0xffL == 0L) { "Unsupported EDNS version" }
                reader.skip(reader.u16())
            }
            require(reader.at == bytes.size) { "Trailing DNS query data" }
            return EndpointDnsQuestion(bytes.copyOf(), id, key, key.labels.takeLast(2) == reserved)
        }
    }
    fun bytes(): ByteArray = original.copyOf()
    fun checkedAnswer(answer: ByteArray, rcode: Int): ByteArray = checkedAnswer(answer, rcode, MAX_MESSAGE)

    fun checkedSystemProxyAnswer(answer: ByteArray, rcode: Int): ByteArray = checkedAnswer(answer, rcode, MAX_SYSTEM_PROXY_ANSWER)

    private fun checkedAnswer(answer: ByteArray, rcode: Int, maximum: Int): ByteArray {
        require(answer.size in 12..maximum && rcode in 0..15) { "Unsupported DNS response size or code" }
        val reader = Reader(answer)
        require(reader.u16() == id) { "DNS response transaction changed" }
        val flags = reader.u16()
        require(flags and 0x8000 != 0 && flags and 0x7800 == 0 && flags and 0x000f == rcode)
        require(reader.u16() == 1)
        val records = reader.u16() + reader.u16() + reader.u16()
        require(records <= (answer.size - reader.at) / 11)
        require(reader.question() == key) { "DNS response question changed" }
        repeat(records) {
            reader.name(readLabels = false)
            reader.u16(); reader.u16(); reader.u32()
            reader.skip(reader.u16())
        }
        require(reader.at == answer.size) { "Malformed DNS response records" }
        return answer.copyOf() // Preserve the platform's records, flags and response code.
    }
    private class Reader(private val bytes: ByteArray) {
        var at = 0
        // One visited table per DNS message, shared by the bounded name walks.
        private val visited = IntArray(bytes.size)
        private var walk = 0
        fun u16(): Int {
            require(at + 2 <= bytes.size)
            return ((bytes[at++].toInt() and 255) shl 8) or (bytes[at++].toInt() and 255)
        }
        fun u32(): Long = (u16().toLong() shl 16) or u16().toLong()
        fun skip(length: Int) { require(length >= 0 && length <= bytes.size - at); at += length }
        fun question() = Key(name(), u16(), u16())
        fun name(readLabels: Boolean = true): List<List<Int>> {
            var cursor = at
            var end: Int? = null
            var length = 1
            val labels = mutableListOf<List<Int>>()
            val nameWalk = ++walk
            repeat(128) {
                require(cursor < bytes.size && visited[cursor] != nameWalk)
                visited[cursor] = nameWalk
                val size = bytes[cursor].toInt() and 255
                if (size and 0xc0 == 0xc0) {
                    require(cursor + 1 < bytes.size)
                    val target = ((size and 63) shl 8) or (bytes[cursor + 1].toInt() and 255)
                    require(target < cursor) { "Invalid DNS compression pointer" }
                    if (end == null) end = cursor + 2
                    cursor = target
                } else {
                    require(size <= 63)
                    cursor++
                    if (size == 0) { at = end ?: cursor; return labels }
                    length += size + 1
                    require(length <= 255 && size <= bytes.size - cursor)
                    if (readLabels) labels.add((cursor until cursor + size).map { position ->
                        val byte = bytes[position].toInt() and 255
                        if (byte in 65..90) byte + 32 else byte
                    })
                    cursor += size
                }
            }
            error("DNS name exceeded its parsing bound")
        }
    }
}
