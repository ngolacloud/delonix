//! What an image declares, and the values it is written in: its name, a duration.

use delonix_model::{Error, Result};

/// What an image's config declares and the image record has no field for.
///
/// Read from the config blob and not from the record, so an image pulled before
/// this existed answers too.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Declared {
    pub labels: std::collections::BTreeMap<String, String>,
    pub volumes: std::collections::BTreeSet<String>,
    /// `STOPSIGNAL`, verbatim (`SIGQUIT`, `QUIT` or `3`).
    pub stop_signal: Option<String>,
    /// `Interval`, `Timeout`, `StartPeriod` (nanoseconds) and `Retries` of the
    /// `HEALTHCHECK`. `None` when it declares no health check of its own.
    pub health_options: Option<serde_json::Map<String, serde_json::Value>>,
}

impl Declared {
    pub fn from_config_blob(bytes: &[u8]) -> Self {
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(bytes) else {
            return Self::default();
        };
        let c = &v["config"];
        Self {
            labels: c["Labels"]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                .collect(),
            volumes: c["Volumes"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(k, _)| k.clone())
                .collect(),
            stop_signal: c["StopSignal"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(String::from),
            health_options: c["Healthcheck"].as_object().map(|h| {
                h.iter()
                    .filter(|(k, _)| *k != "Test")
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect()
            }),
        }
    }

    /// Adds what a stage declares over what its base did: a label or a volume
    /// joins the base's, a stop signal and a health check replace them.
    pub fn extend(&mut self, own: &Self) {
        self.labels.extend(own.labels.clone());
        self.volumes.extend(own.volumes.clone());
        self.stop_signal = own.stop_signal.clone().or(self.stop_signal.take());
        self.health_options = own.health_options.clone().or(self.health_options.take());
    }

    /// Writes the fields into the `config` object of an image config.
    pub fn write_into(&self, config: &mut serde_json::Value) {
        if !self.labels.is_empty() {
            config["Labels"] = serde_json::json!(self.labels);
        }
        if !self.volumes.is_empty() {
            config["Volumes"] = self
                .volumes
                .iter()
                .map(|v| (v.clone(), serde_json::json!({})))
                .collect::<serde_json::Map<_, _>>()
                .into();
        }
        if let Some(s) = &self.stop_signal {
            config["StopSignal"] = serde_json::json!(s);
        }
        if let (Some(options), Some(h)) =
            (&self.health_options, config["Healthcheck"].as_object_mut())
        {
            h.extend(options.clone());
        }
    }
}

/// What an image's config says about how it was built.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Built {
    /// When, in seconds since the epoch. `None` when the config has no date.
    pub created_unix: Option<u64>,
    /// One entry per build step, oldest first: the command, and whether it
    /// produced a layer.
    pub steps: Vec<(String, bool)>,
}

impl Built {
    pub fn from_config_blob(bytes: &[u8]) -> Self {
        let config: serde_json::Value = serde_json::from_slice(bytes).unwrap_or_default();
        let steps = config["history"].as_array().into_iter().flatten().map(|h| {
            let by = h["created_by"].as_str().unwrap_or_default();
            (by.to_string(), h["empty_layer"] != true)
        });
        Built {
            created_unix: config["created"].as_str().and_then(unix_of_rfc3339),
            steps: steps.collect(),
        }
    }
}

/// Seconds since the epoch of a UTC `2026-12-31T23:59:59…Z`.
fn unix_of_rfc3339(text: &str) -> Option<u64> {
    let (date, time) = text.split_once('T')?;
    let numbers =
        |s: &str, sep: char| -> Option<Vec<i64>> { s.split(sep).map(|n| n.parse().ok()).collect() };
    let [y, m, d] = numbers(date, '-')?.try_into().ok()?;
    let [h, min, s]: [i64; 3] = numbers(time.get(..8)?, ':')?.try_into().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    // Howard Hinnant's days_from_civil.
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86_400 + h * 3600 + min * 60 + s).ok()
}

/// Whether `reference` follows the OCI grammar for `[host[:port]/]path[:tag][@digest]`.
/// PURE.
pub fn check_reference(reference: &str) -> Result<()> {
    let refuse = |why: &str| {
        Err(Error::Invalid(format!(
            "'{reference}' is not an image name: {why}"
        )))
    };
    let (rest, digest) = match reference.split_once('@') {
        Some((r, d)) => (r, Some(d)),
        None => (reference, None),
    };
    let (name, tag) = match rest.rsplit_once(':') {
        Some((n, t)) if !t.contains('/') => (n, Some(t)),
        _ => (rest, None),
    };
    let path = match name.split_once('/') {
        Some((host, path)) if host == "localhost" || host.contains(['.', ':']) => {
            let (h, port) = host.split_once(':').unwrap_or((host, "0"));
            let name_ok = !h.is_empty()
                && h.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.');
            if !name_ok || port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                return refuse("the registry is a host name and an optional port");
            }
            path
        }
        _ => name,
    };
    let component = |c: &str| {
        let alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
        let bytes = c.as_bytes();
        let ends =
            bytes.first().is_some_and(|b| alnum(*b)) && bytes.last().is_some_and(|b| alnum(*b));
        // Between letters and digits: one `.`, one or two `_`, or any number of `-`.
        let separators = c
            .split(|ch: char| ch.is_ascii_lowercase() || ch.is_ascii_digit())
            .all(|s| matches!(s, "" | "." | "_" | "__") || s.bytes().all(|b| b == b'-'));
        ends && separators
    };
    if !path.split('/').all(component) {
        return refuse(
            "a name has lowercase letters, digits and single separators (`.`, `_`, `-`), and `/` between its parts",
        );
    }
    if let Some(t) = tag {
        let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
        if t.len() > 128
            || !t.bytes().next().is_some_and(word)
            || !t.bytes().all(|b| word(b) || b == b'.' || b == b'-')
        {
            return refuse(
                "a tag has up to 128 letters, digits, `_`, `.` and `-`, and does not start with `.` or `-`",
            );
        }
    }
    if let Some(d) = digest {
        let ok = d.split_once(':').is_some_and(|(algo, hex)| {
            !algo.is_empty() && hex.len() >= 32 && hex.bytes().all(|b| b.is_ascii_hexdigit())
        });
        if !ok {
            return refuse("a digest is `sha256:` and 64 hexadecimal digits");
        }
    }
    Ok(())
}

/// A Go duration (`1m30s`, `500ms`, `1.5s`) in nanoseconds. PURE.
pub fn duration_nanos(text: &str) -> Option<u64> {
    let mut rest = text;
    let mut total = 0.0;
    while !rest.is_empty() {
        let digits = rest.find(|c: char| !c.is_ascii_digit() && c != '.')?;
        let n: f64 = rest[..digits].parse().ok()?;
        let after = &rest[digits..];
        let unit = after
            .find(|c: char| c.is_ascii_digit())
            .unwrap_or(after.len());
        total += n * match &after[..unit] {
            "ns" => 1.0,
            "us" | "µs" => 1e3,
            "ms" => 1e6,
            "s" => 1e9,
            "m" => 60e9,
            "h" => 3600e9,
            _ => return None,
        };
        rest = &after[unit..];
    }
    (!text.is_empty() && total < u64::MAX as f64).then_some(total as u64)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_reference_follows_the_oci_grammar() {
        let pin = format!("nginx:1.27@sha256:{}", "a".repeat(64));
        for good in [
            "busybox",
            "busybox:1.36",
            "library/nginx:1.27-alpine",
            "localhost:5000/a/b__c-d.e:V1_x",
            "ghcr.io/org/app--x:latest",
            "My-Host.example:443/app",
            "127.0.0.1:5000/app",
            pin.as_str(),
        ] {
            assert!(super::check_reference(good).is_ok(), "{good}");
        }
        let long = format!("a:{}", "t".repeat(129));
        for bad in [
            "",
            "UPPER Case:bad tag!",
            "Bad X",
            "BAD",
            "a//b",
            "-a",
            "a_",
            "a..b",
            "a___b",
            "a:",
            "a:.x",
            "a:b+c",
            "host:port/app",
            "a@sha256:zz",
            long.as_str(),
        ] {
            assert!(super::check_reference(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_config_says_when_and_how_the_image_was_built() {
        let blob = br#"{"created":"2026-12-31T23:59:59.5Z","history":[
            {"created_by":"COPY a b"},{"created_by":"CMD x","empty_layer":true}]}"#;
        let built = super::Built::from_config_blob(blob);
        assert_eq!(built.created_unix, Some(1_798_761_599));
        assert_eq!(
            built.steps,
            [("COPY a b".to_string(), true), ("CMD x".into(), false)]
        );
        assert_eq!(super::unix_of_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        for none in ["", "0001-01-01T00:00:00Z", "2026-13-01T00:00:00Z", "x"] {
            assert_eq!(super::unix_of_rfc3339(none), None, "{none:?}");
        }
    }

    #[test]
    fn a_go_duration_is_read_and_a_bare_number_is_not() {
        assert_eq!(super::duration_nanos("1m30s"), Some(90_000_000_000));
        assert_eq!(super::duration_nanos("1.5s"), Some(1_500_000_000));
        assert_eq!(super::duration_nanos("500ms"), Some(500_000_000));
        for bad in ["", "5", "s", "5x"] {
            assert_eq!(super::duration_nanos(bad), None, "{bad:?}");
        }
    }
}
