#!/usr/bin/env python3
"""ADR-0127 D3: the hand-written chart against the translation, template by template.

A template ships two descriptions of what runs on Kubernetes: the Helm chart under
`deploy/helm/<name>/`, written by hand, and what `delonix manifest convert --to k8s
-f stack.yaml` prints from the same `compose.yaml` the developer runs locally. D3 deletes
the chart of a template once the two agree — not before. This measures where they do not.

For every template with a chart, the project is generated in a scratch directory (an
isolated `DELONIX_ROOT`: nothing touches the node), then:

  * the objects each side renders are compared by `Kind/name`;
  * for every Deployment or StatefulSet both render, the first container's ports, its
    readiness and liveness probes (handler and timings) and its limits (CPU in cores,
    memory in bytes) are compared.

Each difference is one sentence. The sentences are recorded per template in
`scripts/chart_parity_baseline.json`, and the gate fails when a NEW difference appears
(the two drift apart) or a recorded one disappears without the baseline saying so (a
gain nobody wrote down — record it with `--update`). A template with no difference is
green: its chart can go, in the PR that switches `app deploy` to the translated YAML.

It needs `helm` and the binary (`DELONIX_BIN`, default `target/debug/delonix`), and it
refuses without them instead of passing in silence. PyYAML reads both outputs. The CI has
no `helm`, so this is a local gate, like the ones that need the binary.

    python3 scripts/chart_parity.py            # check against the baseline
    python3 scripts/chart_parity.py --update   # record today's differences
    python3 scripts/chart_parity.py --report   # print them, change nothing
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
TEMPLATES = REPO / "bins" / "delonix" / "templates"
BASELINE = REPO / "scripts" / "chart_parity_baseline.json"
NAME = "app"
WORKLOADS = {"Deployment", "StatefulSet"}

try:
    import yaml  # PyYAML
except ImportError:  # pragma: no cover - environment
    sys.exit("chart_parity: needs PyYAML (python3-yaml) to read the two outputs")


def cores(v) -> float | None:
    if v is None:
        return None
    s = str(v)
    return int(s[:-1]) / 1000 if s.endswith("m") else float(s)


def mem_bytes(v) -> int | None:
    if v is None:
        return None
    s = str(v)
    units = {"Ki": 1 << 10, "Mi": 1 << 20, "Gi": 1 << 30, "Ti": 1 << 40, "k": 1000, "M": 10**6, "G": 10**9}
    for u in sorted(units, key=len, reverse=True):
        if s.endswith(u):
            return int(float(s[: -len(u)]) * units[u])
    return int(s)


def probe(p: dict | None) -> str | None:
    """A probe as one comparable string: the handler and the four timings, with
    Kubernetes' defaults written out so an omitted field equals its default."""
    if not p:
        return None
    if "httpGet" in p:
        h = p["httpGet"]
        handler = f"httpGet {h.get('path', '/')} on {h.get('port')}"
    elif "tcpSocket" in p:
        handler = f"tcpSocket on {p['tcpSocket'].get('port')}"
    elif "exec" in p:
        handler = "exec " + " ".join(p["exec"].get("command", []))
    else:
        handler = "grpc"
    return (
        f"{handler}, every {p.get('periodSeconds', 10)}s, timeout {p.get('timeoutSeconds', 1)}s, "
        f"{p.get('failureThreshold', 3)} failures, after {p.get('initialDelaySeconds', 0)}s"
    )


def facts(text: str) -> tuple[set[str], dict[str, dict]]:
    objects: set[str] = set()
    workloads: dict[str, dict] = {}
    for d in yaml.safe_load_all(text):
        if not d or "kind" not in d:
            continue
        key = f"{d['kind']}/{d['metadata']['name']}"
        objects.add(key)
        if d["kind"] in WORKLOADS:
            c = d["spec"]["template"]["spec"]["containers"][0]
            limits = (c.get("resources") or {}).get("limits") or {}
            workloads[key] = {
                "ports": sorted(p.get("containerPort") for p in c.get("ports", [])),
                "readinessProbe": probe(c.get("readinessProbe")),
                "livenessProbe": probe(c.get("livenessProbe")),
                "limits.cpu": cores(limits.get("cpu")),
                "limits.memory": mem_bytes(limits.get("memory")),
            }
    return objects, workloads


def differences(chart: str, translated: str) -> list[str]:
    c_obj, c_wl = facts(chart)
    t_obj, t_wl = facts(translated)
    out = [f"{o}: only the chart renders it" for o in sorted(c_obj - t_obj)]
    out += [f"{o}: only the translation renders it" for o in sorted(t_obj - c_obj)]
    for key in sorted(set(c_wl) & set(t_wl)):
        for field, cv in c_wl[key].items():
            tv = t_wl[key][field]
            if cv != tv:
                out.append(f"{key}: {field} — chart {cv if cv is not None else 'none'}, translation {tv if tv is not None else 'none'}")
    return out


def run(cmd: list[str], cwd: Path, env: dict) -> str:
    p = subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, text=True)
    if p.returncode != 0:
        raise SystemExit(f"chart_parity: `{' '.join(cmd)}` failed in {cwd}:\n{p.stderr.strip()[-800:]}")
    return p.stdout


def measure(binary: str) -> dict[str, list[str]]:
    out: dict[str, list[str]] = {}
    with tempfile.TemporaryDirectory(prefix="chart-parity-") as tmp:
        env = dict(os.environ, DELONIX_ROOT=str(Path(tmp) / "root"))
        for tdir in sorted(TEMPLATES.iterdir()):
            if not (tdir / "deploy" / "helm").is_dir():
                continue
            proj = Path(tmp) / tdir.name
            proj.mkdir()
            run([binary, "stack", "init", "--template", tdir.name, "--name", NAME], proj, env)
            env_file = proj / ".env"
            if not env_file.exists():
                env_file.write_text("A=1\n")
            chart = run(["helm", "template", NAME, f"deploy/helm/{NAME}"], proj, env)
            translated = run([binary, "manifest", "convert", "--to", "k8s", "-f", "stack.yaml"], proj, env)
            out[tdir.name] = differences(chart, translated)
    return out


def main() -> int:
    args = set(sys.argv[1:])
    if not shutil.which("helm"):
        sys.exit("chart_parity: needs `helm` on PATH (`helm template` renders the charts)")
    binary = os.environ.get("DELONIX_BIN", str(REPO / "target" / "debug" / "delonix"))
    if not Path(binary).is_file():
        sys.exit(f"chart_parity: no binary at {binary} — build it, or set DELONIX_BIN")
    now = measure(binary)
    if "--report" in args:
        for t, diffs in now.items():
            print(f"{t}: {len(diffs)} difference(s)" if diffs else f"{t}: green — the chart can go (D3)")
            for d in diffs:
                print(f"  {d}")
        return 0
    if "--update" in args:
        BASELINE.write_text(json.dumps(now, indent=2, ensure_ascii=False) + "\n")
        print(f"recorded: {sum(map(len, now.values()))} differences over {len(now)} templates")
        return 0
    if not BASELINE.exists():
        sys.exit("chart_parity: no baseline — record one with `python3 scripts/chart_parity.py --update`")
    base = json.loads(BASELINE.read_text())
    bad = []
    for t in sorted(set(now) | set(base)):
        new = sorted(set(now.get(t, [])) - set(base.get(t, [])))
        gone = sorted(set(base.get(t, [])) - set(now.get(t, [])))
        bad += [f"{t}: NEW  {d}" for d in new]
        bad += [f"{t}: GONE {d} — a gain: record it with --update" for d in gone]
    if bad:
        print("\n".join(bad), file=sys.stderr)
        return 1
    green = [t for t, d in now.items() if not d]
    print(
        f"ok    {sum(map(len, now.values()))} chart/translation differences over {len(now)} templates, as recorded"
        + (f"; green: {', '.join(green)}" if green else "")
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
