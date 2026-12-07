# Android runtime notice inputs

Main and standalone Sync use Main's shared `android/runtime-notices.gradle`.
For each app variant, it passes the variant's resolved external runtime AARs
and JARs to the collector, using module coordinates from Gradle's artifact
results. BOMs and metadata-only nodes do not add entries. Known project
modules keep their own notice staging; test dependencies are outside the
app configuration.

The collector preserves the original notice bytes and their archive paths,
including notices inside nested JARs. Identical bytes are stored once. The
portable manifest identifies the variant, app ID, versioned coordinates,
artifact filenames, artifact hashes, and every notice's location and digest.
Local artifact paths exist only in the task's temporary input file.

`catalog.json` supplies reviewed source texts where an archive has no license
text or has an identified bundled component. Each entry binds a specific
published artifact filename and SHA-256 to source provenance and text
digests. For standard Apache declarations with no artifact text, the exact
published POM (including its parent where applicable) identifies the
license and the Apache Software Foundation supplies the text. Source-specific
texts and attribution are preserved where present. CameraX 1.6.2 publishes
Apache and BSD declarations; the release revision's build files identify
bundled libyuv. The recorded libyuv source revision identifies the notice
texts, while the AAR digest identifies the distributed CameraX artifact.
The ZXing-C++ wrapper and its libzint backend use their upstream texts.
A missing or changed required entry fails staging. Review version changes
against the newly published artifacts and their primary source before
updating the relevant catalog rows.

After assembling a candidate APK, verify it against the matching variant's
generated assets directory under the app build directory. The explicit output
is `generated/androidRuntimeNotices/<variant>` and contains
`legal/android-runtime/manifest.json`:

```sh
python3 scripts/check_android_runtime_notices.py verify /path/to/app.apk \
  --assets /path/to/app/build/generated/androidRuntimeNotices/debug
```

The verifier compares the full `assets/legal/android-runtime/` namespace
against independently generated assets, including the exact manifest and
every indexed notice. Run the existing first-party, Kotlin-UI and legacy Main
APK notice verifiers too. Main's Rust bridge has separate ARM ABI and producer
evidence and a separate `assets/legal/rust-jni/` namespace.

Reproduce the collector and verifier regressions without an Android build:

```sh
python3 -B -m unittest discover -s scripts -p test_android_runtime_notices.py
```
