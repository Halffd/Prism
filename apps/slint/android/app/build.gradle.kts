plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

android {
    namespace = "com.prism.slint"
    compileSdk = 34

    defaultConfig {
        applicationId = "com.prism.slint"
        // 24 is the first level with a usable NativeActivity plus the
        // APIs the credential/token path relies on. Below this the daemon
        // story does not apply.
        minSdk = 24
        targetSdk = 34
        versionCode = 1
        versionName = "1.0"
        ndk {
            // The .so comes from cargo for the host arch; a device without
            // an entry here installs and immediately fails to load.
            abiFilters.addAll(listOf("arm64-v8a", "armeabi-v7a", "x86_64"))
        }
    }

    sourceSets {
        getByName("main") {
            // Where `cargo build --target <triple>` output is copied by
            // `scripts/android-build.sh`. Keeping it out of `assets/` is
            // the point: the loader dlopens it by ABI path.
            jniLibs.srcDir("src/main/jniLibs")
        }
    }

    buildTypes {
        release {
            // No shrinking: the whole app is the Rust cdylib, and
            // `NativeActivity` resolves `android_main` by symbol name, so
            // an obfuscated build loses it. Turning minification on
            // requires keeping the cdylib's native methods first.
            isMinifyEnabled = false
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_1_8
        targetCompatibility = JavaVersion.VERSION_1_8
    }
    kotlinOptions {
        jvmTarget = "1.8"
    }

    // Slint's Android backend loads the Rust cdylib through the NativeActivity
    // glue; the standard kotlin activity does not run it. `externalNativeBuild`
    // is absent because the link step belongs to cargo.
    packaging {
        jniLibs.useLegacyPackaging = true
    }
}

dependencies {
    implementation("org.jetbrains.kotlin:kotlin-stdlib:2.0.0")
}