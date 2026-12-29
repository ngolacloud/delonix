#!/usr/bin/env python3
"""Signs a plugin document and adds it to an index (docs/plugins.md).

    ./release.py <signing.key> [plugin.json] [dist]

Writes into `dist/` what a node installs from: the signed document, the index
that lists it, and the public key. The key is an ECDSA P-256 private key in PEM;
`openssl` does the signing. A version already in the index is never written
again with other content: raise `version` in the document instead.
"""
import base64
import hashlib
import json
import pathlib
import subprocess
import sys


def openssl(*args: str) -> bytes:
    done = subprocess.run(["openssl", *args], capture_output=True)
    if done.returncode != 0:
        sys.exit(done.stderr.decode().strip())
    return done.stdout


def main() -> None:
    if not 2 <= len(sys.argv) <= 4:
        sys.exit(__doc__)
    key, source, dist = (sys.argv[1:] + ["plugin.json", "dist"][len(sys.argv) - 2 :])[:3]
    data = pathlib.Path(source).read_bytes()
    plugin = json.loads(data)
    name, version = plugin["name"], plugin["version"]
    digest = f"sha256:{hashlib.sha256(data).hexdigest()}"

    out = pathlib.Path(dist)
    index_file = out / "index.json"
    index = {"formatVersion": 1, "plugins": []}
    if index_file.exists():
        index = json.loads(index_file.read_text())
    entry = next((p for p in index["plugins"] if p["name"] == name), None)
    if entry is None:
        entry = {"name": name, "versions": []}
        index["plugins"].append(entry)
    for released in entry["versions"]:
        if released["version"] == version:
            if released["digest"] == digest:
                print(f"{name} {version} is already released")
                return
            sys.exit(f"{name} {version} is released with other content: raise the version")

    # One key signs a whole index: `plugin index add` takes one.
    public = openssl("ec", "-in", key, "-pubout")
    public_file = out / "publisher.pem"
    if public_file.exists() and public_file.read_bytes() != public:
        sys.exit(f"{key} is not the key of what is already in {out}")

    out.mkdir(parents=True, exist_ok=True)
    document = out / f"{name}-{version}.json"
    document.write_bytes(data)
    signature = base64.b64encode(openssl("dgst", "-sha256", "-sign", key, str(document))).decode()
    # Beside the document too: `plugin push` and `plugin install <path>` read it there.
    pathlib.Path(f"{document}.sig").write_text(signature + "\n")
    public_file.write_bytes(public)
    entry["versions"].append(
        {
            "version": version,
            "document": document.name,
            "digest": digest,
            "signature": signature,
        }
    )
    index_file.write_text(json.dumps(index, indent=2) + "\n")
    print(f"{name} {version} released in {out}")


if __name__ == "__main__":
    main()
