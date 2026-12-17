# Kaijutsu Android

Native Android client (Kotlin + Jetpack Compose + Material 3) over the shared Rust core in `crates/kaijutsu-android-core`. See `../docs/android.md` for architecture, invariants, and milestones.

## Building the Rust core (`arm64-v8a` for Pixel 11 Pro)

Prerequisites:

```sh
rustup target add aarch64-linux-android
android sdk install platforms/android-36 build-tools/36.0.0 ndk/29.0.14206865
```

Build `libkaijutsu_android_core.so` into `app/src/main/jniLibs/arm64-v8a/` (uses the NDK clang toolchain directly; pass `debug` for faster iteration or omit for `release`):

```sh
./scripts/build-rust-arm64.sh debug
./scripts/build-rust-arm64.sh release
```

## Building and running the APK on Pixel 11 Pro

Requires JDK 17 or 21 (`JAVA_HOME` / `java` on `PATH`) plus the Android SDK:

```sh
./gradlew assembleDebug
android run
```

## Testing the Rust core and notify daemon without Android SDK

```sh
cargo test -p kaijutsu-android-core
cargo test -p kaijutsu-notify
```
