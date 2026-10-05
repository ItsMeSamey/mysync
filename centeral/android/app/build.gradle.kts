import org.gradle.api.tasks.Exec

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.plugin.compose")
}

val centeralAndroidAbi = providers.gradleProperty("centeralAndroidAbi").orElse("arm64-v8a")
val centeralNdkVersion = "29.0.14206865"

android {
    namespace = "com.smallthingz.centeral"
    compileSdk {
        version = release(37) { minorApiLevel = 2 }
    }
    buildToolsVersion = "37.0.0"
    ndkVersion = centeralNdkVersion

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

val rustJniLibsDir = layout.projectDirectory.dir("src/main/jniLibs")
val repositoryDir = rootProject.projectDir.parentFile
val selectedNdkDirectory = androidComponents.sdkComponents.ndkDirectory
val selectedAndroidAbi = centeralAndroidAbi.get()
val staleRustJniDirs = listOf(
    rustJniLibsDir.dir("arm64-v8a").asFile,
    rustJniLibsDir.dir("x86_64").asFile,
)

fun registerRustBuildTask(name: String, profileArgs: List<String>) =
    tasks.register<Exec>(name) {
        doFirst {
            staleRustJniDirs.forEach { it.deleteRecursively() }
            val ndkHome = selectedNdkDirectory.get().asFile
            check(ndkHome.name == centeralNdkVersion) {
                "Expected Android NDK $centeralNdkVersion, got ${ndkHome.name}"
            }
            environment("ANDROID_NDK_HOME", ndkHome.absolutePath)
            environment("ANDROID_NDK_ROOT", ndkHome.absolutePath)
        }
        workingDir(repositoryDir)
        commandLine(
            listOf(
                "cargo", "ndk", "-t", selectedAndroidAbi,
                "-o", "android/app/src/main/jniLibs", "build",
                "-p", "centeral-android-bridge",
            ) + profileArgs
        )
    }

val buildRustDebug = registerRustBuildTask("buildRustDebug", listOf("--profile", "android-debug"))
val buildRustRelease = registerRustBuildTask("buildRustRelease", listOf("--release"))

tasks.matching { it.name == "preDebugBuild" }.configureEach { dependsOn(buildRustDebug) }
tasks.matching { it.name == "preReleaseBuild" }.configureEach { dependsOn(buildRustRelease) }

dependencies {
    implementation(platform("androidx.compose:compose-bom:2026.08.00"))
    implementation("androidx.activity:activity-compose:1.13.0")
    implementation("androidx.core:core-ktx:1.19.0")
    implementation("androidx.compose.material3:material3")
    implementation("androidx.compose.ui:ui")
    val cameraXVersion = "1.6.2"
    implementation("androidx.camera:camera-core:$cameraXVersion")
    implementation("androidx.camera:camera-camera2:$cameraXVersion")
    implementation("androidx.camera:camera-lifecycle:$cameraXVersion")
    implementation("androidx.camera:camera-view:$cameraXVersion")
    implementation("com.google.zxing:core:3.5.4")
    // Keep the scanner stack aligned with Binary Eye: CameraX frames decoded by
    // the current FOSS ZXing-C++ wrapper, including flexible page-size support.
    implementation("com.github.markusfisch:zxing-cpp:v3.1.1.3")
    debugImplementation("androidx.compose.ui:ui-tooling")
    testImplementation("junit:junit:4.13.2")
}
