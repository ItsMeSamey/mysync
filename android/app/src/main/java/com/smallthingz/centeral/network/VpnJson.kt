package com.smallthingz.centeral.network

import org.json.JSONArray
import org.json.JSONObject

/** Android's platform JSONObject has no upstream similar() API. Compare exact typed structure. */
internal fun JSONObject.sameJson(other: JSONObject): Boolean = sameValue(this, other)
private fun sameValue(left: Any?, right: Any?): Boolean {
    if (left == null || left === JSONObject.NULL) return right == null || right === JSONObject.NULL
    if (right == null || right === JSONObject.NULL) return false
    return when {
        left is JSONObject && right is JSONObject -> {
            val keys = left.keys().asSequence().toSet()
            keys == right.keys().asSequence().toSet() && keys.all { sameValue(left.get(it), right.get(it)) }
        }
        left is JSONArray && right is JSONArray -> left.length() == right.length() && (0 until left.length()).all { sameValue(left.get(it), right.get(it)) }
        left is Number && right is Number -> left.toString() == right.toString()
        else -> left == right
    }
}
