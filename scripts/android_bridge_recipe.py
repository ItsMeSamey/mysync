"""Single exact Main Android JNI build and dependency-notice recipe.

This private coordinated product graph activates specialized Android actors only
after the complete native and installed-service consumers have been qualified.
"""
PACKAGE = "centeral-android-bridge"
ANDROID_API = 28
# Exact final-cdylib policy in crates/centeral-android-bridge/build.rs, also
# covered by the Rust source fingerprint. No generic dependency/desktop flags.
LINKER_POLICY = "android-packed-relr-original-tags-v1"
ABIS = {
    "arm64-v8a": ("aarch64-linux-android", 2, 183),
    "armeabi-v7a": ("armv7-linux-androideabi", 1, 40),
    "x86": ("i686-linux-android", 1, 3),
    "x86_64": ("x86_64-linux-android", 2, 62),
}
_HOST = ("android-exit-host", "android-native-specialized")
VARIANTS = {
    "debug": ("android-debug", _HOST),
    "release": ("release", (*_HOST, "android-release-pruned-jni")),
    "qa": ("android-debug", (*_HOST, "qa-app-id")),
}


def cargo_args(variant):
    profile, features = VARIANTS[variant]
    profile_args = ["--release"] if profile == "release" else ["--profile", profile]
    return [*profile_args, "--features", ",".join(features)]


def build_recipe(abi, variant):
    profile, features = VARIANTS[variant]
    return {"abi": abi, "target": ABIS[abi][0], "package": PACKAGE, "profile": profile,
            "features": list(features), "default_features": True,
            "android_api": ANDROID_API, "linker_policy": LINKER_POLICY}
