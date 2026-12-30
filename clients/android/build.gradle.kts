// SPDX-License-Identifier: MIT
plugins { id("com.android.library") version "9.5.3" }
group = "com.smallthingz.mysync"
version = "0.1.0"
android {
    namespace = "com.smallthingz.mysync.client"
    compileSdk = 37
    defaultConfig { minSdk = 24 }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
}
dependencies {
    testImplementation("junit:junit:4.13.2")
    // Host-only pure wire fixtures require real JSON; no runtime dependency.
    testImplementation("org.json:json:20260814")
}
