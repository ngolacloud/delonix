#!/usr/bin/env python3
"""Tests for `installer_split_gate.py`.

Every check is proved twice: on an install.sh that is right, and on the real
DEFECT it exists for — the installer as it stood until 2026-12-05, with
`WITH_TUNE`/`WITH_GPU` at 1 and the libvirt block running unconditionally. A
gate that has never failed has not been tested.

Nothing is read from the repository's install.sh: each case is a file written
here, so these tests say what the gate DOES rather than what the installer
currently happens to be. (The last test is the deliberate exception: it runs
the gate against the real file, which is what CI wants to know.)
"""

from __future__ import annotations

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import installer_split_gate as g  # noqa: E402


def script(**over: str) -> list[str]:
    """A minimal install.sh, structurally the same as the real one: defaults at
    the top, the parsing `while`, the `case` arms, and the costly blocks."""
    vals = dict(g.END_USER_DEFAULTS)
    vals.update(over)
    head = [f"{k}={v}" for k, v in vals.items()]
    return [
        "#!/usr/bin/env bash",
        "set -euo pipefail",
        *head,
        "while [ $# -gt 0 ]; do",
        "  case \"$1\" in",
        "    --dev)",
        "      WITH_LIBVIRT=1",
        "      WITH_TUNE=1",
        "      WITH_GPU=1",
        "      WITH_NETCAPTURE=1",
        "      WITH_IMAGE_BUILD=1",
        "      WITH_CRI=1",
        "      PERFORMANCE=ask",
        "      ;;",
        "    --with-libvirt) WITH_LIBVIRT=1 ;;",
        "  esac",
        "  shift",
        "done",
        'echo "    VM image building  (libguestfs-tools, dhclient)"',
        'if [ "$WITH_VM" = 1 ]; then',
        '  if [ "$WITH_LIBVIRT" = 1 ]; then',
        '    pkg_install "libvirt-daemon-system|libvirt"',
        '    pkg_install "qemu-system-x86|qemu-kvm"',
        "    $SUDO systemctl enable --now libvirtd.socket",
        "  fi",
        "fi",
        'if [ "$WITH_TUNE" = 1 ]; then',
        "  apply_sysctls",
        "fi",
        'if [ "$WITH_GPU" = 1 ]; then',
        '  pkg_install "nvidia-container-toolkit"',
        "fi",
        'if [ "$WITH_IMAGE_BUILD" = 1 ]; then',
        '  optional_dep imgbuild guestfish "libguestfs-tools"',
        "fi",
        'if [ "$WITH_NETCAPTURE" = 1 ]; then',
        "  optional_dep netcapture tcpdump tcpdump \"delonix net capture\"",
        "fi",
    ]


class Defaults(unittest.TestCase):
    def test_the_end_user_defaults_pass(self) -> None:
        self.assertEqual(g.check_defaults(script()), [])

    def test_the_pre_split_defaults_fail(self) -> None:
        # The real defect: until 2026-12-05 the installer shipped with kernel
        # tuning and accelerators ON, and you opted OUT.
        errs = g.check_defaults(script(WITH_TUNE="1", WITH_GPU="1"))
        self.assertEqual(len(errs), 2, errs)
        self.assertTrue(any("WITH_TUNE=1" in e for e in errs), errs)
        self.assertTrue(any("WITH_GPU=1" in e for e in errs), errs)

    def test_turning_libvirt_back_on_by_default_fails(self) -> None:
        errs = g.check_defaults(script(WITH_LIBVIRT="1"))
        self.assertEqual(len(errs), 1, errs)
        self.assertIn("WITH_LIBVIRT=1", errs[0])

    def test_the_three_always_on_flags_may_not_be_turned_off(self) -> None:
        # The split is not "install less": someone running containers still
        # needs the binary, the VM tools and cgroup delegation.
        errs = g.check_defaults(script(WITH_VM="0", WITH_DELEGATE="0"))
        self.assertEqual(len(errs), 2, errs)

    def test_a_missing_default_is_named(self) -> None:
        src = [l for l in script() if not l.startswith("WITH_NETCAPTURE=")]
        errs = g.check_defaults(src)
        self.assertEqual(len(errs), 1, errs)
        self.assertIn("WITH_NETCAPTURE", errs[0])

    def test_an_assignment_after_the_parser_is_not_a_default(self) -> None:
        # `--with-libvirt) WITH_LIBVIRT=1` sits AFTER the `while`: that is the
        # flag doing its job, not the start-up value.
        self.assertEqual(g.check_defaults(script()), [])


class DevFlag(unittest.TestCase):
    def test_the_dev_arm_passes(self) -> None:
        self.assertEqual(g.check_dev_flag(script()), [])

    def test_a_dev_flag_left_out_of_dev_is_caught(self) -> None:
        src = [l for l in script() if l.strip() != "WITH_GPU=1"]
        errs = g.check_dev_flag(src)
        self.assertEqual(len(errs), 1, errs)
        self.assertIn("WITH_GPU=1", errs[0])

    def test_dev_must_ask_about_performance_not_assume_yes(self) -> None:
        # `PERFORMANCE=1` would apply performance mode WITHOUT asking (it moves
        # the CPU governor); `--dev` only brings the questions back, and it is
        # `--performance` that waives the answer.
        src = ["      PERFORMANCE=1" if l == "      PERFORMANCE=ask" else l for l in script()]
        self.assertIn("      PERFORMANCE=1", src)
        errs = g.check_dev_flag(src)
        self.assertEqual(len(errs), 1, errs)
        self.assertIn("PERFORMANCE=ask", errs[0])

    def test_no_dev_arm_at_all_is_caught(self) -> None:
        src = [l for l in script() if l.strip() != "--dev)"]
        errs = g.check_dev_flag(src)
        self.assertEqual(len(errs), 1, errs)
        self.assertIn("--dev", errs[0])

    def test_the_arm_stops_at_its_own_double_semicolon(self) -> None:
        # An assignment in the NEXT `case` arm is not part of `--dev`: take
        # WITH_TUNE=1 out of --dev and leave it only on the `--with-tune` arm,
        # which is what a half-done split would look like.
        src = [l for l in script() if l != "      WITH_TUNE=1"]
        i = src.index("    --with-libvirt) WITH_LIBVIRT=1 ;;")
        src.insert(i + 1, "    --with-tune) WITH_TUNE=1 ;;")
        self.assertIn("    --with-tune) WITH_TUNE=1 ;;", src)
        errs = g.check_dev_flag(src)
        self.assertEqual(len(errs), 1, errs)
        self.assertIn("WITH_TUNE=1", errs[0])


class Costly(unittest.TestCase):
    def test_a_correct_installer_passes(self) -> None:
        self.assertEqual(g.check_costly_guarded(script()), [])

    def test_the_ungated_libvirt_block_is_caught(self) -> None:
        # The measured defect: all three libvirt lines ran unconditionally,
        # inside `if [ "$WITH_VM" = 1 ]` and not inside their own `if`. 4m54s of
        # apt for a fallback backend.
        src = [
            l
            for l in script()
            if l.strip() not in ('if [ "$WITH_LIBVIRT" = 1 ]; then',)
        ]
        src = [l for l in src if l != "  fi"]
        errs = g.check_costly_guarded(src)
        self.assertEqual(len(errs), 3, errs)
        self.assertTrue(all("$WITH_LIBVIRT" in e for e in errs), errs)
        self.assertTrue(any("libvirt-daemon-system" in e for e in errs), errs)
        self.assertTrue(any("qemu-system-x86" in e for e in errs), errs)
        self.assertTrue(any("libvirtd.socket" in e for e in errs), errs)

    def test_a_costly_line_moved_out_of_its_block_is_caught(self) -> None:
        src = script()
        i = src.index('    pkg_install "qemu-system-x86|qemu-kvm"')
        moved = src.pop(i)
        src.append(moved.strip())
        errs = g.check_costly_guarded(src)
        self.assertEqual(len(errs), 1, errs)
        self.assertIn("qemu-system-x86", errs[0])
        self.assertIn("OUTSIDE", errs[0])

    def test_the_print_plan_echo_is_not_read_as_an_install(self) -> None:
        # `--print-plan` NAMES each flag's packages. A naive version of this
        # gate failed the correct installer because of that `echo`.
        src = script()
        self.assertTrue(any("libguestfs-tools" in l and l.strip().startswith("echo") for l in src))
        self.assertEqual(g.check_costly_guarded(src), [])

    def test_a_costly_command_that_vanished_is_reported_not_ignored(self) -> None:
        src = [l for l in script() if "nvidia-container-toolkit" not in l]
        errs = g.check_costly_guarded(src)
        self.assertEqual(len(errs), 1, errs)
        self.assertIn("gone from install.sh", errs[0])

    def test_a_block_with_no_matching_fi_guards_nothing(self) -> None:
        src = [l for l in script() if l != "fi"]
        errs = g.check_costly_guarded(src)
        self.assertTrue(errs)
        self.assertTrue(any("WITH_GPU" in e for e in errs), errs)


class Ranges(unittest.TestCase):
    def test_the_fi_that_closes_a_block_is_the_one_at_its_own_indent(self) -> None:
        src = [
            'if [ "$WITH_LIBVIRT" = 1 ]; then',
            "  if [ -x /usr/bin/virsh ]; then",
            "    :",
            "  fi",
            "  pkg_install libvirt-daemon-system",
            "fi",
        ]
        self.assertEqual(g.guarded_ranges(src)["WITH_LIBVIRT"], [(1, 6)])

    def test_two_blocks_for_the_same_flag_are_both_recorded(self) -> None:
        src = [
            'if [ "$WITH_GPU" = 1 ]; then',
            "  a",
            "fi",
            'if [ "$WITH_GPU" = 1 ]; then',
            "  b",
            "fi",
        ]
        self.assertEqual(g.guarded_ranges(src)["WITH_GPU"], [(1, 3), (4, 6)])


class Wrapper(unittest.TestCase):
    def test_the_real_wrapper_is_a_wrapper(self) -> None:
        self.assertEqual(g.check_wrapper(), [])


class TheRealInstaller(unittest.TestCase):
    """The gate against the real file — the question CI actually asks."""

    def test_install_sh_passes_every_check(self) -> None:
        src = g.lines(g.INSTALL)
        for name, fn in g.CHECKS:
            self.assertEqual(fn(src), [], f"{name} failed on the real scripts/install.sh")


if __name__ == "__main__":
    unittest.main(verbosity=2)
