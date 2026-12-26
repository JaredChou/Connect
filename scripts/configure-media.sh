#!/usr/bin/env bash
set -eo pipefail
# Working directory = build/{static-media,media}/ff. Keep all paths below the workspace.
export PATH="$(dirname "$(command -v cl)"):$PWD/../tools:/usr/bin:/mingw64/bin:$PATH"
export TMPDIR=../tmp
export PKG_CONFIG_PATH="../prefix/lib/pkgconfig"
export PKG_CONFIG_LIBDIR="../prefix/lib/pkgconfig"
cat > ../prefix/lib/pkgconfig/ffnvcodec.pc <<'PC'
Name: ffnvcodec
Description: NVIDIA hardware codec headers
Version: 12.2.72.0
Cflags: -I../include
PC
cat > ../prefix/lib/pkgconfig/vpl.pc <<'PC'
Name: vpl
Description: Intel oneVPL
Version: 2.17
Cflags: -I../prefix/include -I../prefix/include/vpl
Libs: -L../prefix/lib -lvpl -ladvapi32 -lsetupapi -lcfgmgr32 -lole32
PC
command -v link
command -v make
pkgconf --libs --cflags vpl
pkgconf --modversion ffnvcodec
# A Chinese-only MSVC installation prints "用于 x64 的 Microsoft ..." before the version.
# Relax just the banner match in a disposable copy of the build script.
sed -e 's/grep -q \^Microsoft/grep -q Microsoft/g' -e 's/grep \^Microsoft/grep Microsoft/g' configure > configure.local
bash ./configure.local --toolchain=msvc --target-os=win32 --arch=x86_64 --prefix=../prefix \
 --disable-programs --disable-doc --disable-debug --disable-network --disable-autodetect --disable-everything \
 --disable-avdevice --disable-avfilter --disable-avformat --disable-swresample --disable-swscale \
 --enable-static --disable-shared --enable-avutil --enable-avcodec \
 --enable-encoder=h264_amf,hevc_amf,h264_nvenc,hevc_nvenc,h264_qsv,hevc_qsv \
 --enable-decoder=h264,hevc --enable-parser=h264,hevc \
 --enable-hwaccel=h264_d3d11va,h264_d3d11va2,hevc_d3d11va,hevc_d3d11va2 \
 --enable-d3d11va --enable-amf --enable-ffnvcodec --enable-nvenc --enable-libvpl \
 --pkg-config=pkgconf --extra-cflags="-I../include -I../prefix/include ${CONNECT_CRT:--MD} -Gy -Gw -utf-8" \
 --extra-ldflags="-LIBPATH:../prefix/lib" --enable-runtime-cpudetect --enable-small
make -j8 install-libs install-headers
