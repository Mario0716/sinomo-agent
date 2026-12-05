#!/usr/bin/env python3
"""Draw the README architecture figure: the trust rings as a terraced stack.

The figure is a schematic, not a dependency graph. Each plate is one trust ring
and carries its important crates, grouped by function. A crate that builds on
others in its group sits one terrace higher and further back. Key crates are
thicker and carry the ring color on their front face.

Run from anywhere; it writes a light and a dark SVG under docs/assets/readme:

    python3 scripts/docs/readme_architecture.py

The crate selection, grouping and tiers are editorial. Ring membership must
match the `ring` each crate declares in its Cargo.toml.
"""

from __future__ import annotations

from pathlib import Path
from xml.sax.saxutils import escape

OUT_DIR = Path(__file__).resolve().parents[2] / "docs" / "assets" / "readme"

# (name, x0, x1, terrace level, tier) with x as a fraction of the plate width.
# Tier 1 is a key crate, 2 a normal one, 3 a minor one.
RINGS = [
    {
        "key": "r0",
        "title": "R0 · Foundation",
        "text": ["Identities, Raft cluster KV, networking", "and routing, events, objects."],
        "scale": 1.0,
        "groups": [("contracts", 0.0), ("control state", 0.3), ("network", 0.62)],
        "tiles": [
            ("base", 0.0, 0.13, 0, 3),
            ("object", 0.13, 0.28, 0, 2),
            ("events", 0.0, 0.28, 1, 2),
            ("service", 0.0, 0.28, 2, 2),
            ("local", 0.3, 0.44, 0, 3),
            ("storage", 0.44, 0.6, 0, 2),
            ("kv", 0.3, 0.6, 1, 1),
            ("node", 0.62, 1.0, 0, 2),
            ("network", 0.62, 1.0, 1, 1),
            ("cluster", 0.3, 1.0, 2, 1),
        ],
    },
    {
        "key": "r1",
        "title": "R1 · Trusted runtime",
        "text": ["Daemon, DFS/SIFS, build and rollout,", "policy, sandbox, device authority."],
        "scale": 0.9,
        "groups": [("files", 0.0), ("modules & host", 0.36), ("delivery", 0.66), ("authority", 0.86)],
        "tiles": [
            ("vfs", 0.0, 0.34, 0, 2),
            ("dfs", 0.0, 0.34, 1, 1),
            ("vfs-sifs", 0.0, 0.17, 2, 3),
            ("dfs-history", 0.17, 0.34, 2, 3),
            ("module-api", 0.36, 0.5, 0, 3),
            ("module", 0.5, 0.64, 0, 2),
            ("daemon", 0.36, 0.64, 1, 1),
            ("sandbox", 0.36, 0.64, 2, 2),
            ("build", 0.66, 0.84, 0, 2),
            ("rollout", 0.66, 0.84, 1, 1),
            ("eval", 0.66, 0.84, 2, 3),
            ("config", 0.86, 1.0, 0, 3),
            ("device", 0.86, 1.0, 1, 2),
            ("policy", 0.86, 1.0, 2, 2),
        ],
    },
    {
        "key": "r2",
        "title": "R2 · Services",
        "text": ["Agents, models, memory, perception,", "deliberation, actions."],
        "scale": 0.8,
        "groups": [("perception", 0.0), ("models", 0.32), ("agent", 0.58)],
        "tiles": [
            ("audio", 0.0, 0.1, 0, 3),
            ("video", 0.1, 0.2, 0, 3),
            ("gateway", 0.2, 0.3, 0, 3),
            ("fusion", 0.0, 0.15, 1, 3),
            ("voice", 0.15, 0.3, 1, 3),
            ("models", 0.32, 0.56, 0, 2),
            ("lm", 0.32, 0.56, 1, 1),
            ("memory", 0.58, 0.8, 0, 1),
            ("actions", 0.8, 1.0, 0, 2),
            ("agent", 0.58, 1.0, 1, 1),
            ("deliberation", 0.58, 0.8, 2, 3),
        ],
    },
    {
        "key": "application",
        "title": "Applications",
        "text": ["Graphical app, CLI and terminal", "interface, FUSE mount, Android shell."],
        "scale": 0.7,
        "groups": [("interfaces", 0.0), ("mount", 0.74)],
        "tiles": [
            ("app", 0.0, 0.4, 0, 1),
            ("cli", 0.4, 0.72, 0, 1),
            ("app-android", 0.0, 0.2, 1, 3),
            ("dfs-fuse", 0.74, 1.0, 0, 2),
        ],
    },
]

THEMES = {
    "light": {
        "ink": "#0b0f1a",
        "text": "#1f2633",
        "muted": "#667085",
        "plate_top": "#f1f3f6",
        "tile_top": "#ffffff",
        "tile_side": "#e6eaf0",
        "front": {2: "#dfe4ec", 3: "#ffffff"},
        "edge": "#0b0f1a",
        "dot": "#9aa3b5",
        "on_key": "#0b0f1a",
        "rings": {"r0": "#ff4b2b", "r1": "#6c4dff", "r2": "#2563ff", "application": "#00b4d8"},
        "ring_text": {"r0": "#d93a1d", "r1": "#5a3df0", "r2": "#1d4fe0", "application": "#0086a3"},
    },
    "dark": {
        "ink": "#e6edf3",
        "text": "#d5dbe4",
        "muted": "#8b949e",
        "plate_top": "#141a25",
        "tile_top": "#212a3a",
        "tile_side": "#161c28",
        "front": {2: "#2f3a4f", 3: "#212a3a"},
        "edge": "#93a0b5",
        "dot": "#4a5568",
        "on_key": "#e6edf3",
        "rings": {"r0": "#ff5a3c", "r1": "#7c61ff", "r2": "#3b74ff", "application": "#12b8da"},
        "ring_text": {"r0": "#ff7a61", "r1": "#a08cff", "r2": "#78a0ff", "application": "#45cde8"},
    },
}

MONO = "ui-monospace, SFMono-Regular, 'SF Mono', Menlo, Consolas, 'Liberation Mono', monospace"
SANS = "-apple-system, BlinkMacSystemFont, 'Segoe UI', Helvetica, Arial, sans-serif"

# World units; x is right, y is up, z is toward the viewer.
PLATE_W = 360.0
TILE_D = 20.0
SHIFT = 15.0  # each terrace sits this much further back
STRIP = 11.0  # plate strip in front of the tiles, for group names
PLATE_D = STRIP + TILE_D + 2 * SHIFT + 3
PLATE_H = 3.6
STEP_Y = 6.0
THICK = {1: 5.0, 2: 3.6, 3: 2.4}
FONT = {1: 15.5, 2: 12.5, 3: 10.5}
INSET = 0.8
RING_GAP = 60.0
# Cabinet oblique projection: widths and heights keep their direction, so labels sit
# square on the tiles, and depth recedes up and to the right.
RECEDE_X = 0.36
RECEDE_Y = 0.52
SCALE = 2.4  # pixels per world unit

LEGEND_W = 286.0
LEGEND_GAP = 26.0


def project(x: float, y: float, z: float) -> tuple[float, float]:
    return (x - RECEDE_X * z) * SCALE, (RECEDE_Y * z - y) * SCALE


def paint_order(x: float, z: float) -> tuple[float, float]:
    """Far tiles first, then left to right, so nearer faces cover the ones behind."""
    return (z, x)


def points(corners: list[tuple[float, float, float]]) -> str:
    return " ".join(f"{px:.1f},{py:.1f}" for px, py in (project(*c) for c in corners))


def box(x0, x1, y0, y1, z0, z1, top, front, side, edge, opacity) -> str:
    """Top, front and right faces of an axis-aligned box; the others face away."""
    faces = [
        (side, [(x1, y0, z1), (x1, y0, z0), (x1, y1, z0), (x1, y1, z1)]),
        (top, [(x0, y1, z1), (x1, y1, z1), (x1, y1, z0), (x0, y1, z0)]),
        (front, [(x0, y0, z1), (x1, y0, z1), (x1, y1, z1), (x0, y1, z1)]),
    ]
    return "".join(
        f'<polygon points="{points(corners)}" fill="{fill}" stroke="{edge}" '
        f'stroke-opacity="{opacity}" stroke-width="1" stroke-linejoin="round"/>'
        for fill, corners in faces
    )


def render(theme: dict) -> str:
    body: list[str] = []
    labels: list[str] = []
    bounds: list[tuple[float, float]] = []
    count = len(RINGS)

    def note(px: float, py: float) -> None:
        bounds.append((px, py))

    # A dotted floor and its outline under the bottom ring.
    floor_y = -(count - 1) / 2 * RING_GAP - 14
    half_w, half_d = PLATE_W / 2 + 3, PLATE_D / 2 + 8
    dots = []
    steps_x = int(2 * half_w // 9)
    steps_z = int(2 * half_d // 9)
    for i in range(steps_x + 1):
        for j in range(steps_z + 1):
            px, py = project(-half_w + i * 2 * half_w / steps_x, floor_y, -half_d + j * 2 * half_d / steps_z)
            dots.append(f'<circle cx="{px:.1f}" cy="{py:.1f}" r="0.9"/>')
    body.append(f'<g fill="{theme["dot"]}">{"".join(dots)}</g>')
    outline = [(-half_w, floor_y, half_d), (half_w, floor_y, half_d), (half_w, floor_y, -half_d), (-half_w, floor_y, -half_d)]
    body.append(
        f'<polygon points="{points(outline)}" fill="none" stroke="{theme["rings"]["r0"]}" stroke-width="1"/>'
    )
    for corner in outline:
        note(*project(*corner))

    stack_left = min(px for px, _ in bounds)
    legend_right = stack_left - LEGEND_GAP
    legend_left = legend_right - LEGEND_W

    for index, ring in enumerate(RINGS):
        color = theme["rings"][ring["key"]]
        width = PLATE_W * ring["scale"]
        base = (index - (count - 1) / 2) * RING_GAP
        top = base + PLATE_H / 2
        front = PLATE_D / 2 - STRIP

        def x_at(fraction: float) -> float:
            return -width / 2 + fraction * width

        body.append(
            box(-width / 2 - 3, width / 2 + 3, base - PLATE_H / 2, top, -PLATE_D / 2, PLATE_D / 2,
                theme["plate_top"], color, color, theme["edge"], 0.9)
        )
        for corner_x in (-width / 2 - 3, width / 2 + 3):
            for corner_z in (-PLATE_D / 2, PLATE_D / 2):
                note(*project(corner_x, base - PLATE_H / 2, corner_z))
                note(*project(corner_x, top + 3 * STEP_Y, corner_z))

        for name, start in ring["groups"]:
            px, py = project(x_at(start) + 1, top, PLATE_D / 2 - STRIP / 2)
            labels.append(
                f'<text x="{px:.1f}" y="{py:.1f}" font-family="{MONO}" font-size="9.5" '
                f'letter-spacing="1.3" fill="{theme["muted"]}" dominant-baseline="central">'
                f"{escape(name.upper())}</text>"
            )

        tiles = []
        for name, start, end, level, tier in ring["tiles"]:
            x0, x1 = x_at(start) + INSET, x_at(end) - INSET
            z1 = front - level * SHIFT
            z0 = z1 - TILE_D
            y0 = top + level * STEP_Y
            y1 = y0 + THICK[tier]
            face = color if tier == 1 else theme["front"][tier]
            shape = box(x0, x1, y0, y1, z0, z1, theme["tile_top"], face, theme["tile_side"],
                        theme["edge"], 0.6 if tier == 3 else 0.85)
            tiles.append((paint_order((x0 + x1) / 2, (z0 + z1) / 2), shape))
            # The name sits on the top face, in the strip the terrace above leaves visible.
            px, py = project(x0 + 3.2, y1, z1 - SHIFT * 0.5)
            labels.append(
                f'<text x="{px:.1f}" y="{py:.1f}" font-family="{MONO}" font-size="{FONT[tier]}" '
                f'font-weight="{600 if tier == 1 else 400}" '
                f'fill="{theme["muted"] if tier == 3 else theme["ink"]}" '
                f'dominant-baseline="central">{escape(name)}</text>'
            )
        body.extend(shape for _, shape in sorted(tiles, key=lambda tile: tile[0]))

        # Ring legend, tied to the plate's front-left corner.
        corner_x, corner_y = project(-width / 2 - 3, top, PLATE_D / 2)
        body.append(
            f'<line x1="{legend_right:.1f}" y1="{corner_y:.1f}" x2="{corner_x:.1f}" y2="{corner_y:.1f}" '
            f'stroke="{color}" stroke-width="1" stroke-dasharray="2 3"/>'
        )
        body.append(
            f'<rect x="{legend_left:.1f}" y="{corner_y - 1.5:.1f}" width="{LEGEND_W:.1f}" height="3" fill="{color}"/>'
        )
        labels.append(
            f'<text x="{legend_left:.1f}" y="{corner_y + 22:.1f}" font-family="{SANS}" font-size="16" '
            f'font-weight="600" fill="{theme["ring_text"][ring["key"]]}">{escape(ring["title"])}</text>'
        )
        for line_index, line in enumerate(ring["text"]):
            labels.append(
                f'<text x="{legend_left:.1f}" y="{corner_y + 42 + line_index * 17:.1f}" font-family="{SANS}" '
                f'font-size="12.5" fill="{theme["text"]}">{escape(line)}</text>'
            )
        note(legend_left, corner_y - 2)
        note(legend_left, corner_y + 42 + len(ring["text"]) * 17)

    xs = [px for px, _ in bounds]
    ys = [py for _, py in bounds]
    pad = 24
    caption_h = 34
    min_x, min_y = min(xs) - pad, min(ys) - pad
    width = max(xs) - min(xs) + 2 * pad
    height = max(ys) - min(ys) + 2 * pad + caption_h
    caption_y = min_y + height - pad
    labels.append(
        f'<text x="{min_x + pad:.1f}" y="{caption_y:.1f}" font-family="{MONO}" font-size="11" '
        f'fill="{theme["muted"]}">Schematic: trust rings and their key crates, grouped by function. '
        f"Lower rings never depend on higher ones.</text>"
    )
    return (
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="{min_x:.1f} {min_y:.1f} {width:.1f} {height:.1f}" '
        f'width="{width:.0f}" height="{height:.0f}" role="img" aria-labelledby="title desc">\n'
        "<title id=\"title\">Sinomo Agent architecture</title>\n"
        '<desc id="desc">Four trust rings stacked bottom to top: R0 foundation, R1 trusted runtime, '
        "R2 services, and applications, each showing its key crates grouped by function.</desc>\n"
        + "\n".join(body)
        + "\n"
        + "\n".join(labels)
        + "\n</svg>\n"
    )


def main() -> None:
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    for name, theme in THEMES.items():
        path = OUT_DIR / f"architecture-{name}.svg"
        path.write_text(render(theme), encoding="utf-8", newline="\n")
        print(f"wrote {path}")


if __name__ == "__main__":
    main()
