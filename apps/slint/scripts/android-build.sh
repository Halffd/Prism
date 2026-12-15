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

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"

# Both of these must be exported BEFORE the first cargo invocation, not
# beside the gradle step at the bottom: the slint android backend's build
# script runs `javac` to build the JNI glue, and AGP looks for the SDK
# through this. Exporting late means cargo already ran with a broken one.
#
# The JDK default matters. `/usr/lib/jvm/default-runtime` is a broken
# symlink on this box — its `javac` dies on `libjli.so` — so an unset
# JAVA_HOME reaches a compiler that cannot report its version, and the
# backend fails with a message about javac rather than about the JDK.
export JAVA_HOME="${JAVA_HOME:-/usr/lib/jvm/java-17-openjdk}"
export ANDROID_HOME="${ANDROID_HOME:-$HOME/Android/Sdk}"
# skia-bindings reads `ANDROID_NDK` (not `..._ROOT`, which the NDK itself
# documents) to locate its own toolchain, and only says so by panicking
# deep inside a build that has already spent minutes compiling.
export ANDROID_NDK="${ANDROID_NDK:-$HOME/Android/Sdk/ndk/29.0.13113456}"

NDK_BIN="${ANDROID_NDK}/toolchains/llvm/prebuilt/linux-x86_64/bin"
SHIMS="${ANDROID_CC_SHIMS:-$HOME/android-shims}"
PROFILE="${PROFILE:-release}"

# The API level the NDK's system libraries are taken from, and the only
# place it is decided. It must not also appear in `~/.cargo/config.toml`,
# with or without the linker line: cargo concatenates a config
# `rustflags` entry with a `--config` override instead of replacing it, so
# both levels reach the linker. The NDK's own libraries differ per level
# (`libaaudio` and `libnativewindow` exist at 29 but not at 24), so a
# stale level there can bind symbols the floor device lacks.
#
# 24 is `minSdk` in `app/build.gradle.kts`: the .so is loaded on a device
# running that, so a higher level here claims symbols the loader on the
# floor device does not have, and the library silently won't start there.
API_LEVEL="${ANDROID_API_LEVEL:-24}"

# `--config` only sets rustflags for the crate being built, but a
# config-level rustflags entry applies to every crate. Keeping this here
# and out of the config is what makes the level single-sourced.
#
# `-j2` is deliberate: this box sits at load 16+ with other agents' builds
# running, and an unbounded parallel build gets reaped before the link.
JOBS="${JOBS:-2}"

# rust triple -> android ABI. The names genuinely differ: `armv7a-...` on
# the NDK side, `armeabi-v7a` in the APK.
declare -A TARGETS=(
  [aarch64-linux-android]=arm64-v8a
  [armv7-linux-androideabi]=armeabi-v7a
  [x86_64-linux-android]=x86_64
)

# The clang target name, which is a *third* naming scheme and must not be
# derived from the rust triple by stripping or appending: rust's
# `armv7-linux-androideabi` has neither the NDK's `armv7a` nor its `-linux-`
# infix, and the DATADIR-style `aarch64-linux-android` loses its vendor part.
# Deriving it is how the linker gets handed `aarch64-linux24`.
declare -A NDK_TARGET=(
  [aarch64-linux-android]=aarch64-linux-android
  [armv7-linux-androideabi]=armv7a-linux-androideabi
  [x86_64-linux-android]=x86_64-linux-android
)

FEATURES="${FEATURES:-agent}"

# Everything below here has cost a full build cycle at least once, so it is
# checked up front: a fresh shell fails in seconds with the fix, rather than
# after four targets have compiled.
GRADLE="${GRADLE_BIN:-/tmp/gradle-extract/gradle-8.14/bin/gradle}"

# Every shim the walk actually uses. The 32-bit ARM target is named twice
# because `cc` asks for it as `arm-linux-androideabi-clang` while rust's
# triple is `armv7-linux-androideabi`; both have to exist or the ring
# build fails deep inside a compile that otherwise looks fine.
for shim in aarch64-linux-android armv7a-linux-androideabi arm-linux-androideabi x86_64-linux-android i686-linux-android; do
  for suffix in "" "++"; do
    if [[ ! -e "$SHIMS/${shim}-clang${suffix}" ]]; then
      echo "required shim missing: $SHIMS/${shim}-clang${suffix}" >&2
      echo "  ANDROID_CC_SHIMS selects this directory" >&2
      exit 1
    fi
  done
done

for tool in "$JAVA_HOME/bin/javac" "$NDK_BIN/aarch64-linux-android21-clang" "$GRADLE"; do
  if [[ ! -e "$tool" ]]; then
    echo "required tool missing: $tool" >&2
    echo "  ANDROID_NDK, JAVA_HOME, ANDROID_CC_SHIMS and GRADLE_BIN select these" >&2
    exit 1
  fi
done
if [[ ! -d "$ANDROID_HOME" ]]; then
  echo "Android SDK not found at $ANDROID_HOME" >&2
  echo "  set ANDROID_HOME" >&2
  exit 1
fi
# A JDK present is not the same as a working one. Ask it directly.
if ! "$JAVA_HOME/bin/javac" -version >/dev/null 2>&1; then
  echo "javac at $JAVA_HOME/bin/javac cannot run" >&2
  echo "  set JAVA_HOME to a working JDK" >&2
  exit 1
fi
echo "== toolchain ok (JDK, NDK, shims, gradle, SDK)"

echo "== building the cdylib for ${!TARGETS[*]}"
JNILIBS="$ROOT/apps/slint/android/app/src/main/jniLibs"
declare -a SKIPPED=()
COPIED=0
for triple in "${!TARGETS[@]}"; do
  # The shims and the NDK bin dir both have to be reachable: the shims are
  # what `cc` invokes, the bin dir is what the shims exec.
  # The link argument names the API level and the NDK target, so both come
  # from this script rather than from a `~/.cargo/config.toml` entry that
  # may target a different NDK. The target is looked up from NDK_TARGET,
  # never assembled from the rust triple — see the comment there.
  #
  # A failure here is recorded and skipped rather than fatal: 32-bit ARM
  # cannot build in this environment because skia-bindings' `git-sync-deps`
  # is blocked by something outside it, and letting that abort the whole run
  # would throw away the arm64 and x86_64 artifacts it blocks. The APK then
  # installs only where a library exists, so the missing ABIs are printed.
  #
  # A skipped ABI's destination is deleted first, not left alone: a .so
  # from an earlier run that built successfully would otherwise still be
  # there, and gradle packages whatever it finds, so the APK would ship
  # that older binary for an ABI this run failed to produce.
  if ! PATH="$SHIMS:$NDK_BIN:$PATH" \
    cargo build -j"$JOBS" -p prism-slint --target "$triple" --profile "$PROFILE" --features "$FEATURES" \
    --config "target.$triple.rustflags=[\"-C\",\"link-arg=--target=${NDK_TARGET[$triple]}${API_LEVEL}\"]"; then
    echo "  $triple: build failed, skipping this ABI" >&2
    SKIPPED+=("$triple (${TARGETS[$triple]})")
    rm -rf "$JNILIBS/${TARGETS[$triple]}"
    continue
  fi

  abi="${TARGETS[$triple]}"
  src="$ROOT/target/$triple/$PROFILE/libprism_slint.so"
  dst="$JNILIBS/$abi"
  if [[ ! -f "$src" ]]; then
    echo "  expected $src — cargo reported success but the lib is absent" >&2
    exit 1
  fi
  mkdir -p "$dst"
  cp "$src" "$dst/"
  COPIED=$((COPIED + 1))
  echo "  $triple -> jniLibs/$abi ($(du -h "$dst/libprism_slint.so" | cut -f1))"
done

if (( COPIED == 0 )); then
  echo "no library was produced for any ABI — not running gradle" >&2
  echo "  an APK built from the previous jniLibs content would not contain" >&2
  echo "  any library from this run" >&2
  exit 1
fi

if (( ${#SKIPPED[@]} )); then
  echo "== no library built for: ${SKIPPED[*]}" >&2
  echo "   the APK will not install on those ABIs" >&2
fi

echo "== gradle assembleDebug"
cd "$ROOT/apps/slint/android"
"$GRADLE" --no-daemon assembleDebug "$@"
