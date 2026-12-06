#!/bin/bash
# CI-only copy of NOTES/run-check.sh for the fork's macOS runner.
#
# Why a copy exists: NOTES/ is excluded from every worktree on this host
# (`info/exclude` → /NOTES/), so the workflow cannot call the original file
# without publishing the whole notes tree. This copy lives only on a scratch
# branch `ci/macos-run-check-*`; it is never part of the change under review.
#
# Difference from `ci/macos-run-check-r25` (the decode-side lane): the ffmpeg
# configure here also enables the two VideoToolbox *encoders*
# (`--enable-encoder=h264_videotoolbox,hevc_videotoolbox`). The r25 configure was
# `--disable-everything` plus decoder/parser/hwaccel/videotoolbox only, so
# `avcodec_find_encoder_by_name("h264_videotoolbox")` returned NULL and the
# symbol count in `libavcodec.a` was 0. Presence is asserted below rather than
# assumed, because the ffmpeg build is cached: a cache hit from a run before this
# flag existed would otherwise look like a passing lane with no encoder in it.
#
# `ci/vt-encode-probe.c` then answers the question the symbol alone cannot: can
# the ffmpeg-level encoder be opened on `AV_PIX_FMT_VIDEOTOOLBOX` and fed a frame
# whose `data[3]` is a CVPixelBuffer (the "hand the surface to ffmpeg's own
# encoder" shape), or does it only exist as a symbol?
#
# `--disable-iconv` is load-bearing on CI: configure autodetects iconv and then
# avcodec's decode.o references iconv_open/iconv_close, which the final link does
# not resolve on arm64 macOS (measured: run 44873767144, "Undefined symbols for
# architecture arm64: _iconv_close ... _ff_decode_preinit"). Nothing in the
# surface path needs charset conversion, so it is turned off instead of adding
# -liconv to a link line build.rs owns.
#
# Usage: bash ci/run-check-macos.sh       Exit: 0 = linked, probe ran, tests passed.
set -uo pipefail
REPO=$(cd "$(dirname "$0")/.." && pwd)
S=${REGROW_SCRATCH:-${RUNNER_TEMP:-$HOME/.hermes/cache/scratch}/regrow-compile}
FFVER=7.1.1
FF=$S/ffmpeg-$FFVER
PREFIX=$S/ff7
VP=$S/ff7-vcpkg

if [ ! -f "$PREFIX/lib/libavcodec.a" ]; then
  echo "# building ffmpeg $FFVER static (once, with the VideoToolbox encoders)"
  mkdir -p "$S"
  if [ ! -d "$FF/configure" ]; then
    [ -f "$S/ffmpeg.tar.xz" ] || curl -sSLf -o "$S/ffmpeg.tar.xz" "https://ffmpeg.org/releases/ffmpeg-$FFVER.tar.xz" || exit 2
    tar xf "$S/ffmpeg.tar.xz" -C "$S" || exit 2
  fi
  cd "$FF" || exit 2
  ./configure --prefix="$PREFIX" --disable-programs --disable-doc --disable-everything \
    --disable-shared --enable-static --enable-decoder=h264,hevc \
    --enable-parser=h264,hevc --enable-hwaccel=h264_videotoolbox --enable-videotoolbox \
    --enable-encoder=h264_videotoolbox,hevc_videotoolbox \
    --disable-iconv || exit 2
  make -j"$(sysctl -n hw.ncpu)" && make install || exit 2
fi

# The lane's whole premise: the encoder must be *in* the archive. A cached build
# from before the flag, or a configure that silently dropped it, has to fail here
# instead of three steps later as a NULL codec inside a test.
echo "# --- encoder symbol census (expect 1 definition per codec) ---"
H264_ENC=$(nm -g "$PREFIX/lib/libavcodec.a" 2>/dev/null | grep -c ' S _ff_h264_videotoolbox_encoder')
HEVC_ENC=$(nm -g "$PREFIX/lib/libavcodec.a" 2>/dev/null | grep -c ' S _ff_hevc_videotoolbox_encoder')
H264_REG=$(nm -g "$PREFIX/lib/libavcodec.a" 2>/dev/null | grep -c ' U _ff_h264_videotoolbox_encoder')
H264_HW=$(nm -g "$PREFIX/lib/libavcodec.a" 2>/dev/null | grep -c ' S _ff_h264_videotoolbox_hwaccel')
echo "h264_videotoolbox encoder definitions: ${H264_ENC:-0}"
echo "hevc_videotoolbox encoder definitions: ${HEVC_ENC:-0}"
echo "h264_videotoolbox encoder references (allcodecs.o registration): ${H264_REG:-0}"
echo "h264_videotoolbox hwaccel definitions: ${H264_HW:-0} (control: the decode side was already enabled)"
if [ "${H264_ENC:-0}" -lt 1 ] || [ "${H264_REG:-0}" -lt 1 ]; then
  echo "FAIL: this ffmpeg cannot be asked for h264_videotoolbox by name -- the configure flag did not take, or the cached build predates it"
  exit 3
fi

# build.rs wants a vcpkg-shaped installed/<triplet>/{include,lib}
ARCH=x64-osx; [ "$(uname -m)" = arm64 ] && ARCH=arm64-osx
mkdir -p "$VP/installed/$ARCH"
ln -sfn "$PREFIX/include" "$VP/installed/$ARCH/include"
ln -sfn "$PREFIX/lib" "$VP/installed/$ARCH/lib"

echo "# --- ffmpeg-level VideoToolbox encoder probe ---"
clang -O2 -o "$S/vt-encode-probe" "$REPO/ci/vt-encode-probe.c" \
  -I"$PREFIX/include" "$PREFIX/lib/libavcodec.a" "$PREFIX/lib/libavutil.a" \
  -framework VideoToolbox -framework CoreMedia -framework CoreVideo \
  -framework CoreFoundation -framework Security -framework AudioToolbox \
  -lc++ -lz -lm 2>&1 | grep -v '^ *ld: warning' | tail -20
PROBE_RC=127
if [ -x "$S/vt-encode-probe" ]; then
  "$S/vt-encode-probe"
  PROBE_RC=$?
fi
echo "# probe exit=$PROBE_RC"

export VCPKG_ROOT="$VP"
export LIBCLANG_PATH=${LIBCLANG_PATH:-$(xcode-select -p)/Toolchains/XcodeDefault.xctoolchain/usr/lib}
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$S/target-run}
cd "$REPO" || exit 2
echo "# ci run-check $(git rev-parse --short HEAD) on ffmpeg $FFVER ($ARCH) / $(uname -m) / $(sw_vers -productVersion)"
cargo test --test macos_encode_surface -- --nocapture --test-threads=1 2>&1 | grep -v "^ *ld: warning" | tail -40
TEST_RC=${PIPESTATUS[0]}
echo "# --- summary: h264 encoder symbols=${H264_ENC:-0} probe=$PROBE_RC cargo-test=$TEST_RC ---"
exit "$TEST_RC"
