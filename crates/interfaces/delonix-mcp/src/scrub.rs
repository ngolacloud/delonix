//! Log text, scrubbed before an agent reads it (ADR-0128 D4).
//!
//! `logs.query` is the one tool whose result is written by somebody else. That
//! makes it two problems at once, and the module solves the second:
//!
//! 1. **Untrusted input.** A container can write anything into its own log,
//!    including a sentence addressed to the model. The envelope `logs.query`
//!    wraps this text in says so; nothing here can make text safe, only labelled.
//! 2. **Leaky output.** Applications log their own credentials — a connection
//!    string on boot, an `Authorization` header in a debug line. [`redact`] keeps
//!    them out of the *record*; without this they come straight back out of the
//!    log.
//!
//! **Two passes, and the second is the one a generic scrubber cannot do.** The
//! published token shapes (`AKIA…`, `ghp_…`, a JWT, a PEM private key, a `Bearer`
//! header) catch what any scrubber catches. Then the container's **own env
//! values** are scrubbed by literal match — this server already holds them, so
//! it is the one process that can redact exactly the right strings out of an app
//! that logged its own `DATABASE_URL`.
//!
//! **The length floor is a deliberate trade, not a gap.** Scrubbing every env
//! value would shred the text: `LANG=C`, `PORT=8080` and `RUNNING_UNDER_SYSTEMD=true`
//! turn every `C`, `8080` and `true` in the log into a token, and a log nobody can
//! read is a log nobody will use — which costs more than it saves, because the
//! operator then goes and reads the raw log instead. So a value is scrubbed from
//! LOG TEXT only from [`MIN_OWN_VALUE`] characters up. This is the opposite
//! choice from [`redact`], where every value goes whatever its length, and the
//! reason the two differ is that fail-closed costs nothing in a record (a key
//! with a withheld value still reads fine) and costs legibility here. A secret
//! shorter than the floor is still withheld from the record; it is the log text
//! that keeps it, and `delonix container logs` would have shown it anyway.

use crate::redact::digest8;

/// Shortest env value scrubbed from log text. Eight: long enough that `C`,
/// `true`, `8080`, `/app` and a version number survive, short enough that no
/// credential worth the name is under it.
pub const MIN_OWN_VALUE: usize = 8;

/// Log text with its secrets withheld, and how many were withheld.
#[derive(Debug, Clone, PartialEq)]
pub struct Scrubbed {
    pub text: String,
    pub withheld: usize,
}

fn token(value: &str) -> String {
    format!("<redacted:sha256:{}>", digest8(value))
}

/// A credential shape: a literal prefix, the characters its body is made of,
/// and the shortest body that counts. Hand-scanned rather than matched with a
/// regex engine, which would be a new dependency in seven separate workspace
/// lockfiles for five patterns.
struct Shape {
    prefix: &'static str,
    /// Extra characters allowed in the body beyond ASCII alphanumerics.
    extra: &'static str,
    /// Shortest body (not counting the prefix) that is taken as a credential.
    min_body: usize,
    /// Dots the body must contain — a JWT has two, everything else has none.
    min_dots: usize,
}

const SHAPES: &[Shape] = &[
    // AWS access key id.
    Shape {
        prefix: "AKIA",
        extra: "",
        min_body: 16,
        min_dots: 0,
    },
    Shape {
        prefix: "ASIA",
        extra: "",
        min_body: 16,
        min_dots: 0,
    },
    // GitHub personal access / OAuth / server / refresh tokens.
    Shape {
        prefix: "ghp_",
        extra: "",
        min_body: 20,
        min_dots: 0,
    },
    Shape {
        prefix: "gho_",
        extra: "",
        min_body: 20,
        min_dots: 0,
    },
    Shape {
        prefix: "ghu_",
        extra: "",
        min_body: 20,
        min_dots: 0,
    },
    Shape {
        prefix: "ghs_",
        extra: "",
        min_body: 20,
        min_dots: 0,
    },
    Shape {
        prefix: "ghr_",
        extra: "",
        min_body: 20,
        min_dots: 0,
    },
    Shape {
        prefix: "github_pat_",
        extra: "_",
        min_body: 20,
        min_dots: 0,
    },
    // Google API key.
    Shape {
        prefix: "AIza",
        extra: "_-",
        min_body: 30,
        min_dots: 0,
    },
    // Slack.
    Shape {
        prefix: "xoxb-",
        extra: "-",
        min_body: 10,
        min_dots: 0,
    },
    Shape {
        prefix: "xoxp-",
        extra: "-",
        min_body: 10,
        min_dots: 0,
    },
    Shape {
        prefix: "xapp-",
        extra: "-",
        min_body: 10,
        min_dots: 0,
    },
    // A JWT: three base64url segments. The `eyJ` is the `{"` of its header.
    Shape {
        prefix: "eyJ",
        extra: "_-.",
        min_body: 30,
        min_dots: 2,
    },
    // An HTTP bearer credential, header or log line alike.
    Shape {
        prefix: "Bearer ",
        extra: "._-+/=",
        min_body: 8,
        min_dots: 0,
    },
    Shape {
        prefix: "bearer ",
        extra: "._-+/=",
        min_body: 8,
        min_dots: 0,
    },
];

fn body_len(rest: &str, shape: &Shape) -> Option<usize> {
    let mut len = 0;
    for c in rest.chars() {
        if c.is_ascii_alphanumeric() || shape.extra.contains(c) {
            len += c.len_utf8();
        } else {
            break;
        }
    }
    // A trailing dot belongs to the sentence, not to the token.
    let body = rest[..len].trim_end_matches('.');
    let dots = body.matches('.').count();
    (body.len() >= shape.min_body && dots >= shape.min_dots).then_some(body.len())
}

/// Replace every match of the published credential shapes.
fn scrub_shapes(text: &str, withheld: &mut usize) -> String {
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    'outer: while i < text.len() {
        if text.is_char_boundary(i) {
            for shape in SHAPES {
                if text[i..].starts_with(shape.prefix) {
                    let after = i + shape.prefix.len();
                    if let Some(len) = body_len(&text[after..], shape) {
                        let matched = &text[after..after + len];
                        out.push_str(shape.prefix);
                        out.push_str(&token(matched));
                        *withheld += 1;
                        i = after + len;
                        continue 'outer;
                    }
                }
            }
        }
        let c = text[i..].chars().next().unwrap_or('\0');
        out.push(c);
        i += c.len_utf8();
    }
    out
}

/// Replace a PEM private key block, header and body alike, by one token.
///
/// A key is the one secret whose shape spans lines, so the line scanner above
/// cannot see it. A PUBLIC key block is left alone: it is not a secret, and
/// withholding it would hide a diagnostic for nothing.
fn scrub_pem(text: &str, withheld: &mut usize) -> String {
    const BEGIN: &str = "-----BEGIN ";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(BEGIN) {
        let header_end = match rest[start..].find('\n') {
            Some(n) => start + n,
            None => rest.len(),
        };
        let header = &rest[start..header_end];
        if !header.contains("PRIVATE KEY") {
            out.push_str(&rest[..header_end.min(rest.len())]);
            rest = &rest[header_end.min(rest.len())..];
            continue;
        }
        // Through the matching END line, or to the end of the text when the log
        // was truncated mid-key — a half key is still key material.
        let end = rest[start..]
            .find("-----END ")
            .and_then(|e| rest[start + e..].find('\n').map(|n| start + e + n))
            .unwrap_or(rest.len());
        out.push_str(&rest[..start]);
        out.push_str(&token(&rest[start..end]));
        *withheld += 1;
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// Scrub log text: the published shapes, then this container's own env values.
///
/// `own_values` are the VALUES of the container's `env`, as the record holds
/// them — the caller reads the record, this does not.
pub fn logs(text: &str, own_values: &[String]) -> Scrubbed {
    let mut withheld = 0;
    let text = scrub_pem(text, &mut withheld);
    let mut text = scrub_shapes(&text, &mut withheld);

    // Longest first: a value that contains another must be replaced as a whole,
    // or the shorter one rewrites its middle and the longer never matches.
    let mut values: Vec<&String> = own_values
        .iter()
        .filter(|v| v.len() >= MIN_OWN_VALUE)
        .collect();
    values.sort_unstable_by_key(|v| std::cmp::Reverse(v.len()));
    for value in values {
        if text.contains(value.as_str()) {
            let hits = text.matches(value.as_str()).count();
            text = text.replace(value.as_str(), &token(value));
            withheld += hits;
        }
    }

    Scrubbed { text, withheld }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_env(text: &str) -> Scrubbed {
        logs(text, &[])
    }

    #[test]
    fn an_aws_key_and_a_github_token_are_withheld_and_the_line_still_reads() {
        let out = no_env("boot: key=AKIAIOSFODNN7EXAMPLE token=ghp_1234567890abcdefghijABCD ok");
        assert!(!out.text.contains("AKIAIOSFODNN7EXAMPLE"), "{}", out.text);
        assert!(
            !out.text.contains("1234567890abcdefghijABCD"),
            "{}",
            out.text
        );
        // The prefix stays, so the reader still knows WHICH kind of credential
        // the app logged — which is often the whole finding.
        assert!(out.text.contains("AKIA<redacted:sha256:"), "{}", out.text);
        assert!(out.text.contains("ghp_<redacted:sha256:"), "{}", out.text);
        assert!(out.text.starts_with("boot: key="), "{}", out.text);
        assert!(out.text.ends_with(" ok"), "{}", out.text);
        assert_eq!(out.withheld, 2);
    }

    #[test]
    fn a_jwt_is_withheld_and_a_short_eyj_word_is_not() {
        let jwt =
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dBjftJeZ4CVPmB92K";
        let out = no_env(&format!("auth ok: {jwt}"));
        assert!(!out.text.contains("dBjftJeZ4CVPmB92K"), "{}", out.text);
        assert_eq!(out.withheld, 1);
        // Not every `eyJ` is a token: two dots and 30 characters are required,
        // so an ordinary word starting with those letters survives.
        let plain = no_env("eyJshort and eyJ");
        assert_eq!(plain.withheld, 0, "{}", plain.text);
        assert_eq!(plain.text, "eyJshort and eyJ");
    }

    #[test]
    fn a_bearer_header_loses_its_credential_and_keeps_its_name() {
        let out = no_env("GET /x\nauthorization: Bearer abcdef0123456789\n200");
        assert!(!out.text.contains("abcdef0123456789"));
        assert!(
            out.text.contains("Bearer <redacted:sha256:"),
            "{}",
            out.text
        );
        assert!(out.text.contains("200"));
        assert_eq!(out.withheld, 1);
    }

    #[test]
    fn a_private_key_block_goes_whole_and_a_public_one_stays() {
        let text = "start\n-----BEGIN RSA PRIVATE KEY-----\nMIIEow==\nAAAA\n-----END RSA PRIVATE KEY-----\nend";
        let out = no_env(text);
        assert!(!out.text.contains("MIIEow=="), "{}", out.text);
        assert!(!out.text.contains("PRIVATE KEY"), "{}", out.text);
        assert!(
            out.text.starts_with("start\n") && out.text.ends_with("end"),
            "{}",
            out.text
        );
        assert_eq!(out.withheld, 1);

        let pubkey = "-----BEGIN PUBLIC KEY-----\nMIIBIjAN\n-----END PUBLIC KEY-----";
        let kept = no_env(pubkey);
        assert_eq!(kept.withheld, 0);
        assert_eq!(kept.text, pubkey);
    }

    #[test]
    fn a_key_truncated_by_the_log_is_still_withheld() {
        // A `--tail` can cut a key in half, and half a key is still key material.
        let out = no_env("...\n-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXk");
        assert!(!out.text.contains("b3BlbnNzaC1rZXk"), "{}", out.text);
        assert_eq!(out.withheld, 1);
    }

    #[test]
    fn the_containers_own_value_is_withheld_where_no_shape_would_have_seen_it() {
        // The whole point of the second pass: `hunter2-secret` matches no
        // published shape, and a generic scrubber walks straight past it.
        let own = vec!["hunter2-secret".to_string()];
        let out = logs(
            "connecting to postgres://app:hunter2-secret@db:5432/app",
            &own,
        );
        assert!(!out.text.contains("hunter2-secret"), "{}", out.text);
        assert!(out.text.contains("postgres://app:"), "{}", out.text);
        assert!(out.text.contains("@db:5432/app"), "{}", out.text);
        assert_eq!(out.withheld, 1);
    }

    #[test]
    fn every_occurrence_of_an_own_value_is_counted_and_withheld() {
        let own = vec!["hunter2-secret".to_string()];
        let out = logs("retry 1: hunter2-secret\nretry 2: hunter2-secret\n", &own);
        assert!(!out.text.contains("hunter2-secret"));
        assert_eq!(out.withheld, 2);
    }

    #[test]
    fn a_short_env_value_does_not_shred_the_log() {
        // `LANG=C`, `PORT=8080`, `RUNNING_UNDER_SYSTEMD=true`: scrubbing these
        // would turn every `C`, `8080` and `true` in the text into a token.
        let own = vec!["C".into(), "8080".into(), "true".into(), "/app".into()];
        let out = logs("listening on 8080, locale C, debug=true, cwd=/app", &own);
        assert_eq!(out.withheld, 0);
        assert_eq!(
            out.text,
            "listening on 8080, locale C, debug=true, cwd=/app"
        );
    }

    #[test]
    fn a_value_that_contains_another_is_replaced_whole() {
        // Shortest-first would rewrite the middle of the longer value, leaving
        // its head and tail in the log and never matching it again.
        let own = vec![
            "secret-password".to_string(),
            "secret-password-extended".to_string(),
        ];
        let out = logs("v=secret-password-extended", &own);
        assert!(!out.text.contains("secret-password"), "{}", out.text);
        assert_eq!(out.withheld, 1);
    }

    #[test]
    fn text_with_nothing_to_withhold_comes_back_byte_for_byte() {
        let text = "2026-12-13 19:00:00 INFO ready in 0.4s\nserving on :8080\n";
        let out = logs(text, &["0.4s".into()]);
        assert_eq!(out.text, text);
        assert_eq!(out.withheld, 0);
    }

    #[test]
    fn non_ascii_log_text_survives_the_scan() {
        // The scanner walks bytes; a multi-byte character must not be split.
        let text = "ligação estabelecida — 2 ocorrências\n";
        let out = logs(text, &[]);
        assert_eq!(out.text, text);
        assert_eq!(out.withheld, 0);
    }
}
