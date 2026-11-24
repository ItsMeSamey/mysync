package com.smallthingz.centeral.livefolder

import org.json.JSONObject

/** Routing observations from the dedicated typed catalog. No Android URI or filesystem identity
 * crosses this boundary, and no resource metadata is interpreted as a folder advertisement. */
internal data class FolderCatalogRow(val target: FolderRequesterTarget, val displayName: String)
internal data class FolderCatalogSnapshot(val owner: SafExportOwner, val sdkProviderInstance: String,
    val registrationRevision: String, val rows: List<FolderCatalogRow>) {
    companion object {
        fun parse(owner: SafExportOwner, value: JSONObject): FolderCatalogSnapshot {
            value.exact("owner","registration","entries")
            require(SafExportOwner.parse(value.getJSONObject("owner"))==owner)
            val registration=value.getJSONObject("registration")
            registration.exact("account_public_key","provider_instance","app","registration_revision")
            require(registration.text("account_public_key")==owner.account)
            // SDK instance32 is a separate domain from captured mobile Provider generation64.
            val sdk=registration.text("provider_instance");require(sdk.matches(Regex("[0-9a-f]{32}")))
            val revision=registration.text("registration_revision");require(revision.isNotEmpty() && revision.length<=256)
            val app=registration.getJSONObject("app");app.exact("id","display_name","protocols")
            require(app.text("id")==SHARED_FOLDERS_APP)
            val entries=value.getJSONArray("entries");require(entries.length()<=256)
            val rows=List(entries.length()) { index ->
                val row=entries.getJSONObject(index);row.exact("resource","descriptor")
                val resource=row.getJSONObject("resource");resource.exact("key","display_name","kind","public_key","metadata")
                val key=resource.getJSONObject("key");key.exact("app_id","resource_id")
                val descriptor=row.getJSONObject("descriptor")
                descriptor.exact("version","export_id","export_revision","protocol","host_account","host_device","resource_public_key","root","state")
                require(descriptor.integer("version")==1L && descriptor.text("root")=="root" && descriptor.text("state")=="active")
                require(descriptor.text("protocol")=="centeral.live-folder.v1")
                val bound=SafExportResource(key.text("app_id"),key.text("resource_id"),resource.text("public_key"))
                require(bound.publicKey==descriptor.text("resource_public_key"))
                val label=resource.text("display_name");require(label.isNotBlank() && label.toByteArray(Charsets.UTF_8).size<=256 && label.none(Char::isISOControl))
                FolderCatalogRow(FolderRequesterTarget(descriptor.text("host_account"),descriptor.text("host_device"),bound,
                    descriptor.text("export_id"),descriptor.integer("export_revision")),label)
            }
            require(rows.map { it.target }.toSet().size==rows.size)
            return FolderCatalogSnapshot(owner,sdk,revision,rows)
        }
    }
}
