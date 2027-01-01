import json
import tempfile
import unittest
from pathlib import Path

from cryptography.exceptions import InvalidSignature
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

from manifest import TARGETS, prepare


class ReleaseTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.base = Path(temp.name)
        self.key = Ed25519PrivateKey.generate()
        self.pin = self.key.public_key()
        self.files = [f"tavle-1.0.0-{suffix}" for suffix, _ in TARGETS.values()]
        self.full = self.base / "full"
        self.partial = self.base / "partial"
        self.full.mkdir()
        self.partial.mkdir()
        for name in self.files:
            (self.full / name).write_bytes(b"test")
        (self.partial / self.files[0]).write_bytes(b"rebuilt")

    def build(self):
        prepare(self.full, self.base, "v1.0.0", 30, self.pin, self.key)

    def rebuild(self):
        prepare(self.partial, self.full, "v1.0.0", 60, self.pin, self.key)

    def test_rebuild(self):
        self.build()
        self.rebuild()
        for path, rollout in [(self.full, 30), (self.partial, 60)]:
            raw = (path / "manifest.json").read_bytes()
            signature = bytes.fromhex((path / "manifest.json.sig").read_text())
            self.pin.verify(signature, b"atlify-board:release-manifest:v1\0" + raw)
            manifest = json.loads(raw)
            self.assertEqual(manifest["rollout_percent"], rollout)
            self.assertEqual(len(manifest["assets"]), 4)
            self.assertEqual(len((path / "SHA256SUMS.txt").read_text().splitlines()), 4)
        self.assertEqual(manifest["assets"]["macos-arm64-dmg"]["size"], 7)

    def test_reject_incomplete_or_tampered_metadata(self):
        with self.assertRaises(ValueError):
            self.rebuild()
        self.build()
        with (self.full / "manifest.json").open("ab") as f:
            f.write(b" ")
        with self.assertRaises(InvalidSignature):
            self.rebuild()

    def test_reject_wrong_key(self):
        self.key = Ed25519PrivateKey.generate()
        with self.assertRaises(InvalidSignature):
            self.build()
        self.assertFalse((self.full / "manifest.json.sig").exists())
