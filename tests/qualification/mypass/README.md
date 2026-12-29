# MyPass device test

Run with a Linux x86-64 host and an authorized Android ARM64 test device on the same LAN. Keep the phone connected by ADB. The provider uses the normal account discovery network after pairing. ADB transports the test binaries, commands and full invite. Login changes must travel through Centeral.

Build the Linux and Android helpers in Cloud first. From the workspace root run:

```sh
export PATH="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/bin:$PATH"
export CC_aarch64_linux_android=aarch64-linux-android34-clang
sh centeral/tests/qualification/mypass/build.sh
```


Transfer `pair.py`, `scratch/mypass-kit/linux.tar.xz` and `scratch/mypass-kit/android.tar.xz` into one empty host directory. Run there:

```sh
tar -xf linux.tar.xz
tar -xf android.tar.xz
python3 -u pair.py --serial "$ANDROID_SERIAL"
```

The test creates fresh temporary state on each host. It approves the matching device, verifies a Linux login on Android, edits it on Android, checks the edit on Linux, then deletes it while Android is offline. Both sides must show the deletion after the Android provider restarts. A harness failure exits nonzero. A disconnected ADB cable may leave the printed temporary phone directory behind.

## APK checks

Add Android SDK Build Tools 37 and GNU readelf to PATH. Run from this directory with both final APKs.

```sh
python3 packages.py Centeral.apk MyPass.apk
```

Use `--debug` for the signed QA pair. Use `--unsigned-candidate` for packaging checks before signing. Only the signed checks verify that both apps have the same signer. Run them again after signing.

## Android UI round trip

Install the signed debug pair on a dedicated, unlocked Android 14+ ARM64 test phone. Start with empty QA apps. Grant local network access to Centeral QA on Android 17. Use the English UI with the default device name. Copy `phone_ui.py` alongside `pair.py` and the Linux kit.

```sh
python3 -u phone_ui.py --serial "$ANDROID_SERIAL"
```

This drives the QA screens, enters a disposable full invite, and checks the exact account before confirming sync. It uses the Linux vault driver for the other peer. It leaves the QA apps with synthetic data. Clear only the two QA profiles after testing.

## Notifications and a live mount

Build the optional `centeral-folders` helper for both targets and run the kit builder with `CHECK_DRIVE=1`. Install MySync on Linux, put `device_check.py` beside `pair.py` and run `python3 -u device_check.py --serial "$ANDROID_SERIAL"` from the extracted kit. The test also sends device notifications and reads a synthetic file through the installed Linux FUSE adapter. Android serves fixture bytes through its native Centeral session. This does not exercise an Android folder picker.
