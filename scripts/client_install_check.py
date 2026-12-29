#!/usr/bin/env python3
"""Install a macOS or Windows client with the PUBLISHED installer, against a release
made up on the spot.

    client_install_check.py install dist-client/delonix-aarch64-macos
    client_install_check.py pe dist-client/delonix-x86_64-windows.exe --machine 0x8664

`install` builds a release directory with the given binary, signs its SHA256SUMS with
a throwaway key, serves it on 127.0.0.1 and runs the installer the way a user does
(`curl | bash`, `irm | iex`). The installer is the one in this tree with two strings
replaced, the repository address and the public key. It has no test switch of its own:
an installer that can be told to trust another key is one an attacker can tell too.

Beside the install that must work, it runs the ones that must NOT: another key, no
signature, a changed binary, a release without this client. Each must fail AND leave
what was installed before untouched.

It writes only to a temporary home on macOS. On Windows it also changes the user's
PATH in the registry, which is part of what it checks, so run it on a CI runner.
"""

from __future__ import annotations

import argparse
import functools
import hashlib
import http.server
import os
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import threading
import urllib.request
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
WINDOWS = sys.platform == "win32"
REPO_URL = "https://github.com/ngolacloud/delonix"
TAG = "v9.9.9"


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def replace_once_or_more(text: str, old: str, new: str) -> str:
    if old not in text:
        raise SystemExit(f"FAIL: the installer no longer contains {old!r}")
    return text.replace(old, new)


def pinned_minisign(work: Path) -> Path:
    """The very download the installer pins, so the pin itself is proved."""
    name = "install.ps1" if WINDOWS else "install.sh"
    text = (ROOT / "scripts" / name).read_text(encoding="utf-8")
    url = re.search(r"https://github\.com/jedisct1/\S+?\.zip", text).group(0)
    archive = work / "minisign.zip"
    with urllib.request.urlopen(url, timeout=60) as r:
        archive.write_bytes(r.read())
    if sha256(archive) not in text:
        raise SystemExit(f"FAIL: {url} does not match the digest pinned in {name}")
    with zipfile.ZipFile(archive) as z:
        z.extractall(work / "minisign")
    if WINDOWS:
        # The x86-64 build also runs on an ARM Windows, translated.
        return work / "minisign" / "minisign-win64" / "x86_64" / "minisign.exe"
    tool = work / "minisign" / "minisign"
    tool.chmod(0o755)
    return tool


class Quiet(http.server.SimpleHTTPRequestHandler):
    # What GitHub answers for a release asset, whatever its extension.
    extensions_map = {"": "application/octet-stream"}

    def log_message(self, *_args) -> None:
        pass


class Release:
    def __init__(self, work: Path, asset: Path) -> None:
        self.asset = asset
        self.root = work / "www"
        self.minisign = pinned_minisign(work)
        self.keys = {}
        for who in ("ours", "other"):
            pub, sec = work / f"{who}.pub", work / f"{who}.key"
            subprocess.run(
                [self.minisign, "-G", "-W", "-p", pub, "-s", sec],
                check=True, stdout=subprocess.DEVNULL,
            )
            self.keys[who] = (pub.read_text().splitlines()[1].strip(), sec)
        self.root.mkdir()
        handler = functools.partial(Quiet, directory=str(self.root))
        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
        self.base = f"http://127.0.0.1:{self.server.server_address[1]}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def publish(self, *, key="ours", signed=True, tampered=False, listed=True) -> None:
        """Lays the release out again, whole, under both addresses GitHub has."""
        shutil.rmtree(self.root / "releases", ignore_errors=True)
        d = self.root / "releases" / "latest" / "download"
        d.mkdir(parents=True)
        name = self.asset.name
        shutil.copy(self.asset, d / name)
        # The line of another file whose name ENDS like ours, to prove an exact match.
        lines = [f"{'0' * 64}  not-{name}\n"]
        if listed:
            lines.append(f"{sha256(self.asset)}  {name}\n")
        (d / "SHA256SUMS").write_bytes("".join(lines).encode())
        if signed:
            subprocess.run(
                [self.minisign, "-S", "-s", self.keys[key][1], "-m", d / "SHA256SUMS"],
                check=True, stdout=subprocess.DEVNULL,
            )
        if tampered:
            with (d / name).open("ab") as f:
                f.write(b"x")
        for script in ("install.sh", "install.ps1"):
            text = (ROOT / "scripts" / script).read_text(encoding="utf-8")
            real = re.search(r'MINISIGN_PUBKEY="([^"]+)"',
                             (ROOT / "scripts/install.sh").read_text(encoding="utf-8")).group(1)
            text = replace_once_or_more(text, real, self.keys["ours"][0])
            text = replace_once_or_more(text, REPO_URL, self.base)
            if script == "install.sh":
                text = replace_once_or_more(text, "https://github.com/$REPO", self.base)
            (d / script).write_bytes(text.encode())
        shutil.copytree(d, self.root / "releases" / "download" / TAG)


class Check:
    def __init__(self) -> None:
        self.failed = 0

    def __call__(self, name: str, ok: bool, detail: str = "") -> None:
        print(f"  {'PASS' if ok else 'FAIL'}  {name}")
        if not ok:
            self.failed += 1
            print("        " + detail.strip().replace("\n", "\n        "))


def run(cmd: list, env: dict) -> tuple[int, str]:
    p = subprocess.run(cmd, env=env, capture_output=True, timeout=300, stdin=subprocess.DEVNULL)
    return p.returncode, (p.stdout + p.stderr).decode("utf-8", "replace")


def user_path() -> str:
    import winreg

    with winreg.OpenKey(winreg.HKEY_CURRENT_USER, "Environment") as k:
        try:
            return winreg.QueryValueEx(k, "Path")[0]
        except FileNotFoundError:
            return ""


def install_check(asset: Path) -> int:
    check = Check()
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as t:
        work = Path(t)
        rel = Release(work, asset)
        latest = f"{rel.base}/releases/latest/download"
        env = dict(os.environ)
        shells: list[tuple[str, list]]
        if WINDOWS:
            env["LOCALAPPDATA"] = str(work / "local")
            bin_dir = work / "local" / "Programs" / "delonix"
            client = bin_dir / "delonix.exe"
            one = f"irm {latest}/install.ps1 | iex"
            block = f"& ([scriptblock]::Create((irm {latest}/install.ps1)))"
            shells = [(s, [s, "-NoProfile", "-ExecutionPolicy", "Bypass", "-Command"])
                      for s in ("powershell", "pwsh") if shutil.which(s)]
            check("Windows PowerShell 5.1 and PowerShell 7 are both here", len(shells) == 2, str(shells))
        else:
            home = work / "home"
            home.mkdir()
            env.update(HOME=str(home), PATH="/usr/bin:/bin:/usr/sbin:/sbin")
            bin_dir = home / ".local" / "bin"
            client = bin_dir / "delonix"
            # /bin/bash is the 3.2 every Mac has, not a newer one from Homebrew.
            one = f"curl -fsSL {latest}/install.sh | /bin/bash -s -- --user"
            block = one
            shells = [("bash", ["/bin/bash", "-o", "pipefail", "-c"])]

        def with_option(option: str) -> str:
            return f"{block} {option}"

        version_flag = f"-Version {TAG}" if WINDOWS else f"--version {TAG}"
        remove_flag = "-Uninstall" if WINDOWS else "--uninstall"

        for shell, cmd in shells:
            print(f"{asset.name} with {shell}")
            rel.publish()
            rc, out = run([*cmd, one], env)
            check("the documented command installs", rc == 0 and client.is_file(), out)
            rc, out = run([client, "--version"], env) if client.is_file() else (1, "not installed")
            check("the installed client starts", rc == 0 and "delonix" in out, out)
            check("it is the published file, byte for byte",
                  client.is_file() and sha256(client) == sha256(asset))
            if WINDOWS:
                check("its directory is in the user's PATH once",
                      user_path().split(";").count(str(bin_dir)) == 1, user_path())
            rc, out = run([*cmd, with_option(version_flag)], env)
            check("a named version installs over it", rc == 0, out)
            if WINDOWS:
                check("the PATH entry is still there once",
                      user_path().split(";").count(str(bin_dir)) == 1, user_path())

            # From here on nothing may change what is installed.
            client.write_bytes(b"what was here before")
            for name, how, said in (
                ("another key", {"key": "other"}, "SIGNATURE verification FAILED"),
                ("no signature", {"signed": False}, "no signature"),
                ("a changed binary", {"tampered": True}, "SHA256 verification FAILED"),
                ("no client in the release", {"listed": False}, "client"),
            ):
                rel.publish(**how)
                rc, out = run([*cmd, one], env)
                check(f"refused: {name}",
                      rc != 0 and said in out and client.read_bytes() == b"what was here before",
                      f"rc={rc}\n{out}")
            rel.publish()
            if not WINDOWS:
                for flag in ("--with-cri", "--purge", "--nonsense"):
                    rc, out = run([*cmd, with_option(flag)], env)
                    check(f"refused by name: {flag}", rc != 0 and flag in out, f"rc={rc}\n{out}")
            rc, out = run([*cmd, with_option(remove_flag)], env)
            check("uninstall removes it", rc == 0 and not client.exists(), f"rc={rc}\n{out}")
            if WINDOWS:
                check("and its PATH entry", str(bin_dir) not in user_path(), user_path())
        rel.server.shutdown()
    print(f"\n{'FAIL' if check.failed else 'ok'}: {check.failed} failure(s)")
    return 1 if check.failed else 0


def pe_check(path: Path, machine: int) -> int:
    data = path.read_bytes()
    pe = struct.unpack_from("<I", data, 0x3C)[0]
    if data[:2] != b"MZ" or data[pe : pe + 4] != b"PE\0\0":
        print(f"FAIL: {path} is not a Windows program")
        return 1
    got = struct.unpack_from("<H", data, pe + 4)[0]
    if got != machine:
        print(f"FAIL: {path} is for machine {got:#x}, wanted {machine:#x}")
        return 1
    # An import table names its libraries in plain ASCII.
    runtime = re.search(rb"(?i)(vcruntime\d+|msvcp\d+|api-ms-win-crt-[a-z0-9-]+)\.dll", data)
    if runtime:
        print(f"FAIL: {path} needs {runtime.group(0).decode()}, which a clean Windows may not have")
        return 1
    print(f"ok: {path} is for {machine:#x} and needs no Visual C++ runtime")
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("install")
    p.add_argument("asset", type=Path)
    p = sub.add_parser("pe")
    p.add_argument("asset", type=Path)
    p.add_argument("--machine", type=lambda v: int(v, 0), required=True)
    a = ap.parse_args()
    if a.cmd == "pe":
        return pe_check(a.asset, a.machine)
    if not WINDOWS and sys.platform != "darwin":
        raise SystemExit("`install` runs on macOS or Windows")
    return install_check(a.asset.resolve())


if __name__ == "__main__":
    sys.exit(main())
