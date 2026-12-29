# ADR-0159: A plugin is a signed document that teaches the engine a Kind, and runs nothing

- **Status:** **Accepted** (2026-12-29, by the owner; D9 added the same day), built, and driven end to end on a Linux arm64
  guest. **Not measured: installing from a real `https://` index**, because none is published yet.
- **Date:** 2026-12-28
- **Deciders:** Walter Angolar (owner)
- **Relates to:** ADR-0007 (the schema is generated from the code), ADR-0017 (cosign keys), ADR-0020
  (groups and Kinds), ADR-0069 (strict manifests), ADR-0088 (the Kinds table)

## Context

A platform built on the engine has resources of its own, and its users want to write and check them
with the tool they already have. Today `delonix` refuses any `apiVersion` outside `delonix.io`, and
that is right: the engine knows no consumer, and `scripts/arch_fitness.py` fails on the name of one.
So the engine can receive a way to be taught a Kind, and nothing about any particular one.

Measured on `develop` at `5e3092b7`: there is no plugin mechanism. The Kinds are a static table with
`&'static str` columns that the parser, the reconciler, the schema and the completion read.

## Decision

**D1. A plugin is one JSON document, and it is data.** It has a name, a version, the engine versions
it accepts, and one or more Kinds, each with a schema. It carries no executable, script, template or
hook, and the engine never starts a process or opens a connection because of one. There is nothing to
unpack either: one document has no paths to escape through.

**D2. The schema is a closed subset of JSON Schema, checked by the engine.** Accepted: `type`,
`properties`, `required`, `additionalProperties` (a schema, for a map; or `false`), `items`, `enum`,
`minLength`, `maxLength`, `minItems`, `maxItems`, `minimum`, `maximum`, `description`. **Any other
keyword refuses the plugin**: a constraint the engine would not check must not look checked. An
object is closed unless it says it is a map, so a misspelt field is always refused, also with
`DELONIX_MANIFEST_LENIENT=1`. A schema nothing could satisfy (an object with no fields, a minimum
above its maximum) is refused too, so that its author meets it and not whoever installs the plugin.
How to write one is in [`docs/plugins.md`](../plugins.md).

**D3. A short name is resolved by an index the operator adds.**

```
delonix plugin index add <NAME> <LOCATION> --key <PUBLIC-KEY.pem>
delonix plugin install <PLUGIN>[@<VERSION>]
```

The index is a JSON file, local or `https://`, that names plugins, versions, digests and signatures;
the documents sit next to it. It can also be a path in an OCI registry (D9). A name that two indexes carry is refused until `--index` says which.

**D4. Nothing unsigned is installed by name.** The signature is ECDSA P-256 over the bytes of the
document, what `cosign sign-blob --key` writes, checked with the key given to `index add`. Also
refused: a digest that does not match the index; a document whose name or version is not the one
asked for; a key other than the one the installed version was signed with; an older version nobody
named. The index itself needs no signature: it can only point at documents that carry one, and the
worst a forged one does is hide a version. A local file can be installed with `--key` and a `.sig`
beside it, or with `--allow-unsigned`, which `plugin ls` then shows.

The record keeps the document, its signature and the key, and **every load checks them again**. That
catches a damaged or edited record. It does not stop someone who can write the state root, who can
already replace the engine's own records.

**D5. The engine validates a plugin's Kind and never applies it.** `stack validate`,
`manifest validate`, `api-resources` and `explain` know it. Every command that acts on a manifest
(`apply`, `plan`, `destroy`, a pull pass…) refuses the whole file before touching anything, and says
which plugin owns the Kind. An apply that succeeded after doing nothing would read as a service
created. `validate` says how many documents this node will not apply.

**D6. A plugin cannot change what the engine already means.** Its group must be a DNS name outside
`delonix.io`, and its Kind, plural and short names must not be any the engine or another installed
plugin uses, removed Kinds included. Checked at install and at load, because a newer engine may take
a name. A document under `delonix.io` never consults a plugin, so a broken one cannot break the
engine's own manifests.

One Kind may have several versions of its group in one plugin (`v1alpha1` beside `v1`), when every
name of it is the same. Each document is checked with the schema of the version it names, and nothing
converts between them. `explain` shows the first one the author wrote and names the others, and
`explain --api-version` chooses; `api-resources` lists each. Without this, moving a Kind to a new version would refuse every manifest of the
old one on the day of the upgrade (owner's decision, 2026-12-29).

**D7. Versions.** `formatVersion` is 1 and any other is refused. `engine.min` is required and
`engine.before` is optional; both are compared as `X.Y.Z`, at install and at load, so upgrading the
engine past a plugin turns it off with a message instead of misreading it.

**D8. Plugins belong to a state root**, in `<root>/plugins/`, one file each, mode 0600. There is no
daemon and no automatic update. Without a plugin installed, the engine reads one absent directory.

**D9. An index can be a registry, and one is known from the start** (owner's decision, 2026-12-29).

- `oci://<registry>/<path>` is an index: the plugin `x` is the repository `<path>/x`, and each version
  is a tag. The artifact has one layer, the document, and the signature in an annotation of it. The
  checks are the same as for a file: the signature decides, not the registry.
- **`official`, at `oci://ghcr.io/ngolacloud/delonix-plugins`, is known without `index add`**, with its
  public key in the binary. It is where the official images already are. It is asked only when no index
  of the operator has the name. A registry of the operator that refuses to answer is an error, never a
  reason to go on to the next: that would let another publisher answer for a private name.
- **A private plugin needs a login, and the engine does not keep it.** The login of `delonix image
  login` is used when there is one. Otherwise, at a terminal, the engine offers the GitHub login of
  `gh` for that one download; in a script, `--token-stdin` reads a token. On macOS and Windows the
  client offers it, because `gh` is on that side.
- `plugin push <document> <location> --key <pem>` publishes. It checks the signature first, never
  replaces a version with other content, and never sees the private key.

Private stops people reading a plugin. What stops them changing it is the signature.

## Alternatives rejected

- **An executable on the `PATH`, like `kubectl`.** Third-party code with the user's rights, for a
  need that is reading a schema.
- **WebAssembly.** A runtime in the engine's supply chain, for the same need.
- **Letting the apply record the document.** See D5.

## Consequences

- `apiVersion` outside `delonix.io` now names the group and says a plugin is missing.
- The plugin directory is read by `plugin`, `api-resources`, `explain`, a name no engine Kind has, and
  a manifest with an `apiVersion` outside `delonix.io`. Nothing else pays for it.
- A Kind that must be applied by a node belongs in the engine, not in a plugin.

## Left open

- Applying: a translation into engine Kinds, or a call to the owner's API. Either needs its own ADR,
  because both end D1.
- The published editor schema (`docs/schema/v1/delonix.json`) does not include plugin Kinds.
- Key rotation is `plugin rm`, `index rm`, `index add` and `install`.
