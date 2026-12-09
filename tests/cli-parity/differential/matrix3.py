#!/usr/bin/env python3
"""docker / podman / delonix differential: parity, semantics and security defaults.

Every case runs the SAME argv on the three engines (only the executable
changes), with setup and cleanup kept out of the comparison. It records rc,
stdout, stderr and time per engine as JSONL and prints the divergences. It does
not judge who is right: it measures. The judgement belongs in the report.

Usage (in a throwaway VM with all three engines; NEVER on a host with
production containers: some cases run a filtered `prune` and publish ports):

  DELONIX_ROOT=/tmp/m3/root DELONIX_NET_RUNTIME_DIR=/tmp/m3/run \
  DELONIX_BIN=$CARGO_TARGET_DIR/release/delonix \
    python3 tests/cli-parity/differential/matrix3.py --out m3.jsonl [filter…]
  python3 tests/cli-parity/differential/matrix3_report.py m3.jsonl

Measured on 2026-12-08 (docker 29.1.3, podman 4.9.3, delonix develop cd7b65c48):
see reports/e2e-grupos-2026-12-08.md. The user must reach the docker socket
and rootless podman in the SAME session: a user service started before
`usermod -aG docker` measures docker as rc 1 on everything.
"""
from __future__ import annotations
import json, os, subprocess, sys, time, uuid

ENG = {"docker": "docker", "podman": "podman", "delonix": os.environ.get("DELONIX_BIN", "delonix")}
IMG = os.environ.get("DIFF_IMG", "docker.io/library/busybox:1.36")
TAG = "d3" + uuid.uuid4().hex[:6]


def sh(e, args, timeout=60, stdin=None):
    argv = [ENG[e]] + args
    t0 = time.monotonic()
    try:
        p = subprocess.run(argv, capture_output=True, text=True, timeout=timeout, input=stdin)
        return p.returncode, p.stdout, p.stderr, round(time.monotonic() - t0, 2)
    except subprocess.TimeoutExpired as x:
        return "TIMEOUT", (x.stdout or b"").decode() if isinstance(x.stdout, bytes) else (x.stdout or ""), "", timeout


def q(e, args, timeout=60):
    """setup/cleanup: run it and ignore the result."""
    try:
        subprocess.run([ENG[e]] + args, capture_output=True, timeout=timeout)
    except subprocess.TimeoutExpired:
        pass


N = lambda s: f"{TAG}-{s}"
CASES = []


def case(cid, args, setup=(), cleanup=(), note="", timeout=60, stdin=None):
    CASES.append(dict(id=cid, args=args, setup=list(setup), cleanup=list(cleanup), note=note,
                      timeout=timeout, stdin=stdin))


R = ["run", "--rm"]
# ---- run exit codes (docker documents 125/126/127) ---------------------------
case("run.img-inexistente", R + ["docker.io/library/naoexiste-" + TAG + ":x", "true"], note="docker: 125")
case("run.cmd-inexistente", R + [IMG, "/naoexiste"], note="docker: 127")
case("run.cmd-nao-executavel", R + [IMG, "/etc"], note="docker: 126")
case("run.exit-propagado", R + [IMG, "sh", "-c", "exit 7"], note="7")
case("run.flag-invalida", ["run", "--naoexiste-flag", IMG], note="docker: 125")
case("run.sinal-kill-self", R + [IMG, "sh", "-c", "kill -9 $$"], note="137")
# ---- objects that do not exist -----------------------------------------------
for verb in (["rm"], ["stop"], ["start"], ["kill"], ["logs"], ["inspect"], ["port"], ["top"],
             ["pause"], ["restart"], ["wait"]):
    case("inexistente." + verb[0], verb + [N("nada")])
case("inexistente.rm-f", ["rm", "-f", N("nada")], note="docker 0? measure")
case("inexistente.exec", ["exec", N("nada"), "true"])
case("inexistente.image-rm", ["rmi", "naoexiste-" + TAG + ":x"])
case("inexistente.network-rm", ["network", "rm", N("nada")])
case("inexistente.volume-rm", ["volume", "rm", N("nada")])
case("inexistente.volume-rm-f", ["volume", "rm", "-f", N("nada")])
case("inexistente.network-inspect", ["network", "inspect", N("nada")])
case("inexistente.volume-inspect", ["volume", "inspect", N("nada")])
# ---- conflicts and states ----------------------------------------------------
case("conflito.nome-duplicado", ["run", "-d", "--name", N("dup"), IMG, "sleep", "60"],
     setup=[["run", "-d", "--name", N("dup"), IMG, "sleep", "60"]], cleanup=[["rm", "-f", N("dup")]],
     note="docker: 125 Conflict")
case("conflito.rm-em-execucao", ["rm", N("vivo")],
     setup=[["run", "-d", "--name", N("vivo"), IMG, "sleep", "60"]], cleanup=[["rm", "-f", N("vivo")]])
case("conflito.rename-para-existente", ["rename", N("ra"), N("rb")],
     setup=[["create", "--name", N("ra"), IMG, "true"], ["create", "--name", N("rb"), IMG, "true"]],
     cleanup=[["rm", "-f", N("ra")], ["rm", "-f", N("rb")]])
case("conflito.exec-em-parado", ["exec", N("par"), "true"],
     setup=[["create", "--name", N("par"), IMG, "true"]], cleanup=[["rm", "-f", N("par")]])
case("conflito.exec-em-pausado", ["exec", N("pau"), "true"],
     setup=[["run", "-d", "--name", N("pau"), IMG, "sleep", "60"], ["pause", N("pau")]],
     cleanup=[["unpause", N("pau")], ["rm", "-f", N("pau")]])
case("conflito.start-ja-em-execucao", ["start", N("jae")],
     setup=[["run", "-d", "--name", N("jae"), IMG, "sleep", "60"]], cleanup=[["rm", "-f", N("jae")]],
     note="docker: 0, idempotent")
case("conflito.stop-ja-parado", ["stop", N("jap")],
     setup=[["create", "--name", N("jap"), IMG, "true"]], cleanup=[["rm", "-f", N("jap")]], note="docker: 0")
case("conflito.network-dup", ["network", "create", N("net")],
     setup=[["network", "create", N("net")]], cleanup=[["network", "rm", N("net")]])
case("conflito.network-rm-em-uso", ["network", "rm", N("netu")],
     setup=[["network", "create", N("netu")], ["run", "-d", "--name", N("cnu"), "--network", N("netu"), IMG, "sleep", "60"]],
     cleanup=[["rm", "-f", N("cnu")], ["network", "rm", N("netu")]])
case("conflito.volume-dup", ["volume", "create", N("vol")],
     setup=[["volume", "create", N("vol")]], cleanup=[["volume", "rm", N("vol")]], note="docker: 0, idempotent")
case("conflito.volume-rm-em-uso", ["volume", "rm", N("volu")],
     setup=[["volume", "create", N("volu")], ["create", "--name", N("cvu"), "-v", N("volu") + ":/d", IMG, "true"]],
     cleanup=[["rm", "-f", N("cvu")], ["volume", "rm", N("volu")]])
case("conflito.rmi-em-uso", ["rmi", IMG],
     setup=[["create", "--name", N("rmiu"), IMG, "true"]], cleanup=[["rm", "-f", N("rmiu")]])
case("conflito.porta-ocupada", ["run", "-d", "--name", N("p2"), "-p", "127.0.0.1:18471:80", IMG, "sleep", "60"],
     setup=[["run", "-d", "--name", N("p1"), "-p", "127.0.0.1:18471:80", IMG, "sleep", "60"]],
     cleanup=[["rm", "-f", N("p1")], ["rm", "-f", N("p2")]])
case("net.internal", ["network", "create", "--internal", N("ni")], cleanup=[["network", "rm", N("ni")]])
case("net.label", ["network", "create", "--label", "k=v", N("nl")], cleanup=[["network", "rm", N("nl")]])
case("net.ipv6", ["network", "create", "--ipv6", N("n6")], cleanup=[["network", "rm", N("n6")]])
case("net.opt-mtu", ["network", "create", "-o", "com.docker.network.driver.mtu=1400", N("nm")], cleanup=[["network", "rm", N("nm")]])
case("net.ls-format", ["network", "ls", "--format", "{{.Name}}", "--filter", "name=" + N("nf")],
     setup=[["network", "create", N("nf")]], cleanup=[["network", "rm", N("nf")]])
case("net.prune-f", ["network", "prune", "-f", "--filter", "label=naoexiste" + TAG])
case("vol.ls-format", ["volume", "ls", "--format", "{{.Name}}", "--filter", "name=" + N("vf")],
     setup=[["volume", "create", N("vf")]], cleanup=[["volume", "rm", N("vf")]])
case("vol.label", ["volume", "create", "--label", "k=v", N("vl")], cleanup=[["volume", "rm", N("vl")]])
case("vol.inspect-mountpoint", ["volume", "inspect", "--format", "{{.Mountpoint}}", N("vm")],
     setup=[["volume", "create", N("vm")]], cleanup=[["volume", "rm", N("vm")]])
case("img.inspect-format", ["image", "inspect", "--format", "{{.Os}}/{{.Architecture}}", IMG])
case("img.history", ["history", "--format", "{{.Size}}", IMG])
case("img.tag-e-rmi", ["rmi", "local/" + TAG + ":t"], setup=[["tag", IMG, "local/" + TAG + ":t"]])
case("img.save-load", ["load", "-i", "/tmp/" + TAG + ".tar"], setup=[["save", "-o", "/tmp/" + TAG + ".tar", IMG]])
case("img.ls-filter-ref", ["images", "--format", "{{.Repository}}:{{.Tag}}", "--filter", "reference=*busybox*"])
case("img.pull-digest-invalido", ["pull", "busybox@sha256:" + "0" * 64])
case("sys.info-format", ["info", "--format", "{{json .}}"])
case("sys.df", ["system", "df"])
case("sys.version-format", ["version", "--format", "{{json .}}"])
case("cnt.exists-podman", ["container", "exists", N("nada")])
case("cnt.update-mem", ["update", "--memory", "64m", N("up")],
     setup=[["run", "-d", "--name", N("up"), IMG, "sleep", "60"]], cleanup=[["rm", "-f", N("up")]])
case("cnt.diff", ["diff", N("cd")],
     setup=[["run", "--name", N("cd"), IMG, "sh", "-c", "touch /novo; rm /etc/hostname 2>/dev/null; true"]],
     cleanup=[["rm", "-f", N("cd")]])
case("cnt.export", ["export", "-o", "/tmp/" + TAG + "-exp.tar", N("ex")],
     setup=[["create", "--name", N("ex"), IMG, "true"]], cleanup=[["rm", "-f", N("ex")]])
case("cnt.commit", ["commit", N("cm"), "local/" + TAG + "-cm:1"],
     setup=[["run", "--name", N("cm"), IMG, "touch", "/marca"]], cleanup=[["rm", "-f", N("cm")], ["rmi", "local/" + TAG + "-cm:1"]])
case("cnt.attach-terminado", ["attach", N("at")],
     setup=[["run", "--name", N("at"), IMG, "true"]], cleanup=[["rm", "-f", N("at")]])
case("cnt.top-args", ["top", N("tp"), "-o", "pid,comm"],
     setup=[["run", "-d", "--name", N("tp"), IMG, "sleep", "60"]], cleanup=[["rm", "-f", N("tp")]])
case("cnt.prune-f", ["container", "prune", "-f", "--filter", "label=naoexiste" + TAG])
case("cnt.ps-n-last", ["ps", "-a", "-n", "1", "-q"])
case("cnt.ps-size", ["ps", "-a", "-s", "--filter", "name=" + N("sz"), "--format", "{{.Size}}"],
     setup=[["create", "--name", N("sz"), IMG, "true"]], cleanup=[["rm", "-f", N("sz")]])
case("cnt.logs-timestamps", ["logs", "-t", N("ts")],
     setup=[["run", "--name", N("ts"), IMG, "echo", "x"]], cleanup=[["rm", "-f", N("ts")]])
case("cnt.logs-since", ["logs", "--since", "1h", N("si")],
     setup=[["run", "--name", N("si"), IMG, "echo", "x"]], cleanup=[["rm", "-f", N("si")]])
case("cnt.run-sem-imagem", ["run"])
case("cnt.run-stdin-pipe", ["run", "--rm", "-i", IMG, "cat"], stdin="eco-do-stdin\n")
case("cnt.run-sem-i-nao-le-stdin", ["run", "--rm", IMG, "cat"], stdin="nao-devia-aparecer\n")
# ---- flag semantics ----------------------------------------------------------
case("flag.env", R + ["-e", "A=1", IMG, "sh", "-c", "echo $A"])
case("flag.env-passthrough", R + ["-e", "HOME", IMG, "sh", "-c", "echo $HOME"], note="docker: inherits from the client")
case("flag.workdir", R + ["-w", "/tmp", IMG, "pwd"])
case("flag.workdir-inexistente", R + ["-w", "/nao/existe", IMG, "pwd"], note="docker creates the dir")
case("flag.user", R + ["-u", "1234:5678", IMG, "id"])
case("flag.user-nome-inexistente", R + ["-u", "ninguem", IMG, "id"], note="docker: 126/127? measure")
case("flag.read-only", R + ["--read-only", IMG, "touch", "/x"])
case("flag.tmpfs", R + ["--read-only", "--tmpfs", "/x", IMG, "sh", "-c", "touch /x/a && mount | grep ' /x '"])
case("flag.hostname", R + ["--hostname", "h1", IMG, "hostname"])
case("flag.add-host", R + ["--add-host", "x.local:1.2.3.4", IMG, "grep", "x.local", "/etc/hosts"])
case("flag.dns", R + ["--dns", "9.9.9.9", IMG, "cat", "/etc/resolv.conf"])
case("flag.dns-search", R + ["--dns-search", "exemplo.ao", IMG, "cat", "/etc/resolv.conf"])
case("flag.entrypoint", R + ["--entrypoint", "echo", IMG, "ola"])
case("flag.entrypoint-vazio", R + ["--entrypoint", "", IMG, "echo", "ola"])
case("flag.init", R + ["--init", IMG, "sh", "-c", "cat /proc/1/comm"])
case("flag.network-none", R + ["--network", "none", IMG, "ip", "-o", "link"])
case("flag.label-filtro", ["ps", "-a", "--filter", "label=k=" + TAG, "--format", "{{.Names}}"],
     setup=[["create", "--name", N("lab"), "--label", "k=" + TAG, IMG, "true"]], cleanup=[["rm", "-f", N("lab")]])
case("flag.ps-format-json", ["ps", "-a", "--filter", "name=" + N("fj"), "--format", "{{json .Names}}"],
     setup=[["create", "--name", N("fj"), IMG, "true"]], cleanup=[["rm", "-f", N("fj")]])
case("flag.inspect-format", ["inspect", "--format", "{{.State.Status}}", N("if")],
     setup=[["create", "--name", N("if"), IMG, "true"]], cleanup=[["rm", "-f", N("if")]])
case("flag.inspect-json-chaves", ["inspect", N("ij")],
     setup=[["create", "--name", N("ij"), IMG, "true"]], cleanup=[["rm", "-f", N("ij")]])
case("flag.logs-tail", ["logs", "--tail", "2", N("lt")],
     setup=[["run", "--name", N("lt"), IMG, "sh", "-c", "for i in 1 2 3 4 5; do echo $i; done"]],
     cleanup=[["rm", "-f", N("lt")]])
case("flag.logs-stderr-separado", ["logs", N("le")],
     setup=[["run", "--name", N("le"), IMG, "sh", "-c", "echo out; echo err >&2"]], cleanup=[["rm", "-f", N("le")]])
case("flag.wait-exit", ["wait", N("we")],
     setup=[["run", "-d", "--name", N("we"), IMG, "sh", "-c", "exit 3"]], cleanup=[["rm", "-f", N("we")]])
case("flag.exec-exit", ["exec", N("ee"), "sh", "-c", "exit 5"],
     setup=[["run", "-d", "--name", N("ee"), IMG, "sleep", "60"]], cleanup=[["rm", "-f", N("ee")]])
case("flag.exec-env-workdir", ["exec", "-e", "Z=9", "-w", "/tmp", N("ew"), "sh", "-c", "echo $Z $(pwd)"],
     setup=[["run", "-d", "--name", N("ew"), IMG, "sleep", "60"]], cleanup=[["rm", "-f", N("ew")]])
case("flag.stop-t", ["stop", "-t", "1", N("st")],
     setup=[["run", "-d", "--name", N("st"), IMG, "sh", "-c", "trap '' TERM; sleep 60"]],
     cleanup=[["rm", "-f", N("st")]], timeout=30, note="must finish in ~1s")
case("flag.restart-on-failure", ["inspect", "--format", "{{.RestartCount}}", N("rof")],
     setup=[["run", "-d", "--name", N("rof"), "--restart", "on-failure:2", IMG, "sh", "-c", "exit 1"],
            ["wait", N("rof")]], cleanup=[["rm", "-f", N("rof")]], timeout=60)
case("flag.rm-deixa-nada", ["ps", "-a", "--filter", "name=" + N("rmn"), "-q"],
     setup=[["run", "--rm", "--name", N("rmn"), IMG, "true"]])
case("flag.cp-para-host", ["cp", N("cp") + ":/etc/hostname", "/tmp/" + N("cp")],
     setup=[["create", "--name", N("cp"), IMG, "true"]], cleanup=[["rm", "-f", N("cp")]])
case("flag.cp-host-para-dentro-e-ler", ["start", "-a", N("cpi")],
     setup=[["create", "--name", N("cpi"), IMG, "cat", "/f"]], cleanup=[["rm", "-f", N("cpi")]])
case("flag.kill-sinal", ["kill", "-s", "USR1", N("ks")],
     setup=[["run", "-d", "--name", N("ks"), IMG, "sleep", "60"]], cleanup=[["rm", "-f", N("ks")]])
case("flag.stats-no-stream", ["stats", "--no-stream", N("sn")],
     setup=[["run", "-d", "--name", N("sn"), IMG, "sleep", "60"]], cleanup=[["rm", "-f", N("sn")]])
case("flag.memory-oom", R + ["-m", "16m", "--memory-swap", "16m", IMG, "sh", "-c",
                             "dd if=/dev/zero bs=1M count=64 | tail > /dev/null"], note="137")
case("flag.pids-limit", R + ["--pids-limit", "8", IMG, "sh", "-c",
                             "for i in $(seq 1 20); do sleep 5 & done; wait; echo fim"])
case("flag.env-file", R + ["--env-file", "/tmp/" + TAG + ".env", IMG, "sh", "-c", "echo $EF"])
# ---- security: defaults ------------------------------------------------------
case("seg.capeff", R + [IMG, "grep", "-E", "^Cap(Eff|Bnd|Prm)", "/proc/self/status"])
case("seg.nonewprivs-seccomp", R + [IMG, "grep", "-E", "^(NoNewPrivs|Seccomp):", "/proc/self/status"])
case("seg.proc-kcore", R + [IMG, "sh", "-c", "head -c1 /proc/kcore | wc -c"])
case("seg.proc-sys-ro", R + [IMG, "sh", "-c", "echo 1 > /proc/sys/kernel/sysrq"])
case("seg.sys-ro", R + [IMG, "sh", "-c", "mount | grep ' /sys '"])
case("seg.proc-sysrq-trigger", R + [IMG, "sh", "-c", "echo h > /proc/sysrq-trigger"])
case("seg.mknod", R + [IMG, "mknod", "/tmp/sda", "b", "8", "0"])
case("seg.mount-dentro", R + [IMG, "mount", "-t", "tmpfs", "t", "/mnt"])
case("seg.dev-listagem", R + [IMG, "ls", "/dev"])
case("seg.uid0-mapeado", R + [IMG, "cat", "/proc/self/uid_map"])
case("seg.cap-drop-all", R + ["--cap-drop", "ALL", IMG, "grep", "^CapEff", "/proc/self/status"])
case("seg.cap-add-netadmin", R + ["--cap-add", "NET_ADMIN", IMG, "ip", "link", "add", "d0", "type", "dummy"])
case("seg.privileged-capeff", R + ["--privileged", IMG, "grep", "^CapEff", "/proc/self/status"])
case("seg.security-opt-nnp", R + ["--security-opt", "no-new-privileges", IMG, "grep", "^NoNewPrivs", "/proc/self/status"])
case("seg.pid-host", R + ["--pid", "host", IMG, "sh", "-c", "ls /proc | grep -c '^[0-9]'"])
case("seg.bind-raiz-host", R + ["-v", "/:/host", IMG, "ls", "/host/etc/shadow"])
case("seg.nome-path-traversal", ["create", "--name", "../../x" + TAG, IMG, "true"],
     cleanup=[["rm", "-f", "../../x" + TAG]])
case("seg.nome-newline", ["create", "--name", "a\nb" + TAG, IMG, "true"], cleanup=[["rm", "-f", "a\nb" + TAG]])
case("seg.label-newline-inspect", ["inspect", "--format", "{{json .Config.Labels}}", N("lnl")],
     setup=[["create", "--name", N("lnl"), "--label", "x=a\nb", IMG, "true"]], cleanup=[["rm", "-f", N("lnl")]])
case("seg.env-segredo-no-inspect", ["inspect", "--format", "{{json .Config.Env}}", N("sec")],
     setup=[["create", "--name", N("sec"), "-e", "PASSWORD=hunter2", IMG, "true"]], cleanup=[["rm", "-f", N("sec")]],
     note="docker exposes it; recorded")
case("seg.porta-bind-por-omissao", ["port", N("pb")],
     setup=[["run", "-d", "--name", N("pb"), "-p", "18472:80", IMG, "sleep", "60"]], cleanup=[["rm", "-f", N("pb")]],
     note="docker: 0.0.0.0")


def main():
    out = open(sys.argv[sys.argv.index("--out") + 1], "a") if "--out" in sys.argv else sys.stdout
    flt = [a for a in sys.argv[1:] if not a.startswith("--") and (sys.argv.index(a) == 0 or sys.argv[sys.argv.index(a) - 1] != "--out")]
    engines = [e for e in os.environ.get("ENGINES", "docker podman delonix").split()]
    open(f"/tmp/{TAG}.env", "w").write("EF=do-ficheiro\n")
    for e in engines:
        q(e, ["pull", IMG], timeout=300)
    for c in CASES:
        if flt and not any(f in c["id"] for f in flt):
            continue
        rec = {"id": c["id"], "note": c["note"], "args": c["args"], "eng": {}}
        for e in engines:
            for s in c["setup"]:
                q(e, s)
            if c["id"] == "flag.cp-host-para-dentro-e-ler":
                open(f"/tmp/{TAG}.f", "w").write("conteudo\n")
                q(e, ["cp", f"/tmp/{TAG}.f", N("cpi") + ":/f"])
            rc, so, se, t = sh(e, c["args"], c["timeout"], c["stdin"])
            if c["id"] == "flag.inspect-json-chaves" and rc == 0:
                try:
                    d = json.loads(so)
                    d = d[0] if isinstance(d, list) else d
                    so = " ".join(sorted(d.keys()))
                except Exception as x:
                    so = "NOT-JSON: " + so[:200]
            rec["eng"][e] = {"rc": rc, "out": so.strip()[:600], "err": se.strip()[:600], "t": t}
            for s in c["cleanup"]:
                q(e, s)
        rcs = {e: rec["eng"][e]["rc"] for e in engines}
        rec["rc_diverge"] = len(set(map(str, rcs.values()))) > 1
        out.write(json.dumps(rec, ensure_ascii=False) + "\n"); out.flush()
        mark = "≠" if rec["rc_diverge"] else "="
        print(f"{mark} {c['id']:38s} " + "  ".join(f"{e}={rcs[e]}" for e in engines), file=sys.stderr, flush=True)


if __name__ == "__main__":
    main()
