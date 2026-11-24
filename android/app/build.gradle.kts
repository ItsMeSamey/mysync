import org.gradle.api.tasks.Exec

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.plugin.compose")
}

val centeralAndroidAbi = providers.gradleProperty("centeralAndroidAbi").orElse("arm64-v8a")
val centeralNdkVersion = "29.0.14206865"

android {
    namespace = "com.smallthingz.centeralssh"
    compileSdk {
        version = release(37) { minorApiLevel = 1 }
    }
    buildToolsVersion = "36.0.0"
    ndkVersion = centeralNdkVersion
    defaultConfig {
        applicationId = "com.smallthingz.centeralssh"
        minSdk = 26
        targetSdk = 37
        versionCode = 1
        versionName = "0.1.0-alpha"
        buildConfigField("String", "CENTERAL_PROVIDER_PACKAGE", "\"com.smallthingz.centeral\"")
        buildConfigField("String", "CENTERAL_PROVIDER_NAME", "\"Centeral\"")
        buildConfigField("String", "APP_DISPLAY_NAME", "\"CenteralSSH\"")
        manifestPlaceholders["centeralProviderPackage"] = "com.smallthingz.centeral"
        manifestPlaceholders["appLabel"] = "CenteralSSH"
        ndk { abiFilters += centeralAndroidAbi.get() }
    }
    buildTypes {
        create("qa") {
            initWith(getByName("debug"))
            applicationIdSuffix = ".qa"
            versionNameSuffix = "-qa"
            buildConfigField("String", "CENTERAL_PROVIDER_PACKAGE", "\"com.smallthingz.centeral.qa\"")
            buildConfigField("String", "CENTERAL_PROVIDER_NAME", "\"Centeral QA\"")
            buildConfigField("String", "APP_DISPLAY_NAME", "\"CenteralSSH QA\"")
            manifestPlaceholders["centeralProviderPackage"] = "com.smallthingz.centeral.qa"
            manifestPlaceholders["appLabel"] = "CenteralSSH QA"
        }
    }
    sourceSets {
        getByName("main").kotlin.srcDir("../shared/src/main/kotlin")
        getByName("debug").jniLibs.srcDir(layout.buildDirectory.dir("generated/rustJni/debug").get().asFile)
        getByName("release").jniLibs.srcDir(layout.buildDirectory.dir("generated/rustJni/release").get().asFile)
        getByName("qa").jniLibs.srcDir(layout.buildDirectory.dir("generated/rustJni/qa").get().asFile)
    }
    buildFeatures { compose = true; buildConfig = true }
    packaging { resources.excludes += "META-INF/DEPENDENCIES" }
    compileOptions { sourceCompatibility = JavaVersion.VERSION_17; targetCompatibility = JavaVersion.VERSION_17 }
    lint { disable += "GradleDependency" }
    testOptions { unitTests.isIncludeAndroidResources = true }
}

val repositoryDir = rootProject.projectDir.parentFile
val selectedNdkDirectory = androidComponents.sdkComponents.ndkDirectory
val selectedAndroidAbi = centeralAndroidAbi.get()

fun registerRustHostTask(name: String, variant: String, profileArgs: List<String>) =
    tasks.register<Exec>(name) {
        val outputDirectory = layout.buildDirectory.dir("generated/rustJni/$variant")
        doFirst {
            // Each variant owns this generated directory; stale ABI/profile output
            // cannot leak into the other APK or into the source tree.
            outputDirectory.get().asFile.deleteRecursively()
            val ndkHome = selectedNdkDirectory.get().asFile
            check(ndkHome.name == centeralNdkVersion) {
                "Expected Android NDK $centeralNdkVersion, got ${ndkHome.name}"
            }
            environment("ANDROID_NDK_HOME", ndkHome.absolutePath)
            environment("ANDROID_NDK_ROOT", ndkHome.absolutePath)
        }
        workingDir(repositoryDir)
        commandLine(
            listOf("cargo", "ndk", "-t", selectedAndroidAbi,
                "-o", outputDirectory.get().asFile.absolutePath, "build",
                "--locked", "-p", "centeralssh-host-jni") + profileArgs
        )
    }

val buildRustHostDebug = registerRustHostTask("buildRustHostDebug", "debug", listOf("--profile", "android-debug"))
val buildRustHostRelease = registerRustHostTask("buildRustHostRelease", "release", listOf("--release"))
// Android's logical app identity belongs to Kotlin. The JNI host has no
// centeralssh-core dependency; QA uses the same host code in its own JNI output.
val buildRustHostQa = registerRustHostTask("buildRustHostQa", "qa", listOf("--profile", "android-debug"))
buildRustHostQa.configure {
    doLast {
        val library = layout.buildDirectory.file("generated/rustJni/qa/$selectedAndroidAbi/libcenteralssh_host_jni.so").get().asFile
        check(library.isFile && library.length() > 0) { "QA host JNI output is missing: $library" }
    }
}
tasks.matching { it.name == "preDebugBuild" }.configureEach { dependsOn(buildRustHostDebug) }
tasks.matching { it.name == "preReleaseBuild" }.configureEach { dependsOn(buildRustHostRelease) }
tasks.matching { it.name == "preQaBuild" }.configureEach { dependsOn(buildRustHostQa) }

dependencies {
    implementation(platform("androidx.compose:compose-bom:2026.06.01"))
    implementation("androidx.activity:activity-compose:1.13.0")
    implementation("androidx.compose.material3:material3")
    implementation("androidx.compose.material:material-icons-extended")
    implementation("androidx.compose.ui:ui")
    implementation("androidx.compose.ui:ui-tooling-preview")
    implementation("androidx.lifecycle:lifecycle-runtime-compose:2.11.0")
    implementation("androidx.lifecycle:lifecycle-viewmodel-ktx:2.11.0")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.11.0")
    implementation("androidx.graphics:graphics-path:1.1.0")
    debugImplementation("androidx.compose.ui:ui-tooling")
    testImplementation("junit:junit:4.13.2")
    testImplementation("org.json:json:20240303")
    testImplementation("org.robolectric:robolectric:4.15.1")
}
