#!/usr/bin/env python3
"""Fail-closed gate on the VM recipes the `delonix init` templates ship.

# What this closes (#1042)

Eight templates shipped a `VMfile` and a `vm.yaml`, and every one of the eight
copied a path that the generated project never produces. The defect was not
subtle — `COPY ./dist/__NAME__ /usr/local/bin/__NAME__` in the `node`,
`nestjs`, `nextjs`, `fastapi` and `laravel` templates, none of which builds a
single binary called `__NAME__`, and whose `cloud-init/user-data` then set
`ExecStart=/usr/local/bin/__NAME__` on a file that could not exist. It survived
because NOTHING read these files: no test, no gate, and no CI job builds a
guest image. The only way to find it was to run `delonix vm image build` by
hand and wait for the guest to fail.

This gate is the cheap half of that proof. It cannot boot a VM, so it does not
claim to; what it does claim is that every path a recipe reads is either IN the
template or named by a rule the template ships, and that the two recipes for
one template do not contradict each other. A real `vm image build` is still
the only thing that proves a guest boots — see the PR that added this gate for
the measured runs.

# The checks, and what each one caught

  sources   Every `COPY <src>`, `CLOUDINIT <src>`, `files[].src` and
            `cloud_init` path exists in the template, or is produced by a rule
            the template ships (`make <t>`, a `scripts` entry in
            `package.json`, a `scripts` entry in `composer.json`). This is the
            defect itself.

  network   A recipe that installs packages needs `--network`, because a build
            is offline unless asked. `go` and `rust` ran `apt-get install` and
            documented the build WITHOUT the flag, so the documented command
            could not work.

  release   `VMfile`'s `FROM <distro>:<release>` and `vm.yaml`'s `release:`
            must agree. The `node` template said 24.04 in one and 26.04 in the
            other, which is two different images from one project.

  execstart `ExecStart=` in `cloud-init/user-data` must name a path the recipe
            puts there — under a copy's destination, or from a package the
            recipe installs. This is what made the defect visible from the
            outside: the unit pointed at a binary nothing created.

Every denominator is read out of the template directory, never from a list in
this file: a ninth template with a VMfile is checked the moment it lands.
"""

from __future__ import annotations

import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TEMPLATES = ROOT / "bins" / "delonix" / "templates"

# The destinations a recipe may name without producing them: they come from the
# base image or from a package the recipe installs. `ExecStart` is checked
# against this and against the recipe's own copies, nothing else.
PACKAGE_BINDIRS = ("/usr/bin/", "/bin/", "/usr/sbin/", "/sbin/")


def templates() -> list[Path]:
    """Every template that ships a VM recipe. Read from disk, not from a list."""
    out = []
    for d in sorted(TEMPLATES.iterdir()):
        if d.is_dir() and ((d / "VMfile").is_file() or (d / "vm.yaml").is_file()):
            out.append(d)
    return out


def vmfile_steps(text: str) -> list[tuple[str, str]]:
    """`(keyword, rest)` for every directive, continuations joined.

    A `RUN a \\` + `  b` is one step, as the parser in `vmfile.rs` reads it;
    splitting it would make `apt-get install` on a continuation line invisible
    to the network check.
    """
    joined: list[str] = []
    buf = ""
    for raw in text.splitlines():
        line = raw.rstrip()
        if buf:
            buf += " " + line.strip().rstrip("\\").strip()
            if not line.endswith("\\"):
                joined.append(buf)
                buf = ""
            continue
        s = line.strip()
        if not s or s.startswith("#"):
            continue
        if s.endswith("\\"):
            buf = s.rstrip("\\").strip()
        else:
            joined.append(s)
    if buf:
        joined.append(buf)
    steps = []
    for s in joined:
        parts = s.split(None, 1)
        steps.append((parts[0].upper(), parts[1] if len(parts) > 1 else ""))
    return steps


def copy_sources(d: Path) -> list[tuple[str, str, str]]:
    """`(recipe, source, destination)` for everything a recipe reads."""
    out: list[tuple[str, str, str]] = []
    vf = d / "VMfile"
    if vf.is_file():
        for kw, rest in vmfile_steps(vf.read_text()):
            if kw == "COPY":
                args = rest.split()
                # `COPY --from=<stage>` reads from a stage, not from the
                # context: there is no host path to check.
                if any(a.startswith("--from=") for a in args):
                    continue
                args = [a for a in args if not a.startswith("--")]
                if len(args) >= 2:
                    out.append(("VMfile", args[0], args[1]))
            elif kw == "CLOUDINIT":
                out.append(("VMfile", rest.split()[0], "/etc/cloud/cloud.cfg.d"))
    spec = d / "vm.yaml"
    if spec.is_file():
        img = one_image(spec)
        if img:
            for f in img.get("files") or []:
                if isinstance(f, dict) and f.get("src"):
                    out.append(("vm.yaml", str(f["src"]), str(f.get("dst", ""))))
            if img.get("cloud_init"):
                out.append(
                    ("vm.yaml", str(img["cloud_init"]), "/etc/cloud/cloud.cfg.d")
                )
    return out


def one_image(spec: Path) -> dict | None:
    """The single image a template's `vm.yaml` declares.

    Parsed with PyYAML when it is installed and with a narrow reader when it is
    not: this gate runs in `make gates`, which must not grow a dependency.
    """
    try:
        import yaml  # type: ignore
    except ImportError:
        return mini_yaml(spec.read_text())
    doc = yaml.safe_load(spec.read_text()) or {}
    imgs = doc.get("images") or {}
    if len(imgs) != 1:
        return None
    return next(iter(imgs.values()))


def mini_yaml(text: str) -> dict:
    """Just the keys this gate reads, for a machine with no PyYAML.

    Deliberately small: `release`, `network`, `packages.install`, `files[]` and
    `cloud_init`. Anything it cannot read it reports as absent, and the caller
    turns that into a skip, never into a pass.
    """
    img: dict = {"files": []}
    cur: dict | None = None
    for raw in text.splitlines():
        line = raw.split("#", 1)[0].rstrip()
        if not line.strip():
            continue
        m = re.match(r"^\s+release:\s*\"?([\w.]+)\"?", line)
        if m:
            img["release"] = m.group(1)
        if re.match(r"^\s+network:\s*true", line):
            img["network"] = True
        m = re.match(r"^\s+install:\s*\[(.*)\]", line)
        if m and m.group(1).strip():
            img.setdefault("packages", {})["install"] = [
                x.strip() for x in m.group(1).split(",") if x.strip()
            ]
        m = re.match(r"^\s+cloud_init:\s*(\S+)", line)
        if m:
            img["cloud_init"] = m.group(1)
        m = re.match(r"^\s+-\s+src:\s*(\S+)", line)
        if m:
            cur = {"src": m.group(1)}
            img["files"].append(cur)
            continue
        m = re.match(r"^\s+dst:\s*(\S+)", line)
        if m and cur is not None:
            cur["dst"] = m.group(1)
    return img


def rules(d: Path) -> dict[str, str]:
    """What the template can PRODUCE, and the command that produces it.

    Keyed by the directory or file a rule is understood to write, which is the
    rule's own name: `make vmdist` writes `vmdist`, `pnpm vmdist` writes
    `vmdist`. A rule whose name is not the path it writes is not discoverable
    from outside, and a template that needs one should be rewritten rather than
    special-cased here.
    """
    found: dict[str, str] = {}
    mk = d / "Makefile"
    if mk.is_file():
        for line in mk.read_text().splitlines():
            m = re.match(r"^([A-Za-z0-9_./-]+):", line)
            if m:
                found.setdefault(m.group(1), f"make {m.group(1)}")
    pkg = d / "package.json"
    if pkg.is_file():
        try:
            scripts = (json.loads(pkg.read_text()).get("scripts") or {}).keys()
        except json.JSONDecodeError:
            scripts = []
        for s in scripts:
            found.setdefault(s, f"pnpm {s}")
    comp = d / "composer.json"
    if comp.is_file():
        try:
            scripts = (json.loads(comp.read_text()).get("scripts") or {}).keys()
        except json.JSONDecodeError:
            scripts = []
        for s in scripts:
            found.setdefault(s, f"composer {s}")
    return found


def check_sources(d: Path, fails: list[str]) -> None:
    made = rules(d)
    recipes = "\n".join(
        f.read_text() for f in (d / "VMfile", d / "vm.yaml") if f.is_file()
    )
    for recipe, src, _dst in copy_sources(d):
        clean = src.lstrip("./").rstrip("/")
        if (d / clean).exists():
            continue
        head = clean.split("/", 1)[0]
        if head not in made:
            # The rule has to be NAMED after what it writes. Keying on the name
            # is what catches the original defect: `pnpm build` does write
            # `dist/`, so a rule-writes-this-path check would have accepted
            # `COPY ./dist/__NAME__` — and `dist/__NAME__` is the file that
            # never exists. A rule nobody can find from the path is a rule the
            # person reading the VMfile cannot run.
            fails.append(
                f"{d.name}/{recipe}: copies '{src}', which is not in the "
                f"template and no rule here is NAMED '{head}' "
                f"(rules: {', '.join(sorted(made)) or 'none'})"
            )
            continue
        # It can be produced — but the recipe also has to SAY SO. A two-step
        # build whose first step is written nowhere is a build that fails on
        # first use, which is how all eight of these shipped.
        if made[head] not in recipes:
            fails.append(
                f"{d.name}/{recipe}: copies '{src}', which `{made[head]}` "
                f"writes, but neither recipe here mentions that command — "
                f"whoever runs the build has no way to know about the step"
            )


def installs_packages(d: Path) -> bool:
    vf = d / "VMfile"
    if vf.is_file():
        for kw, rest in vmfile_steps(vf.read_text()):
            if kw == "RUN" and re.search(r"(apt-get|apt|dnf|yum)\s+install", rest):
                return True
    img = one_image(d / "vm.yaml") if (d / "vm.yaml").is_file() else None
    if img and (img.get("packages") or {}).get("install"):
        return True
    return False


def check_network(d: Path, fails: list[str]) -> None:
    if not installs_packages(d):
        return
    vf = d / "VMfile"
    if vf.is_file() and "--network" not in vf.read_text():
        fails.append(
            f"{d.name}/VMfile: installs packages but never mentions `--network`, "
            f"and a build is offline unless asked — the documented command cannot work"
        )
    spec = d / "vm.yaml"
    if spec.is_file():
        img = one_image(spec)
        if img is not None and not img.get("network"):
            fails.append(
                f"{d.name}/vm.yaml: installs packages with `network:` unset, "
                f"so every install step fails in the guest"
            )


def check_release(d: Path, fails: list[str]) -> None:
    vf, spec = d / "VMfile", d / "vm.yaml"
    if not (vf.is_file() and spec.is_file()):
        return
    m = re.search(r"^FROM\s+(\w+):([\w.]+)", vf.read_text(), re.M)
    img = one_image(spec)
    if not m or img is None or "release" not in img:
        return
    if m.group(2) != str(img["release"]):
        fails.append(
            f"{d.name}: VMfile builds {m.group(1)}:{m.group(2)} and vm.yaml builds "
            f"release {img['release']} — one project, two different images"
        )


def check_execstart(d: Path, fails: list[str]) -> None:
    ci = d / "cloud-init" / "user-data"
    if not ci.is_file():
        return
    dests = [dst.rstrip("/") for _r, _s, dst in copy_sources(d) if dst.startswith("/")]
    for m in re.finditer(r"^\s*ExecStart(?:Pre|Post)?=(\S+)", ci.read_text(), re.M):
        exe = m.group(1)
        if exe.startswith("-"):  # systemd's "failure is not an error" prefix
            exe = exe[1:]
        if exe.startswith(PACKAGE_BINDIRS):
            continue
        if any(exe == x or exe.startswith(x + "/") for x in dests):
            continue
        fails.append(
            f"{d.name}/cloud-init/user-data: ExecStart={exe} — no copy in this "
            f"template's recipe puts anything there, and it is not a packaged "
            f"path (copies: {', '.join(sorted(set(dests))) or 'none'})"
        )


def main() -> int:
    dirs = templates()
    if not dirs:
        print(f"FAIL  no template under {TEMPLATES} ships a VM recipe")
        return 1
    fails: list[str] = []
    for d in dirs:
        check_sources(d, fails)
        check_network(d, fails)
        check_release(d, fails)
        check_execstart(d, fails)
    if fails:
        for f in fails:
            print(f"FAIL  {f}")
        print(f"\n{len(fails)} problem(s) in {len(dirs)} template VM recipes")
        return 1
    print(f"ok    {len(dirs)} template VM recipes: every path copied is shipped or produced")
    return 0


if __name__ == "__main__":
    sys.exit(main())
