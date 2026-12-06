# Versioning

Delonix uses [Semantic Versioning](https://semver.org/). Release tags have the
form `v<version>`, for example `v0.2.1`.

## Before 1.0

The project is at `0.x`. Until `1.0.0`:

- A **patch** release (`0.2.0` → `0.2.1`) does not change any command, flag,
  JSON output, manifest field or API in an incompatible way.
- A **minor** release (`0.2` → `0.3`) may. Every incompatible change is listed
  in [CHANGELOG.md](CHANGELOG.md) and marked `BREAKING`.

[docs/cli-stability.md](docs/cli-stability.md) lists what the project already
treats as stable within `0.x`. From `1.0.0` it becomes the SemVer contract.

## What a release contains

Each release on the
[releases page](https://github.com/ngolacloud/delonix/releases) publishes:

- the binaries `delonix`, `delonix-cri`, `delonix-mcp`, `delonix-mgmt` and
  `delonix-node-api`, for `x86_64` (plus an `x86_64-v3` build) and `aarch64`;
- `SHA256SUMS`, signed with minisign (`SHA256SUMS.minisig`);
- an SPDX SBOM, `delonix-sbom.spdx.json`;
- `install.sh`, the installer.

The binaries also carry SLSA build provenance, which you can check with
`gh attestation verify <file> --repo ngolacloud/delonix`.

## Keep the binaries on the same version

`delonix` starts the other binaries for some commands (`delonix serve cri` runs
`delonix-cri`, for example) and refuses one from a different release:

```
delonix-cri: this delonix-cri is version 0.1.2 but delonix is 0.2.1 — install the delonix-cri of the same release next to delonix
```
