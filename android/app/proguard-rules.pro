# Rust JNI exports use the Java class and native method names as ABI symbols.
-keepclasseswithmembernames,includedescriptorclasses class com.smallthingz.centeral.RustBridge {
    native <methods>;
}
