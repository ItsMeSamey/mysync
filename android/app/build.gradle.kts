import java.util.Locale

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
        // Same explicitly approved MyKB release signer as the prior account
        // variant, not a new generated or generic dangerous permission.
        // The production admission source is the single reviewed pin.
        // Track its contents as a Gradle configuration input and fail closed
        // unless exactly one literal lowercase SHA-256 constant is present.
        val keyboardAdmissionSource = providers.fileContents(layout.projectDirectory.file(
            "src/main/java/com/smallthingz/centeral/KeyboardAdmission.kt")).asText.get()
        val keyboardSigner = Regex("""(?m)^internal const val KEYBOARD_SIGNER_SHA256 = "([0-9a-f]{64})"$""")
            .findAll(keyboardAdmissionSource).single().groupValues[1]
        manifestPlaceholders["keyboardSigner"] = keyboardSigner.uppercase(Locale.ROOT)
        buildConfigField("String", "BUILTIN_SSH_APP_ID", "\"com.smallthingz.centeralssh\"")
        buildConfigField("String", "BUILTIN_SYNC_APP_ID", "\"com.smallthingz.centeralsync\"")
        manifestPlaceholders["centeralSyncPackage"] = "com.smallthingz.centeralsync"
        buildConfigField("String", "BUILTIN_TUNNELS_APP_ID", "\"com.smallthingz.centeral.tunnels\"")
        buildConfigField("String", "BUILTIN_DESKTOP_APP_ID", "\"com.smallthingz.centeral.desktop\"")
        minSdk = 28
        targetSdk = 37
        versionCode = 16
        versionName = "0.1.0"
        ndk {
            abiFilters += centeralAndroidAbi.get()
        }
    }

    sourceSets {
        // Ignore obsolete generated binaries left in the source tree by older builds.
        getByName("main").jniLibs.setSrcDirs(emptyList<String>())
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

    compileOptions {
        isCoreLibraryDesugaringEnabled = true
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    packaging {
        resources.excludes += "/META-INF/{AL2.0,LGPL2.1}"
        // The sole ICU4J 78.3 consumer is PortableFilenameUnicode17 in folder-sync:
        // NFC + Unicode version + scalar lowercase. Keep nfc.nrm, uprops.icu and
        // ucase.icu (verified against every Unicode scalar and contextual paths).
        // R8 already removes unused ICU classes, but not these unrelated data files.
        // Do not replace the Unicode 17 tables with device-dependent Android ICU.
        val icuData = "com/ibm/icu/impl/data/icudata"
        resources.excludes += buildSet {
            for (suffix in listOf("res", "brk", "spp", "dict", "cfu")) {
                add("$icuData/*.$suffix")
                add("$icuData/**/*.$suffix")
            }
            for (unused in listOf(
                "coll/ucadata.icu", "nfkc.nrm", "nfkc_cf.nrm", "nfkc_scf.nrm",
                "pnames.icu", "ubidi.icu", "uemoji.icu", "ulayout.icu", "unames.icu",
                "uts46.nrm",
            )) add("$icuData/$unused")
        }
    }
    lint { disable += "GradleDependency" }
}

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
