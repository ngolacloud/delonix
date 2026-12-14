//! The one boundary every record crosses before an agent reads it (ADR-0128).
//!
//! ADR-0025 hardened this server's tool *inputs* — typed, schema-validated, and
//! even the audit log hashes the arguments so "a secret accidentally passed as a
//! tool argument cannot leak into the audit trail" ([`crate::audit::hash_args`]).
//! It never reached the tool *results*: `get_kind` serialized the whole
//! `Container`, and `Container.env` is a `Vec<String>` of `KEY=value` — "image
//! `ENV` + `-e`/stack `env`".
//!
//! Why this is a defect here and not in `delonix container inspect`: the operator
//! running `inspect` already knows the password, it is theirs. The model does
//! not, it did not need the value to answer the question it was asked, and
//! whatever it reads leaves this host in the next request to its provider. ADR-0025
//! named this consumer "an LLM, which must not be trusted with the same blast
//! radius as the operator invoking `delonix` directly". The cleartext *was* that
//! blast radius, by a different door.
//!
//! **One boundary, not one call per tool** (ADR-0128 D1). A tool that forgets to
//! redact is a silent leak, which is the failure mode guardrail "no silent
//! failure" exists for, so there is exactly one function and
//! `redaction_covers_every_record_bearing_tool` fails the build when a
//! record-bearing tool does not route through it.
//!
//! **Keys stay, values go** (D2). An agent asked why an app cannot reach its
//! database needs to know `DATABASE_URL` is set and `DATABASE_HOST` is not; it
//! does not need the password. A truncated digest is published instead of a bare
//! `***` so the agent can still answer "do these two containers share the same
//! value?" — a real diagnostic question — without ever reading one.
//!
//! **Walk the record, do not name one field.** Measured on this repo's own state
//! root, 2026-12-13: of six container records, two carry a
//! `delonix.io/created-spec` annotation holding a serialized spec with its own
//! `env` inside (251 and 46 bytes) — a JSON document inside a string inside the
//! record. A redactor that reached for `Container.env` by name would have left a
//! second, complete copy in place and reported success. So the walk is structural
//! and recurses into annotation strings that parse as JSON.

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

/// A record with its secrets withheld, and how many were withheld — the count is
/// what the audit event publishes (ADR-0128 D6), so an operator reading the trail
/// can tell "read a record that held six secrets and withheld six" from "read a
/// record and withheld none", which are the same line today.
#[derive(Debug, Clone, PartialEq)]
pub struct Redacted {
    pub value: Value,
    pub withheld: usize,
}

/// Field names whose value is a secret-bearing `KEY=value` collection.
///
/// Matched case-insensitively on the exact field name, never as a substring: a
/// field called `environment_class` is not an environment block, and guessing
/// that it is would redact a diagnostic for nothing.
const ENV_FIELDS: &[&str] = &["env", "environment"];

/// Argument-flag stems whose value half is withheld on a `command` vector.
///
/// `command` is the only other place in a record where a key/value pair exists
/// (`--password=hunter2`), so it gets the same rule as an env block: the flag
/// stays, the value goes. A bare positional argument is left alone — there is no
/// key there to fail closed on, and redacting every argument would remove the
/// diagnostic along with the secret for no gain.
const SENSITIVE_FLAG_STEMS: &[&str] = &[
    "pass", "secret", "token", "cred", "apikey", "api-key", "auth", "pwd",
];

/// First 8 hex of the SHA-256 of a value. Eight, not sixty-four: it supports the
/// equality comparison D2 exists for and little else. The trade is written down
/// in the ADR — a truncated digest of a weak password is attackable offline, and
/// that is the reason the published prefix is short rather than the whole digest.
pub(crate) fn digest8(value: &str) -> String {
    let mut h = Sha256::new();
    h.update(value.as_bytes());
    format!("{:x}", h.finalize())[..8].to_string()
}

/// A URL's shape with any `userinfo` dropped: scheme, host, port and path.
///
/// `postgres://app:hunter2@db.internal:5432/app` →
/// `postgres://db.internal:5432/app`. This is the half of the value that
/// diagnoses a misconfiguration; the credential is the half that never needed to
/// leave. Hand-parsed rather than pulling in a URL crate: this needs the
/// authority split and nothing else, and a wrong answer here must be `None`
/// (redact, say nothing) rather than a guess.
///
/// The query string is dropped with the credential — `?sslmode=require` is
/// occasionally useful and `?token=…` is a credential, and there is no way to
/// tell them apart by shape.
fn url_shape(value: &str) -> Option<String> {
    let (scheme, rest) = value.split_once("://")?;
    if scheme.is_empty()
        || !scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return None;
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(authority_end);
    // After the LAST `@`: a password may itself contain one.
    let hostport = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    if hostport.is_empty() {
        return None;
    }
    let path = tail.split(['?', '#']).next().unwrap_or("");
    Some(format!("{scheme}://{hostport}{path}"))
}

/// The token that replaces one value.
fn token(value: &str) -> String {
    match url_shape(value) {
        Some(shape) => format!("<redacted:sha256:{}; url={shape}>", digest8(value)),
        None => format!("<redacted:sha256:{}>", digest8(value)),
    }
}

/// One `KEY=value` entry with its value withheld. An entry with no `=` is a bare
/// key with no value, and there is nothing in it to withhold.
fn redact_pair(entry: &str, withheld: &mut usize) -> String {
    match entry.split_once('=') {
        Some((key, value)) if !value.is_empty() => {
            *withheld += 1;
            format!("{key}={}", token(value))
        }
        _ => entry.to_string(),
    }
}

/// An env block, in either shape a record or an embedded spec writes it: a list
/// of `KEY=value`, a map of key to value, or the single string a serialized spec
/// uses.
fn redact_env(value: &Value, withheld: &mut usize) -> Value {
    match value {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| match item.as_str() {
                    Some(s) => Value::String(redact_pair(s, withheld)),
                    None => redact_tree(item, withheld),
                })
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    let redacted = match v.as_str() {
                        Some(s) if !s.is_empty() => {
                            *withheld += 1;
                            Value::String(token(s))
                        }
                        _ => v.clone(),
                    };
                    (k.clone(), redacted)
                })
                .collect(),
        ),
        // A spec writes `env` as one string (`"A=1 B=2"`, or a single pair).
        Value::String(s) => Value::String(
            s.split_whitespace()
                .map(|pair| redact_pair(pair, withheld))
                .collect::<Vec<_>>()
                .join(" "),
        ),
        other => other.clone(),
    }
}

/// A `command` vector: `--flag=value` loses its value half when the flag names
/// something sensitive; everything else is untouched.
fn redact_command(value: &Value, withheld: &mut usize) -> Value {
    let Value::Array(items) = value else {
        return value.clone();
    };
    Value::Array(
        items
            .iter()
            .map(|item| {
                let Some(arg) = item.as_str() else {
                    return item.clone();
                };
                let Some((flag, v)) = arg.split_once('=') else {
                    return item.clone();
                };
                let stem = flag.trim_start_matches('-').to_ascii_lowercase();
                let sensitive = SENSITIVE_FLAG_STEMS.iter().any(|s| stem.contains(s));
                if sensitive && !v.is_empty() {
                    *withheld += 1;
                    Value::String(format!("{flag}={}", token(v)))
                } else {
                    item.clone()
                }
            })
            .collect(),
    )
}

/// An annotation value that is itself a JSON document gets the full walk and is
/// re-serialized, because a spec stored in an annotation carries its own `env`.
/// A value that is not JSON is left exactly as it was — re-encoding a plain
/// string would change a record for no reason.
fn redact_annotation(value: &Value, withheld: &mut usize) -> Value {
    let Some(text) = value.as_str() else {
        return redact_tree(value, withheld);
    };
    let Ok(inner) = serde_json::from_str::<Value>(text) else {
        return value.clone();
    };
    if !matches!(inner, Value::Object(_) | Value::Array(_)) {
        return value.clone();
    }
    let redacted = redact_tree(&inner, withheld);
    match serde_json::to_string(&redacted) {
        Ok(s) => Value::String(s),
        // Unreachable for a value that just parsed, and if it ever happened the
        // safe answer is the token, never the original.
        Err(_) => Value::String(token(text)),
    }
}

fn redact_object(map: &Map<String, Value>, withheld: &mut usize) -> Value {
    let mut out = Map::with_capacity(map.len());
    for (key, value) in map {
        let lower = key.to_ascii_lowercase();
        let redacted = if ENV_FIELDS.contains(&lower.as_str()) {
            redact_env(value, withheld)
        } else if lower == "command" {
            redact_command(value, withheld)
        } else if lower == "annotations" {
            match value {
                Value::Object(inner) => Value::Object(
                    inner
                        .iter()
                        .map(|(k, v)| (k.clone(), redact_annotation(v, withheld)))
                        .collect(),
                ),
                other => redact_tree(other, withheld),
            }
        } else {
            redact_tree(value, withheld)
        };
        out.insert(key.clone(), redacted);
    }
    Value::Object(out)
}

fn redact_tree(value: &Value, withheld: &mut usize) -> Value {
    match value {
        Value::Object(map) => redact_object(map, withheld),
        Value::Array(items) => {
            Value::Array(items.iter().map(|v| redact_tree(v, withheld)).collect())
        }
        other => other.clone(),
    }
}

/// Withhold every secret value in a record, whatever kind it is.
///
/// Kind-agnostic on purpose: a `Container`, a `Vm`, a `Volume` and the spec
/// embedded in any of their annotations all write their env the same way, and a
/// per-kind redactor is one `match` arm away from the next kind leaking.
pub fn record(value: Value) -> Redacted {
    let mut withheld = 0;
    let redacted = redact_tree(&value, &mut withheld);
    Redacted {
        value: redacted,
        withheld,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn redacted_env(record: &Value) -> Vec<String> {
        record["env"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn an_env_value_is_withheld_and_its_key_is_kept() {
        let out = record(json!({
            "name": "db",
            "env": ["POSTGRES_PASSWORD=hunter2", "LANG=C.UTF-8"],
        }));
        let env = redacted_env(&out.value);
        assert!(env[0].starts_with("POSTGRES_PASSWORD=<redacted:sha256:"));
        assert!(!out.value.to_string().contains("hunter2"));
        // A non-secret value is withheld too: fail closed, no heuristic (D2).
        assert!(env[1].starts_with("LANG=<redacted:sha256:"));
        assert_eq!(out.withheld, 2);
        // The key is still readable, which is the whole point.
        assert_eq!(out.value["name"], "db");
    }

    #[test]
    fn the_same_value_digests_the_same_and_a_different_one_does_not() {
        let a = record(json!({ "env": ["A=same"] }));
        let b = record(json!({ "env": ["B=same"] }));
        let c = record(json!({ "env": ["C=other"] }));
        let digest = |v: &Value| redacted_env(v)[0].split_once('=').unwrap().1.to_string();
        // "Do these two containers share the same value?" answered without
        // reading either — the reason D2 publishes a digest and not `***`.
        assert_eq!(digest(&a.value), digest(&b.value));
        assert_ne!(digest(&a.value), digest(&c.value));
    }

    #[test]
    fn a_url_publishes_its_shape_without_the_credential() {
        let out = record(json!({
            "env": ["DATABASE_URL=postgres://app:hunter2@db.internal:5432/app?sslmode=require"],
        }));
        let entry = &redacted_env(&out.value)[0];
        assert!(
            entry.contains("url=postgres://db.internal:5432/app"),
            "{entry}"
        );
        assert!(!entry.contains("hunter2"));
        assert!(!entry.contains("app:"), "userinfo leaked: {entry}");
        // The query string goes with the credential: `?token=…` and
        // `?sslmode=require` are the same shape.
        assert!(!entry.contains("sslmode"));
    }

    #[test]
    fn a_password_containing_an_at_sign_does_not_leak_through_the_authority_split() {
        // Splitting on the FIRST `@` would have published `pass@word` as the host.
        let out = record(json!({ "env": ["U=redis://user:pass@word@cache:6379/0"] }));
        let entry = &redacted_env(&out.value)[0];
        assert!(entry.contains("url=redis://cache:6379/0"), "{entry}");
        assert!(!entry.contains("pass"), "{entry}");
    }

    #[test]
    fn a_spec_embedded_in_an_annotation_is_redacted_too() {
        // Measured on this repo's state root 2026-12-13: two of six container
        // records carry a serialized spec with its own `env` in an annotation.
        // Reaching for `Container.env` by name leaves this copy untouched.
        let spec = json!({ "image": "app:1", "env": "DB_PASSWORD=hunter2 LANG=C" }).to_string();
        let out = record(json!({
            "name": "app",
            "env": [],
            "annotations": { "delonix.io/created-spec": spec, "delonix.io/generation": "1" },
        }));
        let whole = out.value.to_string();
        assert!(
            !whole.contains("hunter2"),
            "the embedded copy leaked: {whole}"
        );
        assert!(whole.contains("DB_PASSWORD="), "the embedded key was lost");
        assert_eq!(out.withheld, 2);
        // A non-JSON annotation is untouched, not re-encoded.
        assert_eq!(out.value["annotations"]["delonix.io/generation"], "1");
    }

    #[test]
    fn a_sensitive_command_flag_loses_its_value_and_the_rest_is_kept() {
        let out = record(json!({
            "command": ["mysqld", "--password=hunter2", "--datadir=/var/lib/mysql", "serve"],
        }));
        let cmd = out.value["command"].as_array().unwrap();
        assert_eq!(cmd[0], "mysqld");
        assert!(cmd[1]
            .as_str()
            .unwrap()
            .starts_with("--password=<redacted:"));
        // The diagnostic half of the command line survives.
        assert_eq!(cmd[2], "--datadir=/var/lib/mysql");
        assert_eq!(cmd[3], "serve");
        assert_eq!(out.withheld, 1);
    }

    #[test]
    fn a_field_that_merely_contains_env_in_its_name_is_not_an_env_block() {
        let out = record(json!({ "environment_class": "production" }));
        assert_eq!(out.value["environment_class"], "production");
        assert_eq!(out.withheld, 0);
    }

    #[test]
    fn a_record_with_nothing_to_withhold_reports_zero() {
        let out = record(json!({ "name": "web", "status": "running", "cpus": "0.5" }));
        assert_eq!(out.withheld, 0);
        assert_eq!(
            out.value,
            json!({ "name": "web", "status": "running", "cpus": "0.5" })
        );
    }

    #[test]
    fn a_key_without_a_value_has_nothing_to_withhold() {
        let out = record(json!({ "env": ["FLAG", "EMPTY="] }));
        assert_eq!(out.withheld, 0);
        assert_eq!(redacted_env(&out.value), vec!["FLAG", "EMPTY="]);
    }

    #[test]
    fn an_env_map_is_redacted_in_place() {
        let out = record(json!({ "env": { "TOKEN": "abc", "PORT": "8080" } }));
        assert!(out.value["env"]["TOKEN"]
            .as_str()
            .unwrap()
            .starts_with("<redacted:sha256:"));
        assert!(!out.value.to_string().contains("abc"));
        assert_eq!(out.withheld, 2);
    }

    #[test]
    fn env_nested_under_a_pod_or_a_list_of_containers_is_reached() {
        let out = record(json!({
            "containers": [
                { "name": "a", "env": ["A_SECRET=one"] },
                { "name": "b", "env": ["B_SECRET=two"] },
            ]
        }));
        let whole = out.value.to_string();
        assert!(!whole.contains("one") && !whole.contains("two"));
        assert_eq!(out.withheld, 2);
    }

    #[test]
    fn a_value_that_is_not_a_url_gets_a_token_without_a_shape() {
        let out = record(json!({ "env": ["PLAIN=not-a-url"] }));
        let entry = &redacted_env(&out.value)[0];
        assert!(entry.starts_with("PLAIN=<redacted:sha256:"));
        assert!(!entry.contains("url="));
    }

    #[test]
    fn url_shape_refuses_what_it_cannot_parse_rather_than_guessing() {
        assert_eq!(url_shape("not a url"), None);
        assert_eq!(url_shape("://host"), None);
        assert_eq!(url_shape("ht tp://host"), None);
        assert_eq!(url_shape("postgres://"), None);
        assert_eq!(
            url_shape("https://[2001:db8::1]:8443/x"),
            Some("https://[2001:db8::1]:8443/x".to_string())
        );
    }
}
