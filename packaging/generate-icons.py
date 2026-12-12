#!/usr/bin/env python3
"""生成应用图标：Windows ICO/PNG 与 Linux hicolor PNG，仅依赖标准库。"""

import math
import os
import struct
import sys
import zlib

TOP = (46, 139, 242)
BOTTOM = (11, 74, 168)
WHITE = (255.0, 255.0, 255.0)
CYAN = (95.0, 227.0, 242.0)


def clamp(value, low=0.0, high=1.0):
    return low if value < low else high if value > high else value


def mix_color(start, end, t):
    return tuple(start[i] + (end[i] - start[i]) * t for i in range(3))


def mix_pixel(pixels, index, color, coverage):
    if coverage <= 0.0:
        return
    dst_alpha = pixels[index + 3]
    out_alpha = coverage + dst_alpha * (1.0 - coverage)
    if out_alpha <= 0.0:
        return
    keep = dst_alpha * (1.0 - coverage)
    for channel in range(3):
        pixels[index + channel] = (color[channel] * coverage + pixels[index + channel] * keep) / out_alpha
    pixels[index + 3] = out_alpha


def render_background(pixels, size):
    center = size / 2.0
    half = center - 0.5
    radius = size * 0.225
    for y in range(size):
        py = y + 0.5
        for x in range(size):
            px = x + 0.5
            qx = abs(px - center) - (half - radius)
            qy = abs(py - center) - (half - radius)
            distance = math.hypot(max(qx, 0.0), max(qy, 0.0)) + min(max(qx, qy), 0.0) - radius
            coverage = clamp(0.5 - distance)
            if coverage <= 0.0:
                continue
            t = clamp((x + 0.5) / size * 0.35 + (y + 0.5) / size * 0.65)
            index = (y * size + x) * 4
            pixels[index:index + 3] = mix_color(TOP, BOTTOM, t)
            pixels[index + 3] = coverage


def rune_geometry(size):
    if size <= 20:
        height = size * 0.74
        stroke = max(1.3, size * 0.075)
        right = size * 0.23
        left = 0.0
    elif size <= 32:
        height = size * 0.70
        stroke = max(1.8, size * 0.06)
        right = size * 0.17
        left = size * 0.17
    else:
        height = size * (0.62 if size < 64 else 0.68)
        stroke = max(2.4, size * 0.06)
        right = size * 0.17
        left = size * 0.17
    stem = size / 2.0 - (right - left) / 2.0
    top = (size - height) / 2.0
    middle = top + height / 2.0
    bottom = top + height
    upper = top + height * 0.30
    lower = top + height * 0.70
    segments = [
        ((stem, top), (stem, bottom)),
        ((stem, top), (stem + right, upper)),
        ((stem + right, upper), (stem, middle)),
        ((stem, middle), (stem + right, lower)),
        ((stem + right, lower), (stem, bottom)),
    ]
    if left > 0.0:
        segments.append(((stem - left, upper), (stem, middle)))
        segments.append(((stem, middle), (stem - left, lower)))
    return segments, stroke


def distance_to_segment(px, py, start, end):
    ax, ay = start
    bx, by = end
    dx = bx - ax
    dy = by - ay
    length_squared = dx * dx + dy * dy
    if length_squared == 0.0:
        t = 0.0
    else:
        t = clamp(((px - ax) * dx + (py - ay) * dy) / length_squared)
    return math.hypot(ax + t * dx - px, ay + t * dy - py)


def stroke_segments(pixels, size, segments, width, color):
    half = width / 2.0
    margin = half + 1.0
    min_x = max(0, int(math.floor(min(min(a[0], b[0]) for a, b in segments) - margin)))
    max_x = min(size - 1, int(math.ceil(max(max(a[0], b[0]) for a, b in segments) + margin)))
    min_y = max(0, int(math.floor(min(min(a[1], b[1]) for a, b in segments) - margin)))
    max_y = min(size - 1, int(math.ceil(max(max(a[1], b[1]) for a, b in segments) + margin)))
    for y in range(min_y, max_y + 1):
        py = y + 0.5
        for x in range(min_x, max_x + 1):
            px = x + 0.5
            nearest = min(distance_to_segment(px, py, start, end) for start, end in segments)
            coverage = clamp(half + 0.5 - nearest)
            if coverage > 0.0:
                mix_pixel(pixels, (y * size + x) * 4, color, coverage)


def inside_polygon(px, py, points):
    inside = False
    previous = points[-1]
    for current in points:
        if (previous[1] > py) != (current[1] > py):
            cross_x = (current[0] - previous[0]) * (py - previous[1]) / (current[1] - previous[1]) + previous[0]
            if px < cross_x:
                inside = not inside
        previous = current
    return inside


def fill_polygon(pixels, size, points, color, samples=8):
    min_x = max(0, int(math.floor(min(p[0] for p in points))))
    max_x = min(size - 1, int(math.ceil(max(p[0] for p in points))))
    min_y = max(0, int(math.floor(min(p[1] for p in points))))
    max_y = min(size - 1, int(math.ceil(max(p[1] for p in points))))
    total = samples * samples
    for y in range(min_y, max_y + 1):
        for x in range(min_x, max_x + 1):
            hits = 0
            for sy in range(samples):
                py = y + (sy + 0.5) / samples
                for sx in range(samples):
                    if inside_polygon(x + (sx + 0.5) / samples, py, points):
                        hits += 1
            if hits:
                mix_pixel(pixels, (y * size + x) * 4, color, hits / total)


def arrow_points(size, center_y, direction):
    length = size * 0.34
    thickness = max(1.7, size * 0.035)
    head_length = max(2.0, size * 0.045)
    head_half = max(thickness * 0.75, size * 0.04)
    center_x = size / 2.0
    tail = center_x - length / 2.0
    tip = center_x + length / 2.0
    shoulder = tip - head_length
    points = [
        (tail, center_y - thickness / 2.0),
        (shoulder, center_y - thickness / 2.0),
        (shoulder, center_y - head_half),
        (tip, center_y),
        (shoulder, center_y + head_half),
        (shoulder, center_y + thickness / 2.0),
        (tail, center_y + thickness / 2.0),
    ]
    if direction < 0:
        points = [(size - x, y) for x, y in points]
    return points


def render(size):
    pixels = [0.0] * (size * size * 4)
    render_background(pixels, size)
    segments, stroke = rune_geometry(size)
    stroke_segments(pixels, size, segments, stroke, WHITE)
    if size >= 40:
        edge = 0.09 if size < 64 else 0.07
        fill_polygon(pixels, size, arrow_points(size, size * edge, 1), CYAN)
        fill_polygon(pixels, size, arrow_points(size, size * (1.0 - edge), -1), CYAN)
    encoded = bytearray(len(pixels))
    for index, value in enumerate(pixels):
        if index % 4 == 3:
            value *= 255.0
        encoded[index] = int(clamp(round(value), 0, 255))
    return bytes(encoded)


def png_bytes(size, rgba):
    raw = bytearray()
    for y in range(size):
        raw.append(0)
        offset = y * size * 4
        raw.extend(rgba[offset:offset + size * 4])

    def chunk(kind, data):
        return (
            struct.pack(">I", len(data))
            + kind
            + data
            + struct.pack(">I", zlib.crc32(kind + data) & 0xFFFFFFFF)
        )

    header = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", header)
        + chunk(b"IDAT", zlib.compress(bytes(raw), 9))
        + chunk(b"IEND", b"")
    )


def ico_bytes(images):
    count = len(images)
    header = struct.pack("<HHH", 0, 1, count)
    offset = 6 + 16 * count
    entries = bytearray()
    payload = bytearray()
    for size, data in images:
        entries.extend(struct.pack("<BBBBHHII", size % 256, size % 256, 0, 0, 1, 32, len(data), offset))
        payload.extend(data)
        offset += len(data)
    return header + bytes(entries) + bytes(payload)


def dib_entry(size, rgba):
    header = struct.pack("<IiiHHIIiiII", 40, size, size * 2, 1, 32, 0, size * size * 4, 0, 0, 0, 0)
    body = bytearray()
    for y in range(size - 1, -1, -1):
        row = rgba[y * size * 4:(y + 1) * size * 4]
        for x in range(size):
            index = x * 4
            body.extend((row[index + 2], row[index + 1], row[index], row[index + 3]))
    mask_row = ((size + 31) // 32) * 4
    mask = bytearray(mask_row * size)
    for y in range(size):
        for x in range(size):
            if rgba[(y * size + x) * 4 + 3] < 128:
                mask[(size - 1 - y) * mask_row + x // 8] |= 0x80 >> (x % 8)
    return header + bytes(body) + bytes(mask)


def main():
    root = os.path.dirname(os.path.abspath(__file__))
    windows = os.path.join(root, "windows")
    linux_icons = os.path.join(root, "linux", "icons")
    os.makedirs(windows, exist_ok=True)
    os.makedirs(linux_icons, exist_ok=True)

    master = render(256)
    master_png = png_bytes(256, master)
    with open(os.path.join(linux_icons, "bluetooth-transfer-256.png"), "wb") as handle:
        handle.write(master_png)
    with open(os.path.join(windows, "app.png"), "wb") as handle:
        handle.write(master_png)

    sizes = [16, 32, 48, 64, 128, 256]
    images = []
    for size in sizes:
        rgba = master if size == 256 else render(size)
        images.append((size, dib_entry(size, rgba)))
        if size in (16, 32, 48):
            with open(os.path.join(linux_icons, f"bluetooth-transfer-{size}.png"), "wb") as handle:
                handle.write(png_bytes(size, rgba))

    with open(os.path.join(windows, "app.ico"), "wb") as handle:
        handle.write(ico_bytes(images))
    print("icons generated")


if __name__ == "__main__":
    sys.exit(main())
