"""Exercise the fixed copy routine as the current user, exclusively in a temp directory."""

from io import BytesIO, StringIO
import json
from pathlib import Path
import runpy
import subprocess
import tempfile
import unittest
from unittest.mock import patch

installer = runpy.run_path(str(Path(__file__).with_name("install-managed-stack.py")))
copy = {"__name__": "fixture"}
exec(installer["helper"](), copy)
generation = "a" * 64
names = copy["BINARIES"] + copy["CONFIGS"]
signature = b"CodeDirectory v=20500 flags=0x10000(runtime)\nSignature=adhoc"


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

    def plan(self):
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
        return directory

    def test_upgrade_runs_verified_snapshot_and_one_fixed_copy(self):
        directory = self.plan()
        commands = []

        def run(command, **kwargs):
            if command[0] == "/usr/bin/codesign":
                self.assertEqual(command[1:3], ["--verify", "--strict"])
                return
            commands.append(command)
            if command[0] == "/usr/bin/sudo":
                self.assertEqual(len(commands), 2)
                self.assertEqual(command[1:5], ["--", "/usr/bin/python3", "-I", "-S"])
                expected = b"".join(len(data).to_bytes(8, "big") + data
                                    for data in self.files.values())
                self.assertEqual(kwargs, {"input": expected, "check": True})
            else:
                self.assertEqual(command[0].name, "hubu")
                self.assertNotEqual(command[0].parent, directory)
                self.assertEqual(command[1:], ["stack", "upgrade", method,
                                              "--profile", self.base])
                self.assertEqual(kwargs, {"check": True})
                for name in copy["BINARIES"]:
                    self.assertEqual((command[0].parent / name).read_bytes(), self.files[name])
                (directory / "hubu").write_bytes(b"changed")

        for platform, method in [("darwin", "--touch-id"), ("darwin", "--passphrase"),
                                 ("linux", "--passphrase")]:
            args = ["installer", "--upgrade", "--profile", str(self.base), "--bin-dir", str(directory)]
            if method == "--passphrase":
                args.append("--passphrase")
            commands.clear()
            (directory / "hubu").write_bytes(self.files["hubu"])
            with self.subTest(platform=platform, method=method), \
                    patch("sys.platform", platform), patch("os.geteuid", return_value=501), \
                    patch("sys.argv", args), patch("builtins.input", side_effect=["upgrade", generation]), \
                    patch("subprocess.check_output", return_value=signature), patch("subprocess.run", side_effect=run):
                installer["main"]()
                self.assertEqual(len(commands), 2)

    def test_invalid_upgrade_options_stop_before_staging(self):
        args = ["installer", "--profile", str(self.base), "--bin-dir", str(self.base)]
        for platform, options in [("darwin", ["--passphrase"]), ("linux", ["--upgrade"]),
                                  ("darwin", ["--upgrade", "--check"]),
                                  ("darwin", ["--upgrade", "--passphrase", "--check"]),
                                  ("darwin", ["--upgrade", "--pass"])]:
            with self.subTest(options=options), patch("sys.platform", platform), \
                    patch("os.geteuid", return_value=501), patch("sys.argv", args + options), \
                    patch("sys.stderr", new_callable=StringIO), patch("subprocess.run") as run:
                with self.assertRaises(SystemExit) as failure:
                    installer["main"]()
                self.assertEqual(failure.exception.code, 2)
                run.assert_not_called()

    def test_failed_touch_id_upgrade_does_not_retry_or_install(self):
        directory = self.plan()
        args = ["installer", "--upgrade", "--profile", str(self.base), "--bin-dir", str(directory)]
        calls = []

        def run(command, **kwargs):
            if command[0] != "/usr/bin/codesign":
                calls.append(command[1:])
                raise subprocess.CalledProcessError(1, command)

        with patch("sys.platform", "darwin"), patch("os.geteuid", return_value=501), \
                patch("sys.argv", args), patch("builtins.input", return_value="upgrade"), \
                patch("subprocess.check_output", return_value=signature), patch("subprocess.run", side_effect=run):
            with self.assertRaises(subprocess.CalledProcessError):
                installer["main"]()
        self.assertEqual(calls, [["stack", "upgrade", "--touch-id", "--profile", self.base]])

    def test_upgrade_stops_before_import_on_unverified_or_unreviewed_binaries(self):
        directory = self.plan()
        with patch("sys.platform", "darwin"), patch("builtins.input") as prompt, \
                patch("subprocess.run") as run, patch("subprocess.check_output", return_value=b""):
            with self.assertRaises(ValueError):
                installer["snapshot"](self.base, directory, True)
            prompt.assert_not_called()
            self.assertEqual(run.call_count, 1)
            self.assertEqual(run.call_args[0][0][0], "/usr/bin/codesign")
        with patch("sys.platform", "linux"), patch("builtins.input", return_value="cancel"), \
                patch("subprocess.run") as run:
            with self.assertRaises(ValueError):
                installer["snapshot"](self.base, directory, True)
            run.assert_not_called()

    def test_upgrade_rechecks_executables_after_review(self):
        directory = self.plan()
        scratch = tempfile.TemporaryDirectory(dir=self.base)
        staged = Path(scratch.name) / "gongbu-server"

        def replace_binary(_prompt):
            staged.chmod(0o700)
            staged.write_bytes(b"replacement")
            return "upgrade"

        with patch("sys.platform", "linux"), patch("tempfile.TemporaryDirectory", return_value=scratch), \
                patch("builtins.input", side_effect=replace_binary), patch("subprocess.run") as run:
            with self.assertRaisesRegex(ValueError, "changed during confirmation"):
                installer["snapshot"](self.base, directory, True)
            run.assert_not_called()

    def test_plan(self):
        directory = self.plan()
        with patch("sys.platform", "linux"):
            self.assertEqual(installer["snapshot"](self.base, directory), (generation, self.files))
            (directory / "hubu-launch.json").write_text("changed")
            with self.assertRaises(ValueError):
                installer["snapshot"](self.base, directory)


if __name__ == "__main__":
    unittest.main()
