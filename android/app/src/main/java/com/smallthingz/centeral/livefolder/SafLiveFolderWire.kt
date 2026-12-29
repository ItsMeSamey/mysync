package com.smallthingz.centeral.livefolder

import org.json.JSONArray
import org.json.JSONObject

/** One host browse wire contract, used by the pump and actual native begin/result path. */
internal object SafLiveFolderWire {
    fun decode(value: JSONObject): SafLiveFolderOperation? = when (value.text("kind")) {
        "list" -> {
            value.exact("kind", "directory", "cursor")
            SafLiveFolderOperation.ListDirectory(handle(value, "directory"),
                cursor = if (value.isNull("cursor")) null else handle(value, "cursor"))
        }
        "stat" -> { value.exact("kind", "item");SafLiveFolderOperation.Stat(handle(value, "item")) }
        "read_range" -> {
            value.exact("kind", "item", "offset", "length")
            val offset = value.integer("offset");val length = value.integer("length")
            require(offset >= 0 && length in 1..262_144 && offset <= Long.MAX_VALUE - length)
            SafLiveFolderOperation.Read(handle(value, "item"), offset, length.toInt())
        }
        "open_copy" -> { value.exact("kind","item");SafLiveFolderOperation.OpenCopy(handle(value,"item")) }
        "read_copy" -> {
            value.exact("kind","token","offset","length")
            val offset=value.integer("offset");val length=value.integer("length")
            require(offset>=0 && length in 1..262_144 && offset<=Long.MAX_VALUE-length)
            SafLiveFolderOperation.ReadCopy(handle(value,"token"),offset,length.toInt())
        }
        "finish_copy" -> { value.exact("kind","token");SafLiveFolderOperation.FinishCopy(handle(value,"token")) }
        "close_copy" -> { value.exact("kind","token");SafLiveFolderOperation.CloseCopy(handle(value,"token")) }
        else -> null
    }
    private fun handle(value: JSONObject, key: String): String = value.text(key).also {
        require(it.matches(Regex("[A-Za-z0-9_-]{1,128}")))
    }

    fun listRequest(requested: SafLiveFolderOperation.ListDirectory): JSONObject {
        require(requested.limit == 32)
        return JSONObject().put("kind", "list").put("directory", requested.handle)
            .put("cursor", requested.cursor ?: JSONObject.NULL)
    }

    fun listResult(value: SafLiveFolderResult.Directory, entry: (SafLiveFolderEntry) -> JSONObject): JSONObject =
        JSONObject().put("kind", "entries").put("entries", JSONArray(value.entries.map(entry)))
            .put("next_cursor", value.nextCursor ?: JSONObject.NULL)

    fun failure(problem: SafLiveFolderProblem): JSONObject {
        val code = when (problem) {
            SafLiveFolderProblem.Cancelled -> "cancelled"
            SafLiveFolderProblem.AuthorityLost -> "permission_lost"
            SafLiveFolderProblem.Changed -> "changed"
            // Existing typed wire's transient unavailable result: never publish
            // provider-loading rows as a definitive empty or final directory.
            SafLiveFolderProblem.DirectoryPending -> "unavailable"
            SafLiveFolderProblem.UnsupportedRange, SafLiveFolderProblem.LimitExceeded -> "unsupported"
            else -> "io"
        }
        return JSONObject().put("kind", "failed").put("code", code)
    }
}
