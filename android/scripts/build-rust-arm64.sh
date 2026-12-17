#!/usr/bin/env bash
set -euo pipefail

# Build libkaijutsu_android_core.so for Pixel 11 Pro (arm64-v8a, API 31+) and
# copy it into android/app/src/main/jniLibs/arm64-v8a/.
#
# Uses the Android NDK toolchain directly (no cargo-ndk required).
#
# Prerequisites:
#   rustup target add aarch64-linux-android
#   Android NDK installed under $ANDROID_NDK_HOME or $ANDROID_HOME/ndk/<ver>

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
SDK_ROOT="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-$HOME/Android/Sdk}}"

if [[ -n "${ANDROID_NDK_HOME:-}" ]]; then
  NDK_DIR="${ANDROID_NDK_HOME}"
else
  NDK_DIR="$(ls -d "${SDK_ROOT}"/ndk/* 2>/dev/null | sort -V | tail -n 1 || true)"
fi

if [[ -z "${NDK_DIR}" || ! -d "${NDK_DIR}" ]]; then
  echo "error: Android NDK not found under ${SDK_ROOT}/ndk (set ANDROID_NDK_HOME)" >&2
  exit 1
fi

TOOLCHAIN="${NDK_DIR}/toolchains/llvm/prebuilt/linux-x86_64"
API=31
TARGET="aarch64-linux-android"
PROFILE="${1:-release}"

export CC_aarch64_linux_android="${TOOLCHAIN}/bin/aarch64-linux-android${API}-clang"
export CXX_aarch64_linux_android="${TOOLCHAIN}/bin/aarch64-linux-android${API}-clang++"
export AR_aarch64_linux_android="${TOOLCHAIN}/bin/llvm-ar"
export RANLIB_aarch64_linux_android="${TOOLCHAIN}/bin/llvm-ranlib"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="${CC_aarch64_linux_android}"
export ANDROID_NDK_HOME="${NDK_DIR}"
export ANDROID_NDK_ROOT="${NDK_DIR}"

# Point CMake-based crates (such as aws-lc-sys) at the NDK toolchain file.
export CMAKE_TOOLCHAIN_FILE_aarch64_linux_android="${NDK_DIR}/build/cmake/android.toolchain.cmake"
export ANDROID_ABI="arm64-v8a"
export ANDROID_PLATFORM="android-${API}"

cd "${REPO_ROOT}"

CARGO_ARGS=(build -p kaijutsu-android-core --features jni --target "${TARGET}")
if [[ "${PROFILE}" == "release" ]]; then
  CARGO_ARGS+=(--release)
fi

cargo "${CARGO_ARGS[@]}"

OUT_DIR="${REPO_ROOT}/android/app/src/main/jniLibs/arm64-v8a"
mkdir -p "${OUT_DIR}"
cp "${REPO_ROOT}/target/${TARGET}/${PROFILE}/libkaijutsu_android_core.so" "${OUT_DIR}/libkaijutsu_android_core.so"
ls -lh "${OUT_DIR}/libkaijutsu_android_core.so"
