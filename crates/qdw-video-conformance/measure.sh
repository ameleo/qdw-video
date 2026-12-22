#!/bin/bash
# SPDX-License-Identifier: MPL-2.0
#
# Quality against bitrate of each encoder, on two 1080p scenes: text scrolling (30 fps, made
# by the `measure` example) and 10 s of the Sintel trailer (24 fps, CC BY 3.0, Blender
# Foundation). Each encoder runs at a constant bitrate, in real time, as in a session; x264
# (veryfast, zerolatency, CBR, a one-second buffer) is the H.264 reference.
#
# Every stream is decoded to raw YUV, frame for frame, and compared with the frames that went
# in: VMAF and SSIM on 4:2:0, PSNR of each plane on 4:4:4. Needs FFmpeg with libvmaf, libdav1d
# and libx264, and curl.
#
#   measure.sh [work directory]
#
# The results go to <work directory>/results.csv, and their charts (charts.py) to
# <work directory>/quality-*.svg.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
work=${1:-measure-work}
mkdir -p "$work"
cd "$work"

clip=sintel_trailer-1080p.mp4
sum=34bbd52a4b89fdf63c8ace50b268da26653a59508288100cd3c23de276db7931
url=https://download.blender.org/durian/trailer/$clip
size=1920x1080
frame=$((1920 * 1080 * 4))

(cd "$here/../.." && cargo build --release -p qdw-video-conformance --example measure)
measure=$(cd "$here/../.." && cargo metadata --format-version 1 --no-deps |
    python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')/release/examples/measure

if [ ! -f $clip ]; then
    curl -fsSL -o $clip "$url"
fi
echo "$sum  $clip" | sha256sum -c --quiet

# The scenes, as BGRX frames, and their reference in 4:2:0 and 4:4:4.
if [ ! -f video.bgrx ]; then
    ffmpeg -v error -ss 28 -i $clip -frames:v 240 -an -pix_fmt bgr0 -f rawvideo video.bgrx
fi
if [ ! -f scroll.bgrx ]; then
    MEASURE_CODEC=hevc "$measure" scroll 1920 1080 30 4000 420 scroll-made.hevc 300 >/dev/null
    mv scroll-made.hevc.bgrx scroll.bgrx
    rm scroll-made.hevc
fi
for scene in scroll video; do
    for chroma in 420 444; do
        [ -f $scene.$chroma.yuv ] || ffmpeg -v error -f rawvideo -pix_fmt bgr0 -s $size \
            -i $scene.bgrx -pix_fmt yuv${chroma}p -f rawvideo $scene.$chroma.yuv
    done
done

# Two raw YUV files compared with an FFmpeg filter, its log on standard error.
compare() { # chroma distorted reference filter
    ffmpeg -nostats -f rawvideo -pix_fmt yuv$1p -s $size -i "$2" \
        -f rawvideo -pix_fmt yuv$1p -s $size -i "$3" -lavfi "[0][1]$4" -f null - 2>&1
}

out=results.csv
echo "scene,encoder,target_kbps,actual_kbps,encode_ms,vmaf,ssim,psnr_y,psnr_u,psnr_v" > $out
for scene in scroll video; do
    if [ $scene = scroll ]; then fps=30; else fps=24; fi
    frames=$(($(stat -c %s $scene.bgrx) / frame))
    for kbps in 2000 4000 8000; do
        for encoder in av1 hevc vp9 hevc444 vp9444 x264; do
            chroma=420
            codec=$encoder
            case $encoder in
                *444) chroma=444; codec=${encoder%444} ;;
            esac
            stream=$scene-$encoder-$kbps
            if [ $encoder = x264 ]; then
                ffmpeg -v error -y -f rawvideo -pix_fmt bgr0 -s $size -r $fps -i $scene.bgrx \
                    -c:v libx264 -preset veryfast -tune zerolatency -b:v ${kbps}k \
                    -maxrate ${kbps}k -bufsize ${kbps}k -pix_fmt yuv420p -f h264 $stream.h264
                stream=$stream.h264
                actual=$(($(stat -c %s $stream) * 8 * fps / frames / 1000))
                encode_ms=
            else
                line=$(MEASURE_CODEC=$codec "$measure" $scene.bgrx 1920 1080 $fps $kbps $chroma \
                    $stream.out 2>/dev/null)
                actual=$(echo "$line" | sed -n 's/.*kbit_per_second=\([0-9]*\).*/\1/p')
                encode_ms=$(echo "$line" | sed -n 's/.*encode_ms=\([0-9.]*\).*/\1/p')
                format=$(echo "$line" | sed -n 's/.*format=\([a-z]*\).*/\1/p')
                mv $stream.out $stream.$format
                stream=$stream.$format
            fi
            for c in 420 444; do
                ffmpeg -v error -y -i $stream -fps_mode passthrough -pix_fmt yuv${c}p \
                    -f rawvideo decoded.$c.yuv
            done
            vmaf=$(compare 420 decoded.420.yuv $scene.420.yuv \
                "libvmaf=n_threads=2:log_fmt=json:log_path=vmaf.json" >/dev/null &&
                python3 -c 'import json; print("%.2f" % json.load(open("vmaf.json"))["pooled_metrics"]["vmaf"]["mean"])')
            ssim=$(compare 420 decoded.420.yuv $scene.420.yuv ssim |
                sed -n 's/.*All:\([0-9.]*\).*/\1/p' | tail -1)
            psnr=$(compare 444 decoded.444.yuv $scene.444.yuv psnr |
                sed -n 's/.* y:\([0-9.inf]*\) u:\([0-9.inf]*\) v:\([0-9.inf]*\).*/\1,\2,\3/p' | tail -1)
            echo "$scene,$encoder,$kbps,$actual,$encode_ms,$vmaf,$ssim,$psnr" | tee -a $out
            rm -f decoded.420.yuv decoded.444.yuv vmaf.json
        done
    done
done
python3 "$here/charts.py" $out .
