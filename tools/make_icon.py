"""Generates res/app.ico: a color-wheel disc (PNG entries, standard library only)."""
import colorsys, math, struct, sys, zlib
from pathlib import Path

def render(size):
    rows = []
    c = size / 2
    radius = size / 2 - size / 16
    for y in range(size):
        row = bytearray([0])  # PNG filter: none
        for x in range(size):
            dx, dy = x + 0.5 - c, y + 0.5 - c
            d = math.hypot(dx, dy)
            alpha = max(0.0, min(1.0, radius - d + 0.5))
            hue = (math.atan2(dy, dx) / (2 * math.pi)) % 1.0
            sat = min(1.0, (d / radius) ** 0.8)
            r, g, b = colorsys.hsv_to_rgb(hue, sat, 1.0)
            rim = max(0.0, min(1.0, d - (radius - 1.2) + 0.5))
            shade = 1.0 - 0.35 * rim
            row += bytes([int(r * 255 * shade), int(g * 255 * shade), int(b * 255 * shade), int(alpha * 255)])
        rows.append(bytes(row))
    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data) & 0xFFFFFFFF)
    ihdr = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", zlib.compress(b"".join(rows), 9)) + chunk(b"IEND", b"")

def main(out):
    sizes = [16, 20, 24, 32, 40, 48, 64, 256]
    images = [render(s) for s in sizes]
    header = struct.pack("<HHH", 0, 1, len(sizes))
    offset = 6 + 16 * len(sizes)
    entries = b""
    for s, img in zip(sizes, images):
        entries += struct.pack("<BBBBHHII", s % 256, s % 256, 0, 0, 1, 32, len(img), offset)
        offset += len(img)
    Path(out).write_bytes(header + entries + b"".join(images))

main(sys.argv[1] if len(sys.argv) > 1 else "res/app.ico")
