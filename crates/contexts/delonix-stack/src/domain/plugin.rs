//! Plugin documents (ADR-0159): the pure half — what a plugin and an index may
//! say, and whether a `spec` fits the schema a plugin declares.
//!
//! A plugin is DATA. Nothing here runs it, and the schema language is a closed
//! subset on purpose: a keyword this module does not check refuses the plugin,
//! because a constraint that looks declared and is not enforced is worse than
//! one that is missing.
//!
//! Every reason is an English sentence; the CLI wraps it with the plugin's name
//! and where it came from.

use serde::Deserialize;
use serde_json::{Map, Value};

/// The only document and index format this engine reads.
pub const FORMAT_VERSION: u64 = 1;
/// The most bytes a plugin document or an index may have.
pub const MAX_BYTES: usize = 256 * 1024;
/// The most levels a schema may nest.
const MAX_SCHEMA_DEPTH: usize = 16;
/// The most Kinds one plugin may declare.
const MAX_KINDS: usize = 32;

/// A plugin, as its author publishes it.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginDocument {
    /// Always [`FORMAT_VERSION`]; checked before anything else is read.
    pub format_version: u64,
    /// The short name `plugin install` takes.
    pub name: String,
    /// `X.Y.Z`.
    pub version: String,
    /// One line about it.
    #[serde(default)]
    pub description: String,
    /// The engine versions it accepts.
    pub engine: EngineRange,
    /// The Kinds it teaches. One in several versions appears once per version,
    /// and the first is the one `explain` shows.
    pub kinds: Vec<PluginKind>,
}

/// `min <= engine < before`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngineRange {
    /// The first engine version that may load it.
    pub min: String,
    /// The first engine version that may not.
    #[serde(default)]
    pub before: Option<String>,
}

/// One Kind a plugin declares.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginKind {
    /// `<group>/<version>`, the group outside `delonix.io`.
    pub api_version: String,
    /// `CamelCase`.
    pub kind: String,
    /// Lowercase.
    pub plural: String,
    /// Lowercase abbreviations.
    #[serde(default)]
    pub short_names: Vec<String>,
    /// The schema of `spec`.
    pub schema: Value,
}

impl PluginKind {
    /// Every name that reaches this Kind.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        [self.kind.as_str(), self.plural.as_str()]
            .into_iter()
            .chain(self.short_names.iter().map(String::as_str))
    }

    /// The same Kind, whatever the version: its group and every name are equal.
    /// Anything less would be two Kinds answering to one name.
    fn is_another_version_of(&self, other: &PluginKind) -> bool {
        foreign_group(&self.api_version) == foreign_group(&other.api_version)
            && self.names().eq(other.names())
    }

    /// Whether `token` is one of them, in any case.
    pub fn answers_to(&self, token: &str) -> bool {
        self.names().any(|n| n.eq_ignore_ascii_case(token))
    }
}

/// A list of plugins an operator chose to trust the key of.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginIndex {
    /// Always [`FORMAT_VERSION`].
    pub format_version: u64,
    /// The plugins it lists.
    pub plugins: Vec<IndexEntry>,
}

/// One plugin of an index.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexEntry {
    /// The short name.
    pub name: String,
    /// Its published versions, in any order.
    pub versions: Vec<IndexVersion>,
}

/// One published version.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexVersion {
    /// `X.Y.Z`.
    pub version: String,
    /// The document's file name, next to the index.
    pub document: String,
    /// `sha256:<hex>` of the document.
    pub digest: String,
    /// Base64 of the ECDSA P-256 signature over the document.
    pub signature: String,
}

/// `X.Y.Z` as numbers, so versions compare. No pre-release and no build part.
pub fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    let mut parts = text.split('.').map(|p| {
        let digits = !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
        digits.then(|| p.parse::<u64>().ok()).flatten()
    });
    let version = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(version)
}

/// The group of `apiVersion` when it is not the engine's: a DNS name outside
/// `delonix.io`. `None` for the engine's own groups and for a version with no
/// dotted group (`apps/v1`), which no plugin can declare.
pub fn foreign_group(api_version: &str) -> Option<&str> {
    let (group, _) = api_version.split_once('/')?;
    let lower = group.to_ascii_lowercase();
    let engine = lower == "delonix.io" || lower.ends_with(".delonix.io");
    (group.contains('.') && !engine).then_some(group)
}

/// Where an index in an OCI registry is: `oci://<registry>/<path>`, returned
/// without the scheme. The plugin `x` is the repository `<path>/x`, and each
/// version is a tag. A tag or a digest in the address is refused, because the
/// version is what chooses it.
pub fn oci_index(location: &str) -> Option<&str> {
    let base = location.strip_prefix("oci://")?;
    let (host, path) = base.split_once('/')?;
    let part = |p: &str| {
        !p.is_empty()
            && p.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
            && p.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
            })
    };
    let (name, port) = host.split_once(':').unwrap_or((host, "1"));
    let port_ok = port.parse::<u16>().is_ok_and(|p| p > 0);
    (part(name) && port_ok && path.split('/').all(part)).then_some(base)
}

/// A lowercase DNS label: what a plugin and an index are named with.
pub fn valid_label(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && !name.starts_with('-')
        && !name.ends_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn valid_api_version(api_version: &str) -> bool {
    let Some((group, version)) = api_version.split_once('/') else {
        return false;
    };
    let version_ok = version.strip_prefix('v').is_some_and(|v| {
        v.starts_with(|c: char| c.is_ascii_digit())
            && v.len() <= 32
            && v.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    });
    version_ok
        && group.len() <= 253
        && group.split('.').all(valid_label)
        && foreign_group(api_version).is_some()
}

/// Text that reaches a terminal: no control character, and none of the ones
/// that reorder what is printed.
fn printable(text: &str) -> bool {
    !text.chars().any(|c| {
        c.is_control() || matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    })
}

/// The bytes as JSON of format [`FORMAT_VERSION`]. The version is read before
/// the fields, so a newer format says so instead of naming its first new field.
fn read_format(bytes: &[u8]) -> Result<Value, String> {
    if bytes.len() > MAX_BYTES {
        return Err(format!(
            "it has {} bytes, and at most {MAX_BYTES} are read",
            bytes.len()
        ));
    }
    let value: Value =
        serde_json::from_slice(bytes).map_err(|e| format!("it is not valid JSON: {e}"))?;
    match value.get("formatVersion").and_then(Value::as_u64) {
        Some(FORMAT_VERSION) => Ok(value),
        Some(other) => Err(format!(
            "it uses format {other}, and this engine reads format {FORMAT_VERSION}"
        )),
        None => Err("it has no `formatVersion`".into()),
    }
}

impl PluginDocument {
    /// Reads and checks a document. Whether its names are free, and whether
    /// this engine is one it accepts, are the caller's questions.
    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        let doc: PluginDocument =
            serde_json::from_value(read_format(bytes)?).map_err(|e| e.to_string())?;
        if !valid_label(&doc.name) {
            return Err(format!(
                "`name` {:?} is not a lowercase name (letters, digits and `-`)",
                doc.name
            ));
        }
        if !printable(&doc.description) {
            return Err("`description` has control characters".into());
        }
        for (field, text) in [
            ("version", Some(&doc.version)),
            ("engine.min", Some(&doc.engine.min)),
            ("engine.before", doc.engine.before.as_ref()),
        ] {
            if text.is_some_and(|t| parse_version(t).is_none()) {
                return Err(format!("`{field}` is not a version of the form X.Y.Z"));
            }
        }
        let before = doc.engine.before.as_deref().and_then(parse_version);
        if before.is_some_and(|b| Some(b) <= parse_version(&doc.engine.min)) {
            return Err("no engine version fits: `engine.before` is not after `engine.min`".into());
        }
        if doc.kinds.is_empty() || doc.kinds.len() > MAX_KINDS {
            return Err(format!("it must declare between 1 and {MAX_KINDS} Kinds"));
        }
        for (i, kind) in doc.kinds.iter().enumerate() {
            kind.check()?;
            let earlier = &doc.kinds[..i];
            if earlier.iter().any(|k| k.is_another_version_of(kind)) {
                if earlier
                    .iter()
                    .any(|k| k.kind == kind.kind && k.api_version == kind.api_version)
                {
                    return Err(format!(
                        "{} {} is declared twice",
                        kind.api_version, kind.kind
                    ));
                }
                continue;
            }
            let mut seen: Vec<&str> = earlier.iter().flat_map(PluginKind::names).collect();
            for name in kind.names() {
                if seen.iter().any(|s| s.eq_ignore_ascii_case(name)) {
                    return Err(format!(
                        "the name `{name}` is declared twice (one Kind may have several versions: same group, same names)"
                    ));
                }
                seen.push(name);
            }
        }
        Ok(doc)
    }

    /// Whether an engine of this version may load it.
    pub fn accepts_engine(&self, engine: &str) -> bool {
        let Some(engine) = parse_version(engine) else {
            return false;
        };
        parse_version(&self.engine.min).is_some_and(|min| min <= engine)
            && self
                .engine
                .before
                .as_deref()
                .is_none_or(|b| parse_version(b).is_some_and(|before| engine < before))
    }

    /// `>= 0.3.0, < 1.0.0`, for a message.
    pub fn engine_range(&self) -> String {
        match &self.engine.before {
            Some(before) => format!(">= {}, < {before}", self.engine.min),
            None => format!(">= {}", self.engine.min),
        }
    }
}

impl PluginKind {
    fn check(&self) -> Result<(), String> {
        let kind = &self.kind;
        let camel = kind.starts_with(|c: char| c.is_ascii_uppercase())
            && kind.len() <= 63
            && kind.bytes().all(|b| b.is_ascii_alphanumeric());
        if !camel {
            return Err(format!("`kind` {kind:?} is not a CamelCase name"));
        }
        if !valid_api_version(&self.api_version) {
            return Err(format!(
                "{kind}: `apiVersion` {:?} is not `<domain>/<version>` with a domain outside delonix.io",
                self.api_version
            ));
        }
        for name in std::iter::once(&self.plural).chain(&self.short_names) {
            if !valid_label(name) {
                return Err(format!("{kind}: {name:?} is not a lowercase name"));
            }
        }
        check_schema(&self.schema, "spec", 0).map_err(|e| format!("{kind}: {e}"))?;
        if self.schema.get("properties").is_none() {
            return Err(format!("{kind}: the schema of `spec` declares no fields"));
        }
        Ok(())
    }
}

/// Refuses a schema that says anything [`validate`] would not check.
fn check_schema(schema: &Value, path: &str, depth: usize) -> Result<(), String> {
    if depth > MAX_SCHEMA_DEPTH {
        return Err(format!(
            "the schema of `{path}` nests more than {MAX_SCHEMA_DEPTH} levels"
        ));
    }
    let bad = |why: String| Err(format!("the schema of `{path}` {why}"));
    let Some(map) = schema.as_object() else {
        return bad("is not an object".into());
    };
    let kind = map.get("type").and_then(Value::as_str).unwrap_or_default();
    let own: &[&str] = match kind {
        "object" => &["properties", "required", "additionalProperties"],
        "array" => &["items", "minItems", "maxItems"],
        "string" => &["enum", "minLength", "maxLength"],
        "integer" | "number" => &["enum", "minimum", "maximum"],
        "boolean" => &[],
        _ => {
            return bad("needs a `type`: object, array, string, integer, number or boolean".into())
        }
    };
    for (key, value) in map {
        let known = key == "type" || key == "description" || own.contains(&key.as_str());
        if !known {
            return bad(format!(
                "uses `{key}`, which this engine does not check on type {kind}"
            ));
        }
        let well_formed = match key.as_str() {
            "description" => value.as_str().is_some_and(printable),
            "properties" => value
                .as_object()
                .is_some_and(|p| p.keys().all(|k| !k.is_empty() && printable(k))),
            "required" => value
                .as_array()
                .is_some_and(|names| names.iter().all(Value::is_string)),
            "additionalProperties" => value.is_object() || value == &Value::Bool(false),
            "enum" => value.as_array().is_some_and(|options| {
                !options.is_empty()
                    && options
                        .iter()
                        .all(|o| has_type(o, kind) && o.as_str().is_none_or(printable))
            }),
            "minLength" | "maxLength" | "minItems" | "maxItems" => value.is_u64(),
            "minimum" | "maximum" => value.is_number(),
            _ => true,
        };
        if !well_formed {
            return bad(format!("has an invalid `{key}`"));
        }
    }
    // A schema nothing can satisfy would install, and then refuse every manifest
    // of whoever uses the plugin. The author is the one who can fix it.
    for (min, max) in [
        ("minimum", "maximum"),
        ("minLength", "maxLength"),
        ("minItems", "maxItems"),
    ] {
        let edge = |key: &str| map.get(key).and_then(Value::as_f64);
        if edge(min).zip(edge(max)).is_some_and(|(a, b)| a > b) {
            return bad(format!("accepts nothing: `{min}` is above `{max}`"));
        }
    }
    match kind {
        "object" => {
            let declared = map.get("properties").and_then(Value::as_object);
            let is_map = map
                .get("additionalProperties")
                .is_some_and(Value::is_object);
            if !is_map && declared.is_none_or(Map::is_empty) {
                return bad(
                    "declares no fields, so every field would be refused: it needs `properties`, or `additionalProperties` for a map".into(),
                );
            }
            let undeclared = map
                .get("required")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .find(|n| !declared.is_some_and(|d| d.contains_key(*n)));
            if let Some(name) = undeclared {
                return bad(format!("requires `{name}`, which it does not declare"));
            }
            for (name, sub) in map
                .get("properties")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
            {
                check_schema(sub, &format!("{path}.{name}"), depth + 1)?;
            }
            if let Some(sub) = map.get("additionalProperties").filter(|v| v.is_object()) {
                check_schema(sub, &format!("{path}.*"), depth + 1)?;
            }
        }
        "array" => match map.get("items") {
            Some(items) => check_schema(items, &format!("{path}[]"), depth + 1)?,
            None => return bad("has no `items`".into()),
        },
        _ => {}
    }
    Ok(())
}

fn has_type(value: &Value, kind: &str) -> bool {
    match kind {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        _ => false,
    }
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "nothing",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "a list",
        Value::Object(_) => "an object",
    }
}

/// Everything in `spec` that does not fit `schema`, each as `<path>: <why>`.
/// Empty means it fits. `schema` is one [`PluginDocument::parse`] accepted.
pub fn validate(schema: &Value, spec: &Value) -> Vec<String> {
    let mut problems = Vec::new();
    // A document with no `spec` is one with no fields, so that what is missing
    // gets named.
    let empty = Value::Object(Map::new());
    let spec = if spec.is_null() { &empty } else { spec };
    walk(schema, spec, "spec", &mut problems);
    problems
}

fn walk(schema: &Value, value: &Value, path: &str, problems: &mut Vec<String>) {
    let kind = schema
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !has_type(value, kind) {
        problems.push(format!(
            "{path}: expected {kind}, found {}",
            type_name(value)
        ));
        return;
    }
    let limit = |key: &str| schema.get(key).and_then(Value::as_u64);
    match value {
        Value::Object(fields) => {
            let declared = schema.get("properties").and_then(Value::as_object);
            let rest = schema.get("additionalProperties").filter(|v| v.is_object());
            for (name, field) in fields {
                match declared.and_then(|d| d.get(name)).or(rest) {
                    Some(sub) => walk(sub, field, &format!("{path}.{name}"), problems),
                    None => {
                        let accepted: Vec<&str> = declared
                            .into_iter()
                            .flat_map(|d| d.keys().map(String::as_str))
                            .collect();
                        problems.push(format!(
                            "{path}.{name}: unknown field (accepted here: {})",
                            accepted.join(", ")
                        ));
                    }
                }
            }
            for name in schema
                .get("required")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                if !fields.contains_key(name) {
                    problems.push(format!("{path}.{name}: required, and missing"));
                }
            }
        }
        Value::Array(items) => {
            bounds(
                items.len() as u64,
                limit("minItems"),
                limit("maxItems"),
                "items",
                path,
                problems,
            );
            if let Some(sub) = schema.get("items") {
                for (i, item) in items.iter().enumerate() {
                    walk(sub, item, &format!("{path}[{i}]"), problems);
                }
            }
        }
        Value::String(text) => bounds(
            text.chars().count() as u64,
            limit("minLength"),
            limit("maxLength"),
            "characters",
            path,
            problems,
        ),
        Value::Number(number) => {
            let edge = |key: &str| schema.get(key).and_then(Value::as_f64);
            let n = number.as_f64().unwrap_or(f64::NAN);
            // Written so that a number that cannot be compared is refused.
            if edge("minimum")
                .is_some_and(|min| !matches!(n.partial_cmp(&min), Some(o) if o.is_ge()))
                || edge("maximum")
                    .is_some_and(|max| !matches!(n.partial_cmp(&max), Some(o) if o.is_le()))
            {
                problems.push(format!("{path}: {number} is out of range"));
            }
        }
        Value::Null | Value::Bool(_) => {}
    }
    if let Some(options) = schema.get("enum").and_then(Value::as_array) {
        if !options.contains(value) {
            let accepted: Vec<String> = options.iter().map(Value::to_string).collect();
            problems.push(format!(
                "{path}: {value} is not one of {}",
                accepted.join(", ")
            ));
        }
    }
}

fn bounds(
    n: u64,
    min: Option<u64>,
    max: Option<u64>,
    unit: &str,
    path: &str,
    problems: &mut Vec<String>,
) {
    if let Some(min) = min.filter(|m| n < *m) {
        problems.push(format!("{path}: {n} {unit}, at least {min} needed"));
    }
    if let Some(max) = max.filter(|m| n > *m) {
        problems.push(format!("{path}: {n} {unit}, at most {max} allowed"));
    }
}

impl PluginIndex {
    /// Reads and checks an index.
    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        let index: PluginIndex =
            serde_json::from_value(read_format(bytes)?).map_err(|e| e.to_string())?;
        let mut names: Vec<&str> = Vec::new();
        for entry in &index.plugins {
            let name = &entry.name;
            if !valid_label(name) {
                return Err(format!("the plugin name {name:?} is not a lowercase name"));
            }
            if names.contains(&name.as_str()) {
                return Err(format!("the plugin `{name}` is listed twice"));
            }
            names.push(name);
            if entry.versions.is_empty() {
                return Err(format!("the plugin `{name}` has no versions"));
            }
            let mut versions = Vec::new();
            for v in &entry.versions {
                let Some(number) = parse_version(&v.version) else {
                    return Err(format!(
                        "{name}: {:?} is not a version of the form X.Y.Z",
                        v.version
                    ));
                };
                if versions.contains(&number) {
                    return Err(format!("{name}: version {} is listed twice", v.version));
                }
                versions.push(number);
                // A bare file name: it is joined to where the index is, and must
                // not be able to leave there.
                let bare = !v.document.starts_with('.')
                    && !v.document.is_empty()
                    && v.document
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
                if !bare {
                    return Err(format!(
                        "{name}: `document` {:?} is not a plain file name",
                        v.document
                    ));
                }
                let digest_ok = v.digest.strip_prefix("sha256:").is_some_and(|h| {
                    h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                });
                if !digest_ok {
                    return Err(format!("{name}: `digest` is not sha256:<64 hex digits>"));
                }
            }
        }
        Ok(index)
    }

    /// The version asked for, or the highest one.
    pub fn pick(&self, name: &str, version: Option<&str>) -> Option<&IndexVersion> {
        let entry = self.plugins.iter().find(|p| p.name == name)?;
        match version {
            Some(v) => entry.versions.iter().find(|e| e.version == v),
            None => entry
                .versions
                .iter()
                .max_by_key(|e| parse_version(&e.version)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn plugin() -> Value {
        json!({
            "formatVersion": 1, "name": "acme", "version": "1.2.0",
            "engine": { "min": "0.3.0", "before": "1.0.0" },
            "kinds": [{
                "apiVersion": "acme.example/v1", "kind": "Widget", "plural": "widgets",
                "shortNames": ["wd"],
                "schema": {
                    "type": "object",
                    "required": ["size"],
                    "properties": {
                        "size": { "type": "string", "enum": ["small", "large"] },
                        "count": { "type": "integer", "minimum": 1, "maximum": 3 },
                        "tags": { "type": "array", "minItems": 1, "items": { "type": "string", "maxLength": 3 } },
                        "links": { "type": "object", "additionalProperties": { "type": "string" } },
                        "on": { "type": "boolean" }
                    }
                }
            }]
        })
    }

    fn parse(v: &Value) -> Result<PluginDocument, String> {
        PluginDocument::parse(v.to_string().as_bytes())
    }

    fn with(pointer: &str, value: Value) -> Value {
        let mut doc = plugin();
        let (parent, key) = pointer.rsplit_once('/').unwrap();
        doc.pointer_mut(parent)
            .and_then(Value::as_object_mut)
            .unwrap()
            .insert(key.into(), value);
        doc
    }

    #[test]
    fn a_good_document_is_read() {
        let doc = parse(&plugin()).unwrap();
        assert!(doc.kinds[0].answers_to("WIDGET") && doc.kinds[0].answers_to("wd"));
        assert!(!doc.kinds[0].answers_to("w"));
    }

    #[test]
    fn a_document_that_says_what_the_engine_cannot_honour_is_refused() {
        for (pointer, value, says) in [
            ("/formatVersion", json!(2), "format 2"),
            ("/hooks", json!({}), "hooks"),
            ("/name", json!("../acme"), "lowercase name"),
            ("/version", json!("1.2"), "X.Y.Z"),
            ("/version", json!("1.2.0-rc1"), "X.Y.Z"),
            ("/engine/min", json!("+1.0.0"), "X.Y.Z"),
            ("/description", json!("\u{1b}[2J"), "control characters"),
            ("/kinds", json!([]), "between 1"),
            (
                "/kinds/0/apiVersion",
                json!("delonix.io/v1"),
                "outside delonix.io",
            ),
            (
                "/kinds/0/apiVersion",
                json!("x.delonix.io/v1"),
                "outside delonix.io",
            ),
            (
                "/kinds/0/apiVersion",
                json!("acme/v1"),
                "outside delonix.io",
            ),
            ("/kinds/0/kind", json!("widget"), "CamelCase"),
            ("/kinds/0/plural", json!("widget"), "declared twice"),
            ("/kinds/0/schema/pattern", json!("x"), "`pattern`"),
            (
                "/kinds/0/schema/additionalProperties",
                json!(true),
                "additionalProperties",
            ),
            (
                "/kinds/0/schema/required",
                json!(["siez"]),
                "requires `siez`",
            ),
            ("/kinds/0/schema/required", json!([1]), "invalid `required`"),
            (
                "/kinds/0/schema/properties/on/type",
                json!("bool"),
                "needs a `type`",
            ),
            (
                "/kinds/0/schema/properties/on/enum",
                json!([true]),
                "`enum`",
            ),
            ("/kinds/0/schema/properties/size/enum", json!([1]), "`enum`"),
            (
                "/kinds/0/schema/properties/tags/items",
                json!({}),
                "needs a `type`",
            ),
        ] {
            let e = parse(&with(pointer, value)).expect_err(pointer);
            assert!(e.contains(says), "{pointer}: {e}");
        }
    }

    #[test]
    fn a_kind_may_have_several_versions_and_no_two_kinds_share_a_name() {
        let second = |edits: &[(&str, Value)]| {
            let mut doc = plugin();
            let mut kind = doc["kinds"][0].clone();
            for (field, value) in edits {
                kind[*field] = value.clone();
            }
            doc["kinds"].as_array_mut().unwrap().push(kind);
            parse(&doc)
        };
        let v2 = ("apiVersion", json!("acme.example/v2"));
        assert_eq!(second(std::slice::from_ref(&v2)).unwrap().kinds.len(), 2);
        for edits in [
            // The same version twice.
            vec![],
            // Another group, with the same names.
            vec![("apiVersion", json!("other.example/v2"))],
            // The names of the two versions differ, and one is shared.
            vec![v2.clone(), ("plural", json!("widgetses"))],
            vec![v2.clone(), ("shortNames", json!([]))],
            vec![v2, ("kind", json!("Gadget"))],
        ] {
            let e = second(&edits).expect_err(&format!("{edits:?}"));
            assert!(e.contains("declared twice"), "{edits:?}: {e}");
        }
    }

    #[test]
    fn a_document_nothing_could_satisfy_is_refused_when_it_is_read() {
        for (pointer, value, says) in [
            (
                "/engine/before",
                json!("0.3.0"),
                "`engine.before` is not after",
            ),
            (
                "/kinds/0/schema/properties/on",
                json!({ "type": "object" }),
                "`spec.on` declares no fields",
            ),
            (
                "/kinds/0/schema/properties/on",
                json!({ "type": "object", "properties": {}, "additionalProperties": false }),
                "`spec.on` declares no fields",
            ),
            (
                "/kinds/0/schema/properties/count/minimum",
                json!(3.5),
                "`minimum` is above `maximum`",
            ),
            (
                "/kinds/0/schema/properties/tags/maxItems",
                json!(0),
                "`minItems` is above `maxItems`",
            ),
            (
                "/kinds/0/schema/properties/tags/items/minLength",
                json!(4),
                "`minLength` is above `maxLength`",
            ),
        ] {
            let e = parse(&with(pointer, value)).expect_err(pointer);
            assert!(e.contains(says), "{pointer}: {e}");
        }
        // One value is still a range.
        assert!(parse(&with("/kinds/0/schema/properties/count/minimum", json!(3))).is_ok());
    }

    #[test]
    fn a_schema_nested_past_the_limit_is_refused() {
        let mut schema = json!({ "type": "string" });
        for _ in 0..=MAX_SCHEMA_DEPTH {
            schema = json!({ "type": "object", "properties": { "a": schema } });
        }
        let e = parse(&with("/kinds/0/schema", schema)).unwrap_err();
        assert!(e.contains("levels"), "{e}");
    }

    #[test]
    fn an_oversized_document_is_refused_before_it_is_parsed() {
        let e = PluginDocument::parse(&vec![b' '; MAX_BYTES + 1]).unwrap_err();
        assert!(e.contains("bytes"), "{e}");
    }

    #[test]
    fn the_engine_range_is_closed_below_and_open_above() {
        let doc = parse(&plugin()).unwrap();
        for (engine, ok) in [
            ("0.2.9", false),
            ("0.3.0", true),
            ("0.10.0", true),
            ("1.0.0", false),
            ("nonsense", false),
        ] {
            assert_eq!(doc.accepts_engine(engine), ok, "{engine}");
        }
    }

    #[test]
    fn a_spec_that_fits_has_no_problems_and_one_that_does_not_names_each() {
        let doc = parse(&plugin()).unwrap();
        let schema = &doc.kinds[0].schema;
        let good = json!({ "size": "small", "count": 3, "tags": ["a"], "links": { "any": "x" }, "on": true });
        assert_eq!(validate(schema, &good), Vec::<String>::new());

        for (spec, says) in [
            (Value::Null, "spec.size: required"),
            (
                json!({ "size": "small", "conut": 1 }),
                "spec.conut: unknown field",
            ),
            (json!({ "size": "medium" }), "not one of"),
            (json!({ "size": 1 }), "expected string, found a number"),
            (json!({ "size": "small", "count": 4 }), "out of range"),
            (json!({ "size": "small", "count": 1.5 }), "expected integer"),
            (json!({ "size": "small", "tags": [] }), "at least 1"),
            (json!({ "size": "small", "tags": ["abcd"] }), "spec.tags[0]"),
            (
                json!({ "size": "small", "links": { "a": 1 } }),
                "spec.links.a",
            ),
            (json!({ "size": "small", "on": "yes" }), "expected boolean"),
            (json!([]), "expected object, found a list"),
        ] {
            let problems = validate(schema, &spec);
            assert_eq!(problems.len(), 1, "{spec}: {problems:?}");
            assert!(problems[0].contains(says), "{spec}: {problems:?}");
        }
    }

    #[test]
    fn only_a_dotted_group_outside_the_engine_is_foreign() {
        for (api, group) in [
            ("acme.example/v1", Some("acme.example")),
            ("delonix.io/v1", None),
            ("compute.delonix.io/v1beta1", None),
            ("COMPUTE.Delonix.IO/v1", None),
            ("notdelonix.io/v1", Some("notdelonix.io")),
            ("apps/v1", None),
            ("v1", None),
        ] {
            assert_eq!(foreign_group(api), group, "{api}");
        }
    }

    fn index(version: Value) -> Result<PluginIndex, String> {
        let doc =
            json!({ "formatVersion": 1, "plugins": [{ "name": "acme", "versions": [version] }] });
        PluginIndex::parse(doc.to_string().as_bytes())
    }

    #[test]
    fn an_oci_index_is_a_registry_and_a_path_and_nothing_more() {
        assert_eq!(
            oci_index("oci://ghcr.io/acme/plugins"),
            Some("ghcr.io/acme/plugins")
        );
        assert!(oci_index("oci://127.0.0.1:5000/p").is_some());
        for bad in [
            "ghcr.io/acme",
            "https://ghcr.io/acme",
            "oci://ghcr.io",
            "oci://ghcr.io/",
            "oci://ghcr.io/acme/",
            "oci://ghcr.io/acme/../x",
            "oci://ghcr.io/acme/p:1.0.0",
            "oci://ghcr.io/acme/p@sha256:ab",
            "oci://user@ghcr.io/acme",
            "oci://ghcr.io:x/acme",
            "oci://GHCR.io/acme",
        ] {
            assert!(oci_index(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn an_index_cannot_point_outside_its_own_directory() {
        let entry = |document: &str| {
            json!({ "version": "1.0.0", "document": document, "signature": "",
                    "digest": format!("sha256:{}", "a".repeat(64)) })
        };
        assert!(index(entry("acme-1.0.0.json")).is_ok());
        for bad in [
            "../x.json",
            "/etc/passwd",
            "a/b.json",
            "https://x/y",
            "..",
            "",
            "a?b",
            "a%2fb",
        ] {
            assert!(index(entry(bad)).is_err(), "{bad}");
        }
        let mut bad = entry("a.json");
        bad["digest"] = json!("sha256:abc");
        assert!(index(bad).is_err());
    }

    #[test]
    fn the_highest_version_is_picked_by_number_and_not_by_text() {
        let v = |version: &str| {
            json!({ "version": version, "document": "a.json", "signature": "",
                    "digest": format!("sha256:{}", "a".repeat(64)) })
        };
        let doc = json!({ "formatVersion": 1, "plugins": [
            { "name": "acme", "versions": [v("0.9.0"), v("0.10.0"), v("0.2.0")] }] });
        let index = PluginIndex::parse(doc.to_string().as_bytes()).unwrap();
        assert_eq!(index.pick("acme", None).unwrap().version, "0.10.0");
        assert_eq!(index.pick("acme", Some("0.2.0")).unwrap().version, "0.2.0");
        assert!(index.pick("acme", Some("3.0.0")).is_none());
        assert!(index.pick("other", None).is_none());
    }
}
