#!/usr/bin/env bash
# Builds the client library for the Android app (arm64) and puts it where the
# app's Gradle build picks it up:
#   android/app/src/main/jniLibs/arm64-v8a/libhyperspace_android.so
#
#   scripts/build-android.sh          the library only
#   scripts/build-android.sh --apk    then the release APK (android/gradlew assembleRelease)
#
# Needs the Rust target (rustup target add aarch64-linux-android) and the
# Android NDK: ANDROID_NDK_HOME, or else the newest version under
# $ANDROID_HOME/ndk (or $ANDROID_SDK_ROOT/ndk). CARGO_TARGET_DIR is honoured.
set -euo pipefail

APK=0
for arg in "$@"; do
  case "$arg" in
    --apk) APK=1 ;;
    -h|--help) sed -n '2,11p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "unknown option: $arg (try --help)" >&2; exit 2 ;;
  esac
done

ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"

TARGET=aarch64-linux-android
API=29

ndk_dir() {
  if [ -n "${ANDROID_NDK_HOME:-}" ]; then
    printf '%s\n' "$ANDROID_NDK_HOME"
    return
  fi
  local sdk=${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}
  if [ -z "$sdk" ] || [ ! -d "$sdk/ndk" ]; then
    return 1
  fi
  local v newest=""
  for v in "$sdk"/ndk/*/; do
    [ -d "$v" ] || continue
    newest=$(printf '%s\n%s\n' "$newest" "${v%/}" | sed '/^$/d' | sort -V | tail -n 1)
  done
  [ -n "$newest" ] || return 1
  printf '%s\n' "$newest"
}

if ! NDK=$(ndk_dir); then
  echo "Android NDK not found: set ANDROID_NDK_HOME, or ANDROID_HOME with an ndk folder in it." >&2
  exit 1
fi

TOOLS="$NDK/toolchains/llvm/prebuilt/linux-x86_64/bin"
CLANG="$TOOLS/$TARGET$API-clang"
LLVM_AR="$TOOLS/llvm-ar"
READELF="$TOOLS/llvm-readelf"
for tool in "$CLANG" "$LLVM_AR" "$READELF"; do
  if [ ! -x "$tool" ]; then
    echo "not in the NDK at $NDK: $tool" >&2
    exit 1
  fi
done

export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$CLANG"
export CC_aarch64_linux_android="$CLANG"
export AR_aarch64_linux_android="$LLVM_AR"
# 16 KB pages: Android 15 and later phones may use them, and Google Play
# requires libraries that load there. Only the Android target gets the flag.
FLAGS="-C link-arg=-Wl,-z,max-page-size=16384"
# The library keeps source paths for its error messages: without the build
# machine's folders (and so its user name), as the APK may be passed around.
# A folder with a space in its name is left as it is (the flags are split on spaces).
CRATES="${CARGO_HOME:-$HOME/.cargo}/registry/src"
for remap in "$CRATES=/crates" "$ROOT=/hyperspace"; do
  case "$remap" in
    *" "*) ;;
    *) FLAGS="$FLAGS --remap-path-prefix=$remap" ;;
  esac
done
# Cargo ignores the per-target flags when RUSTFLAGS or CARGO_ENCODED_RUSTFLAGS
# is set, which would drop the 16 KB flag without a word: RUSTFLAGS joins the
# per-target flags, and both are unset.
if [ -n "${CARGO_ENCODED_RUSTFLAGS:-}" ]; then
  echo "note: CARGO_ENCODED_RUSTFLAGS is set; it is ignored for this build (use RUSTFLAGS)" >&2
fi
export CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS="${CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS:+$CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS }${RUSTFLAGS:+$RUSTFLAGS }$FLAGS"
unset RUSTFLAGS CARGO_ENCODED_RUSTFLAGS

echo "NDK: $NDK"
cargo build -p hyperspace-android --release --target "$TARGET"

OUT="${CARGO_TARGET_DIR:-$ROOT/target}/$TARGET/release/libhyperspace_android.so"
if [ ! -f "$OUT" ]; then
  echo "the build did not produce $OUT" >&2
  exit 1
fi
# The proof that the 16 KB flag made it: every LOAD segment aligned to 0x4000.
if ! ALIGNS=$("$READELF" -lW "$OUT" | awk '$1 == "LOAD" { print $NF }'); then
  echo "llvm-readelf could not read $OUT" >&2
  exit 1
fi
if [ -z "$ALIGNS" ] || printf '%s\n' "$ALIGNS" | grep -qvx '0x4000'; then
  echo "not aligned for 16 KB pages (LOAD alignments: $(printf '%s' "$ALIGNS" | tr '\n' ' ')): not copied" >&2
  exit 1
fi
DEST="$ROOT/android/app/src/main/jniLibs/arm64-v8a"
mkdir -p "$DEST"
cp "$OUT" "$DEST/libhyperspace_android.so"
echo "library: $DEST/libhyperspace_android.so ($(wc -c <"$DEST/libhyperspace_android.so") bytes)"

if [ "$APK" = 1 ]; then
  if [ ! -x "$ROOT/android/gradlew" ]; then
    echo "no android/gradlew: the APK was not built" >&2
    exit 1
  fi
  # An APK from an earlier run must never sit next to this run's: both kinds
  # go first, and Gradle writes again the one it builds. (The working
  # directory is $ROOT, set above.)
  rm -f android/app/build/outputs/apk/release/app-release.apk \
    android/app/build/outputs/apk/release/app-release-unsigned.apk
  (cd "$ROOT/android" && ./gradlew assembleRelease)
  RELEASE=android/app/build/outputs/apk/release
  if [ -f "$RELEASE/app-release.apk" ]; then
    echo "apk: $ROOT/$RELEASE/app-release.apk ($(wc -c <"$RELEASE/app-release.apk") bytes)"
  elif [ -f "$RELEASE/app-release-unsigned.apk" ]; then
    echo "warning: $ROOT/$RELEASE/app-release-unsigned.apk is not signed, and a phone will refuse to install it." >&2
    echo "Set HYPERSPACE_KEYSTORE_PROPERTIES to a properties file kept outside the repo (storeFile, storePassword, keyAlias, keyPassword), or use the debug build (android/gradlew assembleDebug)." >&2
  else
    echo "Gradle finished but no release APK is in $ROOT/$RELEASE" >&2
    exit 1
  fi
fi
