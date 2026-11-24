plugins { id("com.android.application") }

android {
    namespace = "org.example.centeral.syncpointreference"
    compileSdk { version = release(37) { minorApiLevel = 2 } }
    buildToolsVersion = "37.0.0"
    defaultConfig {
        applicationId = "org.example.centeral.syncpointreference.qa"
        minSdk = 26
        targetSdk = 37
        versionCode = 1
        versionName = "0.1-fixture"
    }
    buildTypes {
        create("qa") { initWith(getByName("debug")) }
    }
    packaging { resources.excludes += "/META-INF/{AL2.0,LGPL2.1}" }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
}
androidComponents.beforeVariants { builder -> builder.enable = builder.buildType == "qa" }

dependencies {
    testImplementation("junit:junit:4.13.2")
    implementation(project(":folder-sync-feature"))
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.11.0")
}
