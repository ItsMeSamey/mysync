# MyPass device test

Run with a Linux x86-64 host and an authorized Android ARM64 test device on the same LAN. Keep the phone connected by ADB. The provider uses the normal account discovery network after pairing. ADB transports the test binaries, commands and full invite. Login changes must travel through Centeral.

Build the Linux and Android helpers in Cloud first. From the workspace root run:

```sh
export PATH="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/bin:$PATH"
export CC_aarch64_linux_android=aarch64-linux-android34-clang
sh centeral/qualification/mypass/build.sh
```


Transfer `pair.py`, `scratch/mypass-kit/linux.tar.xz` and `scratch/mypass-kit/android.tar.xz` into one empty host directory. Run there:

```sh
tar -xf linux.tar.xz
tar -xf android.tar.xz
python3 -u pair.py --serial "$ANDROID_SERIAL"
```

The test creates fresh temporary state on each host. It approves the matching device, verifies a Linux login on Android, edits it on Android, checks the edit on Linux, then deletes it while Android is offline. Both sides must show the deletion after the Android provider restarts. A harness failure exits nonzero. A disconnected ADB cable may leave the printed temporary phone directory behind.
