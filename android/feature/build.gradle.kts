plugins {
    id("com.android.library")
}

apply(from = "../sync-notices.gradle")

configurations.configureEach {
    exclude(group = "androidx.compose.runtime", module = "runtime-annotation")
    exclude(group = "androidx.compose.runtime", module = "runtime-annotation-android")
}

extensions.configure<com.android.build.api.dsl.LibraryExtension> {
    namespace = "com.smallthingz.centeralsync"
    compileSdk { version = release(37) { minorApiLevel = 2 } }
    buildToolsVersion = "37.0.0"

    defaultConfig {
        minSdk = 28
        buildConfigField("String", "APPLICATION_ID", "\"com.smallthingz.centeralsync\"")
        buildConfigField("String", "CENTERAL_PROVIDER_PACKAGE", "\"com.smallthingz.centeral\"")
        buildConfigField("String", "CENTERAL_PROVIDER_NAME", "\"Centeral\"")
        buildConfigField("String", "APP_DISPLAY_NAME", "\"CenteralSync\"")
        consumerProguardFiles("consumer-rules.pro")
    }
    buildTypes {
        create("qa") {
            initWith(getByName("debug"))
            buildConfigField("String", "APPLICATION_ID", "\"com.smallthingz.centeralsync.qa\"")
            buildConfigField("String", "CENTERAL_PROVIDER_PACKAGE", "\"com.smallthingz.centeral.qa\"")
            buildConfigField("String", "CENTERAL_PROVIDER_NAME", "\"Centeral QA\"")
            buildConfigField("String", "APP_DISPLAY_NAME", "\"CenteralSync QA\"")
        }
    }
    sourceSets.named("main") {
        kotlin.srcDir("../app/src/main/java")
        res.srcDir("../ui-res")
    }
    buildFeatures { buildConfig = true }
    compileOptions {
        isCoreLibraryDesugaringEnabled = true
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    packaging { resources.excludes += "/META-INF/{AL2.0,LGPL2.1}" }
    lint { disable += "GradleDependency" }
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
    implementation("androidx.core:core-ktx:1.19.0")
    implementation("androidx.lifecycle:lifecycle-runtime-ktx:2.11.0")
    implementation("androidx.lifecycle:lifecycle-viewmodel-ktx:2.11.0")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.11.0")
    implementation("androidx.work:work-runtime-ktx:2.11.2")
}

