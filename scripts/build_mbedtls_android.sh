#!/bin/sh
# Cross-compile mbedTLS for Android (arm64-v8a) with the Android NDK.
#
# Why mbedTLS and not OpenSSL: FFmpeg only needs a TLS *backend*, and mbedTLS
# builds from a plain Makefile with nothing but the NDK clang -- no perl, no
# cmake, no generated build system. OpenSSL's Android build additionally needs
# a host perl with the right modules, which is one more thing to break on a
# plain Windows box.
#
# Usage (from PowerShell / Git Bash):
#   sh scripts/build_mbedtls_android.sh
#   sh scripts/build_ffmpeg_android.sh        # picks up the prefix below
#
# Env overrides:
#   ANDROID_API       API level (default 26, same as the FFmpeg build)
#   MBEDTLS_SRC       mbedTLS source tree  (default D:/Devs/tmp/mbedtls-src)
#   MBEDTLS_PREFIX    install prefix        (default <repo>/third_party/mbedtls-android/arm64)
#   JOBS              parallel make jobs    (default: nproc)
#
# The source tree only needs `include/`, `library/` and `3rdparty/`; the release
# tarball is enough:
#   curl -L -o mbedtls.tar.bz2 \
#     https://github.com/Mbed-TLS/mbedtls/releases/download/mbedtls-3.6.2/mbedtls-3.6.2.tar.bz2

set -e

API="${ANDROID_API:-26}"
NDK="${NDK_ROOT:-D:/Devs/android_sdk/ndk/28.2.13676358}"
LLVM="$NDK/toolchains/llvm/prebuilt/windows-x86_64"
HOST_BIN="$NDK/prebuilt/windows-x86_64/bin"

SRC="${MBEDTLS_SRC:-D:/Devs/tmp/mbedtls-src}"
PREFIX="${MBEDTLS_PREFIX:-D:/Devs/github/dyl-player/libdyl/third_party/mbedtls-android/arm64}"

MAKE="${MAKE:-$HOST_BIN/make.exe}"
CC="$LLVM/bin/aarch64-linux-android$API-clang"
AR="$LLVM/bin/llvm-ar.exe"
JOBS="${JOBS:-$(nproc 2>/dev/null || echo 4)}"

[ -f "$SRC/library/Makefile" ] || {
    echo "error: $SRC/library/Makefile not found; set MBEDTLS_SRC to an mbedTLS 3.x source tree" >&2
    exit 1
}

echo "==> NDK      : $NDK"
echo "==> API      : $API"
echo "==> Source   : $SRC"
echo "==> Prefix   : $PREFIX"
echo "==> CC       : $CC"
echo "==> Jobs     : $JOBS"

# Release tarballs ship error.c / version_features.c / ssl_debug_helpers_generated.c
# pre-generated, but library/Makefile still lists the generator scripts as
# prerequisites. A plain Windows box has no perl, so satisfy the prerequisites
# with empty stubs and make the generated files newer than them: make then keeps
# the shipped sources instead of trying to regenerate them.
mkdir -p "$SRC/scripts"
for gen in generate_errors.pl generate_features.pl generate_ssl_debug_helpers.py; do
    [ -f "$SRC/scripts/$gen" ] || : > "$SRC/scripts/$gen"
done
for generated in \
    error.c \
    version_features.c \
    ssl_debug_helpers_generated.c \
    psa_crypto_driver_wrappers.h \
    psa_crypto_driver_wrappers_no_static.c; do
    [ -f "$SRC/library/$generated" ] || {
        echo "error: $SRC/library/$generated missing; use a release tarball, not a git checkout" >&2
        exit 1
    }
    touch "$SRC/library/$generated"
done

# -fPIC: the archives end up inside libdyl.so.
# MBEDTLS_FS_IO is left at its default; FFmpeg does not use it, and keeping the
# default avoids a config header that differs from the upstream release.
cd "$SRC/library"
"$MAKE" clean >/dev/null 2>&1 || true
"$MAKE" -j"$JOBS" \
    CC="$CC" \
    AR="$AR" \
    CFLAGS="-O2 -fPIC" \
    libmbedtls.a libmbedx509.a libmbedcrypto.a

mkdir -p "$PREFIX/lib/pkgconfig" "$PREFIX/include"
cp libmbedtls.a libmbedx509.a libmbedcrypto.a "$PREFIX/lib/"
rm -rf "$PREFIX/include/mbedtls" "$PREFIX/include/psa"
cp -r "$SRC/include/mbedtls" "$SRC/include/psa" "$PREFIX/include/"

# FFmpeg's configure resolves mbedtls through pkg-config, so ship .pc files.
# Every entry lists the full link line instead of relying on Requires.private:
# FFmpeg calls pkg-config without --static, and the static archives need the
# dependency order spelled out.
VERSION=$(sed -n 's/^#define MBEDTLS_VERSION_STRING "\(.*\)"/\1/p' "$SRC/include/mbedtls/build_info.h" | head -1)
[ -n "$VERSION" ] || VERSION="3.x"

write_pc() {
    name="$1"
    libs="$2"
    cat > "$PREFIX/lib/pkgconfig/$name.pc" <<EOF
prefix=$PREFIX
libdir=\${prefix}/lib
includedir=\${prefix}/include

Name: $name
Description: mbedTLS ($name) for Android arm64
Version: $VERSION
Libs: -L\${libdir} $libs
Cflags: -I\${includedir}
EOF
}

write_pc mbedtls "-lmbedtls -lmbedx509 -lmbedcrypto"
write_pc mbedx509 "-lmbedx509 -lmbedcrypto"
write_pc mbedcrypto "-lmbedcrypto"

echo "==> done. Installed:"
ls -la "$PREFIX/lib"
echo "==> pkgconfig:"
ls "$PREFIX/lib/pkgconfig"
