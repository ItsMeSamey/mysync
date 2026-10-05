# Rust JNI exports use the Java class and native method names as ABI symbols.
-keepclasseswithmembernames,includedescriptorclasses class com.smallthingz.centeral.RustBridge {
    native <methods>;
}

# Rust calls this non-native callback by its literal JNI name/signature, so R8
# must neither remove nor rename it in release builds.
-keepclassmembers class com.smallthingz.centeral.RustBridge {
    public static boolean showNotification(java.lang.String, java.lang.String, java.lang.String, boolean);
}
