# Rust JNI exports use the Java class and native method names as ABI symbols.
-keepclasseswithmembernames,includedescriptorclasses class com.smallthingz.centeral.RustBridge {
    native <methods>;
}

# Rust calls this non-native callback by its literal JNI name/signature, so R8
# must neither remove nor rename it in release builds.
-keepclassmembers class com.smallthingz.centeral.RustBridge {
    public static boolean showNotification(java.lang.String, java.lang.String, java.lang.String, boolean);
}

# The native userspace exit worker invokes these exact original Network callbacks.
-keep class com.smallthingz.centeral.network.AndroidExitOriginalNetwork {
    public boolean isCurrent();
    public boolean matchesDns(java.lang.String);
    public boolean bindProtectedIpv4(java.lang.String);
    public boolean beginTcp(long, byte[], int);
    public int probeTcp(long);
    public int writeTcp(long, byte[]);
    public int readTcp(long, byte[]);
    public boolean finishTcp(long);
    public void closeTcp(long);
    public boolean beginUdp(long, byte[], int);
    public int sendUdp(long, byte[]);
    public int readUdp(long, byte[]);
    public void closeUdp(long);
    public boolean beginSystemDns(long, byte[]);
    public int pollSystemDns(long, byte[]);
    public void cancelSystemDns(long);
    public boolean shutdownOriginal();
}
