"""Generate the Windows 11 Fluent AltSearch icon (.ico) and visual preview (.png)."""

import math
import os
import struct
import zlib


def clamp(v: float, lo: float = 0.0, hi: float = 1.0) -> float:
    return lo if v < lo else (hi if v > hi else v)


def smoothstep(edge0: float, edge1: float, x: float) -> float:
    t = clamp((x - edge0) / (edge1 - edge0))
    return t * t * (3.0 - 2.0 * t)


def lerp(a: float, b: float, t: float) -> float:
    return a + (b - a) * t


def blend_over(dst, src):
    """Alpha-composite src (r,g,b,a in 0..1) over dst (r,g,b,a in 0..1)."""
    sr, sg, sb, sa = src
    dr, dg, db, da = dst
    out_a = sa + dr * 0.0 + da * (1.0 - sa)
    if out_a <= 1e-6:
        return (0.0, 0.0, 0.0, 0.0)
    r = (sr * sa + dr * da * (1.0 - sa)) / out_a
    g = (sg * sa + dg * da * (1.0 - sa)) / out_a
    b = (sb * sa + db * da * (1.0 - sa)) / out_a
    return (r, g, b, out_a)


def sd_rounded_box(px: float, py: float, bx: float, by: float, r: float) -> float:
    qx = abs(px) - bx + r
    qy = abs(py) - by + r
    dx = max(qx, 0.0)
    dy = max(qy, 0.0)
    return math.hypot(dx, dy) + min(max(qx, qy), 0.0) - r


def sd_segment(px: float, py: float, ax: float, ay: float, bx: float, by: float) -> float:
    pax = px - ax
    pay = py - ay
    bax = bx - ax
    bay = by - ay
    denom = bax * bax + bay * bay
    h = clamp((pax * bax + pay * bay) / denom) if denom > 1e-9 else 0.0
    return math.hypot(pax - bax * h, pay - bay * h)


def sample_icon(nx: float, ny: float, px_scale: float) -> tuple[float, float, float, float]:
    """
    Sample icon in normalized coordinates [-1, 1] x [-1, 1].
    px_scale is roughly 2.0 / target_size for crisp AA.
    """
    aa = max(px_scale * 0.75, 0.004)
    col = (0.0, 0.0, 0.0, 0.0)

    # 1. Outer soft ambient shadow (subtle, lifted Windows 11 feel)
    d_shadow = sd_rounded_box(nx, ny - 0.035, 0.85, 0.85, 0.36)
    if d_shadow < 0.14:
        sh_alpha = (1.0 - smoothstep(-0.04, 0.13, d_shadow)) * 0.34
        col = blend_over(col, (0.02, 0.03, 0.05, sh_alpha))

    # 2. Squircle baseplate: brushed dark slate-graphite
    half = 0.84
    radius = 0.36
    d_box = sd_rounded_box(nx, ny, half, half, radius)
    box_alpha = 1.0 - smoothstep(-aa, aa, d_box)

    if box_alpha > 0.001:
        # Diagonal subtle slate gradient (top-left #2D333D -> bottom-right #191D23)
        grad_t = clamp((nx + ny + 1.6) / 3.2)
        base_r = lerp(0.185, 0.095, grad_t)
        base_g = lerp(0.208, 0.110, grad_t)
        base_b = lerp(0.245, 0.135, grad_t)

        # Subtle cool-ice ambient glow centered behind the lens
        glow_d = math.hypot(nx + 0.10, ny + 0.10)
        glow = math.exp(-glow_d * glow_d * 3.2) * 0.14
        base_r += glow * 0.55
        base_g += glow * 0.72
        base_b += glow * 0.92

        # Subtle top-rim and inner-bevel highlight (Fluent Design border)
        inner_rim = 1.0 - smoothstep(0.0, 0.042, abs(d_box + 0.014))
        top_bias = clamp(0.65 - ny * 0.55, 0.12, 1.0)
        rim_strength = inner_rim * top_bias * 0.22
        base_r = lerp(base_r, 0.82, rim_strength)
        base_g = lerp(base_g, 0.87, rim_strength)
        base_b = lerp(base_b, 0.94, rim_strength)

        col = blend_over(col, (clamp(base_r), clamp(base_g), clamp(base_b), box_alpha))

    # 3. Magnifying lens + handle geometry
    # Lens center shifted slightly upper-left so handle balances cleanly inside squircle
    cx, cy = -0.10, -0.10
    ring_r = 0.34
    ring_half_w = 0.068  # slightly thicker so it stays crisp at 16px & 24px

    # Handle along 45-degree diagonal from lens rim toward bottom-right
    inv_sqrt2 = 0.70710678
    h_start = ring_r + ring_half_w * 0.75
    h_end = 0.68
    ax = cx + inv_sqrt2 * h_start
    ay = cy + inv_sqrt2 * h_start
    bx = cx + inv_sqrt2 * h_end
    by = cy + inv_sqrt2 * h_end

    d_handle = sd_segment(nx, ny, ax, ay, bx, by) - 0.068
    handle_alpha = 1.0 - smoothstep(-aa, aa, d_handle)

    # Subtle drop shadow behind lens & handle for depth
    d_lens_sh = abs(math.hypot(nx - cx, ny - (cy + 0.035)) - ring_r) - ring_half_w
    d_h_sh = sd_segment(nx, ny - 0.035, ax, ay, bx, by) - 0.068
    d_fg_sh = min(d_lens_sh, d_h_sh)
    if d_fg_sh < 0.08:
        fg_sh_a = (1.0 - smoothstep(-0.01, 0.075, d_fg_sh)) * 0.36 * box_alpha
        col = blend_over(col, (0.02, 0.03, 0.04, fg_sh_a))

    # Frosted cool-ice glass fill inside lens
    dist_center = math.hypot(nx - cx, ny - cy)
    glass_d = dist_center - (ring_r - ring_half_w * 0.4)
    glass_alpha = (1.0 - smoothstep(-aa, aa, glass_d))
    if glass_alpha > 0.001:
        # Subtle diagonal reflection inside glass
        refl = clamp(0.5 - (nx - cx + ny - cy) * 0.8) * 0.14
        col = blend_over(col, (0.58 + refl, 0.70 + refl, 0.84 + refl, glass_alpha * 0.16))

        # Crisp minimal "A" / chevron spark inside lens
        # Two clean strokes forming an apex at (cx, cy - 0.13) and legs down to +-0.12
        d_left = sd_segment(nx, ny, cx, cy - 0.125, cx - 0.115, cy + 0.115) - 0.030
        d_right = sd_segment(nx, ny, cx, cy - 0.125, cx + 0.115, cy + 0.115) - 0.030
        d_bar = sd_segment(nx, ny, cx - 0.062, cy + 0.035, cx + 0.062, cy + 0.035) - 0.024
        d_a = min(d_left, d_right, d_bar)
        a_alpha = (1.0 - smoothstep(-aa, aa, d_a)) * glass_alpha
        if a_alpha > 0.001:
            # Soft cool silver-ice glyph
            col = blend_over(col, (0.80, 0.87, 0.94, a_alpha * 0.90))

    # Handle render (slightly darker metallic slate than the ring for subtle separation)
    if handle_alpha > 0.001:
        ht = clamp(((nx - ax) + (ny - ay)) / ((bx - ax) + (by - ay) + 1e-6))
        hr = lerp(0.68, 0.48, ht)
        hg = lerp(0.73, 0.53, ht)
        hb = lerp(0.80, 0.61, ht)
        # Subtle perpendicular highlight along top-right side of handle
        perp = (nx - ax) * (-inv_sqrt2) + (ny - ay) * inv_sqrt2
        sheen = smoothstep(-0.04, 0.05, -perp) * 0.12
        col = blend_over(col, (clamp(hr + sheen), clamp(hg + sheen), clamp(hb + sheen), handle_alpha))

    # Lens ring render: clean brushed silver-pearl gradient
    d_ring = abs(dist_center - ring_r) - ring_half_w
    ring_alpha = 1.0 - smoothstep(-aa, aa, d_ring)
    if ring_alpha > 0.001:
        rt = clamp(((nx - cx) + (ny - cy) + ring_r * 2.0) / (ring_r * 4.0))
        rr = lerp(0.93, 0.65, rt)
        rg = lerp(0.95, 0.70, rt)
        rb = lerp(0.98, 0.77, rt)
        col = blend_over(col, (rr, rg, rb, ring_alpha))

    return col


def render_rgba(size: int, supersample: int = 4) -> bytes:
    """Render size x size RGBA image with NxN supersampling."""
    out = bytearray(size * size * 4)
    inv_s = 1.0 / supersample
    px_scale = 2.0 / size

    for y in range(size):
        for x in range(size):
            ar = ag = ab = aa = 0.0
            for sy in range(supersample):
                fy = (y + (sy + 0.5) * inv_s) / size * 2.0 - 1.0
                for sx in range(supersample):
                    fx = (x + (sx + 0.5) * inv_s) / size * 2.0 - 1.0
                    r, g, b, a = sample_icon(fx, fy, px_scale)
                    ar += r * a
                    ag += g * a
                    ab += b * a
                    aa += a
            n = float(supersample * supersample)
            aa /= n
            if aa > 1e-6:
                r = clamp((ar / n) / aa)
                g = clamp((ag / n) / aa)
                b = clamp((ab / n) / aa)
            else:
                r = g = b = 0.0
            idx = (y * size + x) * 4
            out[idx] = int(round(r * 255.0))
            out[idx + 1] = int(round(g * 255.0))
            out[idx + 2] = int(round(b * 255.0))
            out[idx + 3] = int(round(clamp(aa) * 255.0))
    return bytes(out)


def encode_png(width: int, height: int, rgba: bytes) -> bytes:
    """Encode RGBA bytes into a PNG file."""
    def chunk(tag: bytes, data: bytes) -> bytes:
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)

    ihdr = struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)
    raw_rows = bytearray()
    stride = width * 4
    for y in range(height):
        raw_rows.append(0)  # filter type 0 (None)
        raw_rows.extend(rgba[y * stride : (y + 1) * stride])
    idat = zlib.compress(bytes(raw_rows), 9)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", idat) + chunk(b"IEND", b"")


def encode_ico_dib(size: int, rgba: bytes) -> bytes:
    """Encode 32-bit BGRA DIB + 1-bit AND mask for classic Win32 ICO compatibility."""
    # BITMAPINFOHEADER (40 bytes), height is doubled for XOR + AND masks
    header = struct.pack(
        "<IIIHHIIIIII",
        40,          # biSize
        size,        # biWidth
        size * 2,    # biHeight (XOR + AND)
        1,           # biPlanes
        32,          # biBitCount
        0,           # biCompression (BI_RGB)
        size * size * 4,
        0, 0, 0, 0
    )
    xor_mask = bytearray(size * size * 4)
    # Bottom-up BGRA
    for y in range(size):
        src_y = size - 1 - y
        for x in range(size):
            si = (src_y * size + x) * 4
            di = (y * size + x) * 4
            xor_mask[di] = rgba[si + 2]      # B
            xor_mask[di + 1] = rgba[si + 1]  # G
            xor_mask[di + 2] = rgba[si]      # R
            xor_mask[di + 3] = rgba[si + 3]  # A

    # AND mask: 1-bit per pixel, rows padded to 4-byte boundary, bottom-up
    row_bytes = ((size + 31) // 32) * 4
    and_mask = bytearray(row_bytes * size)
    for y in range(size):
        src_y = size - 1 - y
        for x in range(size):
            a = rgba[(src_y * size + x) * 4 + 3]
            if a < 128:
                and_mask[y * row_bytes + (x // 8)] |= (0x80 >> (x % 8))

    return header + bytes(xor_mask) + bytes(and_mask)


def build_ico(sizes: list[int]) -> tuple[bytes, dict[int, bytes]]:
    rendered: dict[int, bytes] = {}
    payloads: list[tuple[int, bytes]] = []
    for sz in sizes:
        ss = 6 if sz <= 32 else 4
        rgba = render_rgba(sz, supersample=ss)
        rendered[sz] = rgba
        if sz >= 256:
            payload = encode_png(sz, sz, rgba)
        else:
            payload = encode_ico_dib(sz, rgba)
        payloads.append((sz, payload))

    header = struct.pack("<HHH", 0, 1, len(payloads))
    dir_entries = bytearray()
    offset = 6 + 16 * len(payloads)
    for sz, payload in payloads:
        dim = 0 if sz >= 256 else sz
        dir_entries.extend(struct.pack("<BBBBHHII", dim, dim, 0, 0, 1, 32, len(payload), offset))
        offset += len(payload)

    ico_bytes = header + bytes(dir_entries) + b"".join(p for _, p in payloads)
    return ico_bytes, rendered


def composite_on_bg(canvas: bytearray, cw: int, ch: int, ox: int, oy: int, size: int, rgba: bytes):
    for y in range(size):
        cy = oy + y
        if cy < 0 or cy >= ch:
            continue
        for x in range(size):
            cx = ox + x
            if cx < 0 or cx >= cw:
                continue
            si = (y * size + x) * 4
            di = (cy * cw + cx) * 4
            sa = rgba[si + 3] / 255.0
            inv = 1.0 - sa
            canvas[di] = int(round(rgba[si] * sa + canvas[di] * inv))
            canvas[di + 1] = int(round(rgba[si + 1] * sa + canvas[di + 1] * inv))
            canvas[di + 2] = int(round(rgba[si + 2] * sa + canvas[di + 2] * inv))
            canvas[di + 3] = 255


def build_preview(rendered: dict[int, bytes]) -> bytes:
    """Create a 560x320 preview image showing 256px hero + dark & light Windows 11 taskbar strips."""
    w, h = 560, 320
    canvas = bytearray(w * h * 4)
    # Neutral slate backdrop
    for y in range(h):
        for x in range(w):
            i = (y * w + x) * 4
            canvas[i], canvas[i + 1], canvas[i + 2], canvas[i + 3] = 36, 40, 48, 255

    # Left half: 256px hero icon
    composite_on_bg(canvas, w, h, 32, 32, 256, rendered[256])

    # Top-right: Windows 11 Dark Taskbar strip
    for y in range(44, 134):
        for x in range(310, 534):
            i = (y * w + x) * 4
            canvas[i], canvas[i + 1], canvas[i + 2], canvas[i + 3] = 28, 28, 30, 255
    composite_on_bg(canvas, w, h, 336, 77, 24, rendered[24])
    composite_on_bg(canvas, w, h, 384, 73, 32, rendered[32])
    composite_on_bg(canvas, w, h, 444, 65, 48, rendered[48])

    # Bottom-right: Windows 11 Light Taskbar strip
    for y in range(174, 264):
        for x in range(310, 534):
            i = (y * w + x) * 4
            canvas[i], canvas[i + 1], canvas[i + 2], canvas[i + 3] = 240, 242, 246, 255
    composite_on_bg(canvas, w, h, 336, 207, 24, rendered[24])
    composite_on_bg(canvas, w, h, 384, 203, 32, rendered[32])
    composite_on_bg(canvas, w, h, 444, 195, 48, rendered[48])

    return encode_png(w, h, bytes(canvas))


def main():
    os.makedirs("assets", exist_ok=True)
    sizes = [16, 24, 32, 48, 64, 128, 256]
    ico_bytes, rendered = build_ico(sizes)
    with open("assets/altsearch.ico", "wb") as f:
        f.write(ico_bytes)
    preview_png = build_preview(rendered)
    with open("assets/altsearch_preview.png", "wb") as f:
        f.write(preview_png)
    print(f"Generated assets/altsearch.ico ({len(ico_bytes)} bytes) and assets/altsearch_preview.png")


if __name__ == "__main__":
    main()
