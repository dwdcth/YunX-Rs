#!/usr/bin/env python3
"""Generate a macOS HIG-compliant transparent AppIcon.icns.

Features:
- Prefers the high-res 748x748 upstream icon (falls back to crates/yunx-app/assets/appicon.png).
- Removes the pure-white exterior background via 4-connected border flood-fill plus dark-enclosed
  ribbon-loop pockets (preserving light hair, scarf, eyes, teeth, and white scarf doodle).
- Cleans tiny disconnected edge dust and decontaminates 1-2px bright fringe against white halo.
- Fits into an 824x824 centered body on a 1024x1024 transparent canvas (macOS Big Sur+ grid)
  with subtle edge rounding only on hard cropped borders and a soft silhouette drop shadow.
"""
from __future__ import annotations

from collections import deque
import sys
from pathlib import Path

from PIL import Image, ImageDraw, ImageFilter

DEFAULT_SOURCES = [
    "upstream/YunX-Desktop/desktop/src/main/resources/icon.png",
    "crates/yunx-app/assets/appicon.png",
]
ICNS_SIZES = [(16, 16), (32, 32), (64, 64), (128, 128), (256, 256), (512, 512), (1024, 1024)]


def is_white_bg(r: int, g: int, b: int, a: int, lo_min: int = 245, chroma_max: int = 10) -> bool:
    if a < 20:
        return True
    lo = min(r, g, b)
    hi = max(r, g, b)
    return lo >= lo_min and (hi - lo) <= chroma_max


def remove_white_background(src: Image.Image) -> Image.Image:
    rgba = src.convert("RGBA")
    w, h = rgba.size
    px = rgba.load()

    # 1. Exterior 4-connected flood-fill from image perimeter.
    bg_mask = [[False] * w for _ in range(h)]
    q: deque[tuple[int, int]] = deque()

    def push(x: int, y: int) -> None:
        if 0 <= x < w and 0 <= y < h and not bg_mask[y][x]:
            if is_white_bg(*px[x, y]):
                bg_mask[y][x] = True
                q.append((x, y))

    for x in range(w):
        push(x, 0)
        push(x, h - 1)
    for y in range(h):
        push(0, y)
        push(w - 1, y)

    while q:
        x, y = q.popleft()
        push(x - 1, y)
        push(x + 1, y)
        push(x, y - 1)
        push(x, y + 1)

    # 2. Clear large pure-white pockets completely enclosed by dark ink (e.g. hat ribbon loops),
    # while leaving eye highlights, teeth, hair shine, and the white cat doodle untouched.
    # Scan up to 4px past each boundary pixel to skip soft anti-aliased gray fringes inside ink.
    seen = [[False] * w for _ in range(h)]
    min_pocket_area = max(24, int(300 * (w * h) / (748 * 748)))
    reach = max(4, int(round(8 * w / 748)))
    for sy in range(h):
        for sx in range(w):
            if bg_mask[sy][sx] or seen[sy][sx] or not is_white_bg(*px[sx, sy], lo_min=248, chroma_max=7):
                continue
            comp: list[tuple[int, int]] = []
            border_dirs: list[tuple[int, int, int, int]] = []
            cq: deque[tuple[int, int]] = deque([(sx, sy)])
            seen[sy][sx] = True
            while cq:
                x, y = cq.popleft()
                comp.append((x, y))
                for dx, dy in ((-1, 0), (1, 0), (0, -1), (0, 1)):
                    nx, ny = x + dx, y + dy
                    if not (0 <= nx < w and 0 <= ny < h):
                        continue
                    if bg_mask[ny][nx] or seen[ny][nx]:
                        continue
                    if is_white_bg(*px[nx, ny], lo_min=248, chroma_max=7):
                        seen[ny][nx] = True
                        cq.append((nx, ny))
                    else:
                        border_dirs.append((x, y, dx, dy))
            if len(comp) >= min_pocket_area and border_dirs:
                dark_hits = 0
                for x, y, dx, dy in border_dirs:
                    for step in range(1, reach + 1):
                        tx, ty = x + dx * step, y + dy * step
                        if not (0 <= tx < w and 0 <= ty < h):
                            break
                        r, g, b, _ = px[tx, ty]
                        if (r + g + b) / 3.0 < 120:
                            dark_hits += 1
                            break
                if dark_hits / len(border_dirs) >= 0.70:
                    for x, y in comp:
                        bg_mask[y][x] = True

    # 3. Drop tiny disconnected foreground specks left behind along the outer edge.
    fg_seen = [[False] * w for _ in range(h)]
    main_comp: set[tuple[int, int]] = set()
    max_comp: list[tuple[int, int]] = []
    for sy in range(h):
        for sx in range(w):
            if bg_mask[sy][sx] or fg_seen[sy][sx]:
                continue
            comp = []
            cq = deque([(sx, sy)])
            fg_seen[sy][sx] = True
            while cq:
                x, y = cq.popleft()
                comp.append((x, y))
                for nx, ny in ((x - 1, y), (x + 1, y), (x, y - 1), (x, y + 1)):
                    if 0 <= nx < w and 0 <= ny < h and not bg_mask[ny][nx] and not fg_seen[ny][nx]:
                        fg_seen[ny][nx] = True
                        cq.append((nx, ny))
            if len(comp) > len(max_comp):
                max_comp = comp
    main_comp.update(max_comp)
    keep_min = max(12, int(60 * (w * h) / (748 * 748)))
    # Re-scan to mark only disconnected specks smaller than keep_min as background.
    fg_seen = [[False] * w for _ in range(h)]
    for sy in range(h):
        for sx in range(w):
            if bg_mask[sy][sx] or fg_seen[sy][sx] or (sx, sy) in main_comp:
                continue
            comp = []
            cq = deque([(sx, sy)])
            fg_seen[sy][sx] = True
            while cq:
                x, y = cq.popleft()
                comp.append((x, y))
                for nx, ny in ((x - 1, y), (x + 1, y), (x, y - 1), (x, y + 1)):
                    if 0 <= nx < w and 0 <= ny < h and not bg_mask[ny][nx] and not fg_seen[ny][nx]:
                        fg_seen[ny][nx] = True
                        cq.append((nx, ny))
            if len(comp) < keep_min:
                for x, y in comp:
                    bg_mask[y][x] = True

    out = rgba.copy()
    opx = out.load()
    for y in range(h):
        for x in range(w):
            if bg_mask[y][x]:
                opx[x, y] = (0, 0, 0, 0)

    # 4. Soft white-halo decontamination along pixels bordering transparent background.
    decontam = out.copy()
    dpx = decontam.load()
    for y in range(h):
        for x in range(w):
            if bg_mask[y][x]:
                continue
            touches_bg = False
            for dy in (-1, 0, 1):
                for dx in (-1, 0, 1):
                    if dx == 0 and dy == 0:
                        continue
                    nx, ny = x + dx, y + dy
                    if 0 <= nx < w and 0 <= ny < h and bg_mask[ny][nx]:
                        touches_bg = True
                        break
                if touches_bg:
                    break
            if not touches_bg:
                continue
            r, g, b, a = opx[x, y]
            if a == 0:
                continue
            lo = min(r, g, b)
            hi = max(r, g, b)
            if lo >= 200 and (hi - lo) <= 35:
                dist = 255.0 - (r + g + b) / 3.0
                new_a = max(0, min(255, int(round(a * (dist / 55.0)))))
                if new_a > 10:
                    af = new_a / 255.0
                    nr = max(0, min(255, int(round((r - 255.0 * (1.0 - af)) / af))))
                    ng = max(0, min(255, int(round((g - 255.0 * (1.0 - af)) / af))))
                    nb = max(0, min(255, int(round((b - 255.0 * (1.0 - af)) / af))))
                    dpx[x, y] = (nr, ng, nb, new_a)
                else:
                    dpx[x, y] = (0, 0, 0, 0)
    return decontam


def make_squircle_mask(canvas: int, body: int, power: float = 5.0, ss: int = 4) -> Image.Image:
    """Create a supersampled anti-aliased centered superellipse (Apple squircle) mask."""
    c = canvas * ss
    b = body * ss
    half = b / 2.0
    cx = cy = c / 2.0
    offset = (c - b) / 2.0
    q = int(round(cx))

    mask = Image.new("L", (c, c), 0)
    px = mask.load()
    draw = ImageDraw.Draw(mask)
    inv_half = 1.0 / half
    for y in range(int(offset), q):
        ny = abs((y + 0.5) - cy) * inv_half
        if ny >= 1.0:
            continue
        rem = 1.0 - ny**power
        if rem <= 0.0:
            continue
        x_lim = cx - half * (rem ** (1.0 / power))
        x_start = max(int(offset), int(x_lim))
        x_frac = max(0.0, min(1.0, x_start + 1 - x_lim))
        edge_alpha = int(round(x_frac * 255))
        y2 = c - 1 - y
        x_r = c - 1 - x_start
        px[x_start, y] = edge_alpha
        px[x_r, y] = edge_alpha
        px[x_start, y2] = edge_alpha
        px[x_r, y2] = edge_alpha
        if x_start + 1 <= x_r - 1:
            draw.line([(x_start + 1, y), (x_r - 1, y)], fill=255)
            draw.line([(x_start + 1, y2), (x_r - 1, y2)], fill=255)
    return mask.resize((canvas, canvas), Image.Resampling.LANCZOS)


def render_macos_icon(
    src_path: Path,
    canvas: int = 1024,
    body: int = 824,
    transparent_bg: bool = True,
) -> Image.Image:
    src = Image.open(src_path).convert("RGBA")
    if src.width != src.height:
        side = min(src.width, src.height)
        left = (src.width - side) // 2
        top = (src.height - side) // 2
        src = src.crop((left, top, left + side, top + side))

    offset = (canvas - body) // 2
    sq_mask = make_squircle_mask(canvas=canvas, body=body, power=5.0, ss=4)

    placed = Image.new("RGBA", (canvas, canvas), (0, 0, 0, 0))
    if transparent_bg:
        cutout = remove_white_background(src).resize((body, body), Image.Resampling.LANCZOS)
        placed.paste(cutout, (offset, offset), cutout)
        # Intersect with the macOS squircle only to neatly round off the hard cropped
        # lower-right coat edge without introducing any white background.
        fg_alpha = placed.getchannel("A")
        placed.putalpha(Image.composite(fg_alpha, Image.new("L", (canvas, canvas), 0), sq_mask))
        shadow_source = placed.getchannel("A")
    else:
        bg = Image.new("RGBA", src.size, (255, 255, 255, 255))
        bg.alpha_composite(src)
        body_img = bg.resize((body, body), Image.Resampling.LANCZOS)
        placed.paste(body_img, (offset, offset))
        placed.putalpha(sq_mask)
        shadow_source = sq_mask

    shadow_alpha = shadow_source.point(lambda v: int(v * 0.28)).filter(ImageFilter.GaussianBlur(radius=14))
    shadow = Image.new("RGBA", (canvas, canvas), (0, 0, 0, 0))
    shadow.putalpha(shadow_alpha)

    out = Image.new("RGBA", (canvas, canvas), (0, 0, 0, 0))
    out.alpha_composite(shadow, dest=(0, 12))
    out.alpha_composite(placed)
    return out


def render_tight_png(src_path: Path, size: int = 128, body_ratio: float = 0.96) -> Image.Image:
    """Render a crisp transparent cutout PNG suited for system tray, window, and Linux desktop icons.

    Uses minimal padding and no drop shadow so the silhouette stays large and legible at 16-24px.
    """
    src = Image.open(src_path).convert("RGBA")
    if src.width != src.height:
        side = min(src.width, src.height)
        left = (src.width - side) // 2
        top = (src.height - side) // 2
        src = src.crop((left, top, left + side, top + side))

    cutout = remove_white_background(src)
    # Trim excess outer transparency so the character fills the tray/menu-bar slot cleanly.
    bbox = cutout.getchannel("A").point(lambda v: 255 if v > 32 else 0).getbbox()
    if bbox:
        bw = bbox[2] - bbox[0]
        bh = bbox[3] - bbox[1]
        side = max(bw, bh)
        sq = Image.new("RGBA", (side, side), (0, 0, 0, 0))
        sq.paste(cutout.crop(bbox), ((side - bw) // 2, (side - bh) // 2))
        cutout = sq

    body = max(1, int(round(size * body_ratio)))
    offset = (size - body) // 2
    # Work at 2x then downsample for ultra-crisp edges at 128px and 18-24px tray sizes.
    hi = max(size * 2, 256)
    hi_body = max(1, int(round(hi * body_ratio)))
    hi_off = (hi - hi_body) // 2
    hi_img = Image.new("RGBA", (hi, hi), (0, 0, 0, 0))
    resized = cutout.resize((hi_body, hi_body), Image.Resampling.LANCZOS)
    hi_img.paste(resized, (hi_off, hi_off), resized)

    # Gently round only the hard cropped lower-right corner to match the macOS icon silhouette.
    sq_mask = make_squircle_mask(canvas=hi, body=hi_body, power=5.0, ss=2)
    fg_alpha = hi_img.getchannel("A")
    hi_img.putalpha(Image.composite(fg_alpha, Image.new("L", (hi, hi), 0), sq_mask))
    _ = offset
    return hi_img.resize((size, size), Image.Resampling.LANCZOS)


def main() -> int:
    args = sys.argv[1:]
    transparent_bg = True
    png_out: Path | None = None
    ico_out: Path | None = None
    png_size = 128
    if "--keep-bg" in args:
        transparent_bg = False
        args.remove("--keep-bg")
    if "--ico" in args:
        idx = args.index("--ico")
        if idx + 1 >= len(args):
            print("Error: --ico requires an output path", file=sys.stderr)
            return 2
        ico_out = Path(args[idx + 1])
        del args[idx : idx + 2]
    if "--appicon-png" in args:
        idx = args.index("--appicon-png")
        if idx + 1 >= len(args):
            print("Error: --appicon-png requires an output path", file=sys.stderr)
            return 2
        png_out = Path(args[idx + 1])
        del args[idx : idx + 2]
    if "--size" in args:
        idx = args.index("--size")
        if idx + 1 >= len(args):
            print("Error: --size requires an integer", file=sys.stderr)
            return 2
        png_size = int(args[idx + 1])
        del args[idx : idx + 2]

    if ico_out is not None and len(args) <= 1:
        src_path = Path(args[0]) if len(args) == 1 and args[0] else next(
            (Path(p) for p in DEFAULT_SOURCES if Path(p).is_file()), None
        )
        if src_path is None or not src_path.is_file():
            print("Error: source icon not found", file=sys.stderr)
            return 1
        ico_out.parent.mkdir(parents=True, exist_ok=True)
        # Render at 256px transparent tight cutout, then encode multi-size Windows ICO.
        base = render_tight_png(src_path, size=256)
        ico_sizes = [(16, 16), (24, 24), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)]
        base.save(ico_out, format="ICO", sizes=ico_sizes)
        print(f"Generated {ico_out} from {src_path} (multi-size ICO, transparent)")
        return 0

    if png_out is not None and len(args) <= 1:
        src_path = Path(args[0]) if len(args) == 1 and args[0] else next(
            (Path(p) for p in DEFAULT_SOURCES if Path(p).is_file()), None
        )
        if src_path is None or not src_path.is_file():
            print("Error: source icon not found", file=sys.stderr)
            return 1
        png_out.parent.mkdir(parents=True, exist_ok=True)
        out_img = render_tight_png(src_path, size=png_size)
        out_img.save(png_out, format="PNG", optimize=True)
        print(f"Generated {png_out} from {src_path} ({png_size}x{png_size}, transparent)")
        return 0

    if len(args) < 1 or len(args) > 3:
        print(
            "Usage: make-macos-icns.py [--keep-bg] <out.icns> [src.png] [preview.png]\n"
            "       make-macos-icns.py --appicon-png <out.png> [--size 128] [src.png]\n"
            "       make-macos-icns.py --ico <out.ico> [src.png]",
            file=sys.stderr,
        )
        return 2

    out_icns = Path(args[0])
    if len(args) >= 2 and args[1]:
        src_path = Path(args[1])
    else:
        src_path = next((Path(p) for p in DEFAULT_SOURCES if Path(p).is_file()), None)
        if src_path is None:
            print("Error: no source icon found", file=sys.stderr)
            return 1

    preview_path = Path(args[2]) if len(args) == 3 else None
    if not src_path.is_file():
        print(f"Error: source icon not found: {src_path}", file=sys.stderr)
        return 1

    out_icns.parent.mkdir(parents=True, exist_ok=True)
    icon = render_macos_icon(src_path, transparent_bg=transparent_bg)
    icon.save(out_icns, format="ICNS", sizes=ICNS_SIZES)
    if preview_path is not None:
        preview_path.parent.mkdir(parents=True, exist_ok=True)
        icon.save(preview_path, format="PNG")
    mode = "transparent" if transparent_bg else "opaque-squircle"
    print(f"Generated {out_icns} from {src_path} (1024 grid, 824 body, {mode})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
