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

  floor     A recipe that installs a RUNTIME by package (`php-cli`, `nodejs`,
            `python3`) must name a release that ships a version the template's
            own manifest accepts. `laravel` set
            `composer.json: config.platform.php = 8.4.1` — which makes composer
            write a `platform_check.php` that ABORTS below it — and built on
            24.04, which ships PHP 8.3. The container never saw it: its
            `Dockerfile` runs `php8.4`. `go` and `rust` copy a binary compiled
            on the host and install no runtime, so they have no floor to meet
            and none is invented for them.

  pnpm      A template whose settings live in `pnpm-workspace.yaml` must have
            its `vmdist` rule CARRY that file. `nestjs` did not, and
            `pnpm install --frozen-lockfile` in the guest refused with
            `ERR_PNPM_LOCKFILE_CONFIG_MISMATCH` because the lockfile records
            the `overrides` the file declares. The refusal is the mild half: a
            build that got past it would lose `allowBuilds`, which is what
            stops a dependency's install script from running.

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


def unit_sources(d: Path) -> list[tuple[str, str]]:
    """`(where, text)` for every systemd unit the template delivers.

    Two places, and the gate has to read both: the `*.service` files under
    `deploy/vm/`, which is where they belong, and a `write_files:` entry in the
    cloud-init file, which is where they used to be. Reading only the first
    would let `check_execstart` pass by ABSENCE the moment a unit moved.
    """
    out: list[tuple[str, str]] = []
    vm = d / "deploy" / "vm"
    if vm.is_dir():
        for f in sorted(vm.glob("*.service")):
            out.append((f"{d.name}/deploy/vm/{f.name}", f.read_text()))
    ci = d / "cloud-init" / "user-data"
    if ci.is_file():
        out.append((f"{d.name}/cloud-init/user-data", ci.read_text()))
    return out


def check_execstart(d: Path, fails: list[str]) -> None:
    dests = [dst.rstrip("/") for _r, _s, dst in copy_sources(d) if dst.startswith("/")]
    for where, text in unit_sources(d):
        for m in re.finditer(r"^\s*ExecStart(?:Pre|Post)?=(\S+)", text, re.M):
            exe = m.group(1)
            if exe.startswith("-"):  # systemd's "failure is not an error" prefix
                exe = exe[1:]
            if exe.startswith(PACKAGE_BINDIRS):
                continue
            if any(exe == x or exe.startswith(x + "/") for x in dests):
                continue
            fails.append(
                f"{where}: ExecStart={exe} — no copy in this "
                f"template's recipe puts anything there, and it is not a packaged "
                f"path (copies: {', '.join(sorted(set(dests))) or 'none'})"
            )


def live_specifier(line: str) -> str | None:
    """The first systemd specifier a unit line leaves unescaped, if any.

    systemd expands `%x` in `Exec*=` BEFORE the shell sees the line, so a `%`
    meant for `printf` has to be written `%%`. Measured 2026-12-05: laravel's
    prepare unit carried `printf "APP_KEY=base64:%s\\n"`, `%s` is the specifier
    for the user's shell, and the guest's `.env` got `APP_KEY=base64:/bin/sh`
    — one line, so the unit's own `grep -q` was satisfied on every later boot,
    and `app:check-config` refused. A run of `%` is read pairwise: an even run
    is all escapes, an odd one ends in a live specifier.
    """
    i = 0
    while (i := line.find("%", i)) != -1:
        rest = line[i:]
        run = len(rest) - len(rest.lstrip("%"))
        if run % 2 and i + run < len(line):
            return line[i + run - 1 : i + run + 1]
        i += run
    return None


def check_unit_specifiers(d: Path, fails: list[str]) -> None:
    for where, text in unit_sources(d):
        if not where.endswith(".service"):
            continue  # a unit inside cloud-init is already a FAIL elsewhere
        for line in text.splitlines():
            if not re.match(r"\s*Exec(?:Start|Stop|Reload|Condition)", line):
                continue
            if (spec := live_specifier(line)) is None:
                continue
            fails.append(
                f"{where}: `{spec}` is a systemd specifier and systemd expands "
                f"it before the shell runs — write `%{spec}` if printf is meant "
                f"to see it: {line.strip()[:90]}"
            )


FPM_EMPTY = ("false", "off", "no", "none")


def check_fpm_pool_values(d: Path, fails: list[str]) -> None:
    """php-fpm reads a bare `false` as the empty string and refuses the pool.

    Measured 2026-12-05 in a laravel guest: `env[APP_DEBUG] = false` produced
    `ERROR: [/etc/php/8.5/fpm/pool.d/plv.conf:29] empty value`, `FPM
    initialization failed`, five restarts, and nothing listening on the socket
    nginx proxies to. Quoting the value is the whole fix.

    `env[...]` only, and deliberately: php-fpm demands a non-empty string
    there, while a BOOLEAN directive is allowed to be false — the same pool
    file's `decorate_workers_output = no` is correct and php-fpm, which stops
    at the first error, never reached it.
    """
    vm = d / "deploy" / "vm"
    if not vm.is_dir():
        return
    for f in sorted(vm.glob("*.conf")):
        text = f.read_text()
        if "env[" not in text and "pm.max_children" not in text:
            continue  # not an fpm pool
        for n, line in enumerate(text.splitlines(), 1):
            m = re.match(r"\s*(env\[[^]]+\])\s*=\s*(\S+)\s*$", line)
            if m and m.group(2).lower() in FPM_EMPTY:
                fails.append(
                    f"{d.name}/deploy/vm/{f.name}:{n}: `{m.group(1)} = "
                    f"{m.group(2)}` — php-fpm's parser reads that as the EMPTY "
                    f"string and then refuses the whole pool "
                    f'("empty value", "FPM initialization failed"). '
                    f'Quote it: {m.group(1)} = "{m.group(2)}"'
                )


def check_unit_delivery(d: Path, fails: list[str]) -> None:
    """A unit must be COPIED and ENABLED by the recipe, never by cloud-init.

    This is the defect that got past every other check here: the eight
    templates declared their unit in the cloud-init file's `write_files:` and
    enabled it in its `runcmd:`. Both are LISTS, and `delonix vm create`
    generates a per-VM NoCloud seed with lists of its own — cloud-init replaces
    the baked ones with the seed's rather than appending. Measured 2026-12-05:
    the image built, the guest booted, `/etc/systemd/system/<name>.service` was
    absent, and nothing served. A `merge_how: list(append)` on either side does
    not change it.

    So: no unit through `write_files`, and every unit the template ships has to
    be installed and enabled by the recipe itself, at build time.
    """
    ci = d / "cloud-init" / "user-data"
    if ci.is_file():
        text = ci.read_text()
        for m in re.finditer(r"^\s*- path: (/etc/systemd/system/\S+)", text, re.M):
            fails.append(
                f"{d.name}/cloud-init/user-data: delivers {m.group(1)} through "
                f"`write_files:` — `vm create`'s per-VM seed REPLACES that list, "
                f"so the unit never reaches the guest. Ship it under deploy/vm/ "
                f"and install it in the recipe"
            )
        # `systemctl, enable` as well as `systemctl enable`: django wrote its
        # runcmd as a YAML flow list (`- [systemctl, enable, --now, x]`), and a
        # pattern that wanted a space after `systemctl` let it through.
        for m in re.finditer(
            r"^\s*- .*systemctl[ ,]+(?:enable|start|restart)\b.*$", text, re.M
        ):
            fails.append(
                f"{d.name}/cloud-init/user-data: `runcmd:` runs"
                f"{m.group(0).split('systemctl')[1][:40]!r} — that list is "
                f"REPLACED by the per-VM seed too; enable units in the recipe"
            )

    vm = d / "deploy" / "vm"
    if not vm.is_dir():
        return
    units = sorted(f.name for f in vm.glob("*.service"))
    if not units:
        return
    dests = {dst.rstrip("/") for _r, _s, dst in copy_sources(d) if dst.startswith("/")}
    recipe = (d / "VMfile").read_text()
    spec = d / "vm.yaml"
    spec_text = spec.read_text() if spec.is_file() else ""
    for unit in units:
        if f"/etc/systemd/system/{unit}" not in dests:
            fails.append(
                f"{d.name}: ships deploy/vm/{unit} and no recipe copies it to "
                f"/etc/systemd/system/{unit} — a unit nothing installs is a unit "
                f"nothing starts"
            )
            continue
        for where, text in (("VMfile", recipe), ("vm.yaml", spec_text)):
            if not text:
                continue
            if not re.search(rf"systemctl enable\b[^\n]*{re.escape(unit)}", text):
                fails.append(
                    f"{d.name}/{where}: copies {unit} into /etc/systemd/system "
                    f"but never `systemctl enable`s it — systemd starts only what "
                    f"is enabled, so the guest boots with the unit present and "
                    f"stopped"
                )


# What each Ubuntu release actually ships, measured — not read off a changelog.
#
# Taken with `apt-cache policy <pkg>` INSIDE a guest built from the delonix base
# of that release, on 2026-12-05. The command is in this file so the next person
# re-measures instead of guessing:
#
#     printf 'FROM ubuntu:26.04\nSIZE 10G\nRUN apt-get update >/dev/null 2>&1; \
#     for p in php-cli nodejs python3; do echo "$p = $(apt-cache policy $p | \
#     awk "/Candidate/{print \\$2}")"; done; false\n' > VMfile
#     delonix vm image build --network -f ./VMfile -t probe:x .
#
# `false` is deliberate: the engine streams a step's output only when the step
# FAILS, so a probe that succeeds prints nothing.
SHIPS: dict[tuple[str, str], dict[str, str]] = {
    ("ubuntu", "24.04"): {"php": "8.3", "node": "18.19.1", "python": "3.12.3"},
    ("ubuntu", "26.04"): {"php": "8.5", "node": "22.22.1", "python": "3.14.3"},
}

# The apt package that brings each runtime, so "does this recipe install a
# runtime at all?" is answered from the recipe and not from the template's name.
RUNTIME_PKGS = {
    "php": ("php-cli", "php-fpm", "php"),
    "node": ("nodejs",),
    "python": ("python3",),
}


def _ver(v: str) -> tuple[int, ...]:
    """`8.4.1` -> `(8, 4, 1)`, ignoring anything that is not a number."""
    out = []
    for part in re.split(r"[.+~:-]", v):
        if part.isdigit():
            out.append(int(part))
        elif out:
            break
    return tuple(out) or (0,)


def declared_floor(d: Path) -> tuple[str, str, str] | None:
    """`(runtime, floor, where)` the template itself declares, or None.

    Only HARD floors: a version below which the project's own tooling refuses
    to run. `composer.json`'s `config.platform.php` is one — composer writes a
    `platform_check.php` from it — and it outranks `require.php`, which is a
    resolution constraint and was the line that made 24.04 look fine.
    """
    comp = d / "composer.json"
    if comp.is_file():
        cfg = json.loads(comp.read_text())
        plat = cfg.get("config", {}).get("platform", {}).get("php")
        if plat:
            return ("php", plat, "composer.json: config.platform.php")
        req = cfg.get("require", {}).get("php")
        if req:
            return ("php", req.lstrip("^~>=< "), "composer.json: require.php")
    pkg = d / "package.json"
    if pkg.is_file():
        eng = json.loads(pkg.read_text()).get("engines", {}).get("node")
        if eng:
            return ("node", eng.lstrip("^~>=< "), "package.json: engines.node")
    pyp = d / "pyproject.toml"
    if pyp.is_file():
        m = re.search(r'requires-python\s*=\s*"([^"]+)"', pyp.read_text())
        if m:
            return ("python", m.group(1).lstrip("^~>=< "), "pyproject.toml: requires-python")
    return None


def check_runtime_floor(d: Path, fails: list[str]) -> None:
    floor = declared_floor(d)
    if floor is None:
        return
    runtime, want, where = floor
    text = (d / "VMfile").read_text()
    installed = [
        pkg
        for pkg in RUNTIME_PKGS[runtime]
        if re.search(rf"(?<![\w-]){re.escape(pkg)}(?![\w-])", text)
    ]
    if not installed:
        # Nothing to meet: `go` and `rust` copy a binary built on the host.
        return
    # A template may ship only a `VMfile`; `check_release` is what forbids the
    # two disagreeing, so reading `vm.yaml` first and falling back is enough.
    spec = d / "vm.yaml"
    img = one_image(spec) if spec.is_file() else None
    distro = (img or {}).get("distro", "ubuntu")
    release = (img or {}).get("release")
    if release is None:
        m = re.search(r"^FROM\s+(\w+):(\S+)", text, re.M)
        if not m:
            return
        distro, release = m.group(1), m.group(2)
    ships = SHIPS.get((distro, release))
    if ships is None:
        fails.append(
            f"{d.name}: builds {distro}:{release}, and this gate has no MEASURED "
            f"runtime versions for it — measure them (the command is in this "
            f"file's SHIPS comment) and add them, rather than letting an "
            f"unchecked base through"
        )
        return
    have = ships.get(runtime)
    if have is None:
        fails.append(
            f"{d.name}: needs {runtime} >= {want} ({where}) and no measured "
            f"{runtime} version is recorded for {distro}:{release}"
        )
        return
    if _ver(have) < _ver(want):
        fails.append(
            f"{d.name}: {where} = {want}, but {distro}:{release} ships "
            f"{runtime} {have} — the guest installs it with "
            f"`{installed[0]}`, so the build fails INSIDE the guest, after the "
            f"image is downloaded and the packages are installed"
        )


def producer_body(d: Path, name: str) -> str:
    """The TEXT a rule runs, not the command that invokes it.

    `rules()` answers "what produces `vmdist`?" with `pnpm vmdist` — the right
    answer for that question and the wrong one for this check, which has to
    look at what the rule actually copies. Covers the three shapes the
    templates use: a `package.json` script, a `Makefile` recipe, and a shell
    script a one-line rule delegates to.
    """
    body = ""
    pkg = d / "package.json"
    if pkg.is_file():
        try:
            body += (json.loads(pkg.read_text()).get("scripts") or {}).get(name, "")
        except json.JSONDecodeError:
            pass
    mk = d / "Makefile"
    if mk.is_file():
        take = False
        for line in mk.read_text().splitlines():
            if re.match(rf"^{re.escape(name)}:", line):
                take = True
                continue
            if take and line[:1] not in ("\t", " "):
                if line.strip():
                    break
            if take:
                body += line + "\n"
    # A rule that is only a `sh scripts/<name>.sh`, as laravel's is.
    for cand in (d / "scripts" / f"{name}.sh", d / f"{name}.sh"):
        if cand.is_file():
            body += cand.read_text()
    return body


def check_pnpm_settings(d: Path, fails: list[str]) -> None:
    """`vmdist` must carry the file pnpm reads its settings from.

    The lockfile records `overrides`, so a guest without the file refuses the
    frozen install; and `allowBuilds` is a security control, so a guest without
    it would run install scripts the project chose not to run.
    """
    settings = d / "pnpm-workspace.yaml"
    if not settings.is_file():
        return
    if "vmdist" not in rules(d):
        return
    if "pnpm-workspace.yaml" not in producer_body(d, "vmdist"):
        fails.append(
            f"{d.name}: ships pnpm-workspace.yaml (it declares "
            f"{', '.join(sorted(k for k in ('overrides', 'allowBuilds') if k + ':' in settings.read_text())) or 'pnpm settings'}) "
            f"but the `vmdist` rule does not copy it into vmdist/ — "
            f"`pnpm install --frozen-lockfile` in the guest then refuses with "
            f"ERR_PNPM_LOCKFILE_CONFIG_MISMATCH"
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
        check_runtime_floor(d, fails)
        check_pnpm_settings(d, fails)
        check_unit_delivery(d, fails)
        check_unit_specifiers(d, fails)
        check_fpm_pool_values(d, fails)
    if fails:
        for f in fails:
            print(f"FAIL  {f}")
        print(f"\n{len(fails)} problem(s) in {len(dirs)} template VM recipes")
        return 1
    print(f"ok    {len(dirs)} template VM recipes: every path copied is shipped or produced")
    return 0


if __name__ == "__main__":
    sys.exit(main())
