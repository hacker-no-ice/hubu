"""Exercise the fixed copy routine as the current user, exclusively in a temp directory."""

from io import BytesIO
import json
from pathlib import Path
import runpy
import tempfile
import unittest
from unittest.mock import patch

installer = runpy.run_path(str(Path(__file__).with_name("install-managed-stack.py")))
copy = {"__name__": "fixture"}
exec(installer["helper"](), copy)
generation = "a" * 64
names = copy["BINARIES"] + copy["CONFIGS"]


class ManagedInstallTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.base = Path(temporary.name).resolve()
        self.root = self.base / "Hubu"
        self.bin = self.root / "bin"
        self.config = self.root / "generations" / generation
        self.files = {name: name.encode() for name in names}

    def install(self, extra=b""):
        stream = BytesIO(b"".join(len(data).to_bytes(8, "big") + data
                                  for data in self.files.values()) + extra)
        hashes = [installer["digest"](data) for data in self.files.values()]
        copy["install"](self.root, generation, hashes, stream)

    def test_install_and_refresh(self):
        self.install()
        self.files["hubu"] = b"replacement"
        self.install()
        self.assertEqual((self.bin / "hubu").read_bytes(), b"replacement")
        for directory in [self.bin, self.config]:
            for path in directory.iterdir():
                self.assertFalse(path.stat().st_mode & 0o222)
        self.files["provider-targets.json"] = b"changed"
        with self.assertRaises(ValueError):
            self.install()
        self.assertEqual((self.config / "provider-targets.json").read_bytes(), b"provider-targets.json")

    def test_fail_closed(self):
        with self.assertRaises(ValueError):
            self.install(b"extra")
        with self.assertRaises(ValueError):
            copy["install"](self.root, "../other", [], BytesIO())
        with self.assertRaises(ValueError):
            copy["install"](self.root, generation, ["invalid"] * len(names), BytesIO(b"\0"*7+b"\1X"))
        self.assertFalse(self.bin.exists())
        self.bin.symlink_to(self.base)
        with self.assertRaises(ValueError):
            self.install()
        self.assertFalse((self.base / "gongbu-server").exists())
        self.bin.unlink()
        self.root.chmod(0o777)
        with self.assertRaises(ValueError):
            self.install()

    def test_rollback(self):
        self.install()
        self.files["hubu"] = b"replacement"
        rename = Path.rename

        def interrupt(path, target):
            if path.name == "bin" and target == self.bin:
                raise OSError("simulated failure")
            return rename(path, target)

        with patch.object(Path, "rename", interrupt), self.assertRaises(OSError):
            self.install()
        self.assertEqual((self.bin / "hubu").read_bytes(), b"hubu")

    def test_plan(self):
        directory = self.base / "generated" / "generations" / generation
        directory.mkdir(parents=True)
        self.files["gongbu-server.json"] = json.dumps({"providers": {
            "mode": "live", "target_catalog_path": str(directory / "provider-targets.json"),
            "pricing_catalog_path": str(directory / "pricing-catalog.json")}}).encode()
        for name, data in self.files.items():
            (directory / name).write_bytes(data)
        manifest = dict(schema_version=1, generation_id=generation,
                        generation="generations/" + generation, binary_provenance=[
                            dict(component=name, path=str(installer["ROOT"] / "bin" / name))
                            for name in copy["BINARIES"]],
                        generated_file_digests={name: "sha256:" + installer["digest"](self.files[name])
                                                for name in copy["CONFIGS"]})
        (self.base / "generated/active-manifest.json").write_text(json.dumps(manifest))
        with patch("sys.platform", "linux"):
            self.assertEqual(installer["snapshot"](self.base, directory), (generation, self.files))
            (directory / "hubu-launch.json").write_text("changed")
            with self.assertRaises(ValueError):
                installer["snapshot"](self.base, directory)


if __name__ == "__main__":
    unittest.main()
