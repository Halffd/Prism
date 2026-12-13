# The Rust cdylib is loaded through JNI, so its symbols must survive
# shrinking and obfuscation. Without these the release build links but
# crashes on startup with an UnsatisfiedLinkError.
-keep class com.prism.** { *; }
-keepclasseswithmembernames,includedescriptorclasses class * {
    native <methods>;
}
-dontwarn android.app.NativeActivity