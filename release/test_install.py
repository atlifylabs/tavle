"""Exercise the Linux and macOS archive installers without downloading or running binaries."""

import hashlib
import os
from pathlib import Path
import subprocess
import tarfile
import tempfile
import unittest


INSTALLER = Path(__file__).resolve().parents[1] / "install.sh"


class InstallTest(unittest.TestCase):
    def test_archive_layouts(self):
        for system, arch in (("Linux", "x86_64"), ("Darwin", "arm64")):
            for legacy in (True, False):
                with self.subTest(system=system, legacy=legacy), tempfile.TemporaryDirectory() as tmp:
                    root = Path(tmp)
                    bindir = root / "commands"
                    version = "0.2.0" if legacy else "0.2.1"
                    stage = root / f"tavle-{version}-{system.lower().replace('darwin', 'macos')}-{arch}"
                    stage.mkdir()
                    names = ["atlify-board", "tavle-ui", "tavle-daemon"]
                    if not legacy:
                        names.append("tavle")
                    for name in names:
                        (stage / name).write_text(name)
                    archive = root / (stage.name + ".tar.gz")
                    with tarfile.open(archive, "w:gz") as output:
                        output.add(stage, arcname=stage.name)
                    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
                    (root / "SHA256SUMS.txt").write_text(f"{digest}  {archive.name}\n")

                    # Shell functions keep the test offline and independent of the host OS.
                    script = r'''
uname() { if [ "$1" = "-s" ]; then echo "$SYSTEM"; else echo "$ARCH"; fi; }
curl() {
  while [ "$1" != "-o" ]; do url="$1"; shift; done
  cp "$FIXTURES/${url##*/}" "$2"
}
xattr() { :; }
source "$INSTALLER"
'''
                    prefix = "ATLIFY_BOARD" if legacy else "TAVLE"
                    env = {
                        "PATH": os.defpath,
                        "HOME": tmp,
                        "FIXTURES": tmp,
                        "SYSTEM": system,
                        "ARCH": arch,
                        "INSTALLER": str(INSTALLER),
                        f"{prefix}_CLI_ONLY": "1",
                        f"{prefix}_VERSION": version,
                        f"{prefix}_BIN_DIR": str(bindir),
                    }
                    text = subprocess.check_output(["bash", "-c", script], env=env, text=True)
                    self.assertIn("Verified SHA-256", text)
                    self.assertIn("tavle --help", text)
                    self.assertNotIn("atlify-board", text)
                    self.assertEqual((bindir / "tavle").read_text(), "atlify-board" if legacy else "tavle")
                    for name in names:
                        self.assertEqual((bindir / name).read_text(), name)
                        self.assertTrue(os.access(bindir / name, os.X_OK))
