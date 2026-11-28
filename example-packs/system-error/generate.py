#!/usr/bin/env python3
"""Generate the media for the "System Error" pack: original pixel art, fake crash screens,
glitch images, a couple of short videos (ffmpeg) and synthesized sound effects (sox).

Everything is drawn or synthesized here, so nothing is copied from a real operating system.

    python3 generate.py            # writes ./media/<tag>/<file>
"""

import os
import random
import shutil
import subprocess
from pathlib import Path

from PIL import Image, ImageDraw, ImageFilter, ImageFont

HERE = Path(__file__).resolve().parent
OUT = HERE / "media"
REPO = HERE.parent.parent
RETRO_FONT = REPO / "assets" / "fonts" / "W95FA.otf"
MONO_FONT = "/usr/share/fonts/liberation-mono-fonts/LiberationMono-Bold.ttf"

random.seed(1995)


def font(size, mono=False):
    for path in ([MONO_FONT] if mono else []) + [str(RETRO_FONT), MONO_FONT]:
        try:
            return ImageFont.truetype(path, size)
        except OSError:
            continue
    return ImageFont.load_default(size)


def out(tag, name):
    d = OUT / tag
    d.mkdir(parents=True, exist_ok=True)
    return d / name


# ─── Pixel art ──────────────────────────────────────────────────────────────────

def sprite(rows, palette, scale):
    h, w = len(rows), max(len(r) for r in rows)
    img = Image.new("RGBA", (w, h), (0, 0, 0, 0))
    for y, row in enumerate(rows):
        for x, ch in enumerate(row):
            if ch in palette:
                img.putpixel((x, y), palette[ch])
    return img.resize((w * scale, h * scale), Image.NEAREST)


def circle_icon(fill, glyph, size=48):
    """A round icon with a dark rim, a highlight and a pixel glyph, drawn at 16x then scaled."""
    s = 16
    big = Image.new("RGBA", (size * s, size * s), (0, 0, 0, 0))
    d = ImageDraw.Draw(big)
    pad = 2 * s
    d.ellipse([pad + 2 * s, pad + 2 * s, size * s - pad + 2 * s - 2 * s, size * s - pad],
              fill=(0, 0, 0, 90))  # drop shadow
    d.ellipse([pad, pad, size * s - pad - 2 * s, size * s - pad - 2 * s],
              fill=fill, outline=(30, 30, 30, 255), width=s * 2)
    img = big.resize((size, size), Image.LANCZOS)
    g = sprite(glyph, {"#": (255, 255, 255, 255)}, 3)
    img.alpha_composite(g, ((size - 2 - g.width) // 2, (size - 2 - g.height) // 2))
    return img


X_GLYPH = [
    "##.....##",
    "###...###",
    ".###.###.",
    "..#####..",
    "...###...",
    "..#####..",
    ".###.###.",
    "###...###",
    "##.....##",
]
I_GLYPH = ["##", "##", "..", "##", "##", "##", "##", "##", "##"]
Q_GLYPH = [
    ".####.",
    "##..##",
    "....##",
    "...##.",
    "..##..",
    "..##..",
    "......",
    "..##..",
    "..##..",
]


def warning_icon(size=48):
    s = 16
    big = Image.new("RGBA", (size * s, size * s), (0, 0, 0, 0))
    d = ImageDraw.Draw(big)
    top, base = 3 * s, size * s - 4 * s
    d.polygon([(size * s // 2 + s, top + s), (size * s - 2 * s, base + s), (3 * s, base + s)],
              fill=(0, 0, 0, 90))
    d.polygon([(size * s // 2, top), (size * s - 3 * s, base), (2 * s, base)],
              fill=(255, 214, 0, 255), outline=(30, 30, 30, 255), width=s * 2)
    img = big.resize((size, size), Image.LANCZOS)
    g = sprite(I_GLYPH[::-1], {"#": (20, 20, 20, 255)}, 3)
    img.alpha_composite(g, ((size - g.width) // 2, size // 2 - 6))
    return img


def bomb_icon():
    return sprite([
        "..........#.#.",
        ".........#.Y.#",
        "........#.YOY.",
        ".......##..#..",
        ".....BBBB.....",
        "...BBBBBBBB...",
        "..BBWWBBBBBB..",
        "..BWWBBBBBBB..",
        ".BBWBBBBBBBBB.",
        ".BBBBBBBBBBBB.",
        ".BBBBBBBBBBBB.",
        ".BBBBBBBBBBBB.",
        "..BBBBBBBBBB..",
        "..BBBBBBBBBB..",
        "...BBBBBBBB...",
        ".....BBBB.....",
    ], {"#": (90, 60, 30, 255), "Y": (255, 220, 0, 255), "O": (255, 120, 0, 255),
        "B": (25, 25, 30, 255), "W": (200, 200, 210, 255)}, 3)


def make_icons():
    circle_icon((220, 30, 30, 255), X_GLYPH).save(out("icons", "icon-error.png"))
    circle_icon((30, 90, 220, 255), I_GLYPH).save(out("icons", "icon-info.png"))
    circle_icon((30, 90, 220, 255), Q_GLYPH).save(out("icons", "icon-question.png"))
    warning_icon().save(out("icons", "icon-warning.png"))
    bomb_icon().save(out("icons", "icon-bomb.png"))


# The mascot: a grinning little virus, and a few friends.
VIRUS = [
    "......G..G..G......",
    "....G..GGGGG..G....",
    ".....GGGGGGGGG.....",
    "..G.GGGGGGGGGGG.G..",
    "...GGGWWGGGGWWGGG..",
    "G.GGGWKKWGGWKKWGGG.G",
    ".GGGGWKKWGGWKKWGGGG.",
    "..GGGGWWGGGGWWGGGG..",
    "GGGGGGGGGGGGGGGGGGGG",
    "..GGGKGGGGGGGGKGGG..",
    ".GGGGGKKKKKKKKGGGGG.",
    "G.GGGGKWKWKWKKGGGG.G",
    "...GGGGKKKKKKGGGG...",
    "..G.GGGGGGGGGGGG.G..",
    ".....GGGGGGGGGG.....",
    "....G..GGGGGG..G....",
    "......G..G..G.......",
]
WORM = [
    "..............KKKK..",
    "............KGGGGGK.",
    "...........KGWKGWKGK",
    "..........KGGGGGGGGK",
    ".KKKK....KGGGKKKKGK.",
    "KGGGGK..KGGGGGGGGK..",
    "KGGGGGKKGGGGKKKKK...",
    ".KGGGGGGGGGGK.......",
    "..KKGGGGGGKK........",
    "....KKKKKK..........",
]
SKULL = [
    "....WWWWWWWW....",
    "..WWWWWWWWWWWW..",
    ".WWWWWWWWWWWWWW.",
    "WWWWWWWWWWWWWWWW",
    "WWWKKKWWWWKKKWWW",
    "WWKKKKKWWKKKKKWW",
    "WWKKKKKWWKKKKKWW",
    "WWWKKKWWWWKKKWWW",
    "WWWWWWWKKWWWWWWW",
    ".WWWWWKKKKWWWWW.",
    "..WWWWWWWWWWWW..",
    "...WKWKWKWKWKW..",
    "...WKWKWKWKWKW..",
    "....WWWWWWWWW...",
]
HOURGLASS = [
    "KKKKKKKKKKKK",
    "KWWWWWWWWWWK",
    ".KYYYYYYYYK.",
    "..KYYYYYYK..",
    "...KYYYYK...",
    "....KYYK....",
    ".....KK.....",
    "....KWWK....",
    "...KWWYWK...",
    "..KWWYYYWK..",
    ".KWYYYYYYWK.",
    "KWYYYYYYYYWK",
    "KKKKKKKKKKKK",
]
FLOPPY = [
    "KKKKKKKKKKKKKKK.",
    "KBBBSSSSSSSBBBBK",
    "KBBBSSKKSSSBBBBK",
    "KBBBSSKKSSSBBBBK",
    "KBBBSSSSSSSBBBBK",
    "KBBBBBBBBBBBBBBK",
    "KBBWWWWWWWWWWBBK",
    "KBBWRRRRRRRRWBBK",
    "KBBWWWWWWWWWWBBK",
    "KBBWRRRRRRRRWBBK",
    "KBBWWWWWWWWWWBBK",
    "KBBWWWWWWWWWWBBK",
    "KKKKKKKKKKKKKKKK",
]


def make_mascots():
    pal = {"G": (60, 220, 60, 255), "W": (255, 255, 255, 255), "K": (10, 10, 10, 255),
           "Y": (240, 200, 60, 255), "B": (40, 60, 160, 255), "S": (190, 190, 200, 255),
           "R": (220, 40, 40, 255)}
    sprite(VIRUS, pal, 12).save(out("mascots", "virus.png"))
    sprite(WORM, pal, 12).save(out("mascots", "worm.png"))
    sprite(SKULL, {**pal, "W": (235, 235, 225, 255)}, 14).save(out("mascots", "skull.png"))
    sprite(HOURGLASS, pal, 14).save(out("mascots", "hourglass.png"))
    sprite(FLOPPY, pal, 14).save(out("mascots", "floppy.png"))
    # A red-eyed variant of the mascot, for later in the infection.
    sprite(VIRUS, {**pal, "G": (200, 30, 30, 255), "W": (255, 230, 0, 255)}, 12).save(
        out("mascots", "virus-angry.png"))


# ─── Screens ────────────────────────────────────────────────────────────────────

W, H = 1920, 1080


def make_crash_screens():
    blue = (0, 0, 170)
    img = Image.new("RGB", (W, H), blue)
    d = ImageDraw.Draw(img)
    f = font(34, mono=True)
    title = " SYSTEM "
    tw = d.textlength(title, font=f)
    d.rectangle([W / 2 - tw / 2, 250, W / 2 + tw / 2, 296], fill=(170, 170, 170))
    d.text((W / 2, 273), title, font=f, fill=blue, anchor="mm")
    lines = [
        "A fatal exception 0xDEADBEEF has occurred at 0BAD:C0FFEE in",
        "VXD INFECTED.SYS. The current application will be terminated,",
        "and so will the next one, and the one after that.",
        "",
        "*  Press any key to terminate the current application.",
        "*  Press CTRL+ALT+DEL again to restart your computer. You will",
        "   lose any unsaved information, and also your dignity.",
        "",
        "Press any key to continue _",
    ]
    for i, line in enumerate(lines):
        d.text((300, 360 + i * 48), line, font=f, fill=(255, 255, 255))
    img.save(out("screens", "crash-classic.png"))

    # A modern-flavoured one: big sad face, a progress counter.
    img = Image.new("RGB", (W, H), (16, 100, 200))
    d = ImageDraw.Draw(img)
    d.text((240, 220), ":(", font=font(240), fill=(255, 255, 255))
    body = font(46)
    d.text((240, 540), "Your PC caught something and needs to lie down.", font=body,
           fill=(255, 255, 255))
    d.text((240, 610), "We're just collecting your files, then we'll keep them.", font=body,
           fill=(255, 255, 255))
    d.text((240, 720), "66% complete", font=body, fill=(255, 255, 255))
    small = font(28)
    d.text((240, 860), "Stop code: SYSTEM_THOROUGHLY_INFECTED", font=small, fill=(255, 255, 255))
    d.text((240, 905), "What failed: everything.sys", font=small, fill=(255, 255, 255))
    img.save(out("screens", "crash-modern.png"))


def make_wallpapers():
    # A teal retro desktop, overrun.
    img = Image.new("RGB", (W, H), (0, 128, 128))
    d = ImageDraw.Draw(img)
    virus = sprite(VIRUS, {"G": (60, 220, 60, 255), "W": (255, 255, 255, 255),
                           "K": (10, 10, 10, 255)}, 4)
    for _ in range(140):
        img.paste(virus, (random.randrange(-40, W), random.randrange(-40, H)), virus)
    big = font(140)
    for dx, dy, col in [(6, 6, (0, 0, 0)), (0, 0, (255, 255, 255))]:
        d.text((W / 2 + dx, H / 2 - 60 + dy), "YOU HAVE BEEN INFECTED", font=big, fill=col,
               anchor="mm")
    d.text((W / 2 + 3, H / 2 + 83), "have a nice day :)", font=font(60), fill=(0, 0, 0),
           anchor="mm")
    d.text((W / 2, H / 2 + 80), "have a nice day :)", font=font(60), fill=(255, 255, 0),
           anchor="mm")
    img.save(out("wallpapers", "wallpaper-infected.png"))

    # A matrix-ish terminal wall of hex.
    img = Image.new("RGB", (W, H), (0, 0, 0))
    d = ImageDraw.Draw(img)
    f = font(22, mono=True)
    for y in range(0, H, 26):
        line = " ".join(f"{random.randrange(256):02X}" for _ in range(64))
        g = random.randrange(90, 255)
        d.text((10, y), line, font=f, fill=(0, g, 0))
    for _ in range(12):
        x, y = random.randrange(100, W - 600), random.randrange(50, H - 80)
        d.rectangle([x - 10, y - 6, x + 520, y + 40], fill=(0, 0, 0))
        d.text((x, y), random.choice(["DEADBEEF", "ACCESS GRANTED", "UPLOADING...",
                                      "C0FFEE", "ROOT OK", "BAD SECTOR"]),
               font=font(36, mono=True), fill=(255, 40, 40))
    img.save(out("wallpapers", "wallpaper-hex.png"))


def glitch(img, strength):
    """Slice-shift, channel-split and block-corrupt an image."""
    img = img.convert("RGB")
    w, h = img.size
    for _ in range(int(30 * strength)):
        y = random.randrange(h)
        sh = random.randrange(2, max(3, int(h * 0.06)))
        band = img.crop((0, y, w, min(h, y + sh)))
        img.paste(band, (random.randrange(-int(w * 0.2 * strength), int(w * 0.2 * strength) + 1), y))
    r, g, b = img.split()
    off = int(12 * strength) + 1
    r = r.transform(img.size, Image.AFFINE, (1, 0, off, 0, 1, 0))
    b = b.transform(img.size, Image.AFFINE, (1, 0, -off, 0, 1, 0))
    img = Image.merge("RGB", (r, g, b))
    d = ImageDraw.Draw(img)
    for _ in range(int(25 * strength)):
        x, y = random.randrange(w), random.randrange(h)
        bw, bh = random.randrange(8, 80), random.randrange(4, 30)
        d.rectangle([x, y, x + bw, y + bh],
                    fill=random.choice([(255, 0, 255), (0, 255, 0), (0, 0, 0), (255, 255, 255),
                                        (0, 255, 255)]))
    for y in range(0, h, 4):
        d.line([(0, y), (w, y)], fill=(0, 0, 0), width=1)
    return img


def fake_window(w, h, title, body_lines, icon):
    """A crude drawing of an error box, used as raw material for the glitch art."""
    img = Image.new("RGB", (w, h), (192, 192, 192))
    d = ImageDraw.Draw(img)
    d.rectangle([0, 0, w - 1, h - 1], outline=(255, 255, 255))
    d.rectangle([3, 3, w - 4, 30], fill=(0, 0, 128))
    d.text((10, 7), title, font=font(18), fill=(255, 255, 255))
    ic = Image.open(icon).convert("RGBA")
    img.paste(ic, (20, 50), ic)
    for i, line in enumerate(body_lines):
        d.text((90, 55 + i * 26), line, font=font(18), fill=(0, 0, 0))
    bw = 90
    d.rectangle([w / 2 - bw / 2, h - 45, w / 2 + bw / 2, h - 18], outline=(0, 0, 0),
                fill=(192, 192, 192))
    d.text((w / 2, h - 31), "OK", font=font(18), fill=(0, 0, 0), anchor="mm")
    return img


def make_glitches():
    msgs = [
        ("Error", ["Not enough memory to display", "this error message."]),
        ("Fatal", ["The operation completed", "unsuccessfully."]),
        ("Warning", ["Keyboard not found.", "Press F1 to continue."]),
        ("Error", ["Task failed successfully."]),
    ]
    icons = sorted((OUT / "icons").glob("icon-*.png"))
    for i, (title, lines) in enumerate(msgs):
        base = fake_window(480, 200, title, lines, random.choice(icons))
        # A cascade of the same box, smeared diagonally down the frame.
        canvas = Image.new("RGB", (900, 640), (0, 128, 128))
        for k in range(14):
            canvas.paste(base, (20 + k * 26, 20 + k * 30))
        glitch(canvas, 0.6 + 0.25 * i).save(out("glitch", f"glitch-cascade-{i + 1}.png"))

    for i in range(4):
        noise = Image.effect_noise((640, 480), 90).convert("RGB")
        tint = Image.new("RGB", noise.size, random.choice([(255, 0, 80), (0, 255, 120),
                                                          (80, 80, 255), (255, 255, 0)]))
        img = Image.blend(noise, tint, 0.35)
        d = ImageDraw.Draw(img)
        d.text((320, 240), random.choice(["CORRUPTED", "NO SIGNAL", "0x0000DEAD", "READ ERROR"]),
               font=font(64, mono=True), fill=(255, 255, 255), anchor="mm")
        glitch(img, 1.0).save(out("glitch", f"glitch-noise-{i + 1}.png"))

    for i, name in enumerate(["crash-classic.png", "crash-modern.png"]):
        img = Image.open(OUT / "screens" / name).resize((960, 540))
        glitch(img, 1.2).save(out("glitch", f"glitch-crash-{i + 1}.png"))


# ─── Videos (ffmpeg) ────────────────────────────────────────────────────────────

def ffmpeg(*args):
    subprocess.run(["ffmpeg", "-y", "-loglevel", "error", *args], check=True)


def make_videos():
    # A worm spreading: Conway's life, in green on black.
    ffmpeg("-f", "lavfi", "-i",
           "life=s=320x240:mold=10:r=24:ratio=0.08:death_color=#002000:life_color=#30ff30,"
           "scale=640:480:flags=neighbor",
           "-t", "8", "-pix_fmt", "yuv420p", str(out("video", "worm-spreading.mp4")))
    # TV static with a rolling bar and a hum.
    ffmpeg("-f", "lavfi", "-i", "color=c=gray:s=240x180:r=20",
           "-f", "lavfi", "-i", "anoisesrc=color=white:amplitude=0.15",
           "-vf", "noise=alls=100:allf=t,format=gray,"
                  "drawbox=y='mod(t*60,180)':w=iw:h=15:color=white@0.25:t=fill",
           "-t", "4", "-shortest", "-pix_fmt", "yuv420p", "-c:a", "aac",
           str(out("video", "static.mp4")))
    # Cellular automaton "corruption" eating a blue screen from the top.
    ffmpeg("-f", "lavfi", "-i", "cellauto=s=320x240:rule=30:r=30:full=0,format=rgb24,"
           "lutrgb=r=0:g=0:b='if(gt(val,128),0,170)',"
           "scale=640:480:flags=neighbor",
           "-t", "8", "-pix_fmt", "yuv420p", str(out("video", "corruption.mp4")))


# ─── Audio (sox) ────────────────────────────────────────────────────────────────

def sox(path, *effects, inputs=None):
    cmd = ["sox", "-n"] if inputs is None else ["sox", *inputs]
    subprocess.run([*cmd, "-r", "44100", "-c", "1", str(path), *effects], check=True)


def make_audio():
    # Short error chimes: two-note dings in a few flavours. All synthesized.
    sox(out("sfx", "chime-error.wav"),
        "synth", "0.45", "sine", "880", "sine", "660", "remix", "-",
        "fade", "0", "0.45", "0.4", "gain", "-6")
    sox(out("sfx", "chime-ding.wav"),
        "synth", "0.6", "pluck", "1046", "fade", "0", "0.6", "0.5", "gain", "-4")
    sox(out("sfx", "chime-warning.wav"),
        "synth", "0.35", "square", "523", "synth", "0.35", "sine", "amod", "8",
        "fade", "0", "0.35", "0.2", "gain", "-14")
    sox(out("sfx", "chime-question.wav"),
        "synth", "0.25", "sine", "660", ":", "synth", "0.35", "sine", "990",
        "fade", "0", "0.6", "0.3", "gain", "-6")
    # Critical stop: a low descending buzz.
    sox(out("sfx", "critical-stop.wav"),
        "synth", "0.8", "sawtooth", "220-90", "lowpass", "1200", "fade", "0", "0.8", "0.3",
        "gain", "-10")
    # A dial-up-ish screech: swept tones and noise bursts.
    sox(out("sfx", "modem.wav"),
        "synth", "0.4", "sine", "1200", ":", "synth", "0.4", "sine", "2100", ":",
        "synth", "0.8", "sine", "300-3000", ":", "synth", "0.6", "brownnoise", ":",
        "synth", "0.5", "square", "1800", "tremolo", "40", ":",
        "synth", "0.8", "whitenoise", "bandpass", "2000", "500",
        "gain", "-16")
    # Hard drive grinding: noise with clicks.
    sox(out("sfx", "disk-grind.wav"),
        "synth", "3", "brownnoise", "tremolo", "23", "90", "bandpass", "900", "300",
        "fade", "0.1", "3", "0.4", "gain", "-4")
    # Glitch stutter.
    sox(out("sfx", "glitch.wav"),
        "synth", "0.08", "square", "180", ":", "synth", "0.05", "whitenoise", ":",
        "synth", "0.08", "square", "90", ":", "synth", "0.05", "whitenoise", ":",
        "synth", "0.1", "square", "360", "gain", "-18")
    # A longer crash: everything falling apart, then silence.
    sox(out("sfx", "crash.wav"),
        "synth", "2.5", "sawtooth", "400-30", "synth", "2.5", "whitenoise", "mix",
        "overdrive", "20", "lowpass", "2500", "fade", "0", "2.5", "1.5", "gain", "-12")
    # A looping ambient hum for the background, getting more unsettled.
    sox(out("ambience", "hum.wav"),
        "synth", "20", "sine", "60", "sine", "120", "sine", "180", "remix", "-",
        "tremolo", "0.3", "30", "gain", "-18")
    sox(out("ambience", "hum-sick.wav"),
        "synth", "20", "sawtooth", "55", "sine", "57", "brownnoise", "remix", "-",
        "lowpass", "500", "tremolo", "2", "60", "gain", "-12")


def main():
    if OUT.exists():
        shutil.rmtree(OUT)
    make_icons()
    make_mascots()
    make_crash_screens()
    make_wallpapers()
    make_glitches()
    make_videos()
    make_audio()
    for p in sorted(OUT.rglob("*")):
        if p.is_file():
            print(p.relative_to(OUT), os.path.getsize(p))


if __name__ == "__main__":
    main()
