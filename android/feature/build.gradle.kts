plugins {
    id("com.android.library")
    id("org.jetbrains.kotlin.plugin.compose")
}

apply(from = "../sync-notices.gradle")

extensions.configure<com.android.build.api.dsl.LibraryExtension> {
    namespace = "com.smallthingz.centeralsync"
    compileSdk { version = release(37) { minorApiLevel = 2 } }
    buildToolsVersion = "37.0.0"

    defaultConfig {
        minSdk = 26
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
    }
    buildFeatures { compose = true; buildConfig = true }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    packaging { resources.excludes += "/META-INF/{AL2.0,LGPL2.1}" }
    lint { disable += "GradleDependency" }
}

dependencies {
    implementation(platform("androidx.compose:compose-bom:2026.08.00"))
    implementation("androidx.activity:activity-compose:1.13.0")
    implementation("androidx.core:core-ktx:1.19.0")
    implementation("androidx.compose.material3:material3")
    implementation("androidx.compose.material:material-icons-extended")
    implementation("androidx.compose.ui:ui")
    implementation("androidx.compose.ui:ui-tooling-preview")
    implementation("androidx.lifecycle:lifecycle-runtime-compose:2.11.0")
    implementation("androidx.lifecycle:lifecycle-viewmodel-ktx:2.11.0")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.11.0")
    implementation("androidx.work:work-runtime-ktx:2.11.2")
}

