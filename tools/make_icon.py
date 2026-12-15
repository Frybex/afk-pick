"""Icône d'AFK Pick : dessinée en SVG (assets/icon-src), rendue par Edge, réduite par Pillow.

    python tools/make_icon.py          -> assets/icon.ico, icon.png, favicon.png depuis icon-src/trone.svg
Le trône vient d'une proposition de Claude Fable.
"""
import subprocess, sys, tempfile, time
from pathlib import Path
from PIL import Image

EDGE = r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"
ROOT = Path(__file__).resolve().parent.parent
SRC = ROOT / "assets" / "icon-src"
INTER = ROOT / "assets" / "inter.woff2"
def fonts():
    return f'@font-face{{font-family:Inter;src:url("{INTER.as_uri()}");font-weight:100 900}}'

def shot(html: str, w: int, h: int, transparent=False) -> Image.Image:
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp).resolve()
        page, out = tmp / "p.html", tmp / "p.png"
        page.write_text(html, encoding="utf-8")
        args = [EDGE, "--headless=new", "--disable-gpu", "--allow-file-access-from-files",
                f"--window-size={w},{h}", "--virtual-time-budget=3000", f"--screenshot={out}", page.as_uri()]
        if transparent:
            args.insert(2, "--default-background-color=00000000")
        # Edge sans fenêtre rate parfois sa capture : on réessaie avec un profil neuf.
        for attempt in range(5):
            subprocess.run(args + [f"--user-data-dir={tmp / f'u{attempt}'}"], capture_output=True, timeout=60)
            for _ in range(20):
                if out.exists():
                    time.sleep(0.3)
                    return Image.open(out).convert("RGBA").copy()
                time.sleep(0.5)
    sys.exit("Edge n'a pas réussi à faire la capture")

def svg(letter, size):
    s = (SRC / f"{letter}.svg").read_text(encoding="utf-8")
    return s.replace("<svg ", f'<svg width="{size}" height="{size}" style="display:block" ', 1)

def export(letter):
    im = shot(f'<meta charset=utf-8><style>{fonts()}body{{margin:0}}</style>{svg(letter, 1024)}', 1024, 1024, True)
    sizes = [16, 20, 24, 32, 40, 48, 64, 128, 256]
    im.save(ROOT / "assets" / "icon.ico", sizes=[(s, s) for s in sizes])
    im.resize((256, 256), Image.LANCZOS).save(ROOT / "assets" / "icon.png")
    im.resize((64, 64), Image.LANCZOS).save(ROOT / "assets" / "favicon.png")

if __name__ == "__main__":
    export(sys.argv[1] if len(sys.argv) > 1 else "trone")
    print("ok")
