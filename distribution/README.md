# CenteralSync first-party notices

Sync's first-party license is GPL-3.0-only. The repository-root `LICENSE`
contains the standard GNU GPLv3 text; `NOTICE` records the project-specific
GPL-3.0-only notice and the third-party carveout. Both files are listed in
`distribution/first-party-notices.txt`, one filename per line in UTF-8.

The packaging tasks read that list rather than hard-coding filenames. Use simple
filenames beginning with an ASCII letter or digit, followed by letters,
digits, dots, underscores or hyphens. Names must be distinct ignoring case.
Commit the list and its files together. There is no fallback when the list or
a listed file is missing, empty, or invalid.

The standalone Android app and the Sync library consumed by Main stage the
listed files as `assets/notices/centeralsync/<filename>` in every built variant.
The generated asset directory is synchronized so removed list entries do not
linger in subsequent builds. Listed files must be nonempty regular files,
not symlinks. Generated sources also carry the staging task dependency into
Android asset merging.

Run the final artifact check separately on each APK to be distributed, from
the same Sync checkout used for its build. It requires exactly one entry with
the approved bytes for each listed file. A successful check exits with status zero.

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
