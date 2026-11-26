pluginManagement {
    repositories {
        google()
        mavenCentral()
        gradlePluginPortal()
    }
}

dependencyResolutionManagement {
    repositoriesMode.set(RepositoriesMode.FAIL_ON_PROJECT_REPOS)
    repositories {
        google()
        mavenCentral()
        maven("https://jitpack.io") {
            content { includeGroup("com.github.markusfisch") }
        }
    }
}

rootProject.name = "Centeral"
include(":app", ":folder-sync-feature", ":native-ui")
project(":folder-sync-feature").projectDir = file("../../centeralsync/android/feature")

if (providers.gradleProperty("centeralReferenceSyncPoint").orNull == "true") {
    include(":reference-sync-point")
}
