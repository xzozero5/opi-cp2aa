#!/usr/bin/env bash
# Regenerates crates/carplay-target/assets/test_pattern_800x480.h264 (2 s, 30 fps, Baseline 3.1,
# SPS/PPS repeated before every IDR, IDR every 30 frames, Annex-B).
set -euo pipefail
OUT="$(cd "$(dirname "$0")/.." && pwd)/crates/carplay-target/assets"
docker run --rm -v "$OUT:/out" ubuntu:24.04 bash -c '
  apt-get update -qq >/dev/null && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq ffmpeg >/dev/null 2>&1
  ffmpeg -hide_banner -loglevel error -y -f lavfi -i testsrc2=size=800x480:rate=30 -t 2 \
    -c:v libx264 -profile:v baseline -level 3.1 -pix_fmt yuv420p -b:v 600k \
    -x264-params keyint=30:min-keyint=30:scenecut=0:repeat-headers=1:bframes=0 \
    -bsf:v h264_mp4toannexb -f h264 /out/test_pattern_800x480.h264'
ls -l "$OUT"
