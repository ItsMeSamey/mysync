import org.gradle.api.tasks.Exec

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.plugin.compose")
}

android {
    namespace = "com.smallthingz.centeral"
    compileSdk {
        version = release(37) { minorApiLevel = 1 }
    }
    buildToolsVersion = "36.0.0"

    defaultConfig {
        applicationId = "com.smallthingz.centeral"
        minSdk = 26
        targetSdk = 37
        versionCode = 1
        versionName = "0.1.0-alpha"
        ndk {
            abiFilters += providers.gradleProperty("centeralAndroidAbi").orElse("arm64-v8a").get()
        }
    }

    buildFeatures { compose = true }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    packaging { resources.excludes += "/META-INF/{AL2.0,LGPL2.1}" }
    lint { disable += "GradleDependency" }
}

val buildRust by tasks.registering(Exec::class) {
    val androidAbi = providers.gradleProperty("centeralAndroidAbi").orElse("arm64-v8a")
    doFirst {
        project.delete(file("src/main/jniLibs/${androidAbi.get()}"))
    }
    workingDir(rootProject.projectDir.parentFile)
    commandLine(
        "cargo", "ndk", "-t", androidAbi.get(),
        "-o", "android/app/src/main/jniLibs", "build",
        "-p", "centeral-android-bridge", "--profile", "android-debug"
    )
}

tasks.named("preBuild").configure { dependsOn(buildRust) }

dependencies {
    implementation(platform("androidx.compose:compose-bom:2026.06.01"))
    implementation("androidx.activity:activity-compose:1.13.0")
    implementation("androidx.core:core-ktx:1.19.0")
    implementation("androidx.compose.material3:material3")
    implementation("androidx.compose.ui:ui")
    implementation("androidx.compose.ui:ui-tooling-preview")
    implementation("com.google.zxing:core:3.5.4")
    implementation("com.journeyapps:zxing-android-embedded:4.3.0")
    debugImplementation("androidx.compose.ui:ui-tooling")
}
