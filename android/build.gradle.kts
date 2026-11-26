buildscript {
    repositories { google(); mavenCentral() }
    // Keep the compiler previously supplied by the Compose plugin, without Compose.
    dependencies { classpath("org.jetbrains.kotlin:kotlin-gradle-plugin:2.4.10") }
}

plugins {
    id("com.android.application") version "9.4.0" apply false
    id("com.android.library") version "9.4.0" apply false
}
