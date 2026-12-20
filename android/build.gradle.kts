// Bicycle Android worker. The Gradle project builds the Kotlin service and
// copies the Rust worker library built per ABI (see app/build.gradle.kts).
plugins {
    id("com.android.application") version "9.5.3" apply false
    id("org.jetbrains.kotlin.android") version "2.2.21" apply false
    id("org.jetbrains.kotlin.plugin.compose") version "2.2.21" apply false
}
