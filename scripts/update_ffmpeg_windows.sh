#!/bin/sh
# 重建 vcpkg 的 Windows FFmpeg，并打开 zlib（Matroska 压缩字幕轨所需）。
#
# 背景：zlib 端口用 CMake 配置工程，CMake 的编译器探测依赖完整的 VS 环境
# （PATH 里有 rc.exe，INCLUDE/LIB 指向 MSVC 与 Windows SDK）。该环境通常由
# vcvars 建立，而 vcvars 会调用 `reg.exe`。在禁用 reg.exe 的环境里（agent
# 沙箱的程序黑名单、受限 CI），vcpkg 建不出这套环境，于是 configure 以
#   RC Pass 1: command "rc /fo ..." failed ... no such file or directory
# 或
#   LINK : fatal error LNK1104: 无法打开文件“kernel32.lib”
# 告终。脚本会先探测 reg.exe；不可用时按已安装的 MSVC/SDK 目录手工拼出
# PATH/INCLUDE/LIB，并通过 VCPKG_KEEP_ENV_VARS 透传（vcpkg 默认会清洗环境）。
#
# 用法（PowerShell / Git Bash 均可）：
#   bash scripts/update_ffmpeg_windows.sh
#
# 可选环境变量：
#   VCPKG_ROOT   vcpkg 根目录（默认 D:/Devs/vcpkg）
#   WITH_DAV1D   0 关闭 AV1 软解（默认 1）
#   MSVC_ROOT    手工指定 MSVC 工具目录（…/VC/Tools/MSVC/<ver>）
#   SDK_ROOT     手工指定 Windows SDK 根（…/Windows Kits/10）
#
# 幂等：已带 zlib 时 vcpkg 直接报 "already installed"，之后只做 cargo 清理。

set -e

REPO_ROOT=$(cd "$(dirname "$0")/.." && pwd)
VCPKG_ROOT="${VCPKG_ROOT:-D:/Devs/vcpkg}"
VCPKG="$VCPKG_ROOT/vcpkg.exe"
WITH_DAV1D="${WITH_DAV1D:-1}"

[ -x "$VCPKG" ] || { echo "error: 找不到 $VCPKG（用 VCPKG_ROOT 指定）" >&2; exit 1; }

# ── 受限环境的 VS 环境注入 ───────────────────────────────────────────────
# reg.exe 可用时什么都不做：vcpkg 自己会跑 vcvars，环境是完整的。
# 不可用时按目录约定拼 PATH/INCLUDE/LIB —— 这与 vcvars64.bat 的产物等价，
# 只是版本号取自本机实际安装。
needs_env_shim() {
    command -v reg.exe >/dev/null 2>&1 || return 0
    reg query "HKLM\\SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion" >/dev/null 2>&1 && return 1
    return 0
}

to_win() { printf '%s' "$1" | sed 's|^/\([a-zA-Z]\)/|\1:/|; s|/|\\|g'; }

if needs_env_shim; then
    echo "==> reg.exe 不可用：手工注入 MSVC/SDK 环境"

    SDK_ROOT="${SDK_ROOT:-/c/Program Files (x86)/Windows Kits/10}"
    SDK_VER=$(ls "$SDK_ROOT/Include" 2>/dev/null | grep -E '^10\.' | sort -V | tail -1)
    if [ -z "$MSVC_ROOT" ]; then
        for base in "${VCPKG_VISUAL_STUDIO_PATH:-}" \
                    "/d/Devs/VisualStudio/BuildTools" \
                    "/c/Program Files/Microsoft Visual Studio/2022"/* \
                    "/c/Program Files (x86)/Microsoft Visual Studio/2019"/*; do
            [ -n "$base" ] || continue
            hit=$(ls -d "$base"/VC/Tools/MSVC/*/ 2>/dev/null | sort -V | tail -1)
            [ -n "$hit" ] && { MSVC_ROOT="${hit%/}"; break; }
        done
    fi
    [ -n "$SDK_VER" ] || { echo "error: 找不到 Windows SDK（用 SDK_ROOT 指定）" >&2; exit 1; }
    [ -n "$MSVC_ROOT" ] || { echo "error: 找不到 MSVC 工具集（用 MSVC_ROOT 指定）" >&2; exit 1; }

    SDK_W=$(to_win "$SDK_ROOT")
    MSVC_W=$(to_win "$MSVC_ROOT")
    export PATH="$SDK_ROOT/bin/$SDK_VER/x64:$MSVC_ROOT/bin/Hostx64/x64:$PATH"
    export INCLUDE="$MSVC_W\\include;$SDK_W\\Include\\$SDK_VER\\ucrt;$SDK_W\\Include\\$SDK_VER\\shared;$SDK_W\\Include\\$SDK_VER\\um;$SDK_W\\Include\\$SDK_VER\\winrt"
    export LIB="$MSVC_W\\lib\\x64;$SDK_W\\Lib\\$SDK_VER\\ucrt\\x64;$SDK_W\\Lib\\$SDK_VER\\um\\x64"
    export VCPKG_KEEP_ENV_VARS="PATH;INCLUDE;LIB"
    echo "    SDK  : $SDK_W ($SDK_VER)"
    echo "    MSVC : $MSVC_W"
fi

# 和 AGENTS.md 的依赖段保持一致：core 隐式，其余显式列出。
# zlib 是这次要加的那一项，别在重跑时漏掉 dav1d/avdevice，否则 vcpkg 会把它们
# 当成“不再需要”的特性重编一遍。
FEATURES="avcodec,avfilter,avformat,swresample,swscale,avdevice,zlib"
if [ "$WITH_DAV1D" = "1" ]; then
    FEATURES="$FEATURES,dav1d"
fi

echo "==> vcpkg     : $VCPKG_ROOT"
echo "==> features  : $FEATURES"
echo "==> 这一步会重编 FFmpeg（约 10-20 分钟），期间不要中断"

"$VCPKG" install "ffmpeg[$FEATURES]:x64-windows" --recurse

[ -f "$VCPKG_ROOT/installed/x64-windows/include/zlib.h" ] || {
    echo "error: zlib 没装上，FFmpeg 仍未启用 zlib" >&2
    exit 1
}

# FFmpeg 的 headers/libs 换了，ffmpeg-sys-next 的 cargo 指纹察觉不到
# （它只看 FFMPEG_DIR 字符串），必须手动清掉，否则旧的 bindgen 产物会继续被复用。
echo "==> 清理 ffmpeg-sys-next / ffmpeg-next 的构建产物"
cd "$REPO_ROOT"
cargo clean -p ffmpeg-sys-next -p ffmpeg-next
cargo clean --release -p ffmpeg-sys-next -p ffmpeg-next

echo
echo "==> 完成。下一步："
echo "    cargo test -p dyl-ffmpeg --test bitmap_subtitle -- --nocapture"
echo "    （应看到 zlib_compressed_pgs_track_is_inflated ... ok，而不是 SKIP）"
echo "    bash scripts/run_gates.sh"
