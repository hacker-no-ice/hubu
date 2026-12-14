"""Stage a reviewed managed live generation. Run as the owner with python3 -I."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tempfile

BINARIES = ("hubu", "hubu-server", "hubu-unified-mcp", "gongbu-server")
CONFIGS = ("hubu-launch.json", "gongbu-server.json", "provider-targets.json",
           "pricing-catalog.json", "client-handoff.json")
ROOT = Path("/Library/Hubu" if sys.platform == "darwin" else "/opt/hubu")
LIMIT = 512 * 1024 * 1024


def read_file(path, limit):
    if not stat.S_ISREG(path.lstat().st_mode):
        raise ValueError("expected a regular staging file")
    with path.open("rb") as stream:
        data = stream.read(limit + 1)
    if not 0 < len(data) <= limit:
        raise ValueError("empty or oversized staging file")
    return data


def digest(data):
    return hashlib.sha256(data).hexdigest()


def staged_binaries(binaries, upgrade_profile=None, *, passphrase=False):
    images = {name: read_file(binaries / name, LIMIT) for name in BINARIES}
    if sys.platform != "darwin" and upgrade_profile is None:
        return images
    # Verify, run and install the same snapshot, even if the staged files
    # change while the owner reviews them. Python never handles a credential.
    with tempfile.TemporaryDirectory() as scratch:
        for name, data in images.items():
            path = Path(scratch) / name
            path.write_bytes(data)
            path.chmod(0o500)
            if sys.platform == "darwin":
                subprocess.run(["/usr/bin/codesign", "--verify", "--strict", path], check=True)
                details = subprocess.check_output(
                    ["/usr/bin/codesign", "--display", "--verbose=2", "--entitlements", ":-", path],
                    stderr=subprocess.STDOUT)
                if (not re.search(rb"CodeDirectory .*flags=0x[0-9a-f]+\([^)]*\bruntime\b", details)
                        or b"Signature=adhoc" not in details or b"get-task-allow" in details):
                    raise ValueError("expected hardened ad hoc binaries without debug access")
        if upgrade_profile is not None:
            print("Vault unlock:", "passphrase" if passphrase else "Touch ID")
            print("Check these hashes against the reviewed release before granting Keychain access.")
            for name, data in images.items():
                print(digest(data), name)
            if input("Type upgrade to migrate this stopped profile: ") != "upgrade":
                raise ValueError("upgrade cancelled")
            if any(read_file(Path(scratch) / name, LIMIT) != data for name, data in images.items()):
                raise ValueError("reviewed binary changed during confirmation")
            method = "--passphrase" if passphrase else "--touch-id"
            subprocess.run([Path(scratch) / "hubu", "stack", "upgrade", method,
                            "--profile", upgrade_profile], check=True)
    return images


def snapshot(profile, binaries, upgrade=False, *, passphrase=False):
    images = staged_binaries(binaries, profile if upgrade else None, passphrase=passphrase)
    generated = profile.resolve(strict=True) / "generated"
    manifest = json.loads(read_file(generated / "active-manifest.json", 1024 * 1024))
    generation = manifest["generation_id"]
    if (manifest["schema_version"] != 1 or not re.fullmatch("[0-9a-f]{64}", generation)
            or manifest["generation"] != "generations/" + generation):
        raise ValueError("invalid active generation")
    provenance = manifest["binary_provenance"]
    expected = {name: str(ROOT / "bin" / name) for name in BINARIES}
    if (len(provenance) != len(expected)
            or {item["component"]: item["path"] for item in provenance} != expected):
        raise ValueError("stage a managed live profile with fixed binary paths")
    directory = generated / manifest["generation"]
    configs = {name: read_file(directory / name, 16 * 1024 * 1024) for name in CONFIGS}
    if manifest["generated_file_digests"] != {
            name: "sha256:" + digest(data) for name, data in configs.items()}:
        raise ValueError("generated files differ from the active manifest")
    providers = json.loads(configs["gongbu-server.json"])["providers"]
    if (providers["mode"] != "live"
            or providers["target_catalog_path"] != str(directory / "provider-targets.json")
            or providers["pricing_catalog_path"] != str(directory / "pricing-catalog.json")):
        raise ValueError("expected a managed live generation with local catalogs")
    return generation, {**images, **configs}


# The privileged process receives only fixed names, a generation ID and pinned
# byte streams. It never reads the profile, runs staged code or imports the checkout.
INSTALL = r'''
import fcntl
import hashlib
import os
from pathlib import Path
import re
import stat
import sys
import tempfile


def require(condition):
    if not condition:
        raise ValueError("unsafe installation path, conflicting contents or invalid input")


def trusted(path, kind):
    info = path.lstat()
    require(kind(info.st_mode) and info.st_uid == os.geteuid() and not info.st_mode & 0o022)


def install(root, generation, hashes, stream):
    require(re.fullmatch("[0-9a-f]{64}", generation) and len(hashes) == len(BINARIES + CONFIGS))
    for path in (root, root / "generations"):
        path.mkdir(mode=0o755, exist_ok=True)
        trusted(path, stat.S_ISDIR)
    lock = os.open(root, os.O_RDONLY | os.O_DIRECTORY)
    try:
        fcntl.flock(lock, fcntl.LOCK_EX)
        with tempfile.TemporaryDirectory(dir=root) as scratch:
            staged = Path(scratch)
            bins, config = staged / "bin", staged / "config"
            bins.mkdir(mode=0o755)
            config.mkdir(mode=0o755)
            for name, checksum in zip(BINARIES + CONFIGS, hashes):
                size = int.from_bytes(stream.read(8), "big")
                require(0 < size <= LIMIT)
                data = stream.read(size)
                require(len(data) == size and hashlib.sha256(data).hexdigest() == checksum)
                path = (bins if name in BINARIES else config) / name
                with path.open("xb") as out:
                    out.write(data)
                path.chmod(0o555 if name in BINARIES else 0o444)
            require(not stream.read(1))
            dest = root / "generations" / generation
            if os.path.lexists(dest):
                trusted(dest, stat.S_ISDIR)
                require({p.name for p in dest.iterdir()} == set(CONFIGS))
                for name in CONFIGS:
                    trusted(dest / name, stat.S_ISREG)
                    require((dest / name).read_bytes() == (config / name).read_bytes())
            else:
                config.rename(dest)
            active = root / "bin"
            previous = staged / "previous"
            if os.path.lexists(active):
                trusted(active, stat.S_ISDIR)
                require({p.name for p in active.iterdir()} == set(BINARIES))
                for name in BINARIES:
                    trusted(active / name, stat.S_ISREG)
                active.rename(previous)
            try:
                bins.rename(active)
            except BaseException:
                if previous.exists():
                    previous.rename(active)
                raise
    finally:
        os.close(lock)


if __name__ == "__main__":
    require(os.geteuid() == 0)
    os.umask(0o022)
    root = Path(ROOT)
    for parent in reversed(root.parents):
        trusted(parent, stat.S_ISDIR)
    install(root, sys.argv[1], sys.argv[2:], sys.stdin.buffer)
'''


def helper():
    constants = dict(ROOT=str(ROOT), BINARIES=BINARIES, CONFIGS=CONFIGS, LIMIT=LIMIT)
    return "".join(f"{key} = {value!r}\n" for key, value in constants.items()) + INSTALL


def main():
    cli = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    cli.add_argument("--profile", type=Path, required=True)
    cli.add_argument("--bin-dir", type=Path, required=True)
    cli.add_argument("--check", action="store_true", help="verify and print the plan without sudo")
    cli.add_argument("--upgrade", action="store_true",
                     help="migrate a stopped managed live profile (Touch ID by default on macOS)")
    cli.add_argument("--passphrase", action="store_true",
                     help="use a passphrase vault for --upgrade (required on Linux)")
    args = cli.parse_args()
    if args.passphrase and not args.upgrade:
        cli.error("--passphrase requires --upgrade")
    if args.upgrade and args.check:
        cli.error("--upgrade cannot be combined with --check")
    if args.upgrade and sys.platform != "darwin" and not args.passphrase:
        cli.error("Touch ID requires macOS. Use --upgrade --passphrase with a passphrase vault")
    if args.upgrade and not args.profile.is_absolute():
        cli.error("upgrade requires an absolute profile directory")
    if os.geteuid() == 0 or sys.platform not in ("darwin", "linux"):
        cli.error("run as the unprivileged owner on macOS or Linux")
    generation, files = snapshot(args.profile, args.bin_dir, args.upgrade, passphrase=args.passphrase)
    print(f"Install into {ROOT} for generation {generation}")
    hashes = [digest(data) for data in files.values()]
    for name, checksum in zip(files, hashes):
        print(checksum, name)
    if args.check:
        return
    if input("After reviewing the generation and binaries, type the generation ID to install: ") != generation:
        cli.error("installation cancelled")
    command = ["/usr/bin/sudo", "--", "/usr/bin/python3", "-I", "-S", "-c",
               helper(), generation, *hashes]
    payload = b"".join(len(data).to_bytes(8, "big") + data for data in files.values())
    subprocess.run(command, input=payload, check=True)


if __name__ == "__main__":
    try:
        main()
    except (OSError, KeyError, TypeError, ValueError, subprocess.CalledProcessError, EOFError):
        sys.exit("Managed install failed. Check the staged release, generation and destination.")
