"""Tests for `install.sh --uninstall --purge`.

A system purge removed `/var/lib/delonix` and `/etc/delonix` and then printed
that «containers, images, volumes and secrets» were GONE — while a rootless
engine keeps them in the user's `~/.local/share/delonix`, which stayed intact.
The warning was also printed when nothing was removed. A rootless store also
holds files owned by the user's subuids, which a plain `rm -rf` cannot delete.

`purge_dir` and `purge_report` are extracted from `install.sh` itself and run
against temporary directories: no root, no `/var/lib`, no real store.
"""

import os
import re
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

INSTALL = Path(__file__).resolve().parent / "install.sh"
TEXT = INSTALL.read_text()


def function(name: str) -> str:
    """A top-level shell function of install.sh, from its first line to its `}`."""
    m = re.search(rf"^{name}\(\) {{.*?^}}\n", TEXT, re.S | re.M)
    if not m:
        raise AssertionError(f"`{name}` is gone from install.sh or reshaped")
    return m.group(0)


STUBS = (
    'step()  { echo "STEP $*"; }\n'
    'stepok(){ echo "OK $*"; }\n'
    'warn()  { echo "WARN $*"; }\n'
)


def run(call: str, prelude: str = "") -> subprocess.CompletedProcess:
    script = (
        "set -euo pipefail\n"
        + STUBS
        + function("purge_dir")
        + function("purge_report")
        + prelude
        + call
        + "\n"
    )
    return subprocess.run(["bash", "-c", script], capture_output=True, text=True, timeout=60)


def mapped_userns_available() -> bool:
    """Whether this host can BUILD the case: a file owned by a subuid.

    Probes exactly what the test does. Entering the userns is not enough: a CI
    runner entered it and then failed the `chown 1:1`, because no subuid range
    is mapped there.
    """
    if shutil.which("unshare") is None:
        return False
    with tempfile.TemporaryDirectory() as t:
        p = subprocess.run(
            [
                "unshare", "--map-auto", "--map-root-user", "--", "sh", "-c",
                f'touch "{t}/probe" && chown 1:1 "{t}/probe" && rm -f "{t}/probe"',
            ],
            capture_output=True,
            timeout=30,
        )
        return p.returncode == 0


class Purge(unittest.TestCase):
    def test_a_plain_directory_is_purged_and_only_then_called_gone(self):
        with tempfile.TemporaryDirectory() as t:
            state = Path(t) / "state"
            (state / "containers").mkdir(parents=True)
            (state / "containers" / "c.json").write_text("{}")
            p = run(f'purge_report "" "{state}" "" ""')
            self.assertEqual(p.returncode, 0, p.stdout + p.stderr)
            self.assertFalse(state.exists())
            self.assertIn(f"OK uninstall purged {state}", p.stdout)
            self.assertIn("GONE", p.stdout)

    def test_nothing_to_purge_does_not_say_gone(self):
        with tempfile.TemporaryDirectory() as t:
            missing = Path(t) / "absent"
            p = run(f'purge_report "" "{missing}" "" ""')
            self.assertEqual(p.returncode, 0, p.stdout + p.stderr)
            self.assertNotIn("GONE", p.stdout)
            self.assertIn("nothing to purge", p.stdout)

    @unittest.skipIf(os.geteuid() == 0, "root removes anything: the leftover case cannot be built")
    def test_a_directory_left_behind_is_named_not_called_gone(self):
        with tempfile.TemporaryDirectory() as t:
            store = Path(t) / "store"
            sub = store / "sub"
            sub.mkdir(parents=True)
            (sub / "f").write_text("x")
            sub.chmod(0o500)  # the user cannot delete `f`
            try:
                # The mapped fallback is stubbed to fail, as on a host without it.
                p = run(
                    f'purge_report "" "" "" "{store}"',
                    prelude="unshare() { return 1; }\naa-exec() { return 1; }\n",
                )
                self.assertNotEqual(p.returncode, 0, p.stdout + p.stderr)
                self.assertTrue(store.exists())
                self.assertIn(f"WARN could not remove all of {store}", p.stdout)
                self.assertNotIn("GONE", p.stdout)
            finally:
                sub.chmod(0o700)

    @unittest.skipIf(os.geteuid() == 0, "root removes anything: the prefix makes no difference")
    def test_the_sudo_prefix_reaches_the_system_dirs_and_never_the_users_own_store(self):
        with tempfile.TemporaryDirectory() as t:
            state = Path(t) / "var-lib-delonix"
            rootless = Path(t) / "home-store"
            state.mkdir()
            rootless.mkdir()
            # `false` as the prefix: whatever it is put in front of fails.
            p = run(f'purge_report false "{state}" "" "{rootless}"')
            self.assertTrue(state.exists(), "the prefix applies to the state dir")
            self.assertFalse(rootless.exists(), "the user's store is removed without it")
            self.assertNotEqual(p.returncode, 0)
            self.assertIn(f"removed {rootless}", p.stdout)

    @unittest.skipIf(os.geteuid() == 0, "root removes anything: the leftover case cannot be built")
    def test_an_uninstall_whose_purge_left_state_behind_exits_with_an_error(self):
        # The whole `do_uninstall`, in `--user` mode against a fake home: every
        # path it touches is under the temporary directory.
        with tempfile.TemporaryDirectory() as t:
            home = Path(t)
            (home / ".local" / "bin").mkdir(parents=True)
            (home / ".local" / "bin" / "delonix").write_text("")
            sub = home / ".local" / "share" / "delonix" / "volumes"
            sub.mkdir(parents=True)
            (sub / "f").write_text("x")
            sub.chmod(0o500)
            try:
                prelude = (
                    'die()   { echo "DIE $*"; exit 1; }\n'
                    # `delonix system boot disable` must not reach this host.
                    "delonix() { :; }\n"
                    "unshare() { return 1; }\naa-exec() { return 1; }\n"
                    f'USER_INSTALL=1; PURGE=1; SUDO=""; REAL_HOME="{home}"\n'
                    "unset XDG_DATA_HOME\n"
                    + function("do_uninstall")
                )
                p = run("do_uninstall", prelude=prelude)
                self.assertEqual(p.returncode, 1, p.stdout + p.stderr)
                self.assertIn("could not remove all of", p.stdout)
                self.assertIn("DIE uninstall done, but --purge left state behind", p.stdout)
                self.assertNotIn("GONE", p.stdout)
                self.assertNotIn('OK uninstall done', p.stdout)
                self.assertFalse((home / ".local" / "bin" / "delonix").exists())
            finally:
                sub.chmod(0o700)

    @unittest.skipIf(os.geteuid() == 0, "root owns subuid files already")
    @unittest.skipUnless(mapped_userns_available(), "no `unshare --map-auto` on this host")
    def test_files_owned_by_a_subuid_are_removed_through_the_mapped_userns(self):
        with tempfile.TemporaryDirectory() as t:
            store = Path(t) / "store"
            (store / "volumes" / "db" / "_data").mkdir(parents=True)
            # As a container would: a file owned by a SUBUID (uid 1 in the userns).
            subprocess.run(
                [
                    "unshare", "--map-auto", "--map-root-user", "--", "sh", "-c",
                    f'touch "{store}/volumes/db/_data/row" && '
                    f'chown -R 1:1 "{store}/volumes/db/_data"',
                ],
                check=True,
                timeout=30,
            )
            self.assertNotEqual((store / "volumes" / "db" / "_data").stat().st_uid, os.getuid())
            # A plain `rm -rf` cannot: the failure this fixes.
            subprocess.run(["rm", "-rf", "--", str(store)], capture_output=True, timeout=30)
            self.assertTrue(store.exists(), "the precondition: rm alone leaves it")
            p = run(f'purge_report "" "" "" "{store}"')
            self.assertEqual(p.returncode, 0, p.stdout + p.stderr)
            self.assertFalse(store.exists())
            self.assertIn("GONE", p.stdout)


if __name__ == "__main__":
    unittest.main()
