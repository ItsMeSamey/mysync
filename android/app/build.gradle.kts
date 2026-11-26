plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.plugin.compose")
}

apply(from = "../sync-notices.gradle")

android {
    namespace = "com.smallthingz.centeralsync"
    compileSdk {
        version = release(37) { minorApiLevel = 1 }
    }
    buildToolsVersion = "36.0.0"

    defaultConfig {
        applicationId = "com.smallthingz.centeralsync"
        minSdk = 26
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
        compose = true
        buildConfig = true
    }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    lint { disable += "GradleDependency" }
    testOptions { unitTests.isIncludeAndroidResources = true }
    sourceSets.getByName("test") {
        kotlin.srcDir("../test-support/src/main/java")
        resources.srcDir("../test-support/src/main/resources")
    }
}

dependencies {
    implementation(platform("androidx.compose:compose-bom:2026.06.01"))
    implementation("androidx.activity:activity-compose:1.13.0")
    implementation("androidx.compose.material3:material3")
    implementation("androidx.compose.material:material-icons-extended")
    implementation("androidx.compose.ui:ui")
    implementation("androidx.compose.ui:ui-tooling-preview")
    implementation("androidx.lifecycle:lifecycle-runtime-compose:2.11.0")
    implementation("androidx.work:work-runtime-ktx:2.11.2")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.11.0")
    debugImplementation("androidx.compose.ui:ui-tooling")
    testImplementation("junit:junit:4.13.2")
    testImplementation("org.json:json:20250517")
    testImplementation("org.robolectric:robolectric:4.15.1")
}
