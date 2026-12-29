#!/usr/bin/env python3
"""Writes the plugin fixtures: documents, two indexes and two public keys.

The private keys are made here and thrown away, so running this replaces every
signature. Needs `openssl`.
"""
import base64
import hashlib
import json
import pathlib
import subprocess
import tempfile

HERE = pathlib.Path(__file__).parent


def openssl(*args: str) -> bytes:
    return subprocess.run(["openssl", *args], check=True, capture_output=True).stdout


def document(name: str, version: str, kind: str, plural: str, engine: dict) -> bytes:
    doc = {
        "formatVersion": 1,
        "name": name,
        "version": version,
        "engine": engine,
        "kinds": [
            {
                "apiVersion": f"{name}.example/v1",
                "kind": kind,
                "plural": plural,
                "schema": {
                    "type": "object",
                    "required": ["size"],
                    "properties": {
                        "size": {
                            "type": "string",
                            "description": "How big it is.",
                            "enum": ["small", "large"],
                        },
                        "door": {
                            "type": "object",
                            "properties": {"open": {"type": "boolean"}},
                        },
                    },
                },
            }
        ],
    }
    return (json.dumps(doc, indent=2) + "\n").encode()


ANY = {"min": "0.3.0"}
INDEXES = {
    "a": [
        ("acme", "1.0.0", "Widget", "widgets", ANY),
        ("acme", "1.1.0", "Widget", "widgets", ANY),
        ("future", "1.0.0", "Rocket", "rockets", {"min": "9999.0.0"}),
        ("greedy", "1.0.0", "Pod", "podlets", ANY),
        ("twin", "1.0.0", "Gadget", "widgets", ANY),
    ],
    "b": [("acme", "1.2.0", "Widget", "widgets", ANY)],
}

with tempfile.TemporaryDirectory() as tmp:
    for index, documents in INDEXES.items():
        key = f"{tmp}/{index}.key"
        openssl("ecparam", "-genkey", "-name", "prime256v1", "-noout", "-out", key)
        # Not `.pem`: .gitignore keeps those out, and a clean checkout would lack the keys.
        (HERE / f"{index}.pub").write_bytes(openssl("ec", "-in", key, "-pubout"))
        plugins: dict[str, list] = {}
        for name, version, kind, plural, engine in documents:
            file = HERE / f"{name}-{version}.json"
            file.write_bytes(document(name, version, kind, plural, engine))
            signature = openssl("dgst", "-sha256", "-sign", key, str(file))
            plugins.setdefault(name, []).append(
                {
                    "version": version,
                    "document": file.name,
                    "digest": f"sha256:{hashlib.sha256(file.read_bytes()).hexdigest()}",
                    "signature": base64.b64encode(signature).decode(),
                }
            )
        listing = [{"name": n, "versions": v} for n, v in plugins.items()]
        text = json.dumps({"formatVersion": 1, "plugins": listing}, indent=2)
        (HERE / f"index-{index}.json").write_text(text + "\n")
