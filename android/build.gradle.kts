buildscript {
    repositories { google(); mavenCentral() }
    // Keep the compiler previously supplied by the Compose plugin, without Compose.
    dependencies { classpath("org.jetbrains.kotlin:kotlin-gradle-plugin:2.4.10") }
}

plugins {
    id("com.android.application") version "9.4.0" apply false
    id("com.android.library") version "9.4.0" apply false
}

// The pinned folder feature also builds independently. Use this host's name in its prompts.
project(":folder-sync-feature") {
    pluginManager.withPlugin("com.android.library") {
        extensions.configure<com.android.build.api.variant.LibraryAndroidComponentsExtension> {
            finalizeDsl { library ->
                library.buildTypes.forEach { type ->
                    val name = if (type.name == "qa") "MySync QA" else "MySync"
                    type.buildConfigField("String", "CENTERAL_PROVIDER_NAME", "\"$name\"")
                    type.buildConfigField("String", "APP_DISPLAY_NAME", "\"$name\"")
                }
            }
        }
    }
}
