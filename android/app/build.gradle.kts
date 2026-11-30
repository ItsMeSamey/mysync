plugins {
    id("com.android.application")
}

apply(from = "../sync-notices.gradle")
apply(from = rootProject.file("../../centeral/android/runtime-notices.gradle"))

// Match Reverb's native classpath: NavigationEvent's annotations are binary-only.
configurations.configureEach {
    exclude(group = "androidx.compose.runtime", module = "runtime-annotation")
    exclude(group = "androidx.compose.runtime", module = "runtime-annotation-android")
}

android {
    namespace = "com.smallthingz.centeralsync"
    compileSdk {
        version = release(37) { minorApiLevel = 2 }
    }
    buildToolsVersion = "37.0.0"

    defaultConfig {
        applicationId = "com.smallthingz.centeralsync"
        minSdk = 28
        targetSdk = 37
        versionCode = 1
        versionName = "0.1.0-alpha"
        buildConfigField("String", "CENTERAL_PROVIDER_PACKAGE", "\"com.smallthingz.centeral\"")
        buildConfigField("String", "CENTERAL_PROVIDER_NAME", "\"Centeral\"")
        buildConfigField("String", "APP_DISPLAY_NAME", "\"CenteralSync\"")
        manifestPlaceholders["centeralProviderPackage"] = "com.smallthingz.centeral"
        manifestPlaceholders["appLabel"] = "CenteralSync"
    }

    buildTypes {
        create("qa") {
            initWith(getByName("debug"))
            applicationIdSuffix = ".qa"
            versionNameSuffix = "-qa"
            buildConfigField("String", "CENTERAL_PROVIDER_PACKAGE", "\"com.smallthingz.centeral.qa\"")
            buildConfigField("String", "CENTERAL_PROVIDER_NAME", "\"Centeral QA\"")
            buildConfigField("String", "APP_DISPLAY_NAME", "\"CenteralSync QA\"")
            manifestPlaceholders["centeralProviderPackage"] = "com.smallthingz.centeral.qa"
            manifestPlaceholders["appLabel"] = "CenteralSync QA"
        }
    }

    buildFeatures {
        buildConfig = true
    }
    compileOptions {
        isCoreLibraryDesugaringEnabled = true
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    lint { disable += "GradleDependency" }
    testOptions { unitTests.isIncludeAndroidResources = true }
    sourceSets.getByName("test") {
        kotlin.srcDir("../test-support/src/main/java")
        resources.srcDir("../test-support/src/main/resources")
    }
    sourceSets.getByName("main").res.srcDir("../ui-res")
}

dependencies {
    // ICU4J 78 uses Java 11 APIs; supply the supported backport for API 28.
    coreLibraryDesugaring("com.android.tools:desugar_jdk_libs:2.1.5") {
        version { strictly("2.1.5") }
    }
    // Pin filename normalization and full lowercase to Unicode 17 on every OS.
    implementation("com.ibm.icu:icu4j:78.3") {
        version { strictly("78.3") }
    }
    implementation(project(":native-ui"))
    implementation("androidx.activity:activity-ktx:1.13.0")
    implementation("androidx.lifecycle:lifecycle-runtime-ktx:2.11.0")
    implementation("androidx.work:work-runtime-ktx:2.11.2")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.11.0")
    testImplementation("junit:junit:4.13.2")
    testImplementation("org.json:json:20250517")
    testImplementation("org.robolectric:robolectric:4.15.1")
}
