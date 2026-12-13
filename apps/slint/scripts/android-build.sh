#!/usr/bin/env bash
# Build the Rust cdylib for Android and copy it where gradle looks.
#
# Two halves that have to agree, and the disagreement is the bug this
# script exists to avoid: cargo outputs `libprism_slint.so` under
# `target/<triple>/{debug,release}/`, while android's loader expects
# `app/src/main/jniLibs/<abi>/libprism_slint.so` — where <abi> is the ABI
# name, not the rust triple.
#
# The NDK pieces this needs are on this box only:
#   ~/android-shims/<triple>-clang    - the NDK's clang, named the way
#                                       cargo's `cc` crate asks for it
#   ~/.cargo/config.toml              - [target.<triple>] linker entries
# Anything environment-specific is a variable below, so a CI box can
# override it rather than editing this file.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
NDK_HOME="${ANDROID_NDK_ROOT:-$HOME/Android/Sdk/ndk/29.0.13113456}"
NDK_BIN="$NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/bin"
SHIMS="${ANDROID_CC_SHIMS:-$HOME/android-shims}"
PROFILE="${PROFILE:-release}"

# The API level the NDK's system libraries are taken from. It has to be a
# level the sysroot actually has, or the link fails looking for -landroid.
API_LEVEL="${ANDROID_API_LEVEL:-29}"

# rust triple -> android ABI. The names genuinely differ: `armv7a-...` on
# the NDK side, `armeabi-v7a` in the APK.
declare -A TARGETS=(
  [aarch64-linux-android]=arm64-v8a
  [armv7-linux-androideabi]=armeabi-v7a
  [x86_64-linux-android]=x86_64
)

FEATURES="${FEATURES:-agent}"

echo "== building the cdylib for ${!TARGETS[*]}"
for triple in "${!TARGETS[@]}"; do
  # The shims and the NDK bin dir both have to be reachable: the shims are
  # what `cc` invokes, the bin dir is what the shims exec.
  PATH="$SHIMS:$NDK_BIN:$PATH" \
    cargo build -p prism-slint --target "$triple" --profile "$PROFILE" --features "$FEATURES"

  abi="${TARGETS[$triple]}"
  src="$ROOT/target/$triple/$PROFILE/libprism_slint.so"
  dst="$ROOT/apps/slint/android/app/src/main/jniLibs/$abi"
  if [[ ! -f "$src" ]]; then
    echo "  expected $src — cargo reported success but the lib is absent" >&2
    exit 1
  fi
  mkdir -p "$dst"
  cp "$src" "$dst/"
  echo "  $triple -> jniLibs/$abi ($(du -h "$dst/libprism_slint.so" | cut -f1))"
done

echo "== gradle assembleDebug"
export JAVA_HOME="${JAVA_HOME:-/usr/lib/jvm/java-17-openjdk}"
GRADLE="${GRADLE_BIN:-/tmp/gradle-extract/gradle-8.14/bin/gradle}"
cd "$ROOT/apps/slint/android"
"$GRADLE" --no-daemon assembleDebug "$@"