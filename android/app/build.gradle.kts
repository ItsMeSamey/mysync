import com.android.build.api.artifact.SingleArtifact
import org.gradle.api.tasks.Exec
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
        applicationId = "app.itsmesamey.mysync"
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
        buildConfigField("String", "BUILTIN_SYNC_APP_ID", "\"com.smallthingz.centeralsync\"")
        manifestPlaceholders["centeralSyncPackage"] = "com.smallthingz.centeralsync"
        buildConfigField("String", "BUILTIN_TUNNELS_APP_ID", "\"com.smallthingz.centeral.tunnels\"")
        minSdk = 28
        targetSdk = 37
        versionCode = 27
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
        resources.srcDir("../../tests/protocol")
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
            buildConfigField("String", "BUILTIN_SYNC_APP_ID", "\"com.smallthingz.centeralsync.qa\"")
            manifestPlaceholders["centeralSyncPackage"] = "com.smallthingz.centeralsync.qa"
            buildConfigField("String", "BUILTIN_TUNNELS_APP_ID", "\"com.smallthingz.centeral.tunnels.qa\"")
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
        // Map the ARM64 library directly from the aligned APK.
        jniLibs.useLegacyPackaging = false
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

// Release-only export pruning is valid only for the actual minified APK.
// Typed AGP artifact access must live in this plugin-classpath script, not
// the separately applied Groovy script's isolated compilation classloader.
androidComponents.onVariants(androidComponents.selector().withBuildType("release")) { variant ->
    val root = layout.projectDirectory.dir("../..").asFile.canonicalFile
    val apkDirectory = variant.artifacts.get(SingleArtifact.APK)
    val loader = variant.artifacts.getBuiltArtifactsLoader()
    val policy = root.resolve("scripts/android_jni_export_policy.py")
    val allowlist = root.resolve("scripts/android_release_jni_exports.txt")
    val verifyExports = tasks.register<Exec>("verifyReleaseMainJniExports") {
        // This provider is the package task's output, carrying its dependency.
        inputs.dir(apkDirectory)
        inputs.files(policy, allowlist)
        doNotTrackState("Check the current packaged DEX/native ABI, not a previous artifact")
        workingDir(root)
        doFirst {
            val directory = apkDirectory.get()
            val artifacts = loader.load(directory)
                ?: throw GradleException("Expected exactly one current release APK")
            if (artifacts.variantName != "release" ||
                artifacts.applicationId != "app.itsmesamey.mysync" ||
                artifacts.elements.size != 1)
                throw GradleException("Expected exactly one current release APK")
            val apk = file(artifacts.elements.single().outputFile).canonicalFile
            if (!apk.isFile || apk.parentFile != directory.asFile.canonicalFile)
                throw GradleException("Release APK is outside the actual artifact directory")
            commandLine("python3", "-B", policy.absolutePath, "--apk", apk.absolutePath,
                "--abi", centeralAndroidAbi.get())
        }
    }
    tasks.matching { it.name == "assembleRelease" }.configureEach { dependsOn(verifyExports) }
}


dependencies {
    // ICU4J 78 uses Java 11 APIs; supply the supported backport for API 28.
    coreLibraryDesugaring("com.android.tools:desugar_jdk_libs:2.1.5") {
        version { strictly("2.1.5") }
    }
    // One shared Java-only installed-service API artifact. Qualify and pin
    // the exact combined client AAR before the provider/app product graph.
    val mysyncClientAar = providers.gradleProperty("mysyncClientAar")
    if (!mysyncClientAar.isPresent || !file(mysyncClientAar.get()).isFile)
        throw GradleException("Provide the verified shared MySync Android client AAR with -PmysyncClientAar")
    val mysyncClientAarSha256 = providers.gradleProperty("mysyncClientAarSha256")
    if (!mysyncClientAarSha256.isPresent || !Regex("[0-9a-f]{64}").matches(mysyncClientAarSha256.get()))
        throw GradleException("Provide its exact qualified SHA-256 with -PmysyncClientAarSha256")
    implementation(files(mysyncClientAar.get()))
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
    implementation("com.google.zxing:core:3.5.4")
    testImplementation("junit:junit:4.13.2")
    testImplementation("org.robolectric:robolectric:4.15.1")
}

apply(from = rootProject.file("release-signing.gradle"))
