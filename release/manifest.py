"""Prepare the exact v1 document verified by tavle-updater. Never execute an artifact."""

import datetime
import hashlib
import json
import os
import re
from pathlib import Path

from cryptography.hazmat.primitives.asymmetric.ed25519 import (
    Ed25519PrivateKey,
    Ed25519PublicKey,
)

DOMAIN = b"atlify-board:release-manifest:v1\0"
TARGETS = {
    "macos-arm64-dmg": ("macos-arm64.dmg", "macos-dmg"),
    "macos-arm64-tar": ("macos-arm64.tar.gz", "tar.gz"),
    "linux-x86_64": ("linux-x86_64.tar.gz", "tar.gz"),
    "windows-x86_64": ("windows-x86_64.zip", "zip"),
}


def previous_assets(directory, public, tag):
    path = directory / "manifest.json"
    if not path.exists():
        return {}
    raw = path.read_bytes()
    signature = bytes.fromhex((directory / "manifest.json.sig").read_text())
    public.verify(signature, DOMAIN + raw)
    previous = json.loads(raw)
    if previous["tag"] != tag or previous["version"] != tag[1:]:
        raise ValueError("Previous manifest belongs to another release")
    return previous["assets"]


def prepare(dist, prior, tag, rollout, public, private):
    if not re.fullmatch(r"v\d+\.\d+\.\d+(?:-[a-zA-Z0-9.-]+)?", tag) or not 0 <= rollout <= 100:
        raise ValueError("Invalid release version or rollout")
    version = tag[1:]
    base = f"https://github.com/atlifylabs/tavle/releases/download/{tag}"
    names = {f"tavle-{version}-{suffix}" for suffix, _ in TARGETS.values()}
    paths = list(dist.iterdir())
    if not paths or any(p.name not in names or not p.is_file() or p.is_symlink() for p in paths):
        raise ValueError("Unexpected build output")
    previous = previous_assets(prior, public, tag) if len(paths) < len(names) else {}
    assets = {}
    for platform, (suffix, kind) in TARGETS.items():
        name = f"tavle-{version}-{suffix}"
        path = dist / name
        if path.exists():
            digest = hashlib.sha256()
            with path.open("rb") as artifact:
                for chunk in iter(lambda: artifact.read(1 << 20), b""):
                    digest.update(chunk)
            sha256, size = digest.hexdigest(), path.stat().st_size
        elif platform in previous and previous[platform]["name"] == name:
            sha256, size = previous[platform]["sha256"], previous[platform]["size"]
        else:
            raise ValueError(f"Missing {name}. Run a complete build before a partial rebuild.")
        if size <= 0 or not re.fullmatch("[a-f0-9]{64}", sha256):
            raise ValueError(f"Invalid asset metadata for {name}")
        assets[platform] = dict(name=name, url=f"{base}/{name}", sha256=sha256, size=size, kind=kind)

    manifest = dict(
        version=version, tag=tag, channel="beta" if "-" in version else "stable",
        rollout_percent=rollout, min_protocol_version=1,
        published_at=datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        assets=assets,
    )
    raw = (json.dumps(manifest, indent=2) + "\n").encode()
    signature = private.sign(DOMAIN + raw)
    public.verify(signature, DOMAIN + raw)
    (dist / "manifest.json").write_bytes(raw)
    (dist / "manifest.json.sig").write_text(signature.hex() + "\n")
    (dist / "SHA256SUMS.txt").write_text(
        "".join(f"{a['sha256']}  {a['name']}\n" for a in assets.values())
    )


if __name__ == "__main__":
    pin = Path(__file__).with_suffix(".pub").read_text()
    prepare(
        Path("release-assets"), Path("prior"), os.environ["TAG"],
        int(os.environ["ROLLOUT_PERCENT"]),
        Ed25519PublicKey.from_public_bytes(bytes.fromhex(pin)),
        Ed25519PrivateKey.from_private_bytes(bytes.fromhex(os.environ.pop("TAVLE_RELEASE_SIGNING_KEY"))),
    )
