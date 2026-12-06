#!/usr/bin/env bash
# Builds remdes for Windows from Linux, with the MinGW-w64 toolchain.
#
#     scripts/build-windows.sh             # the client and the server
#     scripts/build-windows.sh client      # or just one of them: client, server
#
# All come out as single .exe files that need nothing installed. The client has FFmpeg
# (HEVC and Opus decoding, with D3D11VA and DXVA2 hardware decoding), SDL2 and the C
# runtime linked in; the server has libopus (for audio) and the C runtime. FFmpeg, Opus
# (and NASM, if it isn't installed) are built from source the first time, into
# target/windows-deps.
#
# Needs rustup's x86_64-pc-windows-gnu target, MinGW-w64, CMake, make and curl.
# On Arch: rustup target add x86_64-pc-windows-gnu; pacman -S mingw-w64-gcc cmake
set -euo pipefail

target=x86_64-pc-windows-gnu
cross=x86_64-w64-mingw32
ffmpeg_version=9.1
ffmpeg_sha256=1a4d394ae63d190a526cd052eb4415c156b5c5e2df37efab41a7de0b8fde2433
nasm_version=3.02
nasm_sha256=87336eba53b4acfe917424ab5d500d2b0054d9f5148d35c2273ccf2cfb712f0d
opus_version=1.6.1
opus_sha256=6ffcb593207be92584df15b32466ed64bbec99109f007c82205f0194572411a1

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
deps=$root/target/windows-deps
jobs=$(nproc)

die() {
    echo "error: $*" >&2
    exit 1
}

packages=()
for arg in "$@"; do
    case $arg in
    client | server) packages+=("$arg") ;;
    -h | --help)
        sed -n '2,14p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
        exit
        ;;
    *) die "unknown argument '$arg': expected client or server" ;;
    esac
done
[ ${#packages[@]} -gt 0 ] || packages=(client server)

for tool in "$cross-gcc" cmake make curl; do
    command -v "$tool" > /dev/null || die "$tool not found: install MinGW-w64, CMake, make and curl"
done
if command -v rustup > /dev/null && ! rustup target list --installed | grep -qx $target; then
    die "the Rust standard library for Windows is missing: rustup target add $target"
fi
mkdir -p "$deps"

# Downloads `url` to `file`, unless it's there already, and checks it against `sha256`.
fetch() {
    local url=$1 sha256=$2 file=$3
    if [ -f "$file" ] && echo "$sha256  $file" | sha256sum --check --status; then
        return
    fi
    echo "Downloading $url"
    curl --fail --location --proto '=https' --silent --show-error --output "$file.part" "$url"
    echo "$sha256  $file.part" | sha256sum --check --status || die "$url doesn't match its checksum"
    mv "$file.part" "$file"
}

# Runs a build step quietly, showing its log if it fails.
quietly() {
    local log=$1
    shift
    "$@" > "$log" 2>&1 || {
        tail -n 30 "$log" >&2
        die "failed; the whole log is in $log"
    }
}

build_ffmpeg() {
    # FFmpeg's SIMD decoding is written for NASM.
    local nasm
    nasm=$(command -v nasm || true)
    if [ -z "$nasm" ]; then
        nasm=$deps/nasm-$nasm_version/nasm
        if [ ! -x "$nasm" ]; then
            fetch "https://www.nasm.us/pub/nasm/releasebuilds/$nasm_version/nasm-$nasm_version.tar.xz" \
                $nasm_sha256 "$deps/nasm-$nasm_version.tar.xz"
            echo "Building NASM $nasm_version"
            rm -rf "$deps/nasm-$nasm_version"
            tar -xf "$deps/nasm-$nasm_version.tar.xz" -C "$deps"
            (
                cd "$deps/nasm-$nasm_version"
                quietly "$deps/nasm.log" sh -c "./configure && make -j$jobs nasm"
            )
        fi
    fi

    # Only what the viewer uses: HEVC and Opus decoding, on the GPU through Direct3D
    # when it can (the Opus decoder needs libswresample). Threads are Windows' own, so
    # no pthreads DLL is needed.
    local flags=(
        --enable-cross-compile --cross-prefix=$cross- --arch=x86_64 --target-os=mingw32
        --x86asmexe="$nasm"
        --enable-static --disable-shared --disable-programs --disable-doc --disable-debug
        --disable-autodetect --disable-everything --disable-network
        --disable-avdevice --disable-avformat --disable-avfilter --disable-swscale
        --enable-w32threads --enable-d3d11va --enable-dxva2
        --enable-decoder=hevc,opus
        --enable-hwaccel=hevc_d3d11va,hevc_d3d11va2,hevc_dxva2
    )
    ffmpeg=$deps/ffmpeg-$ffmpeg_version-$target
    if [ -f "$ffmpeg/lib/libavcodec.a" ] && [ "$(cat "$ffmpeg/flags" 2> /dev/null)" = "${flags[*]}" ]; then
        return
    fi
    fetch "https://ffmpeg.org/releases/ffmpeg-$ffmpeg_version.tar.xz" $ffmpeg_sha256 \
        "$deps/ffmpeg-$ffmpeg_version.tar.xz"
    echo "Building FFmpeg $ffmpeg_version for Windows (takes a minute)"
    local src=$deps/ffmpeg-$ffmpeg_version
    rm -rf "$src" "$ffmpeg"
    tar -xf "$deps/ffmpeg-$ffmpeg_version.tar.xz" -C "$deps"
    (
        cd "$src"
        quietly "$deps/ffmpeg.log" sh -c "$(printf '%q ' ./configure --prefix="$ffmpeg" "${flags[@]}") && make -j$jobs && make install"
    )
    # ffmpeg-sys-next's bindgen chokes on the Windows SDK headers these two pull in
    # (x86 intrinsics, through windows.h). The viewer doesn't need their types: it
    # picks the hardware decoder by name, and decoding on the GPU works all the same.
    rm "$ffmpeg/include/libavutil/hwcontext_d3d11va.h" "$ffmpeg/include/libavutil/hwcontext_d3d12va.h"
    rm -rf "$src"
    # configure drops what it can't build without saying so.
    local symbols
    symbols=$($cross-nm "$ffmpeg/lib/libavcodec.a" 2> /dev/null)
    for wanted in ff_hevc_decoder ff_opus_decoder ff_hevc_d3d11va_hwaccel; do
        grep -q " $wanted\$" <<< "$symbols" || die "FFmpeg was built without $wanted"
    done
    echo "${flags[*]}" > "$ffmpeg/flags"
}

build_opus() {
    # The audio encoder, linked into the server (see server/build.rs). No stack
    # protector: with it, MinGW's GCC would want libssp's DLL.
    local flags=(
        --host=$cross --enable-static --disable-shared --disable-doc --disable-extra-programs
        --disable-stack-protector
    )
    opus=$deps/opus-$opus_version-$target
    if [ -f "$opus/lib/libopus.a" ] && [ "$(cat "$opus/flags" 2> /dev/null)" = "${flags[*]}" ]; then
        return
    fi
    fetch "https://downloads.xiph.org/releases/opus/opus-$opus_version.tar.gz" $opus_sha256 \
        "$deps/opus-$opus_version.tar.gz"
    echo "Building Opus $opus_version for Windows"
    local src=$deps/opus-$opus_version
    rm -rf "$src" "$opus"
    tar -xf "$deps/opus-$opus_version.tar.gz" -C "$deps"
    (
        cd "$src"
        quietly "$deps/opus.log" sh -c "$(printf '%q ' ./configure --prefix="$opus" "${flags[@]}") && make -j$jobs && make install"
    )
    rm -rf "$src"
    echo "${flags[*]}" > "$opus/flags"
}

build=()
for package in "${packages[@]}"; do
    build+=(-p "$package")
done
if [[ " ${packages[*]} " == *" client "* ]]; then
    build_ffmpeg
    export FFMPEG_DIR=$ffmpeg
fi
if [[ " ${packages[*]} " == *" server "* ]]; then
    build_opus
    export OPUS_STATIC_DIR=$opus
fi
# SDL2's own CMake files predate CMake 4.
export CMAKE_POLICY_VERSION_MINIMUM=3.5
cd "$root"
cargo build --release --target $target --config profile.release.strip=true "${build[@]}"

# What each program needs to start: only DLLs that come with Windows. (The server
# also loads the NVIDIA driver's NVENC.)
system='^(advapi32|bcrypt|bcryptprimitives|cfgmgr32|combase|comctl32|comdlg32|coremessaging|crypt32|d3d11|d3d12|d3dcompiler_47|dinput8|dwmapi|dxgi|gdi32|hid|imm32|iphlpapi|kernel32|mmdevapi|msvcrt|ntdll|ole32|oleaut32|opengl32|secur32|setupapi|shell32|shlwapi|ucrtbase|user32|userenv|uxtheme|version|winmm|ws2_32|api-ms-win-[a-z0-9-]+)\.dll$'
for package in "${packages[@]}"; do
    exe=$root/target/$target/release/$package.exe
    dlls=$($cross-objdump -p "$exe" | awk '/DLL Name:/ { print tolower($3) }' | sort -u)
    others=$(echo "$dlls" | grep -vE "$system" || true)
    echo "$exe ($(du -h "$exe" | cut -f1))"
    [ -z "$others" ] || echo "warning: it needs DLLs that don't come with Windows:" $others >&2
done
