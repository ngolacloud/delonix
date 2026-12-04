# Releases and stability

**Before you read:** [Contribution workflow](contributing-workflow.md#version-alignment) (the version gate) and [Publishing the documentation](publishing-docs.md) (what a release regenerates).

This page is about the other half of a release: what the `version` in `Cargo.toml` promises,
what happens when a `v*` tag is pushed, and what the engine promises not to break (kept stable
within `0.x`, contractual from `1.0.0`). [Publishing the documentation](publishing-docs.md) already covers the docs side of
a release (what regenerates, what CI checks); this page covers the version number itself and the
CLI/manifest contract it backs.

## Two version lines

The product was renamed from `delonix-runtime` to **Delonix** and deliberately re-based its version
number ([`VERSIONING.md`](../../VERSIONING.md) is the source):

| Line | Tags | State |
|---|---|---|
| `delonix-runtime` | `v1.0.0` … `v5.1.1` | frozen: historical releases, never overwritten, never continued |
| **Delonix** | `v0.1.0` onward | active |

`0.1.0 < 5.1.1` in plain SemVer, and that is intentional: a new line, not a regression. Delonix
tags keep the `v<version>` shape because `release.yml` and `vmimage.rs` compose `v{version}`.
Anything that compares versions has to know which line it is looking at; the version gate does it
with `line_of` (`scripts/version_gate.py`), which today splits by major (0 is Delonix, 1 to 5 are
`delonix-runtime`). That split has to be revisited before the Delonix line reaches `1.0.0`, when a
major alone can no longer tell the two lines apart.

## The version gate

`scripts/version_gate.py` (CI job `version`, `fetch-depth: 0` because it needs every tag) runs two
checks. Across every line, the commit must contain the newest tag of the frozen `delonix-runtime`
line, so no shipped work is undone. Within the line of the workspace `version` (the root
`Cargo.toml`), the version must be exactly one of two things:

1. **Equal to the newest tag of its line that this commit contains.** Ordinary work between
   releases. Two builds with the same version number are told apart by `delonix --version`, which
   prints the distance from that tag: `commit: <hash> (+N commits since vX.Y.Z)`.
2. **Greater than that tag, only in the release commit** — and then `docs/releases/v<version>.md`
   must exist, because the release workflow publishes it as the GitHub Release body. A version
   that opens a line (no tag of its line exists yet) is also only allowed with its notes.

Everything else fails, each with a reason tied to a real failure mode:

| What the gate sees | Why it fails |
|---|---|
| The newest `v5.*` tag is not an ancestor of this commit | The branch predates a shipped `delonix-runtime` release; merging it as-is undoes what that release shipped. |
| Tags of its own line exist and this commit contains none of them | The branch started before its line's releases. Fetch the tags and rebase onto the branch's base (see [Troubleshooting](troubleshooting.md#the-version-gate-refuses-your-branch)). |
| `Cargo.toml` is lower than the newest contained tag of its line | An older version number would be published over a newer one. |
| `Cargo.toml` is higher than the newest contained tag of its line, with no `docs/releases/v<version>.md` | A bump with no matching tag — sends the `delonix-cri` download (which is resolved from the running binary's own version, see `vmimage.rs`) to a release that will never exist. |

The version is not decoration: besides the `delonix-cri` download, it is the Docker API's
`ServerVersion`, the `delonix_version` recorded in every resource backup, and what the release
workflow (below) checks the built binary against before publishing anything.

Do not bump the version in a feature PR, and do not use a `-dev` suffix — the gate's first rule
already covers ordinary work, and a `-dev` suffix would point the CRI download at a release that
does not exist.

## What publishing a release does

Pushing the tag publishes **nothing**. Since 2026-09-23 the release workflow is
`workflow_dispatch`-only: the tag and the release are two separate decisions, so a tag that
reaches the remote by accident (`git push --tags`, `push.followTags=true`) can no longer put a
binary in front of the world. A tag with no release is a normal intermediate state here.

```bash
git tag -a v0.2.1 -m "v0.2.1" && git push origin v0.2.1   # cuts the version
gh workflow run release.yml -f tag=v0.2.1                 # publishes it
```

A `guard` job runs first and costs seconds: it refuses a `tag` that is not shaped `vX.Y.Z`, one
that does not exist on the remote, and one that already has a release — the input picks the commit
to build and names the release, so an unchecked `tag: main` would have published a release called
"main". Only then, in one job:

1. Builds `delonix`, `delonix-cri`, `delonix-mcp`, `delonix-mgmt` and `delonix-node-api` twice — once generic
   x86-64, once with `-C target-cpu=x86-64-v3` (AVX2/BMI2/FMA) — on `ubuntu-22.04` specifically,
   so the binaries stay compatible with RHEL 9 and Debian 12, not just the newest Ubuntu. The
   glibc floor measured on the published binaries (the highest `GLIBC_` symbol, `readelf -V`) is
   **2.34** on every variant, below the runner's own 2.35, because Rust links against the oldest
   versioned symbol it needs. `scripts/install.sh` picks the `-v3` build automatically when the host CPU supports it.
   A separate `build-arm64` job builds the same five binaries natively on an aarch64 runner (one
   per component, no `-v3` variant), and they are published as `<name>-aarch64-linux` under the same
   `SHA256SUMS`. `install.sh` installs them on an aarch64 host (#447). The job only runs at release time, so its
   first execution was the v4.2.0 release of the `delonix-runtime` line; CI runs the test suite natively on arm64 in the
   `test (arm64)` job on every PR.
2. **Regenerates the user site against this exact release build and fails if `docs/` differs.**
   This gate exists because it once did not: a site gap shipped live in v0.48.0 (of the `delonix-runtime` line), hiding a new
   command for hours while a parallel CI job was already red about it — the two workflows just
   were not looking at each other. Running `docs/gen.py` here, before publishing, closes that.
3. Builds a checksummed `SHA256SUMS`, an SPDX 2.3 SBOM (`scripts/sbom.py`, from `Cargo.lock`,
   itself hashed into `SHA256SUMS`), and — when the `MINISIGN_SECRET_KEY` secret is configured —
   a minisign signature over `SHA256SUMS`. `SHA256SUMS` alone only proves transfer integrity (it
   comes from the same URL as the binary); the signature proves the release came from this
   project, since `install.sh` carries the public key embedded and refuses to install an
   unsigned release without `--insecure-skip-signature`. Failing to sign when a key **is**
   configured is a hard error — it would break every installer's signature check at once.
4. Verifies its own binary reports the tag's version (`delonix --version | grep <tag>`) before
   publishing anything — the same class of check `version_gate.py` runs earlier, against the
   artefact that is actually about to ship.
5. Attaches SLSA build provenance (`actions/attest-build-provenance`, GitHub's own action, kept
   separate from minisign on purpose: provenance proves *where and from which commit* something
   was built, to someone who does not trust the project up front; minisign proves the release is
   *this project's*, to someone who already trusts its embedded public key).
6. Publishes the GitHub Release, with `docs/releases/<tag>.md` as its notes when that file
   exists, or `--generate-notes` otherwise.
7. Starts from `main` and regenerates `docs/RELEASES.md` (`scripts/gen-releases.sh`) and the
   handbook's generated facts (`scripts/dev_docs.py`) and, separately, the handbook **site**
   (`scripts/dev_docs_site.py`) — pushing whichever changed to a `release-docs/<tag>` branch.
   `main` is protected (PR and required checks), so a maintainer opens the PR the job summary
   links to and merges it once CI is green: the docs trail a release by that one PR. A generator failure here is a loud warning, not
   a failed release: the release itself does not depend on it.

The **narrative** half of the handbook — the prose on these pages — is not regenerated by CI.
After a release is published, a maintainer-run review reads what changed since the previous tag
(commits, release notes) and updates only the pages that change affects, exactly as described in
[Publishing the documentation § What happens at release time](publishing-docs.md#what-happens-at-release-time).

## What is stable, and where that promise lives

`docs/cli-stability.md` is the actual contract, in the same repository, read by `delonix explain`
and generated pages alike — this section only orients you to it, since duplicating its content
here would give it a second copy to fall out of step with the code. While the Delonix line is in
`0.x` it is the list of what the project already treats as stable and tries hard not to break; a
minor release **may** still break a CLI, API, JSON or schema contract, and every such break is
recorded as `BREAKING` in `CHANGELOG.md`, while a patch never does. It becomes the strict SemVer
contract at `1.0.0` (the pre-1.0 policy is in [`VERSIONING.md`](../../VERSIONING.md)). The older
version numbers it cites (`v0.47.0`, `v1.0.0`, `v5.x`) belong to the frozen `delonix-runtime`
line.

**Stable — kept stable within `0.x`, contractual from `1.0.0`:**

- The container/image lifecycle verbs (`container run`, `ps`, `stop`, `exec`, …) and image
  verbs, with Docker/Podman's own names and argument order, and the specific short/long flags
  `docs/cli-stability.md` lists for `run`/`exec`.
- Exit codes (`0` success, `4` not found, `5` conflict, `69` missing host capability, `124`
  timeout, …) and the `DX-CDNN` dictionary number each failure carries (ADR-0043) — the number
  identifies *which* failure and never changes meaning or gets reused; `delonix explain DX-4501`
  looks one up.
- `-o json` on every listing command: fields can be added, never removed or retyped (ADR-0005).
- The **manifest schema** for Kinds with a typed spec (`Container`, `Pod`, `Volume`, `Network`,
  and the others `delonix manifest schema` lists): a field is never removed, retyped or
  repurposed; a new field is always optional with a default that preserves old behaviour; a
  renamed field keeps the old spelling as an alias; `apiVersion: delonix.io/v1` keeps loading
  even after the per-domain groups (`compute.delonix.io/v1alpha1`, …) became canonical. This is
  the promise that matters most in practice — it protects what people put in git and review in a
  PR, not just what they type at a prompt.
- The node's **providers file** (`providers.yaml`, `apiVersion: config.delonix.io/v1`, ADR-0054)
  carries the same promise as the manifest schema: a key is never removed or repurposed, a new key
  is always optional, and the `apiVersion` only changes with a `v2` that ships while `v1` is still
  read. The schema is generated from the types the engine reads (`delonix provider config schema`,
  published as `docs/schema/v1/providers.json`, with a test that fails when the published copy is
  not the generated one).

**Not stable — can change in any version:** `serve cri`/`serve api`/`serve node-api`/`serve docker-api` (the local
management API in particular has no published contract and is explicitly not something to
automate against — see [The crates § `delonix-mgmt`](crates.md#delonix-mgmt) and ADR-0040/0041);
the `cluster`/`vm`/`pod`/`workload`/`net` imperative surfaces (their manifest **schema**, where one
exists, is covered above — only the verbs and flags around it are not); `compose`; `backup`;
`mcp`; `system`/`dashboard`/`completion`/`init`/`man`/`config`/`explain`; the on-disk state format
under `$DELONIX_ROOT`; and `stack history`/`stack rollback` (ADR-0019 — nothing reads that
history to decide what exists, so losing it changes nothing the reconciler does).

## How a breaking change is made, when it has to happen

The precedent, already applied more than once (the v0.30.0 CLI reorganisation, the v2.0.0
`image list`→`image ls` reversal, both on the `delonix-runtime` line): **a clean cut, no compatibility alias.** The old spelling fails
with `unrecognized subcommand`, loudly, in every version from the break onward — never a silent
alias that quietly changes behaviour later. `docs/cli-stability.md § How a break is made, when it has to happen`
records a real lesson from doing this: a rename can leave an *internal* caller behind (the CRI
server itself kept invoking a removed `delonix netns attach` for months after the v0.30.0
reorganisation, breaking rootless pod creation) — grepping the whole workspace for the old
spelling, not just the docs and the tests, is part of making the cut.

A breaking change to something this page or `docs/cli-stability.md` marks stable needs an ADR
first ([Contribution workflow § When to write an ADR](contributing-workflow.md#when-to-write-an-adr)),
because it moves a structural boundary by definition — the same reasoning that applies to a new
backend or a new privilege boundary applies here too.

---

**Next:** [Publishing the documentation](publishing-docs.md) — how the site and this handbook are generated, gated and published, and what your PR must regenerate.
