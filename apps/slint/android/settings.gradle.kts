pluginManagement {
    repositories {
        google()
        mavenCentral()
        gradlePluginPortal()
    }
}

dependencyResolutionManagement {
    repositoriesMode.set(RepositoriesMode.FAIL_ON_PROJECT_REPOS)
    repositories {
        google()
        mavenCentral()
    }
}

rootProject.name = "prism-android"

// The Rust cdylib is built by cargo, not by gradle: `apps/slint` compiles
// to a `.so` that lands in `app/src/main/jniLibs/<abi>/`. See
// `scripts/android-build.sh` for the cargo step, and the comment on
// `sourceSets` in `app/build.gradle.kts`.
include(":app")