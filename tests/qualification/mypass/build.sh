#!/bin/sh
# Run from the Cloud workspace root after both target builds.
set -eu
src=centeral/tests/qualification/mypass
for target in linux android; do
  cc=cc
  prefix=
  if [ "$target" = android ]; then cc=$CC_aarch64_linux_android; prefix=aarch64-linux-android/; fi
  dest=scratch/mypass-kit/$target
  mkdir -p "$dest"
  cp "${CENTERAL_TARGET:-centeral/target}"/${prefix}debug/centeral-provider "${CENTERAL_TARGET:-centeral/target}"/${prefix}debug/centeral-passwords "${CENTERAL_TARGET:-centeral/target}"/${prefix}debug/centeral-account MyPass/core/target/${prefix}release/mypass-sync "$dest"/
  if [ "${CHECK_DRIVE:-0}" = 1 ]; then
    cp "${CENTERAL_TARGET:-centeral/target}"/${prefix}debug/centeral-folders "$dest"/
  fi
  "$cc" -O2 -I MyPass/core/bindings "$src"/vault.c MyPass/core/target/${prefix}release/libmypass_core.a -lm -ldl -pthread -o "$dest"/vault
  llvm-strip "$dest"/*
  tar -C scratch/mypass-kit -cf - "$target" | xz -3 > scratch/mypass-kit/"$target".tar.xz
done
