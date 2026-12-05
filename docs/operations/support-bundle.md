# Runbook — what to send when you ask for help

> **Scope:** producing one file that lets somebody else diagnose a node they
> cannot log into, without handing them your secrets. The verb is
> `delonix system support-bundle` (ADR-0115 D4). The behaviour described here is
> **measured**, not claimed: the executable proof is the two
> `system support-bundle` cases in `scripts/e2e.sh`, and what is still unproven
> is stated in [Limits](#limits).

## The short version

```sh
delonix system support-bundle
# support bundle written to delonix-support-<host>-<instant>.tar.gz
#   — 18 report(s), …
# redacted: 3 environment value(s), 0 URL credential(s). …
```

Then read it before you send it:

```sh
tar tzf delonix-support-*.tar.gz        # what is in it
tar xzOf delonix-support-*.tar.gz manifest.json | python3 -m json.tool
```

The file is created `0600`. It is plain text and JSON — no binary blob — so you
can satisfy yourself about every byte before it leaves the node.

## What it collects

Eighteen reports, each one a read-only command this CLI already serves, run by
re-execing the binary so the output is identical to what you would have pasted
by hand: `version`, `system info`, `system doctor --strict`, `system features`,
`system df`, `system resources`, `system metrics`, `provider ls`,
`provider matrix`, the records of containers (including the stopped ones), VMs,
networks, volumes, pods and workloads, `secret ls` (names and versions, never a
value), and the per-container `container inspect` detail.

`--events N` adds the last N entries of the event log. It is off by default
because the log is the one report whose size has no ceiling.

A report that exits non-zero travels **with** its output and its status, and the
summary names it. `system doctor --strict` exits 1 whenever it has a real
finding, so seeing it in that list is normal and is usually the interesting part.

## What it does not collect

The bundle **opens no file of its own**. Everything in it came out of a report
command. So the secret store, `auth.json`, the tunnel keyring and every volume's
data are outside it because nothing read them — not because a filter took them
out afterwards.

## What it redacts from what it does collect

One report carries values you would not want to send: `container inspect`
prints a container's environment, and an environment is where a password ends
up. So, by default:

- the **value** of every `KEY=value` is replaced by `[redacted]`, and the key is
  kept — `PGPASSWORD=[redacted]` tells a reader the variable is set, which is
  what makes a diagnosis possible;
- the **password** of every `scheme://user:password@host` is replaced, and the
  scheme, user and host are kept;
- `manifest.json` records **how many** of each were removed, per member, so you
  are told what was taken out instead of having to wonder.

Check it yourself, which is the only check worth anything:

```sh
tar xzOf delonix-support-*.tar.gz | grep -F '<the secret you are worried about>'
```

`--no-redact` produces the same bundle with the values in the clear. It says so
loudly on stdout. Use it for a local reproduction; do not send the result to
anyone.

## It never reaches the network

No report in the bundle contacts a registry or any other service. Measured: the
whole command completes `rc=0` under `unshare -rn`, on a node with no network at
all. A diagnostic that phones home is not a diagnostic.

## Limits

- **Redaction is a filter over text, not a classifier over meaning.** It knows
  the two shapes above. A secret pasted into a container **label**, an
  **annotation** or a **command line** is not in either shape and travels. Read
  the bundle before sending it; that is why it is plain text.
- **Secret and config NAMES travel.** That is deliberate — a name is what lets
  someone say «that variable is not being resolved» — but a name chosen
  carelessly (`prod-db-password-is-hunter2`) leaks by itself.
- **It is a single node.** There is no fleet-wide bundle; run it per node. The
  `kind: HostSet` fan-out of ADR-0115 D2 would be the place for one, and it is
  not built.
- **The event log is off by default.** If the problem is a sequence of events,
  pass `--events` explicitly and say so.
