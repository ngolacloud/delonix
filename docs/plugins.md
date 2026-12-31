# Writing a plugin

A plugin teaches `delonix` a Kind it does not ship. With it installed,
`stack validate` checks manifests of that Kind field by field, `explain` prints
its fields, and `api-resources` lists it.

**It is a schema and nothing else.** There is no code in a plugin, and the
engine creates nothing for its Kinds: `apply`, `plan` and every other command
that acts refuse a file that holds one, before touching anything. What creates
the resource is your own tool or API. The reasons are in
[ADR-0159](adr/0159-a-plugin-is-a-signed-document-that-teaches-the-engine-a-kind-and-runs-nothing.md).

[`examples/plugin/`](../examples/plugin) is a complete one to copy: a document,
and `release.py`, which signs it. This page follows it from start to end.

## 1. Write the document

One JSON file of at most 256 KiB:

| Field | What it is |
|---|---|
| `formatVersion` | `1` |
| `name` | what `plugin install` takes: lowercase letters, digits and `-` |
| `version` | `X.Y.Z`, with no `-rc1` or other suffix |
| `description` | one line, optional |
| `engine.min` | the first engine version it works with |
| `engine.before` | the first one it does not, optional |
| `kinds[]` | 1 to 32 Kinds |

Each Kind:

| Field | What it is |
|---|---|
| `apiVersion` | `<domain>/<version>`, a domain **you own** and never one under `delonix.io` |
| `kind` | `CamelCase` |
| `plural`, `shortNames` | lowercase; the other names `explain` takes |
| `schema` | the schema of `spec`, an object with at least one field |

No name may be one the engine or another installed plugin already uses.

### The schema

It is a small part of JSON Schema. **Any other keyword refuses the plugin**, so
that no rule looks checked and is not:

| `type` | Accepts |
|---|---|
| `object` | `properties`, `required`, `additionalProperties` |
| `array` | `items` (mandatory), `minItems`, `maxItems` |
| `string` | `enum`, `minLength`, `maxLength` |
| `integer`, `number` | `enum`, `minimum`, `maximum` |
| `boolean` | — |

All of them take `description`, which is what `explain` prints. Write one for
every field.

- **Every object is closed**: a field you did not declare is refused. That is
  what catches a misspelt one.
- **A map** (names chosen by the user) is an object whose
  `additionalProperties` is the schema of its values.
- There is no `pattern`, `format`, `default`, `oneOf` or `$ref`. Say the rule in
  `description`, and check it in the tool that receives the manifest.

## 2. Try it

Use a state directory of its own, so the node you work on is not changed:

```bash
export DELONIX_ROOT="$(mktemp -d)"
delonix plugin install ./plugin.json --allow-unsigned
delonix explain Bookshelf.books
```

A mistake in the document is refused here, with the field that has it. Then
check a manifest, and one that should fail:

```yaml
apiVersion: library.example/v1
kind: Bookshelf
metadata:
  name: novels
spec:
  room: study
  books:
    - title: Mayombe
      copies: 2
  labels:
    language: pt
```

```bash
delonix stack validate -f shelf.yaml
```

An object with no fields, or a limit that leaves no value, is refused at install
too: every manifest of your users would fail on it.

After an edit, run `delonix plugin rm library` before installing again: the same
version with other content is refused, on purpose. When you are done, `unset
DELONIX_ROOT`.

## 3. Release it

Make the signing key once. Whoever has it can publish a plugin that every node
trusting you will accept, so keep it out of the repository:

```bash
openssl ecparam -genkey -name prime256v1 -noout -out publisher.key
./release.py publisher.key
```

`dist/` now has everything a node needs, all of it public:

- `library-1.0.0.json`, the document, byte for byte what was signed;
- `index.json`, which lists each version with its digest and signature;
- `publisher.pem`, the public key.

There are two ways to publish.

**In an OCI registry**, public or private, such as the one your images are in:

```bash
gh auth token | delonix plugin push dist/library-1.0.0.json oci://ghcr.io/acme/plugins --key dist/publisher.pem --token-stdin
```

The plugin is then `ghcr.io/acme/plugins/library`, with a tag per version. The index is
`oci://ghcr.io/acme/plugins`, and there is no index file. On ghcr.io a new package is private.

**As files.** Publish the directory at any `https://` address. The documents have to sit next
to `index.json`, and the address cannot have `?` or `#`. Give users the key by a
way they already trust: it is what they check everything else against.

### Rehearse the install

Before publishing, install it the way a user will. The index can be a local path:

```bash
export DELONIX_ROOT="$(mktemp -d)"
delonix plugin index add library dist/index.json --key dist/publisher.pem
delonix plugin install library
```

### Without `release.py`

The signature is ECDSA P-256 over the SHA-256 of the file, in base64 on one line
(`-A`). That is also what `cosign sign-blob --key` writes.

```bash
openssl dgst -sha256 -sign publisher.key library-1.0.0.json | openssl base64 -A
```

An entry of the index:

```json
{
  "formatVersion": 1,
  "plugins": [
    {
      "name": "library",
      "versions": [
        {
          "version": "1.0.0",
          "document": "library-1.0.0.json",
          "digest": "sha256:<64 hex digits>",
          "signature": "<base64>"
        }
      ]
    }
  ]
}
```

A document can also be installed without an index, with its signature beside it
in `library-1.0.0.json.sig`: `delonix plugin install ./library-1.0.0.json --key
publisher.pem`.

## 4. What your users run

```bash
delonix plugin index add library https://plugins.library.example/index.json --key publisher.pem
delonix plugin install library
```

The first line is once per node: it says whom the node trusts. For a registry the
address is `oci://ghcr.io/acme/plugins`.

A plugin of the `official` index needs only the second line. That index is this
project's own, in `ghcr.io/ngolacloud/delonix-plugins`, and is used when no other
index has the name.

### When the plugin is private

`plugin install` uses the login of `delonix image login`, if there is one. If not,
it offers the GitHub login of `gh`, for that download only. Nothing of it is
stored. The GitHub login needs the permission to read packages, once:

```bash
gh auth refresh -h github.com -s read:packages
```

In a script, where nobody answers:

```bash
gh auth token | delonix plugin install library --token-stdin
```

## 5. A new version

Raise `version`, run `release.py` again with the same key, and publish `dist/`.
Users run `plugin install library` to get it; nothing updates by itself. Old
versions stay in the index, and `library@1.0.0` goes back to one.

- **Adding an optional field** breaks nobody. A new required field, a removed
  one or a narrower limit makes manifests that passed fail.
- **A new `apiVersion` of a Kind** goes beside the old one, not in its place.
  Add another entry to `kinds[]` with the same group, `kind`, `plural` and
  `shortNames`, and its own schema. Each manifest is checked with the schema of
  the version it names, so the old ones pass until you remove the old entry. Put
  the one to use first: `explain` shows it, and `explain --api-version` the
  others.
- **A new `engine.before`** is how a plugin stops loading on an engine it was
  not made for. It is then refused with that reason, never misread.
- **Another key** is refused over an installed version. Users have to run
  `plugin rm`, `plugin index rm`, and add the index again with the new key.

## When it is refused

`delonix plugin ls` lists every installed plugin and, for one that is not used,
the reason. The checks run again each time a plugin is read, so a file changed
on disk stops working instead of being trusted.
