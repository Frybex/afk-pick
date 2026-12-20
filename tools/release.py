"""Publie une nouvelle version d'AFK Pick sur GitHub.

    python tools/release.py "Ce qui change, en une phrase"
    python tools/release.py "…" --version 1.2.0     (numéro choisi à la main)

Étapes (chacune arrête tout si elle échoue) :
 1. l'arbre git est propre et on est sur main ;
 2. version = dernière release + 0.0.1 (sauf --version) ;
 3. cargo test puis cargo build --release ;
 4. manifeste signé avec ..\\afk-pick-secrets\\update_key.pem, vérifié avec la clé publique ;
 5. commit, tag vX.Y.Z, push, release GitHub avec afk-pick.exe et afk-pick-manifest.json.

Les programmes déjà installés voient la nouvelle version dans l'heure (ou au prochain
lancement) et se mettent à jour seuls, jamais pendant une file ou une sélection.
"""
import argparse
import base64
import hashlib
import json
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parent.parent
KEY = ROOT.parent / "afk-pick-secrets" / "update_key.pem"
DIST = ROOT / "dist"
CONTEXT = b"afk-pick-update-v1."


def stop(msg):
    print(f"ARRÊT : {msg}")
    sys.exit(1)


def run(*cmd, capture=False):
    print("›", " ".join(cmd))
    r = subprocess.run(cmd, cwd=ROOT, text=True, capture_output=capture)
    if r.returncode != 0:
        stop(f"{cmd[0]} a échoué{(': ' + r.stderr.strip()) if capture else ''}")
    return r.stdout.strip() if capture else ""


def b64url(data):
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode()


def last_release():
    r = subprocess.run(["gh", "release", "view", "--json", "tagName", "-q", ".tagName"],
                       cwd=ROOT, text=True, capture_output=True)
    return r.stdout.strip().lstrip("v") if r.returncode == 0 else None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("notes", help="ce qui change, affiché sur la page de la release")
    ap.add_argument("--version")
    args = ap.parse_args()

    if not KEY.exists():
        stop(f"clé de signature introuvable : {KEY}")
    if run("git", "status", "--porcelain", capture=True):
        stop("des fichiers ne sont pas commités")
    if run("git", "branch", "--show-current", capture=True) != "main":
        stop("il faut être sur la branche main")

    last = last_release()
    if args.version:
        version = args.version
    elif last:
        a, b, c = map(int, last.split("."))
        version = f"{a}.{b}.{c + 1}"
    else:
        version = re.search(r'^version = "([^"]+)"', (ROOT / "Cargo.toml").read_text(encoding="utf-8"), re.M)[1]
    if not re.fullmatch(r"\d+\.\d+\.\d+", version):
        stop(f"numéro de version invalide : {version}")
    print(f"Version : {version} (dernière publiée : {last or 'aucune'})")

    cargo = ROOT / "Cargo.toml"
    text = cargo.read_text(encoding="utf-8")
    new_text = re.sub(r'^version = "[^"]+"', f'version = "{version}"', text, count=1, flags=re.M)
    cargo.write_text(new_text, encoding="utf-8")

    run("cargo", "test", "--release")
    run("cargo", "build", "--release")

    DIST.mkdir(exist_ok=True)
    exe = DIST / "afk-pick.exe"
    shutil.copyfile(ROOT / "target" / "release" / "afk-pick.exe", exe)
    data = exe.read_bytes()
    payload = b64url(json.dumps({
        "version": version,
        "asset_name": "afk-pick.exe",
        "asset_size": len(data),
        "sha256": hashlib.sha256(data).hexdigest(),
    }).encode())

    with tempfile.TemporaryDirectory() as tmp:
        msg = pathlib.Path(tmp) / "msg.bin"
        sig = pathlib.Path(tmp) / "sig.bin"
        pub = pathlib.Path(tmp) / "pub.pem"
        msg.write_bytes(CONTEXT + payload.encode())
        run("openssl", "dgst", "-sha256", "-sign", str(KEY), "-out", str(sig), str(msg))
        run("openssl", "pkey", "-in", str(KEY), "-pubout", "-out", str(pub))
        run("openssl", "dgst", "-sha256", "-verify", str(pub), "-signature", str(sig), str(msg))
        signature = b64url(sig.read_bytes())
    manifest = DIST / "afk-pick-manifest.json"
    manifest.write_text(json.dumps({"payload": payload, "signature": signature}, indent=2), encoding="utf-8")
    print(f"afk-pick.exe : {len(data) / 1024:.0f} Ko, manifeste signé")

    tag = f"v{version}"
    run("git", "add", "Cargo.toml", "Cargo.lock")
    if run("git", "status", "--porcelain", capture=True):
        run("git", "commit", "-m", f"release: {tag}")
    run("git", "tag", "-a", tag, "-m", tag)
    run("git", "push", "origin", "main", tag)
    # Notes passées par un fichier UTF-8 : en argument, gh casse les accents sous Windows.
    notes = DIST / "notes.md"
    notes.write_text(args.notes + "\n", encoding="utf-8")
    run("gh", "release", "create", tag, str(exe), str(manifest), "--title", f"AFK Pick {version}", "--notes-file", str(notes))
    print(f"Publié : {tag}")


if __name__ == "__main__":
    main()
