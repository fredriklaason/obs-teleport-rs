"""Draw the README's diagrams, each in a light and a dark variant.

    python3 assets/readme/make.py

Writes overview, latency, audio-tracks and strip-streaming (.svg and
-dark.svg) next to this file. The README shows them with <picture>, so
GitHub picks the variant that matches the reader's theme. The variants
differ only in their <style> colours: change a diagram here, not in the
SVGs, and run this again. The network timings come from docs/SETUP.md.
"""
from pathlib import Path

OUT = Path(__file__).resolve().parent

THEMES = {
    "light": dict(ink="#1f2328", mut="#59636e", line="#d1d9e0", faint="#f6f8fa",
                  bg="#ffffff", wire="#d8dee4", a="#6D4CFF", b="#0E9FBC", hatch="#afb8c1"),
    "dark": dict(ink="#f0f6fc", mut="#9198a1", line="#3d444d", faint="#151b23",
                 bg="#0d1117", wire="#2f353d", a="#8F7BFF", b="#16A9C7", hatch="#656c76"),
}

FONT = "-apple-system, BlinkMacSystemFont, 'Segoe UI', 'Noto Sans', Helvetica, Arial, sans-serif"


def network_timings():
    """Read median / p95 pairs in milliseconds from the setup guide."""
    guide = (OUT.parents[1] / "docs" / "SETUP.md").read_text()
    header = "| Stream | Gigabit Ethernet | 2.5 GbE |"
    _, found, following = guide.partition(header)
    if not found:
        raise ValueError("Missing network timing table in docs/SETUP.md")
    table = following.strip().split("\n\n", 1)[0]

    def pair(cell):
        median, p95 = cell.replace("**", "").split(" ms")[0].split(" / ")
        return float(median), float(p95)

    for row in table.splitlines()[1:]:
        stream, gigabit, faster = row.strip("| ").split(" | ")
        resolution, codec = stream.split(", ")
        yield resolution, codec, pair(gigabit), pair(faster)


LATENCY = list(network_timings())


def style(t):
    return f"""<style>
    text {{ font-family: {FONT}; font-variant-numeric: tabular-nums; }}
    .t {{ fill: {t['ink']}; }}
    .m {{ fill: {t['mut']}; }}
    .cap {{ fill: {t['mut']}; font-size: 11px; font-weight: 600; letter-spacing: 0.08em; }}
    .box {{ fill: none; stroke: {t['line']}; stroke-width: 1; }}
    .rule {{ stroke: {t['line']}; stroke-width: 1; }}
    .grid {{ stroke: {t['line']}; stroke-width: 1; opacity: 0.6; }}
    .faint {{ fill: {t['faint']}; }}
    .wire {{ fill: {t['wire']}; }}
    .bg {{ fill: {t['bg']}; }}
    .a {{ fill: {t['a']}; }}
    .as {{ stroke: {t['a']}; fill: none; }}
    .b {{ fill: {t['b']}; }}
    .bs {{ stroke: {t['b']}; fill: none; }}
    .ts {{ stroke: {t['ink']}; }}
    .ms {{ stroke: {t['mut']}; fill: none; }}
    .hatch-line {{ stroke: {t['hatch']}; stroke-width: 1.5; }}
  </style>"""


def svg(w, h, label, body, t):
    return f"""<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {w} {h}" width="{w}" height="{h}" role="img" aria-label="{label}">
  {style(t)}
{body}
</svg>
"""


def port(x, y, cls="a"):
    return f'<circle cx="{x}" cy="{y}" r="5" class="bg"/><circle cx="{x}" cy="{y}" r="3.5" class="{cls}"/>'


def arrow(x, y, cls, left=False):
    """A small open arrowhead whose tip is at (x, y)."""
    d = -1 if left else 1
    return f'<path d="M{x-7*d} {y-4.5} L{x} {y} L{x-7*d} {y+4.5}" class="{cls}" stroke-width="1.5" stroke-linejoin="round"/>'


# ---------------------------------------------------------------- overview
def overview(t):
    L, R = 0.5, 579.5          # left box x, right box x
    BW = 300                  # box width
    TOP, BOT = 40, 262
    rows = [96, 156, 216]
    out = []
    # boxes and captions
    out.append(f'<text x="{L+0.5}" y="26" class="cap">GAMING PC</text>')
    out.append(f'<text x="{R+0.5}" y="26" class="cap">STREAMING PC</text>')
    out.append(f'<rect x="{L}" y="{TOP}" width="{BW}" height="{BOT-TOP}" rx="8" class="box"/>')
    out.append(f'<rect x="{R}" y="{TOP}" width="{BW}" height="{BOT-TOP}" rx="8" class="box"/>')

    left = [("Program output", "with its audio tracks and canvases"),
            ("One source", "a camera or an overlay, with alpha"),
            ("A whole scene", "or any other source")]
    px, py = L + BW, 161
    for (title, sub), y in zip(left, rows):
        out.append(f'<text x="20" y="{y}" font-size="14" font-weight="600" class="t">{title}</text>')
        out.append(f'<text x="20" y="{y+18}" font-size="12" class="m">{sub}</text>')
        ly = y + 5
        out.append(f'<path d="M262 {ly} C282 {ly} 280 {py} {px} {py}" class="as" stroke-width="1.5"/>')
        out.append(f'<circle cx="262" cy="{ly}" r="2.5" class="a"/>')

    right = [("Teleport RS source", "the picture, with its latency"),
             ("Audio Track sources", "one mixer fader per track")]
    rx = R
    for (title, sub), y in zip(right, rows[:2]):
        ly = y + 5
        out.append(f'<path d="M{rx} {py} C{rx+10} {py} {rx+8} {ly} {rx+18} {ly}" class="as" stroke-width="1.5"/>')
        out.append(f'<text x="{rx+24}" y="{y}" font-size="14" font-weight="600" class="t">{title}</text>')
        out.append(f'<text x="{rx+24}" y="{y+18}" font-size="12" class="m">{sub}</text>')
    out.append(f'<line x1="{rx+20}" y1="{rows[2]-26}" x2="{R+BW-20}" y2="{rows[2]-26}" class="rule"/>')
    out.append(f'<text x="{rx+24}" y="{rows[2]}" font-size="14" font-weight="600" class="t">Stream and record</text>')
    out.append(f'<text x="{rx+24}" y="{rows[2]+18}" font-size="12" class="m">with any encoder and settings</text>')

    # the link
    out.append(f'<line x1="{px}" y1="{py}" x2="{R}" y2="{py}" class="as" stroke-width="2"/>')
    out.append(port(px, py))
    out.append(port(R, py))
    cx = (px + R) / 2
    median = next(gbe[0] for res, codec, gbe, _ in LATENCY if (res, codec) == ("1080p60", "JPEG 90"))
    out.append(f'<text x="{cx}" y="80" text-anchor="middle" font-size="28" font-weight="600" class="t">{median:.1f} ms</text>')
    out.append(f'<text x="{cx}" y="101" text-anchor="middle" font-size="12" class="m">1080p60 JPEG · simulated gigabit</text>')
    out.append(f'<text x="{cx}" y="119" text-anchor="middle" font-size="12" class="m">Median to decode, before OBS playback</text>')
    out.append(f'<text x="{cx}" y="150" text-anchor="middle" font-size="13" class="t">JPEG, HEVC or H.264</text>')
    out.append(f'<text x="{cx}" y="181" text-anchor="middle" font-size="12" class="m">over Ethernet or Wi-Fi</text>')
    out.append(f'<text x="{cx}" y="228" text-anchor="middle" font-size="12" class="m">found by name, no IP addresses</text>')
    out.append(f'<text x="{cx}" y="246" text-anchor="middle" font-size="12" class="m">optional encryption with a code</text>')
    return svg(880, 266, f"Teleport RS sends OBS's program output, one source or a scene from the gaming PC as JPEG, HEVC or H.264. On the streaming PC a Teleport RS source shows the picture and Audio Track sources give each track its own fader. The streaming PC streams and records. For 1080p60 JPEG over simulated gigabit, median time from encoder input to decoded frame was {median:.1f} ms before OBS playback.", "\n".join("  " + s for s in out), t)


# ---------------------------------------------------------------- latency chart
def latency(t):
    X0, X1, MAX = 196, 860, 24
    def X(ms): return X0 + (X1 - X0) * ms / MAX
    out = []
    out.append('<text x="0" y="18" font-size="15" font-weight="600" class="t">Frame delivery before OBS playback</text>')
    out.append('<text x="0" y="38" font-size="12" class="m">Encoder input to decoded frame, median (bar) / p95 (tick) in milliseconds. Game scene at 60 fps on simulated links.</text>')
    # legend
    out.append(f'<rect x="{X1-232}" y="8" width="12" height="12" rx="2" class="a"/>')
    out.append(f'<text x="{X1-214}" y="18.5" font-size="12" class="t">Gigabit Ethernet</text>')
    out.append(f'<rect x="{X1-94}" y="8" width="12" height="12" rx="2" class="b"/>')
    out.append(f'<text x="{X1-76}" y="18.5" font-size="12" class="t">2.5 GbE</text>')

    top, step, bh, gap = 68, 50, 14, 4
    bottom = top + step * len(LATENCY) - 8
    # grid and axis
    for ms in range(0, MAX + 1, 4):
        x = X(ms)
        out.append(f'<line x1="{x}" y1="{top-10}" x2="{x}" y2="{bottom}" class="grid"/>')
        out.append(f'<text x="{x}" y="{bottom+18}" text-anchor="middle" font-size="11" class="m">{ms}</text>')
    out.append(f'<text x="{X1}" y="{bottom+34}" text-anchor="end" font-size="11" class="m">milliseconds</text>')
    # one frame at 60 fps
    fx = X(1000 / 60)
    out.append(f'<line x1="{fx}" y1="{top-14}" x2="{fx}" y2="{bottom}" class="ms" stroke-width="1.5" stroke-dasharray="4 3"/>')
    out.append(f'<text x="{fx-8}" y="{top+6}" text-anchor="end" font-size="12" class="t">one frame at 60 fps</text>')
    out.append(f'<text x="{fx-8}" y="{top+22}" text-anchor="end" font-size="12" class="m">16.7 ms</text>')

    def bar(y, v, cls):
        p50, p95 = v
        x = X(p50)
        r = 3
        d = f"M{X0} {y} H{x-r} Q{x} {y} {x} {y+r} V{y+bh-r} Q{x} {y+bh} {x-r} {y+bh} H{X0} Z"
        out.append(f'<path d="{d}" class="{cls}"/>')
        out.append(f'<line x1="{X(p95)}" y1="{y-2}" x2="{X(p95)}" y2="{y+bh+2}" class="ts" stroke-width="2"/>')
        out.append(f'<text x="{X(p95)+6}" y="{y+11}" font-size="12" class="t">{p50:.1f} / {p95:.1f}</text>')

    for i, (res, codec, gbe, two) in enumerate(LATENCY):
        y = top + i * step
        out.append(f'<text x="{X0-14}" y="{y+13}" text-anchor="end" font-size="13" font-weight="600" class="t">{res}</text>')
        out.append(f'<text x="{X0-14}" y="{y+30}" text-anchor="end" font-size="12" class="m">{codec}</text>')
        bar(y, gbe, "a")
        bar(y + bh + gap, two, "b")
    out.append(f'<line x1="{X0}" y1="{top-10}" x2="{X0}" y2="{bottom}" class="ms" stroke-width="1"/>')
    label = "Median and p95 times from encoder input to decoded frame in milliseconds on simulated Ethernet links, before OBS playback. "
    label += " ".join(
        f"{res} {codec} took {a:.1f} and {b:.1f} over gigabit, {c:.1f} and {d:.1f} over 2.5 GbE."
        for res, codec, (a, b), (c, d) in LATENCY
    )
    return svg(880, bottom + 40, label, "\n".join("  " + s for s in out), t)


# ---------------------------------------------------------------- audio tracks
def audio(t):
    L, R, BW = 0.5, 579.5, 300
    rows = [("VIDEO", "Program output", "Teleport RS", "Audio Track: None (video only)", None),
            ("TRACK 1", "Game", "Game", "Audio Track source, track 1", 0.72),
            ("TRACK 2", "Voice chat", "Voice chat", "Audio Track source, track 2", 0.82),
            ("TRACK 3", "Music", "Music", "Audio Track source, track 3", 0.38),
            ("TRACK 4", "Microphone", "Microphone", "Audio Track source, track 4", 0.64)]
    top, step, gap = 40, 46, 30
    fwd_bottom = top + step * len(rows)
    ret_top = fwd_bottom + gap          # the return-audio row, below a gap
    h = ret_top + step + 12
    out = []
    out.append(f'<text x="{L+0.5}" y="26" class="cap">GAMING PC</text>')
    out.append(f'<text x="{R+0.5}" y="26" class="cap">STREAMING PC</text>')
    out.append(f'<rect x="{L}" y="{top}" width="{BW}" height="{fwd_bottom-top}" rx="8" class="box"/>')
    out.append(f'<rect x="{R}" y="{top}" width="{BW}" height="{fwd_bottom-top}" rx="8" class="box"/>')
    for i, (tag, src, name, sub, level) in enumerate(rows):
        y0 = top + i * step
        cy = y0 + step / 2
        if i:
            out.append(f'<line x1="{L+12}" y1="{y0}" x2="{L+BW-12}" y2="{y0}" class="rule"/>')
            out.append(f'<line x1="{R+12}" y1="{y0}" x2="{R+BW-12}" y2="{y0}" class="rule"/>')
        out.append(f'<text x="20" y="{cy+4}" class="cap">{tag}</text>')
        out.append(f'<text x="96" y="{cy+5}" font-size="14" class="t">{src}</text>')
        out.append(f'<text x="{R+20}" y="{cy-3}" font-size="14" font-weight="600" class="t">{name}</text>')
        out.append(f'<text x="{R+20}" y="{cy+14}" font-size="12" class="m">{sub}</text>')
        if i == 0:
            out.append(f'<line x1="{L+BW}" y1="{cy}" x2="{R-6}" y2="{cy}" class="as" stroke-width="3"/>')
            out.append(arrow(R - 7, cy, "as"))
            out.append(port(L + BW, cy))
            out.append(port(R, cy))
        else:
            out.append(f'<line x1="{L+BW}" y1="{cy}" x2="{R-6}" y2="{cy}" class="bs" stroke-width="1.5"/>')
            out.append(arrow(R - 7, cy, "bs"))
            out.append(port(L + BW, cy, "b"))
            out.append(port(R, cy, "b"))
        if level is not None:
            fx0, fx1 = R + 196, R + BW - 20
            kx = fx0 + (fx1 - fx0) * level
            out.append(f'<line x1="{fx0}" y1="{cy}" x2="{fx1}" y2="{cy}" class="rule" stroke-width="2"/>')
            out.append(f'<line x1="{fx0}" y1="{cy}" x2="{kx}" y2="{cy}" class="bs" stroke-width="2"/>')
            out.append(f'<rect x="{kx-3.5}" y="{cy-8}" width="7" height="16" rx="2" class="t"/>')
    cx = (L + BW + R) / 2
    out.append(f'<rect x="{cx-58}" y="{top+step/2-22}" width="116" height="16" class="bg"/>')
    out.append(f'<text x="{cx}" y="{top+step/2-10}" text-anchor="middle" font-size="12" class="m">the picture</text>')
    ty = top + step * 2.5
    out.append(f'<rect x="{cx-100}" y="{ty-11}" width="200" height="22" class="bg"/>')
    out.append(f'<text x="{cx}" y="{ty+4}" text-anchor="middle" font-size="12" class="m">48 kHz stereo · 3.1 Mbit/s each</text>')

    # return audio: the streaming PC's alerts back to the gaming PC's headset
    out.append(f'<text x="{L+0.5}" y="{ret_top-10}" class="cap">BACK TO THE GAMING PC</text>')
    out.append(f'<rect x="{L}" y="{ret_top}" width="{BW}" height="{step}" rx="8" class="box"/>')
    out.append(f'<rect x="{R}" y="{ret_top}" width="{BW}" height="{step}" rx="8" class="box"/>')
    cy = ret_top + step / 2
    out.append(f'<text x="20" y="{cy+4}" class="cap">HEADSET</text>')
    out.append(f'<text x="96" y="{cy-3}" font-size="14" class="t">Alerts</text>')
    out.append(f'<text x="96" y="{cy+14}" font-size="12" class="m">Play Only on This PC</text>')
    out.append(f'<text x="{R+20}" y="{cy-3}" font-size="14" font-weight="600" class="t">Alert source</text>')
    out.append(f'<text x="{R+20}" y="{cy+14}" font-size="12" class="m">with the Teleport RS (Audio) filter</text>')
    out.append(f'<line x1="{L+BW+6}" y1="{cy}" x2="{R}" y2="{cy}" class="bs" stroke-width="1.5" stroke-dasharray="5 4"/>')
    out.append(arrow(L + BW + 7, cy, "bs", left=True))
    out.append(port(L + BW, cy, "b"))
    out.append(port(R, cy, "b"))
    out.append(f'<rect x="{cx-112}" y="{cy-11}" width="224" height="22" class="bg"/>')
    out.append(f'<text x="{cx}" y="{cy+4}" text-anchor="middle" font-size="12" class="m">heard, but sent back in no track</text>')
    return svg(880, h, "Separate audio: on the gaming PC, game, voice chat, music and microphone each go to their own track. On the streaming PC a Teleport RS source set to Audio Track None carries the picture, and one Audio Track source per track gives each its own fader. Each 48 kHz stereo track uses about 3.1 Mbit/s for audio alone. Back the other way, an alert source on the streaming PC with the Teleport RS (Audio) filter plays in the gaming PC's headset through a Teleport RS source set to Play Only on This PC, so the gaming PC does not send it back in any track.", "\n".join("  " + s for s in out), t)


# ---------------------------------------------------------------- strip streaming
def strips(t):
    X0, X1, MAX = 196, 860, 12.0
    def X(ms): return X0 + (X1 - X0) * ms / MAX
    out = []
    out.append(f'<defs><pattern id="hatch" width="5" height="5" patternUnits="userSpaceOnUse" patternTransform="rotate(45)"><line x1="0" y1="0" x2="0" y2="5" class="hatch-line"/></pattern></defs>')
    out.append('<text x="0" y="18" font-size="15" font-weight="600" class="t">Where a 1440p60 frame’s time goes over gigabit</text>')
    out.append('<text x="0" y="38" font-size="12" class="m">Totals are measured medians (p50). The spans inside them are approximate.</text>')
    # legend
    lg = [("a", "Encode"), ("wire", "Wire"), ("b", "Decode"), ("hatch", "Queues and hand-offs")]
    lx = 0
    ly = 62
    for cls, name in lg:
        if cls == "wire":
            out.append(f'<rect x="{lx}" y="{ly-10}" width="12" height="12" rx="2" class="wire"/>')
        elif cls == "hatch":
            out.append(f'<rect x="{lx}" y="{ly-10}" width="12" height="12" rx="2" fill="url(#hatch)"/>')
        else:
            out.append(f'<rect x="{lx}" y="{ly-10}" width="12" height="12" rx="2" class="{cls}"/>')
        out.append(f'<text x="{lx+18}" y="{ly}" font-size="12" class="t">{name}</text>')
        lx += 18 + len(name) * 7 + 22

    lane_h, lane_gap = 14, 4
    def lanes(y, enc, wire, dec, queue, total, title, sub, dec_ticks=False):
        out.append(f'<text x="{X0-14}" y="{y+12}" text-anchor="end" font-size="13" font-weight="600" class="t">{title}</text>')
        out.append(f'<text x="{X0-14}" y="{y+29}" text-anchor="end" font-size="12" class="m">{sub}</text>')
        ye, yw, yd = y, y + lane_h + lane_gap, y + 2 * (lane_h + lane_gap)
        out.append(f'<rect x="{X(enc[0])}" y="{ye}" width="{X(enc[1])-X(enc[0])}" height="{lane_h}" rx="2" class="a"/>')
        out.append(f'<rect x="{X(wire[0])}" y="{yw}" width="{X(wire[1])-X(wire[0])}" height="{lane_h}" rx="2" class="wire"/>')
        if dec_ticks:
            ms = dec[0]
            while ms < dec[1] - 0.01:
                out.append(f'<rect x="{X(ms)}" y="{yd}" width="2.5" height="{lane_h}" rx="1" class="b"/>')
                ms += 0.2
            out.append(f'<rect x="{X(dec[1])-2.5}" y="{yd}" width="2.5" height="{lane_h}" rx="1" class="b"/>')
        else:
            out.append(f'<rect x="{X(dec[0])}" y="{yd}" width="{X(dec[1])-X(dec[0])}" height="{lane_h}" rx="2" class="b"/>')
        out.append(f'<rect x="{X(queue[0])}" y="{ye}" width="{X(queue[1])-X(queue[0])}" height="{3*lane_h+2*lane_gap}" rx="2" fill="url(#hatch)"/>')
        tx = X(total)
        out.append(f'<line x1="{tx}" y1="{y-6}" x2="{tx}" y2="{yd+lane_h+6}" class="ts" stroke-width="1.5"/>')
        out.append(f'<text x="{tx+8}" y="{y+29}" font-size="15" font-weight="600" class="t">{total:.1f} ms</text>')

    r1, r2 = 100, 196
    lanes(r1, (0, 0.8), (0.8, 9.8), (9.8, 10.6), (10.6, 11.0), 11.0, "Whole frames", "1.1: code, send, decode")
    out.append(f'<text x="{(X(0.8)+X(9.8))/2}" y="{r1+lane_h+lane_gap+10.5}" text-anchor="middle" font-size="11" class="t">about 1 MB per frame: 9 ms on gigabit</text>')
    lanes(r2, (0, 0.8), (0.1, 9.1), (0.3, 9.4), (9.4, 10.0), 10.0, "Strip streaming", "1.2: about 45 strips", dec_ticks=True)
    out.append(f'<text x="{(X(0.1)+X(9.1))/2}" y="{r2+lane_h+lane_gap+10.5}" text-anchor="middle" font-size="11" class="t">each strip leaves as soon as it is coded</text>')

    bottom = r2 + 3 * lane_h + 2 * lane_gap + 16
    for ms in range(0, 13, 2):
        x = X(ms)
        out.append(f'<line x1="{x}" y1="{r1-14}" x2="{x}" y2="{bottom}" class="grid"/>')
        out.append(f'<text x="{x}" y="{bottom+18}" text-anchor="middle" font-size="11" class="m">{ms}</text>')
    out.append(f'<text x="{X1}" y="{bottom+34}" text-anchor="end" font-size="11" class="m">milliseconds</text>')
    # put grid behind: move grid lines to the start of the body after defs and headings
    grid = [s for s in out if 'class="grid"' in s or ('font-size="11" class="m">' in s and 'text-anchor="middle"' in s and f'y="{bottom+18}"' in s)]
    rest = [s for s in out if s not in grid]
    out = rest[:1] + grid + rest[1:]
    return svg(880, bottom + 40, "Where a 1440p60 frame's time goes over gigabit Ethernet, p50. Whole frames, as in 1.1: encode 0.8 ms, wire about 9 ms, decode 0.8 ms, 11.0 ms in all. Strip streaming, as in 1.2: about 45 strips, each sent as soon as it is coded and decoded as soon as it lands, so encode and decode overlap the wire: 10.0 ms in all.", "\n".join("  " + s for s in out), t)


DIAGRAMS = [("overview", overview), ("latency", latency), ("audio-tracks", audio), ("strip-streaming", strips)]
for name, fn in DIAGRAMS:
    for theme, colors in THEMES.items():
        suffix = "" if theme == "light" else "-dark"
        (OUT / f"{name}{suffix}.svg").write_text(fn(colors))
print("wrote", ", ".join(n for n, _ in DIAGRAMS), "to", OUT)
