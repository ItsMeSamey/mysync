import org.gradle.api.tasks.Exec

plugins {
    id("com.android.application")
}

apply(from = "../first-party-notices.gradle")
apply(from = "../runtime-notices.gradle")

// NavigationEvent DTO annotations are binary-only; native Views need no Compose runtime.
configurations.configureEach {
    exclude(group = "androidx.compose.runtime", module = "runtime-annotation")
    exclude(group = "androidx.compose.runtime", module = "runtime-annotation-android")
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
        buildConfigField("String", "BUILTIN_SSH_APP_ID", "\"com.smallthingz.centeralssh\"")
        buildConfigField("String", "BUILTIN_SYNC_APP_ID", "\"com.smallthingz.centeralsync\"")
        manifestPlaceholders["centeralSyncPackage"] = "com.smallthingz.centeralsync"
        buildConfigField("String", "BUILTIN_TUNNELS_APP_ID", "\"com.smallthingz.centeral.tunnels\"")
        buildConfigField("String", "BUILTIN_DESKTOP_APP_ID", "\"com.smallthingz.centeral.desktop\"")
        minSdk = 28
        targetSdk = 37
        versionCode = 1
        versionName = "0.1.0-alpha"
        ndk {
            abiFilters += centeralAndroidAbi.get()
        }
    }

    sourceSets {
        // Ignore obsolete generated binaries left in the source tree by older builds.
        getByName("main").jniLibs.setSrcDirs(emptyList<String>())
        getByName("debug").jniLibs.srcDir(layout.buildDirectory.dir("generated/rustJni/debug").get().asFile)
        getByName("release").jniLibs.srcDir(layout.buildDirectory.dir("generated/rustJni/release").get().asFile)
    }
    buildFeatures {
        buildConfig = true
    }
    testOptions { unitTests.isIncludeAndroidResources = true }
    sourceSets.getByName("test") {
        resources.srcDir("../../test-fixtures")
        kotlin.srcDir("../../../centeralsync/android/test-support/src/main/java")
        resources.srcDir("../../../centeralsync/android/test-support/src/main/resources")
    }

    buildTypes {
        if (providers.gradleProperty("centeralPhysicalLayoutFixture").orNull == "true") {
            create("layoutFixture") {
                initWith(getByName("debug"))
                applicationIdSuffix = ".layoutfixture"
                matchingFallbacks += listOf("debug")
            }
        }
        create("qa") {
            initWith(getByName("debug"))
            applicationIdSuffix = ".qa"
            versionNameSuffix = "-qa"
            buildConfigField("String", "BUILTIN_SSH_APP_ID", "\"com.smallthingz.centeralssh.qa\"")
            buildConfigField("String", "BUILTIN_SYNC_APP_ID", "\"com.smallthingz.centeralsync.qa\"")
            manifestPlaceholders["centeralSyncPackage"] = "com.smallthingz.centeralsync.qa"
            buildConfigField("String", "BUILTIN_TUNNELS_APP_ID", "\"com.smallthingz.centeral.tunnels.qa\"")
            buildConfigField("String", "BUILTIN_DESKTOP_APP_ID", "\"com.smallthingz.centeral.desktop.qa\"")
        }
        release {
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro",
            )
        }
    }

    sourceSets.getByName("qa").jniLibs.srcDir(
        layout.buildDirectory.dir("generated/rustJni/qa").get().asFile,
    )

    compileOptions {
        isCoreLibraryDesugaringEnabled = true
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    packaging { resources.excludes += "/META-INF/{AL2.0,LGPL2.1}" }
    lint { disable += "GradleDependency" }
}

val repositoryDir = rootProject.projectDir.parentFile
val selectedNdkDirectory = androidComponents.sdkComponents.ndkDirectory
val selectedAndroidAbi = centeralAndroidAbi.get()

fun registerRustBuildTask(name: String, variant: String, profileArgs: List<String>) =
    tasks.register<Exec>(name) {
        val outputDirectory = layout.buildDirectory.dir("generated/rustJni/$variant")
        doFirst {
            val ndkHome = selectedNdkDirectory.get().asFile
            check(ndkHome.name == centeralNdkVersion) {
                "Expected Android NDK $centeralNdkVersion, got ${ndkHome.name}"
            }
            environment("ANDROID_NDK_HOME", ndkHome.absolutePath)
            environment("ANDROID_NDK_ROOT", ndkHome.absolutePath)
            val output = outputDirectory.get().asFile
            check(!output.exists() || output.deleteRecursively()) {
                "Could not clear Rust JNI output for $variant"
            }
            commandLine(
                listOf(
                    "cargo", "ndk", "-t", selectedAndroidAbi,
                    "-o", output.absolutePath, "build", "--locked",
                    "-p", "centeral-android-bridge",
                ) + profileArgs
            )
        }
        workingDir(repositoryDir)
    }

val buildRustDebug = registerRustBuildTask("buildRustDebug", "debug", listOf("--profile", "android-debug", "--features", "android-exit-host"))
val buildRustRelease = registerRustBuildTask("buildRustRelease", "release", listOf("--release", "--features", "android-exit-host"))
val buildRustQa = registerRustBuildTask("buildRustQa", "qa", listOf("--profile", "android-debug", "--features", "qa-app-id,android-exit-host"))

tasks.matching { it.name == "preDebugBuild" }.configureEach { dependsOn(buildRustDebug) }
tasks.matching { it.name == "preReleaseBuild" }.configureEach { dependsOn(buildRustRelease) }
tasks.matching { it.name == "preQaBuild" }.configureEach { dependsOn(buildRustQa) }

apply(from = "../rust-jni-notices.gradle")

dependencies {
    // ICU4J 78 uses Java 11 APIs; supply the supported backport for API 28.
    coreLibraryDesugaring("com.android.tools:desugar_jdk_libs:2.1.5") {
        version { strictly("2.1.5") }
    }
    implementation(project(":native-ui"))
    implementation(project(":folder-sync-feature"))
    implementation("androidx.lifecycle:lifecycle-runtime-ktx:2.11.0")
    implementation("androidx.lifecycle:lifecycle-viewmodel-ktx:2.11.0")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.11.0")
    // The main-owned managed folder worker uses WorkManager directly.
    implementation("androidx.work:work-runtime-ktx:2.11.2")
    implementation("androidx.activity:activity-ktx:1.13.0")
    implementation("androidx.core:core-ktx:1.19.0")
    implementation("androidx.graphics:graphics-path:1.1.0")
    val cameraXVersion = "1.6.2"
    implementation("androidx.camera:camera-core:$cameraXVersion")
    implementation("androidx.camera:camera-camera2:$cameraXVersion")
    implementation("androidx.camera:camera-lifecycle:$cameraXVersion")
    implementation("androidx.camera:camera-view:$cameraXVersion")
    implementation("com.google.zxing:core:3.5.4")
    // Keep the scanner stack aligned with Binary Eye: CameraX frames decoded by
    // the current FOSS ZXing-C++ wrapper, including flexible page-size support.
    implementation("com.github.markusfisch:zxing-cpp:v3.1.1.3")
    testImplementation("junit:junit:4.13.2")
    testImplementation("org.robolectric:robolectric:4.15.1")
}
