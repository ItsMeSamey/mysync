import org.gradle.api.tasks.Exec

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.plugin.compose")
}

val centeralAndroidAbi = providers.gradleProperty("centeralAndroidAbi").orElse("arm64-v8a")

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
            abiFilters += centeralAndroidAbi.get()
        }
    }

    buildFeatures { compose = true }

    buildTypes {
        release {
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro",
            )
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    packaging { resources.excludes += "/META-INF/{AL2.0,LGPL2.1}" }
    lint { disable += "GradleDependency" }
}

fun registerRustBuildTask(name: String, profileArgs: List<String>) =
    tasks.register<Exec>(name) {
        doFirst {
            project.delete(file("src/main/jniLibs/arm64-v8a"))
            project.delete(file("src/main/jniLibs/x86_64"))
        }
        workingDir(rootProject.projectDir.parentFile)
        commandLine(
            listOf(
                "cargo", "ndk", "-t", centeralAndroidAbi.get(),
                "-o", "android/app/src/main/jniLibs", "build",
                "-p", "centeral-android-bridge",
            ) + profileArgs
        )
    }

val buildRustDebug = registerRustBuildTask("buildRustDebug", listOf("--profile", "android-debug"))
val buildRustRelease = registerRustBuildTask("buildRustRelease", listOf("--release"))

tasks.named("preDebugBuild").configure { dependsOn(buildRustDebug) }
tasks.named("preReleaseBuild").configure { dependsOn(buildRustRelease) }

dependencies {
    implementation(platform("androidx.compose:compose-bom:2026.06.01"))
    implementation("androidx.activity:activity-compose:1.13.0")
    implementation("androidx.core:core-ktx:1.19.0")
    implementation("androidx.compose.material3:material3")
    implementation("androidx.compose.ui:ui")
    val cameraXVersion = "1.4.2"
    implementation("androidx.camera:camera-core:$cameraXVersion")
    implementation("androidx.camera:camera-camera2:$cameraXVersion")
    implementation("androidx.camera:camera-lifecycle:$cameraXVersion")
    implementation("androidx.camera:camera-view:$cameraXVersion")
    implementation("com.google.zxing:core:3.5.4")
    // Keep the scanner stack aligned with Binary Eye: CameraX frames decoded by
    // the current FOSS ZXing-C++ wrapper, including flexible page-size support.
    implementation("com.github.markusfisch:zxing-cpp:v3.1.0.0")
    debugImplementation("androidx.compose.ui:ui-tooling")
}
