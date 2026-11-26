# CenteralSync first-party notices

After the owner approves the texts and attribution, put those exact files at
the Sync repository root. In `distribution/first-party-notices.txt`, list
each approved filename once on its own line, encoded in UTF-8. Use simple
filenames beginning with an ASCII letter or digit, followed by letters,
digits, dots, underscores or hyphens. Names must be distinct ignoring case.
Commit the list and its approved files together. No default list is provided.

Android generated asset integration is pending for standalone Sync and for
the Sync feature included in Main. Once that integration ships with the
approved files, run the verifier explicitly on each final APK from the Sync
checkout used to build it. It expects exactly one entry with the approved
bytes at `assets/notices/centeralsync/<filename>` for each listed file.

    python3 scripts/package-sync-notices.py verify-apk /path/to/standalone-sync.apk
    python3 scripts/package-sync-notices.py verify-apk /path/to/main.apk

To distribute an existing standalone Sync desktop executable with these
first-party files, create a new ZIP. Supply the built executable for the
target platform and a new output filename. The executable goes at the ZIP
root, with the approved files under `notices/centeralsync/`. The command
checks the packaged notice bytes before returning.

    python3 scripts/package-sync-notices.py package-desktop /path/to/centeralsync output.zip

For Windows, supply `centeralsync.exe`. This utility checks only the listed
first-party files. Other distribution inputs and notices require their own checks.
