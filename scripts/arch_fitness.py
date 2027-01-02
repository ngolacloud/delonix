#!/usr/bin/env python3
"""Architecture fitness gate: the dependency direction of ADR-0040, enforced.

ADR-0040 fixes four layers and one direction:

    interfaces ─► contexts (domain + app) ◄─ adapters / providers
         │                                        ▲
         └──────────── composes (bins) ───────────┘

This gate exists BEFORE the crates move (phase P0), so the restructuring cannot
regress while it happens. It answers two questions, and they fail differently:

1. **Rules.** A dependency that the layer table forbids fails immediately, unless
   it is a declared EXCEPTION. Every exception names the phase that removes it —
   an exception without a phase is itself a failure, because that is how a
   temporary allowance becomes permanent.
2. **Ratchets.** Numbers that must not grow: how many library crates re-run the
   engine's own binary instead of calling a function, and how many of them print
   to stdout/stderr instead of using `tracing`. Same semantics as
   `lang_ratchet.py` — failing when the number RISES and when it FALLS without
   the baseline being lowered in the same commit. A `<=` would let the debt read
   as green forever.

   One ratchet is counted in BLOCKS, not units: see `GRANULARITY`. A ratchet
   measured in tens of thousands of lines moved on literally every commit, so
   its baseline — a VERSIONED file — was rewritten by every branch at once and
   turned into the single largest source of merge conflicts in the repo. The
   debt is still a ceiling and still cannot grow; it is only recorded to the
   nearest block above, so an ordinary commit no longer touches the file. The
   price is stated plainly: up to `block - 1` of debt can enter without the
   gate naming it. Crossing the block still fails, and paying a whole block
   still forces the ceiling down (`--update`), so the debt cannot read as green
   forever — the grain is coarser, the direction is not.

    python3 scripts/arch_fitness.py            # check (exit 1 when misaligned)
    python3 scripts/arch_fitness.py --list     # show what each number counts
    python3 scripts/arch_fitness.py --update   # lower the baseline
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BASELINE = Path(__file__).resolve().parent / "arch_baseline.json"

# The grain each ratchet is recorded at. Absent means 1: the baseline IS the
# measured value and any change at all must be banked in the same commit —
# right for a count of violations, where every unit is a thing to remove.
#
# `cli_context_lines` is not a count of violations, it is a SIZE: ~139 000
# lines of CLI that R4 will move into contexts. Every commit that adds or
# removes a line of `bins/delonix/src/cmd` moved it, so every branch rewrote
# `arch_baseline.json`, and two branches open at once conflicted on it with
# near-certainty. At 500 it moves about once every ten commits instead.
GRANULARITY = {"cli_context_lines": 500}


def ceiling(name: str, value: int) -> int:
    """The value as the baseline records it: rounded UP to this ratchet's grain."""
    g = GRANULARITY.get(name, 1)
    return -(-value // g) * g


def ratchet_verdict(name: str, value: int, want: int | None) -> tuple[bool, str]:
    """(passes, line) for one ratchet. Kept out of `main` so the decisions below
    are testable without a tree, a baseline file or a toolchain."""
    grain = GRANULARITY.get(name, 1)
    if want is None:
        return False, f"FAIL  {name}: not in the baseline"
    if grain > 1 and want % grain:
        # Without this the slack decays silently: one `--update` replaced by a
        # hand-written exact value and the file churns on every commit again,
        # with nobody able to point at when it started.
        return False, (
            f"FAIL  {name}: baseline {want} is not a multiple of {grain} — it was "
            f"written by hand, not by --update, and the grain that keeps this file out "
            f"of merge conflicts is gone. Run: python3 scripts/arch_fitness.py --update"
        )
    if value > want:
        return False, f"FAIL  {name}: {value} (baseline {want}) — new debt entered"
    if value <= want - grain:
        return False, (
            f"FAIL  {name}: {value} (baseline {want}) — debt was paid; lower the "
            f"baseline in the same commit (--update)"
        )
    if value < want:
        return True, f"ok    {name}: {value} (ceiling {want}, headroom {want - value})"
    return True, f"ok    {name}: {value}"

FOUNDATION, CONTEXT, ADAPTER, PROVIDER, INTERFACE, ASSEMBLY, BIN = (
    "foundation",
    "context",
    "adapter",
    "provider",
    "interface",
    "assembly",
    "bin",
)

# The layer of every crate, by its name TODAY. ADR-0040's D2 names the crates
# these become; this table is updated in the phase that renames each one, so the
# gate keeps working during the move instead of after it.
LAYERS = {
    "delonix-state": ADAPTER,
    "delonix-telemetry": ADAPTER,
    "delonix-model": FOUNDATION,
    "delonix-stack": CONTEXT,
    "delonix-compute": CONTEXT,
    "delonix-networking": CONTEXT,  # ADR-0059 D7: the network role ports and their registries
    "delonix-storage": CONTEXT,  # ADR-0067 D1: the storage pool port, its registry and the allowlist
    "delonix-node": CONTEXT,
    "delonix-net-rules": FOUNDATION,  # → delonix-networking/domain (P2)
    "delonix-spiffe": FOUNDATION,  # ADR-0102: the node's SPIFFE X.509-SVID identity as rustls material
    "delonix-security": CONTEXT,  # → delonix-security (P2)
    "delonix-host": ADAPTER,  # the host adapter: the delonix-node split's process/fs mechanism (R2)
    "delonix-pool-helper": ADAPTER,  # the storage pool helper protocol, lifted out of the storage context (R2c)
    "delonix-release": ADAPTER,  # ADR-0119 D1: fetch, prove and swap a published release, on the three platforms
    "delonix-warm": ADAPTER,  # the warm-plane runner pool (ADR-0095): OS process/socket orchestration, no engine knowledge

    "delonix-linux": ADAPTER,
    "delonix-sdn": ADAPTER,
    "delonix-oci": ADAPTER,
    "delonix-scanner": ADAPTER,
    "delonix-volume": ADAPTER,  # → delonix-provider-mount (P4)
    "delonix-vm": ADAPTER,  # the VM composition root since P4b.4; absorbed by the application layer (P5)
    "delonix-provider-proxmox": PROVIDER,  # → delonix-provider-proxmox (P4)
    "delonix-provider-libvirt": PROVIDER,
    "delonix-provider-cloud-hypervisor": PROVIDER,
    "delonix-provider-lvm": PROVIDER,  # ADR-0067 P4: the lvm-thin storage pool driver
    "delonix-provider-zfs": PROVIDER,  # ADR-0067 P3: the zfs storage pool driver
    "delonix-provider-btrfs": PROVIDER,  # ADR-0067 P2: the btrfs storage pool driver
    "delonix-provider-ceph": PROVIDER,  # ADR-0081: the ceph-rbd/cephfs drivers and the RGW port
    "delonix-provider-vz": PROVIDER,  # ADR-0036 Phase 2: Apple Virtualization.framework, macOS-only
    "delonix-provider-wsl": PROVIDER,  # ADR-0148: WSL2 through `wsl.exe`, for a Windows host
    "delonix-provider-truenas": PROVIDER,  # → delonix-provider-truenas (P4)
    "delonix-provider-opnsense": PROVIDER,  # ADR-0051: GatewayProvider, same P4 shape as delonix-provider-proxmox
    "delonix-provider-powerdns": PROVIDER,  # ADR-0064 D6: the engine's own PowerDNS credential, record cleanup
    "delonix-engine": ASSEMBLY,  # the single composition root (ADR-0040 D1/A5)
    "delonix-cri": INTERFACE,
    "delonix-mgmt": INTERFACE,  # replaced by delonix-node-api (P5)
    "delonix-mcp": INTERFACE,
    "delonix-bin": BIN,  # → delonix-cli (interfaces) + bins/delonix (P2)
    "delonix-cri-bin": BIN,  # `delonix-cri`, run by `delonix serve cri` (ADR-0040 D2.4, R3h)
    "delonix-mcp-bin": BIN,  # `delonix-mcp`, run by `delonix mcp` (ADR-0040 D2.4 amended)
    "delonix-mgmt-bin": BIN,  # `delonix-mgmt`, run by `delonix serve api`
    "delonix-node-api": INTERFACE,  # the node contract on the socket (ADR-0040 P5); replaces delonix-mgmt
    "delonix-node-api-bin": BIN,  # `delonix-node-api`, run by `delonix serve node-api`
    "delonix-storage-helper": BIN,  # the privileged storage pool helper (ADR-0067 D3, P1)
    "delonix-machine": BIN,  # ADR-0036 Phase 2: the macOS host client (`delonix` on macOS)
}

# The one adapter that adapters and providers may depend on directly (ADR-0040
# A1): the shared host mechanism of the delonix-node split. Everything above the
# adapter layer already reaches any adapter.
HOST_ADAPTER = {"delonix-host"}

# The adapters R2 lifted OUT of a context (the node split's host mechanism, the
# storage context's pool-helper protocol). An interface that depends on one was
# already coupled to that mechanism when it lived in the context — which the
# interface_mechanism_deps ratchet never counted — so counting it now would read
# a corrected classification as new coupling. R3 composes both away via the
# Engine; until then they do not count against the ratchet (every OTHER
# interface→adapter/provider edge still does).
R2_LIFTED_ADAPTERS = {"delonix-host", "delonix-pool-helper"}

# Cross-cutting observability: metrics and tracing are a concern EVERY layer emits
# into, not a mechanism the Engine is meant to compose away — the same status the
# host adapter has for process/fs. An interface incrementing a counter
# (`metrics::inc_*`) or serving `/metrics` (`metrics::encode`) is not coupled to a
# composable policy; a port over a counter `++` would be ceremony that hides,
# rather than removes, a dependency that belongs everywhere. So, like the host
# adapter, it does not count against the interface→mechanism ratchet. (R3h left the
# `delonix-cri` interface with this as its only remaining adapter edge once
# oci/state/linux/sdn moved behind Engine ports.)
CROSS_CUTTING_ADAPTERS = {"delonix-telemetry"}

# Which layers each layer may depend on. The direction, in one place.
ALLOWED = {
    FOUNDATION: {FOUNDATION},
    CONTEXT: {FOUNDATION, CONTEXT},
    ADAPTER: {FOUNDATION, CONTEXT},
    PROVIDER: {FOUNDATION, CONTEXT},
    INTERFACE: {FOUNDATION, CONTEXT, ADAPTER, PROVIDER},
    # assembly (delonix-engine, ADR-0040 D1/A1): the single composition root, may
    # depend on everything below it — never on an interface or a bin.
    ASSEMBLY: {FOUNDATION, CONTEXT, ADAPTER, PROVIDER},
    BIN: {FOUNDATION, CONTEXT, ADAPTER, PROVIDER, INTERFACE, ASSEMBLY},
}

# Dependencies that carry a runtime, a server or a CLI. A foundation or context
# crate that takes one of these has stopped being pure, whatever its name says.
HEAVY = {
    "tokio",
    "axum",
    "hyper",
    "hyper-util",
    "tonic",
    "reqwest",
    "clap",
    "ratatui",
    "serde_yaml",
    "rmcp",
    "opentelemetry",
    "opentelemetry_sdk",
    "opentelemetry-otlp",
    "tracing-opentelemetry",
    "prometheus-client",
}

# Each exception names the ADR-0040 phase that removes it. No phase = failure.
EXCEPTIONS = {
    ("dep", "delonix-linux", "delonix-state"): (
        "P4a",
        "the StateRepository<Container> port landed and covers wait_and_record/stop/"
        "persist_stop/remove (ADR-0044 D6); spawn/create_with still open SecretStore "
        "directly (2 sites) and write_private_temp once for the AppArmor profile — a "
        "SecretVault port closes those, not yet built",
    ),
    ("dep", "delonix-vm", "delonix-state"): (
        "P5",
        "delonix-vm is the VM composition root (ADR-0044 P4b.4): it opens the JsonStore it hands the "
        "engine as its StateRepository<Vm>, and writes the default-backend marker with the state "
        "layer's atomic write; the backends no longer touch the state layer (the libvirt XML writes "
        "use delonix-node's write_atomic_mode since P4b.4b). The application layer absorbs the "
        "composition in P5",
    ),
    ("dep", "delonix-sdn", "delonix-state"): (
        "P4",
        "the adapter writes its own files with the state layer's atomic write; P4 hands it the StateRepository port that owns those files",
    ),
    ("dep", "delonix-oci", "delonix-state"): (
        "P4",
        "the adapter writes its own files with the state layer's atomic write; P4 hands it the StateRepository port that owns those files",
    ),
    ("dep", "delonix-volume", "delonix-state"): (
        "P4",
        "the adapter writes its own files with the state layer's atomic write; P4 hands it the StateRepository port that owns those files",
    ),
    ("dep", "delonix-vm", "delonix-provider-cloud-hypervisor"): (
        "P5",
        "delonix-vm is the VM composition root until the application layer exists: it "
        "seeds the registry with the local backends and assembles the engine the bin and "
        "three interfaces share, and no layer below INTERFACE may depend on a provider "
        "(ADR-0044 P4b.4, docs/discovery/61, accepted 2026-09-29)",
    ),
    ("dep", "delonix-vm", "delonix-provider-libvirt"): (
        "P5",
        "delonix-vm is the VM composition root until the application layer exists: it "
        "seeds the registry with the local backends and assembles the engine the bin and "
        "three interfaces share, and no layer below INTERFACE may depend on a provider "
        "(ADR-0044 P4b.4, docs/discovery/61, accepted 2026-09-29)",
    ),
    ("dep", "delonix-scanner", "delonix-oci"): (
        "P4",
        "the scanner reads layers through the OCI adapter instead of through an "
        "ImageStore port",
    ),
    ("dep", "delonix-mcp", "delonix-mgmt"): (
        "P5",
        "the MCP server reuses the management API's collector; both move onto the "
        "application layer",
    ),
    ("roles", "delonix-bin", "2 interfaces"): (
        "P5",
        "ADR-0116: the CLI is a CLIENT of `delonix.node.v1`, so it names the generated "
        "stubs, which live in the interface crate that serves the contract (that crate's "
        "Cargo.toml says why they are not a `delonix-node-proto` crate). The second "
        "interface is the OVERLAP, not a second role: `delonix-mgmt` is the bin's old one "
        "(dash's collector + the `EngineOps` port it hands the mgmt API), and the LAYERS "
        "table already records that `delonix-node-api` REPLACES it in P5 — when it does, "
        "the bin is back to one. Measured, not assumed: the edge adds 4 crates to the "
        "bin's graph (457 -> 461) — `delonix-node-api`, `pbjson`, `pbjson-types`, "
        "`base64`; tonic, hyper and axum were already reachable. The cost the rule guards "
        "against is that the bin COULD now compose the server; `cli_names_only_the_contract` "
        "fails if it ever names anything but `proto::v1`, so this exception cannot widen "
        "into the thing D2.4 forbids without the gate saying so",
    ),
}

# `Command::new` is legitimate in an adapter: that is what an adapter is for
# (`ip`, `nft`, `qemu-img`, `ssh`). What this counts is the engine re-running
# ITS OWN binary, which is the hidden cycle ADR-0040 removes — every one of these
# becomes a call into a use case, or a typed spec handed to delonix-launcher.
# `own_exe()` is the same act under its safe name (`delonix_node::own_exe`), so it
# counts the same: swapping the spelling must not read as paying the debt. Its
# own `fn` line is the definition, not a site.
SELF_EXEC = re.compile(
    r"current_exe\(\)|(?<!fn )\bown_exe\(\)|\bcli_bin\(\)|\bdelonix_bin\(\)"
)

# A raw `std::env::current_exe()` is the path the kernel names for the running
# image, and after an upgrade under a running command that is
# `/usr/local/bin/delonix (deleted)`: a path no file has. Measured 2026-12-13, a
# `cluster create` that was running while `install-system` replaced the binary
# handed that path to `ip netns exec`, and the kind node never started. Every
# re-exec, and every path written into a unit, goes through
# `delonix_node::own_exe()`. These are the calls that do neither, each with why.
RAW_CURRENT_EXE = re.compile(r"\bcurrent_exe\(\)")
RAW_CURRENT_EXE_ALLOWED = {
    "crates/contexts/delonix-node/src/app/host.rs": "the definition of `own_exe` itself",
    "crates/adapters/delonix-host/src/dispatch.rs": (
        "reads only the parent directory, which a replaced binary keeps; the crate "
        "sits below delonix-node and cannot call it"
    ),
    "crates/adapters/delonix-telemetry/src/telemetry.rs": (
        "reads the file name once at start-up for the service label; the crate has "
        "no delonix dependency"
    ),
    "crates/adapters/delonix-vm/src/lib.rs": "a test re-running its own test binary",
    "bins/delonix-machine/src/upgrade.rs": (
        "read once, before the swap it is about to make; the client runs on macOS and "
        "Windows and cannot link delonix-node"
    ),
    "bins/delonix-machine/src/vz.rs": (
        "the macOS machine binary checks its own code-signing entitlement; there is "
        "no `(deleted)` marker on that kernel"
    ),
    "bins/delonix-machine/src/plugin_login.rs": (
        "the same macOS and Windows binary, running itself again within one command; "
        "it has no dependency on delonix-node, and no `(deleted)` marker there either"
    ),
}


def raw_current_exe() -> list[str]:
    """Hard rule: no raw `std::env::current_exe()` outside the allowed list."""
    bad: list[str] = []
    files = sorted((ROOT / "crates").rglob("*.rs")) + sorted((ROOT / "bins").rglob("*.rs"))
    for f in files:
        rel = f.relative_to(ROOT).as_posix()
        if "/tests/" in rel or rel in RAW_CURRENT_EXE_ALLOWED:
            continue
        text = code_only(f.read_text(encoding="utf-8", errors="replace"))
        for i, line in enumerate(text.splitlines(), 1):
            if RAW_CURRENT_EXE.search(line):
                bad.append(
                    f"{rel}:{i}: raw `current_exe()` — use `delonix_node::own_exe()`, "
                    "which still names a file after an upgrade replaced the binary"
                )
    for rel in RAW_CURRENT_EXE_ALLOWED:
        f = ROOT / rel
        text = code_only(f.read_text(encoding="utf-8", errors="replace")) if f.exists() else ""
        if not RAW_CURRENT_EXE.search(text):
            bad.append(
                f"{rel}: in RAW_CURRENT_EXE_ALLOWED but has no raw call any more — delete the entry"
            )
    return bad
# A library does not write to the terminal; it emits `tracing`, and whoever
# prints is the interface. The number is high because two classes of print cannot
# be paid by swapping the macro — measured 2026-11-22, when the count was 121:
#
#   * `delonix-linux` holds 59 of them, and the crate has NO `tracing` dependency
#     on purpose: most of that code runs in the container child, after `clone()`
#     and before `execve`, where a subscriber would allocate and take locks the
#     parent held. `eprintln!` on the inherited stderr is the child's only way to
#     say why it died. Paying those means moving the code, not the macro.
#   * The interface crates' server processes (`delonix-mgmt` 6, `delonix-cri` 5)
#     speak to the operator who launched them. That is the half of the rule that
#     says "whoever prints is the interface".
#
# And 44 of the 121 are in `tests/`, where a live test's `println!` IS its
# reporting channel (`cargo test` captures it and shows it on failure). That is a
# third false-positive class, left measured rather than excluded: filtering it
# would lower both sides of the ratchet by the same 44 and change no verdict, so
# it is work for the campaign that pays this counter down, not for a gate pass.
PRINTS = re.compile(r"\b(?:e?println!|print!)\s*[(\[]")
# A context crate running an external program (ADR-0044 P4b.3b). The VM use
# cases moved into `delonix-compute` precisely because `qemu-img`/`cloud-localds`
# went behind ports an adapter implements; the first `Command::new` in
# `crates/contexts/` is how that would quietly come back. Adapters and providers
# are not counted — running programs is what they are for.
CONTEXT_SPAWNS = re.compile(r"\bCommand::new\s*\(")
CONTEXT_DIRS = ("crates/contexts/",)
# Writes to the PROCESS environment. Tests run on parallel threads, and a write
# there races every reader of the environment (libc's `getenv` takes no Rust lock);
# in the engine's own code a write is only sound in a single-threaded child. The
# remaining sites are the `delonix-sdn` test guard, the container init, and tests
# not yet moved to injected values — this number only goes down.
# `set_var`/`remove_var` mutate state shared by the whole process, so a second
# thread reading the same variable has no ordering to rely on. The accepted ones
# are the engine's own re-exec contract: `DELONIX_REEXEC_ID`/`_IP` are how the
# cold second pass learns the id and the IP, read in 11 places inside `cmd_run`
# and its helpers. The warm plane's isolated path (ADR-0095,
# `run_spec_resident_isolated`) sets the same two in-process to reuse exactly
# those read sites — single-threaded by construction at that point, as its
# doc-comment records. Paying that pair means threading `(id, ip)` explicitly
# through `cmd_run` and all 11 sites: ADR-0095 follow-up work, not a gate tweak.
ENV_WRITES = re.compile(r"\benv::(?:set_var|remove_var)\s*\(")
# An adapter or provider importing the SHARED error as its own (ADR-0040 P3: errors
# per crate, each converting into the `DX_*` class the foundation owns). A crate
# with its own `Error` still names `delonix_model::Error` — in its `From`, not in a
# `use` that makes the shared type its result type.
SHARED_ERROR = re.compile(
    r"use\s+delonix_model::(?:\{[^}]*\b(?:Error|Result)\b[^}]*\}|(?:Error|Result)\b)"
)
SHARED_ERROR_DIRS = ("crates/adapters/", "crates/providers/")
# A `match`/`matches!` on a variant of the shared error, outside the foundation
# (ADR-0043 D4). A crate's error travels inside the shared class with its code, and
# `Err(Error::NotFound(_))` stops matching it without a word from the compiler.
# Ask `e.is_not_found()`/`e.class()`, or match on `e.root()` for a payload.
_VARIANTS = r"(?:NotFound|VmNotFound|NotRunning|Invalid|Conflict|Unavailable|Timeout|Registry|Runtime|Io|Json)"
RAW_VARIANT_MATCH = re.compile(
    r"Err\(\s*(?:\w+::)*(?:Error|EngineError)::" + _VARIANTS
    + r"\s*(?:\(\s*(?:_|\.\.)\s*\)|\{\s*\.\.\s*\}|\(\s*\w+\s*\)\)\s*(?:=>|if\b))"
    + r"|matches!\(\s*(?:(?!\.(?:into_)?root\(\))[^;])*?,\s*(?:Err\()?\s*(?:\w+::)*(?:Error|EngineError)::"
    + _VARIANTS + r"\b"
)
RAW_VARIANT_SKIP = ("crates/foundation/delonix-model/",)

# Two of the patterns above match the anti-pattern they TEACH, so a sentence
# explaining the rule counted as a breach of it. Measured 2026-11-22, before
# `code_only` existed: `raw_error_variant_matches` was 1 of 1 a comment
# (`bins/delonix/src/cmd/util.rs`, saying why the code asks `code()` instead of
# `matches!(e, Error::NotFound(_))`) and `self_exec_sites` 2 of 37
# (`delonix-node/src/app/host.rs`, `delonix-cri/src/spdy.rs`). A counter whose
# only hit is the sentence describing the rule measures nothing — the same
# defect the `build.rs` line in `count()` already fixed for PRINTS, and the one
# AGENTS.md records for the language ratchet's `nas`.
#
# PRINTS and ENV_WRITES stay comment-SIGHTED, and that is a measurement, not an
# omission: both scored 0 hits inside comments on the same day, so filtering
# them would change no number today while widening what the gate stops seeing
# tomorrow — a commented-out `println!` is code someone is about to restore.
COMMENT_BLIND = (RAW_VARIANT_MATCH, SELF_EXEC)


def code_only(text: str) -> str:
    """`text` with every whole-line `//` comment blanked, lines kept so a
    reported count still lines up with the file.

    Only a line whose first non-space characters are `//` goes: a trailing
    comment after real code stays, because the code before it is the thing the
    patterns are looking for, and cutting at `//` would also cut inside a string
    literal that contains it (`"https://…"`)."""
    return "\n".join(
        "" if line.lstrip().startswith("//") else line for line in text.splitlines()
    )

# ---------------------------------------------------------------------------
# ADR-0040 R5 restructuring (owner amendment, R0 2026-11-04). The C1 fitness
# functions of the restructuring prompt, each with today's value as its baseline,
# descending only. The data below is the ONE place each fact is declared:
# `arch_report.py` imports it, so the report and the gate never disagree.
# ---------------------------------------------------------------------------

# The Part D map: which crate each CLI command module's BUSINESS RULE belongs to
# (the CLI migration plan under docs/discovery/52, and the restructuring prompt, Part D).
# The destination is a CONTEXT crate when the module carries application logic to
# extract in R4; otherwise it names where the module ends up (presentation in
# delonix-cli, the composition root, an adapter, or a local surface). The six
# names Part D lists that are NOT cmd modules (`names`, `kinds`, `reconcile`,
# `revision`, `cdi`, `exitcode`) are already in their destination crate and do
# not appear here. A cmd module missing from this map fails `cli_destination_map`.
CLI_DESTINATION = {
    # delonix-compute
    "container": "delonix-compute", "pod": "delonix-compute", "hibernate": "delonix-compute", "workload": "delonix-compute",
    "vm": "delonix-compute", "vmspec": "delonix-compute", "system_container": "delonix-compute",
    "oci_runtime": "delonix-compute", "application": "delonix-compute", "job": "delonix-compute",
    # `appliance` (ADR-0144) produces a plain VM and holds no table of products: the
    # reading of an image's own contract is `appliance_contract`, in delonix-artifact.
    "appliance": "delonix-compute",
    # `appliance_login` (ADR-0146 D1) is the VM's `credentials:` and its seed —
    # the same context as `appliance` and `vm`, whose record and seed it fills.
    "appliance_login": "delonix-compute",
    # `appliance_document` (ADR-0144 P6b) writes the `kind: VirtualMachine` a run equals.
    "appliance_document": "delonix-compute",
    # delonix-networking
    "network": "delonix-networking", "netroute": "delonix-networking", "firewall": "delonix-networking",
    "network_access_rule": "delonix-networking", "service": "delonix-networking", "svc": "delonix-networking",
    "dependency": "delonix-networking", "namespace": "delonix-networking", "vlan": "delonix-networking",
    "netns": "delonix-networking", "flow": "delonix-networking", "capture": "delonix-networking",
    "vmbridge": "delonix-networking", "network_zone": "delonix-networking",
    "network_zone_providers": "delonix-networking", "network_gateway": "delonix-networking",
    "gatewayproviders": "delonix-networking", "net_profiles": "delonix-networking",
    "net_profiles_install": "delonix-networking", "network_provider": "delonix-networking",
    "ippool": "delonix-networking", "hosts": "delonix-networking", "hosts_file": "delonix-networking",
    # `ipaddress` is the `kind: IPAddress` surface — a claim from an `IPPool`, so
    # it extracts to the same context as `ippool`.
    "ipaddress": "delonix-networking",
    "dns_cleanup": "delonix-networking", "vm_expose": "delonix-networking",
    "vm_publish": "delonix-networking",
    # delonix-gateway (created in R4)
    "httproute": "delonix-gateway", "tunnel": "delonix-gateway",
    "kube_forward": "delonix-gateway",
    # delonix-storage
    "volume": "delonix-storage", "storage": "delonix-storage", "storage_pool": "delonix-storage",
    "sharevolume": "delonix-storage", "provision": "delonix-storage", "backup": "delonix-storage",
    "rbackup": "delonix-storage", "objectstorage": "delonix-storage",
    # `snapshot` is the `kind: Snapshot` surface — a point-in-time snapshot of a
    # Volume or VM; it belongs with the storage context like `volume`.
    "snapshot": "delonix-storage",
    # delonix-artifact (created in R4; vmimage's guestfs half goes to delonix-guestfs)
    "image": "delonix-artifact", "build": "delonix-artifact", "scan": "delonix-artifact",
    # `builder` is the build CACHE's own verb group. It goes with `build`, not with
    # `prune` (delonix-node): what it reclaims is a build artefact, and the context
    # that owns builds owns the cache they fill.
    "builder": "delonix-artifact",
    "app": "delonix-artifact", "vmfile": "delonix-artifact", "vmfile_slim": "delonix-artifact",
    "vmfile_kernel": "delonix-artifact", "vmspec_small": "delonix-artifact",
    "vmfile_bootstrap": "delonix-artifact", "vmfile_tree": "delonix-artifact",
    "vmimage": "delonix-artifact", "vmimage_layered": "delonix-artifact",
    "appliance_contract": "delonix-artifact",
    # `appliance_ready` is the same substance as `appliance_contract`: it reads
    # ONE key of the image's own contract (`ready`) and turns it into what can
    # be asked, plus the rule measured in ADR-0145 C0 for when an answer counts.
    # It touches no VM — the probing itself stays in `cmd/appliance.rs`, which
    # is where the host is — so it belongs with the contract and not with
    # compute.
    "appliance_ready": "delonix-artifact",
    "vmimage_bootarea": "delonix-artifact",
    # `distroless` straddles two consumers — `scaffold` (delonix-cli) reads the
    # registry and the token it substitutes, `util` (delonix-engine) reads the
    # fallback on the pull path — and the substance decides: the module IS a table
    # of base images and the conventional base that carries the same runtime when
    # the distroless one cannot be pulled. That is knowledge about images, so it
    # extracts with `image`/`build`, not with the scaffold that happens to read it.
    "distroless": "delonix-artifact",
    # delonix-cluster (created in R4)
    "cluster": "delonix-cluster", "kindmode": "delonix-cluster", "kindconfig": "delonix-cluster",
    "kubeadm_config": "delonix-cluster", "k8s_recipes": "delonix-cluster", "etcd": "delonix-cluster",
    "etcd_backup": "delonix-cluster", "pki": "delonix-cluster", "lb": "delonix-cluster",
    "kube": "delonix-cluster",
    # `environment` is the `kind: Environment` surface: a kubeconfig, a namespace
    # and the Helm values of ONE deploy target. Unlike `appdeploy`, which only
    # orchestrates, this module owns substance — the spec, its refusals (no
    # kubeconfig path in a manifest; no remote cluster without a registry) and
    # the resolution of a kubeconfig out of the vault. That substance is
    # knowledge about a Kubernetes cluster, so it extracts with `cluster` and
    # `kindmode`, not with the CLI glue that reads it.
    "environment": "delonix-cluster",
    # delonix-stack
    # `manifest convert --to k8s` (ADR-0123 D6): the Kinds as Kubernetes objects —
    # a translation of the manifest model, so it extracts with `manifest`.
    "k8s_convert": "delonix-stack",
    "k8s_convert_gate": "delonix-stack",  # the round-trip gate of k8s_convert (tests only)
    "compose_verbs": "delonix-stack",  # stop/start/exec/run over a compose project, a submodule of compose
    "applied": "delonix-stack",  # get/describe/delete of what `stack plan` reads inside another record
    "compose_lower": "delonix-stack",  # compose → Pod/Volume/Network, a submodule of compose (ADR-0127)
    "compose_parity": "delonix-stack",  # the compose-up/lowered-Stack parity gate (tests only)
    # `manifest convert` of the Kinds ADR-0123 D1 retires: a rewrite of the
    # manifest model, so it extracts with `manifest` too.
    "kind_convert": "delonix-stack",
    "manifest": "delonix-stack", "stack": "delonix-stack", "compose": "delonix-stack",
    "schema": "delonix-stack", "diff": "delonix-stack", "drift": "delonix-stack",
    "resource": "delonix-stack", "verbs": "delonix-stack", "conditions": "delonix-stack",
    "gitops": "delonix-stack",
    # `pipeline` is the `kind: Pipeline` surface (ADR-0137): it proposes to a
    # GitOpsSource and never applies, so it extracts to the same context as
    # `gitops`.
    "pipeline": "delonix-stack",
    # ADR-0137 F2: the executor of a Pipeline — the run graph, the step cache and
    # the run history, the same context as the Kind it executes.
    "pipeline_run": "delonix-stack",
    # ADR-0124 D1: the `kind: Telemetry` document — its spec, the destinations
    # it may name and the signals each of those can receive. It renders nothing
    # and runs nothing (the renderer and the `delonix-otel` supervisor are D2),
    # so what it owns is manifest knowledge, like `pipeline`: the same context.
    "telemetry": "delonix-stack",
    # ADR-0137 F7: the translator that reads a GitHub Actions workflow and
    # writes a `kind: Pipeline`, refusing by name what it cannot honour. It
    # reads one file and applies nothing, so it extracts with the Kind whose
    # document it writes.
    "pipeline_import": "delonix-stack",
    # `compute_placement` is the `kind: ComputePlacement` surface (ADR-0141): it
    # decides WHERE a resource can run and never creates it (D1(a)), so it owns
    # no compute of its own and extracts to the context that owns the apply
    # cycle, not to `delonix-compute`.
    "compute_placement": "delonix-stack",
    # `compute_placement_eval` is the PURE half of that surface (ADR-0141 F2):
    # the arithmetic of D6 over facts that were already read, with no process
    # spawned and no file opened. It goes to the same context for the same
    # reason, and it is a module of its own so that the worked example of the
    # ADR can be checked without a cluster.
    "compute_placement_eval": "delonix-stack",
    # `compute_placement_catalogue` is the catalogue of D7 and the residency
    # rule it makes evaluable (ADR-0141 F4a). Also pure: the shipped data is
    # `include_str!`'d and the operator's two files are read by the caller, so
    # this module opens nothing. Same context, same reason — residency is part
    # of the apply cycle's decision, not a compute concern.
    "compute_placement_catalogue": "delonix-stack",
    # `compute_placement_offers` is the read adapter of ADR-0141 F4b: the only
    # module of this surface that opens a socket, and it opens it for GET and
    # nothing else. It stays beside the other two — consulting an operator is
    # part of what an apply of this Kind answers — and it is a module of its own
    # so that «zero writes» is a property of one file a reviewer can read whole.
    "compute_placement_offers": "delonix-stack",
    # delonix-security (renamed from delonix-security in R1)
    # `plugin` (ADR-0159) is Kinds a third party adds: the model is in
    # `delonix_stack::plugin`, beside the Kinds table it extends.
    "plugin": "delonix-stack",
    "secret": "delonix-security", "policy": "delonix-security", "credentials": "delonix-security",
    # `config_kind` is the `kind: Config` surface — the cleartext sibling of
    # `secret`, so it extracts to the same context as `secret`.
    "config_kind": "delonix-security",
    # delonix-node (the context half of the R2 split)
    "boot": "delonix-node", "prune": "delonix-node", "system": "delonix-node", "upgrade": "delonix-node", "migrate": "delonix-node",
    # delonix-cli (presentation; `serve` becomes the mode dispatcher, R5)
    "output": "delonix-cli", "po": "delonix-cli", "man": "delonix-cli", "manual": "delonix-cli",
    "manual_entries": "delonix-cli", "complete": "delonix-cli", "dash": "delonix-cli",
    # `help` renders clap's own help and only regroups the flat command block into
    # semantic sections — presentation, like `output` and `man`.
    "help": "delonix-cli",
    "codes": "delonix-cli", "init": "delonix-cli", "scaffold": "delonix-cli",
    # `appdeploy` is `delonix app deploy`: it owns no domain substance of its
    # own, it orchestrates surfaces that already have a home — the cluster
    # (`cluster`), the image build (`build`), the chart (Helm, a foreign tool)
    # and the tunnel (`tunnel`) — by shelling out to this very binary. That is
    # the same shape as `init`/`scaffold`: CLI glue, so it extracts with them.
    "appdeploy": "delonix-cli",
    "apps": "delonix-cli",  # app new|ls|get|rm and the application record's I/O (ADR-0127 D4)
    # `support_bundle` is `delonix system support-bundle`, and it is the same
    # shape as `appdeploy`: it owns no node substance of its own, it collects
    # read-only reports that already have a home by re-execing this very binary.
    # The one thing it does own — `redact`, which decides what a collected
    # report may SHOW — is presentation, like `output`. So it extracts with the
    # CLI, not with `system`'s half in `delonix-node`.
    "support_bundle": "delonix-cli",
    "compatibility": "delonix-cli", "features": "delonix-cli", "config": "delonix-cli",
    "net": "delonix-cli", "manifestcmd": "delonix-cli", "mod": "delonix-cli", "serve": "delonix-cli",
    # node identity / enrollment (ADR-0097): a local bootstrap surface — the node
    # CA, the enrollment authority and the member client. It holds no node data.
    "node_enroll": "delonix-cli",
    # `kind: Node` declarative apply (ADR-0101): the node-API command family's CLI
    # glue, beside `node_enroll`/`serve`. The substance (the record shape, the merge
    # and the version rule) lives in `delonix-model::node_meta`; this module is the
    # reconcile glue that writes that shared record from a manifest.
    "node": "delonix-cli",
    # `delonix node-api` (ADR-0116): the CLI as a CLIENT of `delonix.node.v1`.
    # Presentation only — connect, call, print. It carries no business rule: the
    # rule is the contract, and the contract is generated from `proto/`. Beside
    # `node`/`node_enroll`/`serve` for the same reason they are here.
    "node_api": "delonix-cli",
    # delonix-engine (composition root, R3)
    "vmbackends": "delonix-engine", "providers_config": "delonix-engine", "provider": "delonix-engine",
    "util": "delonix-engine", "engine_vms": "delonix-engine",
    # adapters
    "mapped": "delonix-linux", "ingress_proxy": "delonix-l7proxy", "remote": "delonix-ssh",
    "gitops_git": "delonix-git", "cni_plugins": "delonix-sdn",
    # warm plane (ADR-0095): the runner (`__poolrunner`) and the measurement bench
    # (`__poolbench`) drive the `delonix-warm` pool; `prespawn` is the pre_spawn
    # profiler that justified it (env-gated, a no-op by default).
    "warmpool": "delonix-warm", "prespawn": "delonix-warm",
    # local surfaces
    "dockerapi": "delonix-docker-api", "dockerio": "delonix-docker-api", "mcp": "delonix-mcp",
    # tests
    "fuzz_smoke": "tests",
}

# The context crates a CLI module may belong to (current + future names). A
# module whose destination is one of these is application logic the R4 extraction
# removes from the CLI — that is what the `cli_context_lines` ratchet counts down.
CONTEXT_DESTINATIONS = {
    "delonix-compute", "delonix-networking", "delonix-gateway", "delonix-storage",
    "delonix-artifact", "delonix-cluster", "delonix-stack", "delonix-security", "delonix-node",
}

# A3's inter-context dependency graph, declared in ONE place. A context may depend
# on foundation and on the contexts listed here, and on no other context.
A3_ALLOWED = {
    "delonix-stack": {
        "delonix-compute", "delonix-networking", "delonix-storage",
        "delonix-gateway", "delonix-artifact", "delonix-cluster", "delonix-security",
    },
    "delonix-cluster": {"delonix-compute", "delonix-networking", "delonix-storage"},
    "delonix-gateway": {"delonix-networking"},
}
# Reserved for reading an old context name as its renamed one during a split; empty
# since R1 renamed delonix-security-runtime to delonix-security in place.
_CTX_RENAME: dict[str, str] = {}

# A crate above this many lines of Rust needs an ADR or a registered split plan
# (C1 #6). The allowlist is that register: each oversize crate names the phase or
# ADR that divides it. An oversize crate NOT here fails; an entry that is no longer
# oversize also fails, so the register cannot rot.
SIZE_LIMIT = 20_000
OVERSIZE_ALLOWLIST = {
    "delonix-bin": "R4 extracts its use cases into the contexts; the residue becomes delonix-cli",
    "delonix-provider-proxmox": "R5 split plan for delonix-provider-proxmox (ADR pending)",
    "delonix-sdn": "R5 split plan for the SDN adapter (ADR pending)",
    "delonix-linux": "R5 split plan for the container runtime adapter (ADR pending)",
    "delonix-oci": "the Dockerfile parser (build.rs) reads text and moves to the compute context, as "
    "image_ref did (ADR pending)",
    # R3d routed the mechanism edges behind ports (ADR-0040 A5); the port records
    # the interface re-declares (image/linux/volume/ceph summaries) are what push
    # it over. R3h moves the container/image/volume services into the Engine, so
    # the routing + records shrink back out of the interface (ADR-0040, ADR-0081).
    "delonix-node-api": "R3h moves the services into the Engine; the port records shrink out (ADR-0040)",
}

# Imports that make a `domain/` module impure (C1 #2). A pure domain is types and
# rules: no filesystem, no process, no syscalls, no async runtime.
DOMAIN_IMPURE = re.compile(
    r"\bstd::fs\b|\bstd::process\b|\bnix::|\blibc::|\btokio\b|\buse\s+nix\b|\buse\s+libc\b"
)
PUB_TRAIT = re.compile(r"\bpub\s+trait\s+(\w+)")

PROVIDER_PREFIXES = ("delonix-provider-",)
# The provider crates by name today (the four unprefixed ones rename in R1).
PROVIDER_NAMES = {
    "delonix-provider-opnsense", "delonix-provider-powerdns", "delonix-provider-proxmox", "delonix-provider-truenas",
    "delonix-provider-btrfs", "delonix-provider-ceph", "delonix-provider-cloud-hypervisor",
    "delonix-provider-libvirt", "delonix-provider-lvm", "delonix-provider-zfs",
}


def crate_rs_lines() -> dict[str, int]:
    """Lines of Rust per workspace member, attributing each `.rs` to the DEEPEST
    crate that owns it.

    `bins/delonix/templates/rust` is a scaffold crate vendored under
    the CLI; counting a crate's whole subtree would bill its template's lines to
    the CLI AND to the template, double-counting. Deepest-owner attribution bills
    each file once; the result is filtered to the layer table, so the scaffold
    (not an engine member) drops out instead of inflating the report.
    """
    manifests = [
        m
        for top in ("crates", "bins")
        for m in (ROOT / top).rglob("Cargo.toml")
        if "target" not in m.parts
    ]
    # dir → package name: delonix-bin lives in bins/delonix (its binary is `delonix`),
    # so key by the package name, not the directory, or that divergence vanishes.
    name_of = {
        m.parent: tomllib.loads(m.read_text(encoding="utf-8")).get("package", {}).get("name", m.parent.name)
        for m in manifests
    }
    crate_dirs = sorted(name_of, key=lambda p: -len(p.parts))  # deepest first
    lines: dict[str, int] = {}
    for top in ("crates", "bins"):
        for f in (ROOT / top).rglob("*.rs"):
            if "target" in f.parts:
                continue
            owner = next((d for d in crate_dirs if d in f.parents), None)
            if owner is None:
                continue
            name = name_of[owner]
            lines[name] = lines.get(name, 0) + len(
                f.read_text(encoding="utf-8", errors="replace").splitlines()
            )
    return {name: n for name, n in lines.items() if name in LAYERS}


def cmd_module_lines() -> dict[str, int]:
    """Lines of each `bins/delonix/src/cmd/<module>`.

    A module is a `<name>.rs` file, a `<name>/` directory, or BOTH: `gitops.rs`
    declares `mod tests;` which lives in `gitops/tests.rs`, so the module's lines
    are the file PLUS its directory, added — not one overwriting the other.
    """
    base = ROOT / "bins/delonix/src/cmd"
    out: dict[str, int] = {}

    def add(name: str, n: int) -> None:
        out[name] = out.get(name, 0) + n

    if not base.is_dir():
        return out
    for f in base.glob("*.rs"):
        add(f.stem, len(f.read_text(encoding="utf-8", errors="replace").splitlines()))
    for d in base.iterdir():
        if d.is_dir():
            add(d.name, sum(
                len(f.read_text(encoding="utf-8", errors="replace").splitlines())
                for f in d.rglob("*.rs")
            ))
    return out


def cli_destination_map() -> tuple[int, list[str]]:
    """Lines of the CLI whose destination is a context (C1 #1 ratchet), and the
    coverage failures: a cmd module with no Part D destination, or a destination
    for a module that no longer exists."""
    mods = cmd_module_lines()
    bad: list[str] = []
    for m in sorted(mods):
        if m not in CLI_DESTINATION:
            bad.append(f"cmd/{m}: no Part D destination — add it to CLI_DESTINATION (scripts/arch_fitness.py)")
    for m in sorted(CLI_DESTINATION):
        if m not in mods and CLI_DESTINATION[m] != "tests":
            bad.append(f"CLI_DESTINATION names cmd/{m}, which is not a module — remove it or it is already placed")
    context_lines = sum(
        n for m, n in mods.items()
        if CLI_DESTINATION.get(m) in CONTEXT_DESTINATIONS
    )
    return context_lines, bad


def interface_mechanism_deps(pkgs: dict[str, dict]) -> tuple[int, list[str]]:
    """Interface crates depending on an adapter or a provider (C1 #3 ratchet).
    An interface sees contexts (app); mechanism arrives already composed.

    The shared host adapter (`delonix-host`, A1) does not count: it is the
    process/fs mechanism everything may depend on directly, not a provider the
    Engine is meant to compose away. (The delonix-node split moved dispatch/
    peer_cred there — the interfaces already used them when they lived in the
    node context, which this ratchet never counted, so counting them now would
    read corrected classification as new coupling.)

    Cross-cutting observability (`delonix-telemetry`, CROSS_CUTTING_ADAPTERS) is
    exempt for the same reason the host adapter is: metrics/tracing is a concern
    every layer emits into, not a composable mechanism."""
    where: list[str] = []
    for name, pkg in sorted(pkgs.items()):
        if LAYERS.get(name) != INTERFACE:
            continue
        for dep in pkg["dependencies"]:
            if dep["name"] in R2_LIFTED_ADAPTERS or dep["name"] in CROSS_CUTTING_ADAPTERS:
                continue
            if dep["kind"] is None and LAYERS.get(dep["name"]) in (ADAPTER, PROVIDER):
                where.append(f"{name} -> {dep['name']} ({LAYERS[dep['name']]})")
    return len(where), where


def provider_namers(pkgs: dict[str, dict]) -> tuple[int, list[str]]:
    """Crates other than the assembly root that name a provider crate as a normal
    dependency (C1 #4 ratchet). Only `delonix-engine` composes providers."""
    where: list[str] = []
    for name, pkg in sorted(pkgs.items()):
        if name in ("delonix-engine",):
            continue
        for dep in pkg["dependencies"]:
            if dep["kind"] is None and dep["name"] in PROVIDER_NAMES:
                where.append(f"{name} -> {dep['name']}")
    return len(where), where


def bin_crates(pkgs: dict[str, dict]) -> tuple[int, list[str]]:
    """Packages that live under bins/ (C1 #5 ratchet). The target is ONE,
    `delonix-bin`; everything else is a multicall symlink or a subcommand."""
    names = sorted(n for n, p in pkgs.items()
                   if Path(p["manifest_path"]).parent.relative_to(ROOT).parts[:1] == ("bins",))
    return len(names), names


def inter_context_violations(pkgs: dict[str, dict]) -> tuple[int, list[str]]:
    """Inter-context dependency edges not permitted by A3 (C1 #8 ratchet)."""
    where: list[str] = []
    for name, pkg in sorted(pkgs.items()):
        if LAYERS.get(name) != CONTEXT:
            continue
        src = _CTX_RENAME.get(name, name)
        allowed = A3_ALLOWED.get(src, set())
        for dep in pkg["dependencies"]:
            if dep["kind"] is not None or LAYERS.get(dep["name"]) != CONTEXT:
                continue
            tgt = _CTX_RENAME.get(dep["name"], dep["name"])
            if tgt not in allowed:
                where.append(f"{name} -> {dep['name']} (not in A3)")
    return len(where), where


# Every path through which `bins/delonix` may name the node-API interface crate.
# The CLI is a CLIENT of the contract (ADR-0116), so it may name the GENERATED
# contract and nothing else — not `service`, not `activation`, not a server type.
CLI_CONTRACT_ONLY = "delonix_node_api::proto::v1"
_NODE_API_PATH = re.compile(r"\bdelonix_node_api(::[A-Za-z0-9_:]*)?")


def cli_names_only_the_contract() -> list[str]:
    """The `("roles", "delonix-bin", "2 interfaces")` exception, kept narrow.

    That exception is declared because the CLI needs the generated CLIENT stubs,
    which live in the crate that also SERVES the contract. What ADR-0040 D2.4
    actually forbids is a binary holding a second long-running role — and nothing
    in the dependency graph distinguishes «names the generated messages» from
    «composes the server»: both are the same edge.

    So the distinction is made here instead. A `delonix_node_api::` path in
    `bins/delonix` that is not under `proto::v1` fails, which is the only way the
    exception could quietly grow into the thing the rule exists to stop.
    """
    bad: list[str] = []
    src = ROOT / "bins/delonix/src"
    for f in sorted(src.rglob("*.rs")):
        code = rust_code_only(f.read_text(encoding="utf-8", errors="replace"))
        for m in _NODE_API_PATH.finditer(code):
            path = m.group(0)
            if path.startswith(CLI_CONTRACT_ONLY):
                continue
            rel = f.relative_to(ROOT).as_posix()
            line = code[: m.start()].count("\n") + 1
            bad.append(
                f"{rel}:{line}: `{path}` — bins/delonix may name only "
                f"`{CLI_CONTRACT_ONLY}` (the generated contract). Anything else makes the "
                "CLI a composer of the node API's SERVER, which is what the "
                "one-interface-per-binary rule forbids (ADR-0040 D2.4, ADR-0116)"
            )
    return bad


def domain_impurities() -> list[str]:
    """A `domain/` module that touches the filesystem, a process, a syscall or a
    runtime (C1 #2, hard rule). No `domain/` exists yet, so this is 0 today and
    starts biting the moment R2 creates the first one."""
    bad: list[str] = []
    for d in sorted((ROOT / "crates/contexts").glob("*/src/domain")):
        for f in sorted(d.rglob("*.rs")):
            code = rust_code_only(f.read_text(encoding="utf-8", errors="replace"))
            if DOMAIN_IMPURE.search(code):
                rel = f.relative_to(ROOT).as_posix()
                hit = DOMAIN_IMPURE.search(code).group(0)
                bad.append(f"{rel}: domain/ is not pure — it uses {hit!r}")
    return bad


_PUB_ITEM = re.compile(r"\bpub (?:struct|enum|fn|const|type|trait) ([A-Za-z_][A-Za-z0-9_]*)")
_CRATE_GROUP = re.compile(r"crate::\{([^}]*)\}")
_CRATE_ITEM = re.compile(r"crate::([A-Za-z_][A-Za-z0-9_]*)")


def domain_app_refs() -> tuple[int, list[str]]:
    """A `domain/` module referencing a VALUE defined in an `app/` module of the
    same context (C1 #2b ratchet).

    `domain_impurities` proves a domain module runs no I/O, but a module can be
    pure and still point the WRONG WAY: compute's `domain/vm_provider` uses the
    `CpuTopology`/`ExtraDisk` value types that sit in `app/record` (reached through
    the crate-root `pub use record::*`), so cargo is happy and purity holds, yet
    domain depends on app. This counts those references — a pure domain type
    trapped in an impure module is lifted into `domain/` to pay it down. Measured
    by crate-root item name (that is how the reference is written), so it sees the
    re-export path the module ref check misses."""
    where: list[str] = []
    for ctx in sorted((ROOT / "crates/contexts").glob("*")):
        dom, app = ctx / "src" / "domain", ctx / "src" / "app"
        if not dom.is_dir() or not app.is_dir():
            continue
        app_items: set[str] = set()
        for f in app.glob("*.rs"):
            if f.name == "mod.rs":
                continue
            app_items |= set(_PUB_ITEM.findall(f.read_text(encoding="utf-8", errors="replace")))
        for f in sorted(dom.rglob("*.rs")):
            if f.name == "mod.rs":
                continue
            code = rust_code_only(f.read_text(encoding="utf-8", errors="replace"))
            names = set(_CRATE_ITEM.findall(code))
            for grp in _CRATE_GROUP.findall(code):
                names |= {n for n in re.split(r"[,\s]+", grp) if n}
            for name in sorted(names & app_items):
                where.append(f"{f.relative_to(ROOT).as_posix()}: crate::{name} (in app/)")
    return len(where), where


def duplicate_context_traits() -> list[str]:
    """The same `pub trait` name declared in two different contexts (C1 #7, hard
    rule): a port carries the consumer's name (VmNetwork, WorkloadVolumes), so two
    contexts never declare the same one."""
    seen: dict[str, str] = {}
    bad: list[str] = []
    for d in sorted((ROOT / "crates/contexts").glob("*")):
        if not d.is_dir():
            continue
        for f in sorted((d / "src").rglob("*.rs")):
            for m in PUB_TRAIT.finditer(rust_code_only(f.read_text(encoding="utf-8", errors="replace"))):
                tname = m.group(1)
                if tname in seen and seen[tname] != d.name:
                    bad.append(f"pub trait {tname}: in both {seen[tname]} and {d.name} — ports name their consumer")
                else:
                    seen.setdefault(tname, d.name)
    return bad


def oversize_crates(lines: dict[str, int]) -> list[str]:
    """A crate over SIZE_LIMIT lines with no ADR/split plan, or a stale allowlist
    entry no longer oversize (C1 #6, hard rule)."""
    bad: list[str] = []
    for name, n in sorted(lines.items()):
        if n > SIZE_LIMIT and name not in OVERSIZE_ALLOWLIST:
            bad.append(f"{name}: {n} lines (> {SIZE_LIMIT}) with no ADR/split plan — register it in OVERSIZE_ALLOWLIST")
    for name in sorted(OVERSIZE_ALLOWLIST):
        if lines.get(name, 0) <= SIZE_LIMIT:
            bad.append(f"{name}: in OVERSIZE_ALLOWLIST but is {lines.get(name, 0)} lines (<= {SIZE_LIMIT}) — remove it")
    return bad


FORBIDDEN_SUFFIXES = ("-core", "-common", "-utils", "-types")


def name_convention() -> list[str]:
    """The naming half of C1 #5 (hard rule): a provider crate's name starts with
    `delonix-provider-`, and no crate ends in a junk-drawer suffix. The one-bin
    rule is the `bin_crates` ratchet; this is the part that is 0 today and stays 0
    once R1 has renamed the four unprefixed providers."""
    bad: list[str] = []
    for name, layer in sorted(LAYERS.items()):
        if layer == PROVIDER and not name.startswith("delonix-provider-"):
            bad.append(f"{name}: a provider crate must start with 'delonix-provider-'")
        if name.endswith(FORBIDDEN_SUFFIXES):
            bad.append(f"{name}: a crate must not end in -core/-common/-utils/-types")
    return bad


def crates() -> dict[str, Path]:
    out = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--no-deps"],
        cwd=ROOT,
        capture_output=True,
        text=True,
        check=True,
    )
    meta = json.loads(out.stdout)
    return {p["name"]: p for p in meta["packages"]}


def rule_failures(pkgs: dict[str, dict]) -> tuple[list[str], set[tuple]]:
    """Layer and purity violations, and which exceptions were actually used."""
    bad: list[str] = []
    used: set[tuple] = set()
    # One long-running role per executable (ADR-0040 D2.4): a binary composes ONE
    # interface. Linking a second one is how the CLI ends up holding four servers
    # and the servers end up re-running the CLI.
    for name, pkg in sorted(pkgs.items()):
        if LAYERS.get(name) != BIN:
            continue
        ifaces = sorted(
            d["name"]
            for d in pkg["dependencies"]
            if d["kind"] is None and LAYERS.get(d["name"]) == INTERFACE
        )
        if len(ifaces) > 1:
            key = ("roles", name, f"{len(ifaces)} interfaces")
            if key in EXCEPTIONS:
                used.add(key)
            else:
                bad.append(f"{name}: composes {len(ifaces)} interfaces ({', '.join(ifaces)})")
    for name, pkg in sorted(pkgs.items()):
        layer = LAYERS.get(name)
        if layer is None:
            bad.append(f"{name}: crate not in the layer table (scripts/arch_fitness.py)")
            continue
        for dep in pkg["dependencies"]:
            if dep["kind"] is not None:  # dev/build dependencies do not carry the design
                continue
            dname = dep["name"]
            if dname in LAYERS:
                dlayer = LAYERS[dname]
                # A1 exception: the host adapter is the one adapter that adapters and
                # providers may depend on directly (the shared process/filesystem
                # mechanism of the delonix-node split, ADR-0040 R2). Interfaces and
                # bins already reach any adapter.
                if dname in HOST_ADAPTER and layer in (ADAPTER, PROVIDER, INTERFACE, BIN):
                    pass
                elif dlayer not in ALLOWED[layer]:
                    key = ("dep", name, dname)
                    if key in EXCEPTIONS:
                        used.add(key)
                    else:
                        bad.append(f"{name} ({layer}) → {dname} ({dlayer}): forbidden direction")
            elif dname in HEAVY and layer in (FOUNDATION, CONTEXT):
                key = ("heavy", name, dname)
                if key in EXCEPTIONS:
                    used.add(key)
                else:
                    bad.append(f"{name} ({layer}) → {dname}: a runtime/server/CLI dependency")
    return bad, used


# Where each layer lives on disk (ADR-0040 D2.5). The layer is readable from the
# path, so a crate in the wrong directory is a crate whose layer nobody can trust.
LAYER_DIR = {
    FOUNDATION: "crates/foundation",
    CONTEXT: "crates/contexts",
    ADAPTER: "crates/adapters",
    PROVIDER: "crates/providers",
    INTERFACE: "crates/interfaces",
    ASSEMBLY: "crates/assembly",
    BIN: "bins",
}


# The one crate whose directory is deliberately not its name: the single binary
# package `delonix-bin` lives in `bins/delonix` because the binary it builds is
# `delonix` (A6a, multicall). Every other crate's directory is its name.
DIR_OVERRIDE = {"delonix-bin": "bins/delonix"}


def misplaced(pkgs: dict[str, dict]) -> list[str]:
    """A crate whose directory is not the one its declared layer lives in."""
    bad: list[str] = []
    for name, pkg in sorted(pkgs.items()):
        layer = LAYERS.get(name)
        if layer is None:
            continue  # already reported by rule_failures
        rel = Path(pkg["manifest_path"]).parent.relative_to(ROOT).as_posix()
        want = DIR_OVERRIDE.get(name, f"{LAYER_DIR[layer]}/{name}")
        if rel != want:
            bad.append(f"{name}: lives in {rel}, but its layer ({layer}) lives in {want}")
    return bad

# The engine knows NO consumer (AGENTS.md, «Identidade e fronteira do motor»). It is
# an abstraction over containers and microVMs with its own Kinds and its own provider
# ports; whoever consumes it adapts to its contracts. A consumer's name in the code,
# a comment or the contract is the first step of shaping the engine around that
# consumer — so it fails here, comments included. History that needs the name lives
# in docs/, never in crates/, bins/ or proto/.
#
# ONE exception: a hosting reference. Where the engine is HOSTED — the repo URL, the
# GHCR image path, the Pages host, the proto `go_package` import path — is not the
# engine knowing who consumes it. Decision 2026-10-28: the engine repo lives in the
# `ngolacloud` org (`github.com/ngolacloud/delonix`), so the consumer name is allowed
# inside a hosting URL and nowhere else (not in logic, not in free prose).
CONSUMER_NAMES = re.compile(
    r"delonix[-_](?:paas|api|core|orchestrator|console)\b|ngc[-_](?:agent|api)\b"
    r"|\bdelonixctl\b|\bngolacloud\b|\bpaas\b",
    re.IGNORECASE,
)
HOSTING = re.compile(
    r"github\.com/[\w.-]+|ghcr\.io/[\w.-]+|[\w.-]+\.github\.io", re.IGNORECASE
)
BOUNDARY_ROOTS = ("crates", "bins", "proto")
BOUNDARY_FILES = ("Cargo.toml", "Makefile")
TEXT_SUFFIXES = {".rs", ".proto", ".toml", ".md", ".c", ".h", ".sh", ".py", ".json", ".yaml", ".yml"}


def consumer_hit(line: str) -> str | None:
    """The consumer name a line names in engine logic, or None. A name that falls
    inside a hosting reference (repo URL / GHCR path / Pages host / go_package) is
    allowed — that is where the engine lives, not who it is shaped around."""
    hosting = [m.span() for m in HOSTING.finditer(line)]
    for m in CONSUMER_NAMES.finditer(line):
        a, b = m.span()
        if any(hs <= a and b <= he for hs, he in hosting):
            continue
        return m.group(0)
    return None


def consumer_mentions() -> list[str]:
    """Every place under the engine's code and contract that names a consumer."""
    files = [ROOT / f for f in BOUNDARY_FILES]
    for root in BOUNDARY_ROOTS:
        files += [
            f for f in sorted((ROOT / root).rglob("*"))
            if f.is_file() and f.suffix in TEXT_SUFFIXES and "target" not in f.parts
        ]
    bad: list[str] = []
    for f in files:
        if not f.is_file():
            continue
        for n, line in enumerate(f.read_text(encoding="utf-8", errors="replace").splitlines(), 1):
            hit = consumer_hit(line)
            if hit:
                rel = f.relative_to(ROOT).as_posix()
                bad.append(f"{rel}:{n}: names a consumer ({hit!r}) — the engine knows none")
    return bad

# An integration test that RETURNS passes. `let Ok(url) = env::var(..) else { return; }`
# is how live tests against real Proxmox, OPNsense, TrueNAS and PowerDNS read as
# `passed` in every run that never had a target (B-66): a CI with none of the
# variables set looked exactly like one that drove the appliances. A test that
# needs something it cannot get is `#[ignore = "what it needs"]` and FAILS, naming
# it, when run with `--ignored` -- never a silent pass. The rule is absolute (no
# ratchet): measured 2026-10-11, every `return;` in an integration test body was
# one of these skips.
TEST_ROOTS = ("crates", "bins")
TEST_ATTR = re.compile(r"#\[\s*(?:tokio::)?test\b")
TEST_FN = re.compile(r"\bfn\s+(\w+)")
EARLY_RETURN = re.compile(r"\breturn\s*(?:Ok\s*\(\s*\(\s*\)\s*\)\s*)?;")
IGNORE_ATTR = re.compile(r"#\[\s*ignore\s*(?:=\s*\"([^\"]*)\")?\s*\]")
RAW_STRING = re.compile(r'b?r(#*)"')
CHAR_LITERAL = re.compile(r"'(?:\\(?:u\{[0-9a-fA-F]+\}|x[0-9a-fA-F]{2}|.)|[^\\'])'")


def rust_code_only(src: str) -> str:
    """`src` with comments, string and char literals blanked, offsets kept.

    So a brace or a `return;` inside a message or a comment is neither a block
    nor a skip. Lifetimes (`'a`) are left as they are.
    """
    out = list(src)
    i, n = 0, len(src)

    def blank(a: int, b: int) -> None:
        for k in range(a, min(b, n)):
            if out[k] != "\n":
                out[k] = " "

    while i < n:
        c = src[i]
        raw = RAW_STRING.match(src, i) if c in "br" else None
        if raw and i and (src[i - 1].isalnum() or src[i - 1] == "_"):
            raw = None  # the tail of an identifier, not a literal's prefix
        if src.startswith("//", i):
            j = src.find("\n", i)
            j = n if j < 0 else j
            blank(i, j)
            i = j
        elif src.startswith("/*", i):
            depth, j = 1, i + 2
            while j < n and depth:
                if src.startswith("/*", j):
                    depth, j = depth + 1, j + 2
                elif src.startswith("*/", j):
                    depth, j = depth - 1, j + 2
                else:
                    j += 1
            blank(i, j)
            i = j
        elif raw:
            end = src.find('"' + raw.group(1), raw.end())
            j = n if end < 0 else end + 1 + len(raw.group(1))
            blank(i, j)
            i = j
        elif c == '"':
            j = i + 1
            while j < n and src[j] != '"':
                j += 2 if src[j] == "\\" else 1
            blank(i, j + 1)
            i = j + 1
        elif c == "'" and (ch := CHAR_LITERAL.match(src, i)):
            blank(i, ch.end())
            i = ch.end()
        else:
            i += 1
    return "".join(out)


def test_functions(src: str) -> list[tuple[str, int, str, str]]:
    """Every `#[test]` function: (name, line, its attributes, its body as code only)."""
    code = rust_code_only(src)
    found = []
    for m in TEST_ATTR.finditer(code):
        fn = TEST_FN.search(code, m.end())
        if not fn:
            continue
        # The attributes around `#[test]`: from the end of the previous item to `fn`.
        start = max(code.rfind("}", 0, m.start()), code.rfind(";", 0, m.start())) + 1
        attrs = src[start : fn.start()]
        open_ = code.find("{", fn.end())
        if open_ < 0:
            continue
        depth, j = 0, open_
        while j < len(code):
            if code[j] == "{":
                depth += 1
            elif code[j] == "}":
                depth -= 1
                if depth == 0:
                    break
            j += 1
        line = code.count("\n", 0, fn.start()) + 1
        found.append((fn.group(1), line, attrs, code[open_ : j + 1]))
    return found


def integration_test_files(root: Path = ROOT) -> list[Path]:
    """Every `.rs` under a `tests/` directory of a crate or a bin."""
    files: list[Path] = []
    for top in TEST_ROOTS:
        files += [
            f
            for f in sorted((root / top).rglob("*.rs"))
            if "tests" in f.relative_to(root).parts and "target" not in f.parts
        ]
    return files


def silent_test_skips(files: list[Path], root: Path = ROOT) -> list[str]:
    """Integration tests that pass without running, and live ones that hide what they need.

    1. A `return;` (or `return Ok(());`) in a test body: the test reports
       `passed` having proven nothing, whatever made it stop.
    2. A bare `#[ignore]` in a `tests/*live*.rs` file: whoever reads the
       `cargo test` output sees `ignored` and has to open the file to learn
       which appliance, variable or tool turns it on.
    """
    bad: list[str] = []
    for f in files:
        rel = f.relative_to(root).as_posix()
        src = f.read_text(encoding="utf-8", errors="replace")
        live = "live" in f.stem
        for name, line, attrs, body in test_functions(src):
            n = len(EARLY_RETURN.findall(body))
            if n:
                bad.append(
                    f"{rel}:{line}: {name} has {n} early return(s) -- a test that returns "
                    f"passes without running; mark it #[ignore = \"needs ...\"] and fail "
                    f"naming what is missing"
                )
            if live:
                for ig in IGNORE_ATTR.finditer(attrs):
                    if not (ig.group(1) or "").strip():
                        bad.append(
                            f"{rel}:{line}: {name} is #[ignore] without a reason -- write "
                            f"#[ignore = \"needs <variable/tool>: <command> -- --ignored\"]"
                        )
    return bad


# A crate that has no `unsafe` says so to the compiler, at its root. Clippy's
# `undocumented_unsafe_blocks` only asks a block to explain itself; it lets the
# first block into `delonix-security` or `delonix-model` as easily as into
# `delonix-linux`. `forbid` is the one level a module cannot lower with an
# `allow`, so after it the crate can only gain `unsafe` by a reviewed edit of
# its root. Measured 2026-12-19: 20 of the workspace's crates had no `unsafe`
# and none declared it. The rule reads the code, not the comments: a doc line
# that says "unsafe deserialization" does not exempt a crate.
FORBID_UNSAFE = re.compile(r"#!\[\s*forbid\s*\(\s*unsafe_code\s*\)\s*\]")
UNSAFE_WORD = re.compile(r"\bunsafe\b")
# Target kinds whose `src_path` is a crate root compiled into the product.
# `test`, `bench`, `example` and `custom-build` are crates of their own.
ROOT_KINDS = {"lib", "rlib", "dylib", "cdylib", "staticlib", "proc-macro", "bin"}


def missing_unsafe_forbid(pkgs: dict[str, dict], root: Path = ROOT) -> list[str]:
    """Crate roots without `#![forbid(unsafe_code)]` in a package whose `src/` has no `unsafe`."""
    bad: list[str] = []
    for name, pkg in sorted(pkgs.items()):
        src = Path(pkg["manifest_path"]).parent / "src"
        files = sorted(src.rglob("*.rs")) if src.is_dir() else []
        if any(
            UNSAFE_WORD.search(rust_code_only(f.read_text(encoding="utf-8", errors="replace")))
            for f in files
        ):
            continue
        for target in pkg["targets"]:
            if not ROOT_KINDS.intersection(target["kind"]):
                continue
            crate_root = Path(target["src_path"])
            code = rust_code_only(crate_root.read_text(encoding="utf-8", errors="replace"))
            if FORBID_UNSAFE.search(code):
                continue
            try:
                rel = crate_root.relative_to(root).as_posix()
            except ValueError:
                rel = crate_root.as_posix()
            bad.append(
                f"{rel}: {name} has no `unsafe` -- declare #![forbid(unsafe_code)] at "
                f"this root so none can enter"
            )
    return bad


DEP_TABLES = ("dependencies", "dev-dependencies", "build-dependencies")


def inline_versions(pkgs: dict[str, dict]) -> list[str]:
    """A version written in a member manifest instead of `[workspace.dependencies]`.

    ADR-0040 P0 puts every version in ONE place. Two crates writing their own
    version of the same library is how the same dependency ends up resolved twice,
    and how `default-features = false` in one crate is silently undone by another.
    """
    bad: list[str] = []
    for name, pkg in sorted(pkgs.items()):
        manifest = tomllib.loads(Path(pkg["manifest_path"]).read_text(encoding="utf-8"))
        tables = [(t, manifest.get(t, {})) for t in DEP_TABLES]
        for target, spec in manifest.get("target", {}).items():
            tables += [(f"target.{target}.{t}", spec.get(t, {})) for t in DEP_TABLES]
        for table, deps in tables:
            for dep, value in deps.items():
                if isinstance(value, dict) and (value.get("workspace") or "path" in value):
                    continue
                bad.append(f"{name}: [{table}] {dep} has its own version — move it to [workspace.dependencies]")
    return bad


def shared_package_keys() -> list[str]:
    """The keys the root manifest offers every member through `[workspace.package]`."""
    root = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
    return sorted(root.get("workspace", {}).get("package", {}))


def inline_package_fields(pkgs: dict[str, dict], shared: list[str]) -> list[str]:
    """A `[package]` field written by hand where the workspace already declares it.

    The sibling of `inline_versions`, for the crate's OWN metadata instead of its
    dependencies', and it exists because of what it failed to catch: the
    `delonix-mgmt` manifest said `version = "0.1.0"` for two and a half months
    while the workspace walked to 4.5.0 (#704). Nothing noticed, because
    `inline_versions` only ever looked at DEPENDENCY versions.

    A copied value is not a pin: it is the workspace's value frozen on the day
    the file was written, and the drift is silent by construction. Omitting a key
    is fine and stays fine -- 9 of the 29 crates do not declare `repository` --
    so this only fails on a member that writes a key the root also declares.
    """
    if not shared:
        # A gate that measures nothing reads as green. If the root ever stops
        # declaring these, say so instead of passing over every manifest.
        return ["the root manifest declares no [workspace.package] keys — this gate guards nothing"]
    bad: list[str] = []
    for name, pkg in sorted(pkgs.items()):
        manifest = tomllib.loads(Path(pkg["manifest_path"]).read_text(encoding="utf-8"))
        table = manifest.get("package", {})
        for key in shared:
            value = table.get(key)
            if value is None or (isinstance(value, dict) and value.get("workspace") is True):
                continue
            bad.append(
                f"{name}: [package] {key} = {value!r} is written by hand — "
                f"write `{key}.workspace = true` so the root stays the one place it lives"
            )
    return bad


def count(
    pattern: re.Pattern[str], skip_bin: bool = True, only: tuple[str, ...] = ()
) -> tuple[int, list[str]]:
    total = 0
    where: list[str] = []
    files = sorted((ROOT / "crates").rglob("*.rs")) + sorted((ROOT / "bins").rglob("*.rs"))
    for f in files:
        rel = f.relative_to(ROOT).as_posix()
        if skip_bin and rel.startswith("bins/"):
            continue
        if only and not rel.startswith(only):
            continue
        if pattern is RAW_VARIANT_MATCH and rel.startswith(RAW_VARIANT_SKIP):
            continue
        # A build script speaks to cargo through stdout (`cargo:rerun-if-changed=…`);
        # that is the protocol, not a library writing to a terminal. Measured
        # 2026-09-25: the CRI's `build.rs` was the one false positive in the count,
        # and a second proto-building crate would have read as new debt.
        if pattern is PRINTS and f.name == "build.rs":
            continue
        text = f.read_text(encoding="utf-8", errors="replace")
        if pattern in COMMENT_BLIND:
            text = code_only(text)
        n = len(pattern.findall(text))
        if n:
            total += n
            where.append(f"{rel}: {n}")
    return total, where


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--list", action="store_true", help="show what each number counts")
    ap.add_argument("--update", action="store_true", help="lower the baseline")
    args = ap.parse_args()

    pkgs = crates()
    bad, used = rule_failures(pkgs)
    bad += inline_versions(pkgs)
    shared = shared_package_keys()
    bad += inline_package_fields(pkgs, shared)
    bad += misplaced(pkgs)
    bad += consumer_mentions()
    bad += silent_test_skips(integration_test_files())
    bad += missing_unsafe_forbid(pkgs)

    # An exception with no phase is worse than the violation it covers.
    for key, (phase, reason) in EXCEPTIONS.items():
        if not phase:
            bad.append(f"exception {key} has no phase that removes it")
        if not reason:
            bad.append(f"exception {key} has no reason")
    for key in EXCEPTIONS:
        if key not in used:
            bad.append(f"exception {key} no longer applies — delete it from EXCEPTIONS")

    self_exec, self_where = count(SELF_EXEC)
    prints, print_where = count(PRINTS)
    env_writes, env_where = count(ENV_WRITES, skip_bin=False)
    shared_err, shared_err_where = count(SHARED_ERROR, only=SHARED_ERROR_DIRS)
    spawns, spawn_where = count(CONTEXT_SPAWNS, only=CONTEXT_DIRS)

    # C1 restructuring ratchets (ADR-0040 R0 amendment, 2026-11-04).
    cli_ctx_lines, cli_map_bad = cli_destination_map()
    iface_mech, iface_mech_where = interface_mechanism_deps(pkgs)
    prov_namers, prov_namers_where = provider_namers(pkgs)
    n_bins, bin_where = bin_crates(pkgs)
    ctx_viol, ctx_viol_where = inter_context_violations(pkgs)
    dom_app, dom_app_where = domain_app_refs()
    crate_lines = crate_rs_lines()
    # C1 hard rules (no ratchet: a violation fails, full stop).
    bad += cli_map_bad
    bad += domain_impurities()
    bad += cli_names_only_the_contract()
    bad += duplicate_context_traits()
    bad += oversize_crates(crate_lines)
    bad += name_convention()
    bad += raw_current_exe()

    current = {
        "self_exec_sites": self_exec,
        "library_prints": prints,
        "env_writes": env_writes,
        "shared_error_imports": shared_err,
        "raw_error_variant_matches": count(RAW_VARIANT_MATCH, skip_bin=False)[0],
        "context_spawns": spawns,
        "cli_context_lines": cli_ctx_lines,
        "interface_mechanism_deps": iface_mech,
        "provider_namers": prov_namers,
        "bin_crates": n_bins,
        "inter_context_violations": ctx_viol,
        "domain_app_refs": dom_app,
    }

    if args.list:
        print("self-exec sites (a library crate re-running the engine's own binary):")
        for w in self_where:
            print(f"  {w}")
        print("\nlibrary prints (stdout/stderr instead of tracing):")
        for w in print_where:
            print(f"  {w}")
        print("\nprocess-environment writes (set_var/remove_var):")
        for w in env_where:
            print(f"  {w}")
        print("\nadapters/providers using the shared error as their own:")
        for w in shared_err_where:
            print(f"  {w}")
        print("\ncontext crates running an external program (Command::new):")
        for w in spawn_where:
            print(f"  {w}")
        print("\nfields every member takes from [workspace.package]:")
        print(f"  {', '.join(shared) or '(none — the gate would guard nothing)'}")
        print("\nexceptions still standing:")
        for (kind, a, b), (phase, reason) in sorted(EXCEPTIONS.items()):
            print(f"  [{phase}] {kind} {a} → {b}: {reason}")
        print(f"\nCLI lines with a context destination (C1 #1): {cli_ctx_lines}")
        print("interface → adapter/provider (C1 #3):")
        for w in iface_mech_where:
            print(f"  {w}")
        print("provider namers outside delonix-engine (C1 #4):")
        for w in prov_namers_where:
            print(f"  {w}")
        print(f"crates under bins/ (C1 #5): {', '.join(bin_where)}")
        print("inter-context edges outside A3 (C1 #8):")
        for w in ctx_viol_where:
            print(f"  {w}")
        print("domain/ referencing an app/ value (C1 #2b):")
        for w in dom_app_where:
            print(f"  {w}")
        print("crates over the size budget (C1 #6):")
        for name, n in sorted(crate_lines.items()):
            if n > SIZE_LIMIT:
                tag = OVERSIZE_ALLOWLIST.get(name, "NO PLAN")
                print(f"  {name}: {n} — {tag}")
        return 0

    if args.update:
        banked = {k: ceiling(k, v) for k, v in current.items()}
        BASELINE.write_text(json.dumps(banked, indent=2) + "\n", encoding="utf-8")
        print(f"baseline updated: {banked}")
        for k, v in sorted(current.items()):
            if banked[k] != v:
                print(f"  {k}: measured {v}, banked {banked[k]} "
                      f"(grain {GRANULARITY[k]}, headroom {banked[k] - v})")
        return 0

    base = json.loads(BASELINE.read_text(encoding="utf-8"))
    rc = 0
    for name, value in sorted(current.items()):
        passes, line = ratchet_verdict(name, value, base.get(name))
        print(line)
        if not passes:
            rc = 1

    for b in bad:
        print(f"FAIL  {b}")
        rc = 1
    if not bad:
        print(f"ok    layer direction: {len(pkgs)} crates, {len(EXCEPTIONS)} declared exceptions")
    return rc


if __name__ == "__main__":
    sys.exit(main())
