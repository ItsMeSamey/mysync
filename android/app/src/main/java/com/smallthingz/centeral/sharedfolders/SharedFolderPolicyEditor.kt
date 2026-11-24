package com.smallthingz.centeral.sharedfolders

import com.smallthingz.centeral.livefolder.*

internal const val POLICY_READ_CEILING = "ceiling:read"
internal fun policyChoiceKey(principal: FolderPolicyPrincipal): String = when (principal) {
    is FolderPolicyPrincipal.Account -> principal.account
    is FolderPolicyPrincipal.Group -> "group:${principal.groupId}"
}

/** Opaque UI keys are resolved only against the exact original snapshot by the controller. */
internal fun policyEditorChoices(original: FolderPolicy?, accounts: List<FolderPolicyAccount>,
    groups: List<FolderAudienceGroup>, edits: Map<String, Boolean>): List<SharedFolderPolicyChoiceUi> {
    val grants = original?.grants.orEmpty().associateBy { policyChoiceKey(it.principal) }
    val eligible = linkedMapOf<String, String?>()
    accounts.forEach { eligible[it.account] = if (it.isLocal) "My linked devices" else it.displayName }
    groups.forEach { eligible["group:${it.id}"] = "Group: ${it.name}" }
    val keys = (eligible.keys + grants.keys).distinct()
    return listOf(SharedFolderPolicyChoiceUi(POLICY_READ_CEILING, "Allow reading this folder",
        edits[POLICY_READ_CEILING] ?: original?.ceiling?.read ?: false,
        retainedWrite = original?.ceiling?.write == true, edited = POLICY_READ_CEILING in edits)) + keys.map { key ->
        SharedFolderPolicyChoiceUi(key, eligible[key] ?: if (key.startsWith("group:")) "Group ${key.removePrefix("group:").take(12)}" else null,
            edits[key] ?: grants[key]?.rights?.read ?: false,
            retainedWrite = grants[key]?.rights?.write == true, unavailable = key !in eligible, edited = key in edits)
    }
}

/** Unchanged rules retain unsupported intent. Only an explicit Off removes that rule. */
internal fun editedFolderPolicy(original: FolderPolicy?, choices: List<SharedFolderPolicyChoiceUi>): FolderPolicy {
    val ceilingRead = choices.single { it.accountId == POLICY_READ_CEILING }.read
    val oldCeiling = original?.ceiling ?: FolderPolicyRights(false, false)
    val ceiling = if (ceilingRead == oldCeiling.read) oldCeiling else FolderPolicyRights(ceilingRead, false)
    val byKey = choices.filter { it.accountId != POLICY_READ_CEILING }.associateBy { it.accountId }
    val retained = original?.grants.orEmpty().filter { byKey[policyChoiceKey(it.principal)]?.let { choice -> choice.edited && !choice.read } != true }.map {
        if (!it.rights.read && byKey[policyChoiceKey(it.principal)]?.read == true)
            FolderPolicyGrant(it.principal, FolderPolicyRights(true, false)) else it
    }
    val existing = retained.map { policyChoiceKey(it.principal) }.toSet()
    val added = byKey.values.filter { it.read && it.accountId !in existing && !it.unavailable }.map {
        val principal = if (it.accountId.startsWith("group:")) FolderPolicyPrincipal.Group(it.accountId.removePrefix("group:"))
            else FolderPolicyPrincipal.Account(it.accountId)
        FolderPolicyGrant(principal, FolderPolicyRights(true, false))
    }
    return FolderPolicy(ceiling, retained + added)
}
