package com.smallthingz.centeralssh

internal object NativeShellHost {
    init { System.loadLibrary("centeralssh_host_jni") }
    external fun start(privateWorkingDir: String): String
    external fun stop(handle: String)
    external fun wait(handle: String)
}
