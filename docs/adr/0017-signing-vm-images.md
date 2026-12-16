# ADR-0017: Sign VM images with cosign, not with the release keypair

- **Status:** Accepted; both halves built — VERIFICATION 2026-12-15 (`vm image pull --verify`),
  SIGNING 2026-12-16 (`vm-image.yml` signs the golden it publishes). The first signed publication
  waits on the `VM_IMAGE_SIGNING_KEY` secret — see the addenda at the end.
- **Date:** 2026-08-18
- **Deciders:** walter, Claude

## Context

Reviewing `delonix-vm-base` against what a cloud requires of a base image
turned up seven gaps. Six are closed in code; this is the one that is a
decision rather than a patch.

A VM image is the artefact with the widest blast radius this project
publishes: it is a whole operating system, it is booted with privilege, and
`delonix cluster kubeadm` pulls it automatically. Today a `vm pull` proves
only that the bytes match the digest the registry itself served — which is
integrity against a corrupted transfer, not authenticity against a
compromised registry. The 2026-08-10 audit already found the neighbouring
version of this bug (digest-pinning that verified blobs against the
manifest but never the manifest against the requested digest) and rated it
HIGH.

Two signing mechanisms already exist in this repository, and that is the
fact that shapes the decision:

- **minisign** (`.github/workflows/release.yml`) signs `SHA256SUMS` for the
  release binaries. The keypair exists, the CI signs and then verifies with
  the public key embedded in `install.sh`, failing the release if they ever
  diverge.
- **cosign/sigstore** (`delonix-image::sign`, ECDSA P-256 over `ring`)
  verifies container image signatures, wired into `image pull --pubkey`.
  `verify_signature` fetches the manifest, computes `sha256-<hex>.sig`, and
  checks the simple-signing payload.

## Decision

VM images are signed and verified with **cosign**, reusing
`delonix_image::sign::verify_signature` unchanged, and `image vm pull`
grows the same `--pubkey` flag `image pull` already has.

minisign is NOT extended to cover them. Its job is to protect a download
that happens **before** any Delonix binary exists on the machine, which is
why its verifier has to be a shell script and its public key has to be
embedded in that script. A VM image is pulled BY a `delonix` that is
already installed and already carries an ECDSA verifier — using the shell
mechanism there would mean shipping a second trust root to solve a problem
the first one does not have.

**Not implemented in this change, deliberately.** The wiring is small (the
artefact is an ordinary OCI manifest, so `verify_signature` applies to it
as it stands; what it needs is an `ImageStore` for registry credentials and
the flag). What it is not is verifiable here: there is no signed VM
artefact in any registry to test against, and a signature path that has
never rejected a real bad signature is the same decorative verification
this project has already had to fix once. It ships when it can be exercised
end to end, and it takes a `delonix-runtime-sec` pass before it merges —
the standing rule for a new trust boundary.

## Alternatives considered

- **Extend minisign to VM images.** Rejected above: it solves bootstrapping,
  which is not this problem, and a second trust root doubles what an
  operator has to rotate.
- **Sign the qcow2 blob rather than the manifest.** Rejected: the manifest
  is what carries the annotations this series just added (distro, kernel,
  cloud-init, package inventory). Signing only the blob leaves every one of
  those forgeable while the signature still verifies.
- **Do nothing, rely on the digest.** Rejected: a digest verifies that the
  registry gave us what the registry said it would. That is precisely the
  assumption an attacker who owns the registry does not violate.

## Consequences

- Verification stays **opt-in** (`--pubkey`), matching `image pull`. Making
  it mandatory would break every image not yet signed, including images
  users build and push themselves — that is a separate decision, and it
  belongs after publishing is signing.
- One trust model for two artefact classes: an operator who already pins a
  cosign key for container images uses the same key here.
- Until this lands, `vm pull` from a compromised registry is undetected.
  That is stated here rather than left implicit, because the metadata this
  series added (`built_by`, `base_sha256`, the package inventory) reads like
  provenance and is not: it is self-reported by the image, and self-reported
  provenance is exactly what a signature exists to make trustworthy.

## Addendum — the verification half is built (2026-12-15)

`delonix vm image pull --verify <PEM>` verifies the cosign signature AFTER the pull and fails if
it does not match. Until then a `vm image pull` proved only that the bytes matched the digest the
registry itself served — integrity against a truncated download, not authenticity against a
registry that lies.

**The flag is `--verify`, not `--pubkey`.** This ADR writes `--pubkey`, and that name exists
nowhere in the tree: the sibling it is meant to match is `image pull --verify <PEM>`, which has
been there since the container half. Following the ADR's letter would have given one idea two
spellings on two commands. The DECISION — cosign rather than the release keypair, reusing the
container check, opt-in rather than on by default — is what was honoured.

**What it cost in `delonix-oci`, and why.** `verify_signature` and `registry_client` take a
container `ImageStore`, and a VM image has none. Their signatures could NOT change:
`delonix-scanner/src/admission.rs` is one of four callers and sits outside this repo's edit
policy for the session. So each grew a sibling that works from a root path —
`verify_signature_at`, `registry_client_at` — and the originals became one-line delegations. The
store was being read for exactly one thing anyway (`auth::lookup(store.root(), …)`), which is what
made the split honest rather than a duplicate.

`read_verify_key` unified the three places that read a public key — `image pull --verify`,
`vm image pull --verify`, and the positional `<PEM>` of `image verify` — with the flag's own name
in the error, so a missing file says which argument was wrong.

Measured live against a local `registry:2` with a signed VM artifact: no signature → `DX-1413
image not signed`; right key → `valid signature for … (sha256:…)`; wrong key → `DX-1414 invalid
signature`; a PEM that does not exist → `DX-1000` naming `--verify`. Without the flag, an unsigned
image still pulls, which is the opt-in this ADR chose.

### Still open (at the time)

**Signing the published golden VM images in CI.** The workflow that pushes them is
`.github/workflows/vm-image.yml` (not `release.yml` — this ADR says in its own words that minisign
is NOT extended to cover them, and `release.yml` only appears here as where minisign lives). That
workflow is `workflow_dispatch`-only and needs the cosign key as a secret, so the end-to-end
rejection of a real bad signature cannot be proven from a developer machine. It is a separate
slice, and it is the one that makes `--verify` worth typing. Built in the next addendum.

## Addendum — the signing half is built (2026-12-16)

`.github/workflows/vm-image.yml` signs the golden it has just published, with cosign, using the
`image sign` that containers already had. Nothing in Rust changed: `sign_image` reads the
manifest from the registry and never opens the container store for anything but credentials, the
same finding that made the verification half a sibling rather than a rewrite.

**The key.** `VM_IMAGE_SIGNING_KEY`, an ECDSA P-256 private key in PKCS#8 PEM, as
`openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256` writes it (measured: the
`openssl pkey -pubout` of that key is byte-for-byte the `.pub` that `image sign` writes next to
it). A run with `publish: true` stops in its FIRST step, before the build, unless the secret is a
PKCS#8 PEM whose curve is P-256 — presence alone is not enough, because a SEC1 `EC PRIVATE KEY` or
a P-384 key would pass it and fail only after the push had made the tag live. And `image sign`
given a key path that does not exist GENERATES a key there, so a missing secret discovered late
would have signed with a key no operator holds.

**What this does not promise.** The push makes the tag live a moment before its signature exists.
If signing then fails (the registry refusing the `.sig`), the run fails red and that tag stays
unsigned until a re-run signs it. Publishing to a staging tag and moving it only once signed would
close that window; `vm image push` has no retag today.

**Signed by digest, not by tag.** `vm image push` prints the manifest digest on stdout; that
exact digest is what gets signed. Signing `repo:tag` would sign whatever the registry serves under
the tag at that instant — the party this decision exists not to trust.

**Proven in the run, against the artefact as published.** Through the TAG an operator pulls:
the right key must verify the very digest that was pushed, and a freshly generated key that signed
nothing must be refused with `DX-1414`. A verifier that accepted anything would pass the first
check alone; the second is the one that fails it.

Each step's `run:` was executed verbatim (`bash -eo pipefail`, the runner's shell) against a local
`registry:2`, with only the ghcr login stubbed:

| case | result |
|---|---|
| publish with the key | push → sign by digest → verify OK with that digest → foreign key `DX-1414` — rc=0 |
| re-run on bytes already signed | rc=0 (`--force` re-issues the signature with the same key) |
| `publish: true`, no secret | first step `::error::…needs the VM_IMAGE_SIGNING_KEY secret…` — rc=1, before any build |
| secret is SEC1, P-384, or not a key | first step `::error::…is not an ECDSA P-256 private key in PKCS#8 PEM…` — rc=1 (all three) |
| tag moved to an UNSIGNED manifest after signing | `DX-1413` — rc=1 |
| tag moved to ANOTHER manifest signed by the same key | `verified, but not as <digest>` — rc=1 |
| a verifier that accepts any key (stubbed) | `a key that signed nothing verified …` — rc=1 |

And on the operator's side, a fresh state root: `vm image pull --verify <openssl-derived .pub>`
rc=0; with another key `DX-1414`, rc=1.

### Still open

- **The key itself.** The owner generates it, stores it as the `VM_IMAGE_SIGNING_KEY` secret and
  runs `vm-image.yml` once; until then a publishing run refuses to start, by design. That run is
  also the first proof on ghcr itself.
- **Where operators get the public key.** Today the run's summary prints it. A pinned copy in the
  repository (the way `install.sh` carries the minisign key) needs the key to exist first.
- **The appliances** (`vm-appliances.yml`) are VM images too and are not signed yet: same steps,
  another workflow, another slice.
- **Who can reach the key** — from the security review of this slice (the repository has no
  `delonix-runtime-sec` agent; `delonix-security-reviewer` did the pass, read-only). The workflow
  is `workflow_dispatch` from ANY ref, and the key is a plain repository secret, so anyone with
  write access can dispatch it from a branch that changes the recipe — or the workflow — and get
  the official key's signature on that image (P2). The fix is repository configuration, which is
  the owner's: an `environment:` with required reviewers and deployment branches limited, the key
  as that environment's secret, and the signing moved to its own job that receives only the
  digest (the build job runs distro package scripts and chroots — P3). Not done in this slice
  because which ref publishes goldens is a decision this ADR never made.
- ~~**`vm image pull --verify` checks the tag twice, not the bytes once**~~ — **fixed 2026-12-16**,
  see the addendum below. (P2, from the same review, pre-existing in the verification half: it
  pulled by tag, then verified by fetching the tag again, and never compared the two digests. A
  registry that serves an unsigned manifest to the pull and a signed one to the verify got a
  "valid signature".)
- Verification binds the manifest digest, not the tag: a registry writer can re-tag an older
  signed golden as current (rollback). Pre-existing in the container half too.

## Addendum — `--verify` checks the manifest that was pulled (2026-12-16)

The P2 above is closed. `vm image pull --verify` no longer asks the registry for the tag a second
time: the pull returns the digest of the MANIFEST it read (`PulledArtifact::manifest_digest`),
and `verify_pulled_signature_at` checks `<registry>/<repo>@<that digest>`. A tag that moves
between the pull and the check — or a registry that answers them differently — now gets the
verdict `DX-1413 image not signed` for the unsigned disk that was actually delivered.

**The fix the review wrote was not quite the fix.** "Verify `source@<pulled digest>`" reads
naturally as `pulled.digest`, and that field is the digest of the qcow2 BLOB, not of the
manifest. Cosign signs the manifest; a check against the blob's digest would have failed for
every image, signed or not — no manifest lives at that digest. The manifest digest is a new
field, hashed from the bytes the pull already verifies.

**A pinned reference is now a promise about bytes in the check too.** `verify_signature_at`
hashed whatever manifest came back and looked up the signature of THAT, so a registry that
answered `@sha256:<X>` with another, signed manifest got «valid signature». It now refuses with
the same `manifest digest mismatch` the pull gives (`verify_manifest_digest`, shared).

Proven in `delonix-oci`: `a_tag_moved_after_the_pull_does_not_vouch_for_the_pulled_disk` replays
the race against the test registry (the check by tag still says «valid» — kept as an assertion of
what the test guards — and the check of the pulled manifest says «not signed»), and
`a_pinned_check_refuses_a_substituted_signed_manifest` the substitution. Each is killed by its
mutant: verifying by `source` again, and dropping the digest check. The test registry learned to
serve a manifest pushed by tag under its digest as well, as a real registry does.

~~**Still open:** `image pull --verify` for CONTAINER images has the same shape~~ — **fixed
2026-12-16**, see the next addendum.

## Addendum — container `image pull --verify` checks the manifest that was pulled (2026-12-16)

`image pull --verify` pulled by tag and then called `verify_signature` with the reference again:
the same two fetches the VM half had. The container pull now says which manifest it read
(`registry::pull_image_with_events` returns a `PulledImage` with `manifest_digest`), and the
command checks that digest through the same `verify_pulled_signature_at`.

**The digest is the TOP-LEVEL manifest's.** The stored `Image` could not supply it: its id is
the CONFIG digest, and its `name@sha256:` names accumulate across pulls. And a tag can name a
multi-arch index, which is what cosign signs when given the tag: pinned to the platform entry
the pull picked inside the index, the check would look for a signature nobody attached and refuse
every signed multi-arch image. The digest is hashed from the bytes the pull fetched first,
before the platform is picked.

Proven in `delonix-oci`: `a_tag_moved_after_an_image_pull_does_not_vouch_for_the_pulled_image`
replays the race with container images (the check by tag still says «valid»; the check of the
pulled manifest says «not signed»), and `an_image_pull_of_an_index_names_the_index_not_the_platform_entry`
signs an index and verifies it by the digest the pull reported. The latter is killed by its
mutant, reporting the platform entry's digest. The test registry now serves each manifest with
the media type it declares, as a real registry serves the one it was pushed with; before, an
index came back labelled as a plain manifest and no test could pull one.

**Still open, same shape:** the signature-trust admission (`trust.json`, GAP-0017) that every
pull passes through. `delonix_scanner::admission::check_trust` verifies with `verify_signature`
by the reference after the pull, so an enforced policy can be answered by a manifest other than
the one stored. The fix is the same (hand it the pulled digest), but it lives in
`delonix-scanner`, and through `admit_unattended` reaches the CRI and the node API too: its own
slice.

