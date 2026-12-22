#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Quality-against-bitrate charts, as SVG, from measure.sh's results.csv.

    charts.py results.csv output-directory
"""
import csv
import math
import sys

rows = list(csv.DictReader(open(sys.argv[1])))
out = sys.argv[2]

SERIES = [  # key, label, colour, dashed
    ("av1", "AV1", "#257de0", False),
    ("hevc", "HEVC", "#f47230", False),
    ("vp9", "VP9", "#00b894", False),
    ("hevc444", "HEVC 4:4:4", "#f2a600", False),
    ("vp9444", "VP9 4:4:4", "#ee7fac", False),
    ("x264", "H.264 (x264)", "#666666", True),
]
TEXT, MUTED, GRID, SURFACE = "#191919", "#666666", "#e6e6e6", "#ffffff"
W, H = 720, 420
L, R, T, B = 64, 150, 64, 56  # plot margins: the right one holds the line labels


def chart(name, title, subtitle, scene, metric, y0, y1, step, keys, unit):
    pw, ph = W - L - R, H - T - B
    x_of = lambda kbps: L + (math.log2(kbps / 1500) / math.log2(9000 / 1500)) * pw
    y_of = lambda v: T + ph - (v - y0) / (y1 - y0) * ph
    s = [
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {W} {H}" width="{W}" height="{H}" '
        f'font-family="system-ui, -apple-system, Segoe UI, Roboto, sans-serif" role="img" '
        f'aria-label="{title}">',
        f'<rect width="{W}" height="{H}" rx="8" fill="{SURFACE}"/>',
        f'<text x="{L}" y="28" font-size="16" font-weight="600" fill="{TEXT}">{title}</text>',
        f'<text x="{L}" y="47" font-size="12" fill="{MUTED}">{subtitle}</text>',
    ]
    v = y0
    while v <= y1 + 1e-9:
        y = y_of(v)
        s.append(f'<line x1="{L}" x2="{L + pw}" y1="{y:.1f}" y2="{y:.1f}" stroke="{GRID}" stroke-width="1"/>')
        s.append(f'<text x="{L - 8}" y="{y + 4:.1f}" font-size="11" fill="{MUTED}" text-anchor="end">{v:g}</text>')
        v += step
    for kbps in (2000, 4000, 8000):
        x = x_of(kbps)
        s.append(f'<text x="{x:.1f}" y="{T + ph + 18}" font-size="11" fill="{MUTED}" text-anchor="middle">{kbps // 1000} Mbit/s</text>')
    s.append(f'<text x="{L + pw / 2:.1f}" y="{H - 12}" font-size="11" fill="{MUTED}" text-anchor="middle">Bitrate actually used (log scale)</text>')
    s.append(f'<text x="16" y="{T + ph / 2:.1f}" font-size="11" fill="{MUTED}" text-anchor="middle" '
             f'transform="rotate(-90 16 {T + ph / 2:.1f})">{unit}</text>')
    ends = []
    for key, label, colour, dashed in SERIES:
        if key not in keys:
            continue
        pts = sorted(
            (float(r["actual_kbps"]), float(r[metric]))
            for r in rows if r["scene"] == scene and r["encoder"] == key and r[metric]
        )
        if not pts:
            continue
        path = " ".join(f"{'M' if i == 0 else 'L'}{x_of(k):.1f},{y_of(q):.1f}" for i, (k, q) in enumerate(pts))
        dash = ' stroke-dasharray="6 4"' if dashed else ""
        s.append(f'<path d="{path}" fill="none" stroke="{colour}" stroke-width="2" '
                 f'stroke-linejoin="round" stroke-linecap="round"{dash}/>')
        for k, q in pts:
            s.append(f'<circle cx="{x_of(k):.1f}" cy="{y_of(q):.1f}" r="4.5" fill="{colour}" '
                     f'stroke="{SURFACE}" stroke-width="2"><title>{label}: {q:.1f} {unit} at {k / 1000:.1f} Mbit/s</title></circle>')
        ends.append([y_of(pts[-1][1]), x_of(pts[-1][0]), label, colour, pts[-1][1]])
    # Line-end labels, spread apart with leader lines where lines converge.
    ends.sort()
    for i in range(1, len(ends)):
        ends[i].append(None)
    placed = []
    for e in ends:
        y = max(e[0], placed[-1] + 15) if placed else e[0]
        placed.append(y)
    shift = max(0, placed[-1] - (T + ph)) if placed else 0
    for e, y in zip(ends, placed):
        y -= shift
        lx = L + pw + 14
        s.append(f'<line x1="{e[1] + 6:.1f}" y1="{e[0]:.1f}" x2="{lx - 4}" y2="{y:.1f}" stroke="{GRID}" stroke-width="1"/>')
        s.append(f'<circle cx="{lx + 2}" cy="{y:.1f}" r="4" fill="{e[3]}"/>')
        s.append(f'<text x="{lx + 10}" y="{y + 4:.1f}" font-size="12" fill="{TEXT}">{e[2]} '
                 f'<tspan fill="{MUTED}">{e[4]:.1f}</tspan></text>')
    s.append("</svg>")
    open(f"{out}/{name}.svg", "w").write("\n".join(s) + "\n")


chart("quality-text", "Scrolling text: sharpness against bitrate",
      "1080p, 30 fps, constant bitrate. Higher is better.",
      "scroll", "psnr_y", 20, 55, 5, ["av1", "hevc", "vp9", "hevc444", "vp9444", "x264"], "PSNR (dB)")
chart("quality-text-colour", "Coloured text: colour accuracy against bitrate",
      "Same scene, PSNR of the blue-difference (U) plane. 4:2:0 halves the colour resolution.",
      "scroll", "psnr_u", 20, 45, 5, ["av1", "hevc", "vp9", "hevc444", "vp9444", "x264"], "PSNR (dB)")
chart("quality-video", "Video: perceived quality against bitrate",
      "Sintel trailer, 1080p, 24 fps, constant bitrate. Higher is better.",
      "video", "vmaf", 80, 100, 5, ["av1", "hevc", "vp9", "hevc444", "vp9444", "x264"], "VMAF")
