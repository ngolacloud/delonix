//! `delonix manifest convert` for the Kinds ADR-0123 D1 takes out of the
//! written catalog: each document of a retired Kind is rewritten as the Kind
//! that replaces it, the rest of the file is left byte for byte.
//!
//! | Written | Becomes | How |
//! |---|---|---|
//! | `Application` | `Pod` (same spec, `replicas` included) | the `kind:` line |
//! | `Container` with `spec.containers[]` | `Pod` | the `kind:` line |
//! | `Container` in its flat form (`spec.image`) | `Pod` with one member | [`flat_to_pod_shape`](super::container::flat_to_pod_shape), field by field |
//! | `Workload` | `Pod`, `VirtualMachine` or `Container` | the load's own lowering |
//! | `App` | `Image` with `build.buildpack` | `source` → `context`, `image` → `tag` |
//!
//! A flat Container with a field no Pod key carries (a user NAME, `envFile`,
//! `detect`…) is left as written and reported with those fields: it still
//! loads.

use super::kinds as k;
use super::manifest::{canonical_kind, ManifestDoc};
use delonix_model::{Error, Result};

/// One document of a retired Kind: rewritten, or kept and why.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct KindChange {
    /// `<OldKind>/<name>` as written.
    pub from: String,
    /// `<NewKind>/<name>`; `None` when the document was left as written, the
    /// note then naming the fields that kept it.
    pub to: Option<String>,
    /// What the rewrite changes besides the spelling, when it changes anything.
    pub note: Option<String>,
}

/// Rewrites every document of a retired Kind in `text`; every other document,
/// comment and separator is left as it was. Pure.
pub(crate) fn convert_kinds_text(text: &str) -> Result<(String, Vec<KindChange>)> {
    let mut out = String::with_capacity(text.len());
    let mut changes = Vec::new();
    for chunk in chunks(text) {
        match convert_chunk(chunk)? {
            Some((new, change)) => {
                out.push_str(&new);
                changes.push(change);
            }
            None => out.push_str(chunk),
        }
    }
    Ok((out, changes))
}

/// The file cut at its `---` lines; each separator opens the chunk after it.
fn chunks(text: &str) -> Vec<&str> {
    let mut cuts = vec![0];
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        if at > 0 && line.trim_end() == "---" {
            cuts.push(at);
        }
        at += line.len();
    }
    cuts.push(text.len());
    cuts.windows(2).map(|w| &text[w[0]..w[1]]).collect()
}

fn convert_chunk(chunk: &str) -> Result<Option<(String, KindChange)>> {
    let Ok(value) = serde_yaml::from_str::<serde_yaml::Value>(chunk) else {
        return Ok(None);
    };
    let Some(kind) = value.get("kind").and_then(serde_yaml::Value::as_str) else {
        return Ok(None);
    };
    let kind = canonical_kind(kind).to_string();
    let kind = kind.as_str();
    let name = value
        .get("metadata")
        .and_then(|m| m.get("name"))
        .and_then(serde_yaml::Value::as_str)
        .unwrap_or("?")
        .to_string();
    let change = |to: &str, note: Option<String>| KindChange {
        from: format!("{kind}/{name}"),
        to: Some(format!("{to}/{name}")),
        note,
    };
    if kind == k::APPLICATION {
        // Same group, same spec: a Pod takes `replicas` and names its
        // instances `<name>-<i>` exactly as the Application did.
        return Ok(rename_kind(chunk, k::POD).map(|t| (t, change(k::POD, None))));
    }
    if kind == k::CONTAINER
        && value
            .get("spec")
            .and_then(|s| s.get("containers"))
            .is_some()
    {
        let mut note = super::po::tf(
            "the container '{name}' becomes a member of the Pod '{name}', with its own network namespace, and is recreated under the member's name ({name}-<member>)",
            &[("name", &name)],
        )
        .to_string();
        let Some(mut text) = rename_kind(chunk, k::POD) else {
            return Ok(None);
        };
        // A Container does not restart unless told to; a written Pod restarts
        // `Always`. Saying `Never` keeps what the file did.
        if !has_restart_policy(&value) {
            match insert_spec_key(&text, "restartPolicy: Never") {
                Some(t) => text = t,
                None => {
                    note.push_str("; ");
                    note.push_str(super::po::t(
                        "write `restartPolicy: Never` to keep it from restarting, as a Pod restarts `Always` by default",
                    ));
                }
            }
        }
        return Ok(Some((text, change(k::POD, Some(note)))));
    }
    if kind == k::CONTAINER {
        return flat_container(chunk, value, &name);
    }
    if kind == k::APP {
        return app(chunk, value, &name);
    }
    if kind == k::STORAGE_POOL {
        return Ok(Some((chunk.to_string(), storage_pool(&value, &name))));
    }
    if kind == k::WORKLOAD {
        let doc: ManifestDoc = serde_yaml::from_value(value)
            .map_err(|e| Error::Invalid(format!("Workload/{name}: {e}")))?;
        // The load's own lowering, so the file says exactly what the load
        // made of it — the microvm backend included.
        let child = super::workload::lower_workload(&doc)?;
        let api_version = k::facts(&child.kind)
            .map(|f| f.api_version.to_string())
            .unwrap_or(child.api_version.clone());
        let to = child.kind.clone();
        let mut new = ManifestDoc {
            api_version,
            ..child
        };
        // The load hands a Workload's Pod over without the `Always` default a
        // written Pod gets; `Never` keeps what the file did.
        if to == k::POD && !has_restart_policy_spec(&new.spec) {
            if let Some(m) = new.spec.as_mapping_mut() {
                m.insert("restartPolicy".into(), "Never".into());
            }
        }
        let body = serde_yaml::to_string(&new)
            .map_err(|e| Error::Invalid(format!("Workload/{name}: {e}")))?;
        let (head, rest) = leading_comments(chunk);
        let (rest, tail) = trailing_comments(rest);
        let mut note = None;
        if rest.lines().any(|l| l.contains('#')) {
            note = Some(super::po::t("the comments inside the document were not kept").to_string());
        }
        if to == k::CONTAINER {
            let flat =
                super::po::t("a `kind: Container` still loads; `kind: Pod` is the way forward");
            note = Some(match note {
                Some(n) => format!("{n}; {flat}"),
                None => flat.to_string(),
            });
        }
        return Ok(Some((format!("{head}{body}{tail}"), change(&to, note))));
    }
    Ok(None)
}

/// A `kind: StoragePool` stays as written (ADR-0123 D5): what it carries
/// belongs in the administrator's allowlist, a file this command does not
/// write, so the note spells out the lines to move there.
fn storage_pool(value: &serde_yaml::Value, name: &str) -> KindChange {
    let spec = value.get("spec");
    let ratio = spec
        .and_then(|s| s.get("overcommit"))
        .and_then(|o| o.get("maxRatio"))
        .and_then(serde_yaml::Value::as_f64);
    let alert = spec
        .and_then(|s| s.get("alertPct"))
        .and_then(serde_yaml::Value::as_u64);
    let file = delonix_storage::allowlist::path().display().to_string();
    let mut lines = Vec::new();
    if let Some(r) = ratio {
        lines.push(format!("overcommit: {{maxRatio: {r}}}"));
    }
    if let Some(a) = alert {
        lines.push(format!("alertPct: {a}"));
    }
    let note = if lines.is_empty() {
        super::po::tf(
            "a pool the administrator declared needs no StoragePool — a Volume with `pool: \
             {name}` uses it; remove this document",
            &[("name", name)],
        )
    } else {
        super::po::tf(
            "a pool's policy belongs to the administrator — add {lines} to `pools.{name}` in \
             {file}, then remove this document",
            &[
                ("lines", &lines.join(", ")),
                ("name", name),
                ("file", &file),
            ],
        )
    };
    KindChange {
        from: format!("{}/{name}", k::STORAGE_POOL),
        to: None,
        note: Some(note),
    }
}

/// A flat `kind: Container` as the one-member Pod it runs as, or left as
/// written with the fields that keep it.
fn flat_container(
    chunk: &str,
    value: serde_yaml::Value,
    name: &str,
) -> Result<Option<(String, KindChange)>> {
    use super::container::{flat_to_pod_shape, FlatToPod};
    use serde_yaml::{Mapping, Value};
    let from = format!("{}/{name}", k::CONTAINER);
    let mut metadata = value.get("metadata").cloned().unwrap_or_default();
    let doc: ManifestDoc =
        serde_yaml::from_value(value).map_err(|e| Error::Invalid(format!("{from}: {e}")))?;
    let (spec, labels) = match flat_to_pod_shape(&doc)? {
        FlatToPod::Kept(fields) => {
            let note = super::po::tf(
                "left as a Container — no Pod key carries {fields}",
                &[("fields", &fields.join("; "))],
            );
            return Ok(Some((
                chunk.to_string(),
                KindChange {
                    from,
                    to: None,
                    note: Some(note),
                },
            )));
        }
        FlatToPod::Pod { spec, labels } => (spec, labels),
    };
    if !labels.is_empty() {
        if let Value::Mapping(meta) = &mut metadata {
            let entry = meta
                .entry("labels".into())
                .or_insert_with(|| Value::Mapping(Mapping::new()));
            if let Value::Mapping(l) = entry {
                for (k, v) in labels {
                    l.insert(k.into(), v.into());
                }
            }
        }
    }
    let api_version = k::facts(k::POD)
        .map(|f| f.api_version.to_string())
        .unwrap_or_else(|| "compute.delonix.io/v1beta1".to_string());
    let mut out = Mapping::new();
    out.insert("apiVersion".into(), api_version.into());
    out.insert("kind".into(), k::POD.into());
    out.insert("metadata".into(), metadata);
    out.insert("spec".into(), Value::Mapping(spec));
    let body = serde_yaml::to_string(&Value::Mapping(out))
        .map_err(|e| Error::Invalid(format!("{from}: {e}")))?;
    let (head, rest) = leading_comments(chunk);
    let (rest, tail) = trailing_comments(rest);
    let mut note = super::po::tf(
        "the container '{name}' becomes a member of the Pod '{name}', with its own network namespace, and is recreated under the member's name ({name}-<member>)",
        &[("name", name)],
    );
    if rest.lines().any(|l| l.contains('#')) {
        note.push_str("; ");
        note.push_str(super::po::t(
            "the comments inside the document were not kept",
        ));
    }
    Ok(Some((
        format!("{head}{body}{tail}"),
        KindChange {
            from,
            to: Some(format!("{}/{name}", k::POD)),
            note: Some(note),
        },
    )))
}

/// An App as the `kind: Image` that builds the same image the same way: the
/// source is the build's `context` (both relative to where the command runs),
/// the image its `tag`, and the builder and run image its `buildpack`. Under
/// the same name the Image keeps the App's build record, so it is not rebuilt.
fn app(chunk: &str, value: serde_yaml::Value, name: &str) -> Result<Option<(String, KindChange)>> {
    use serde_yaml::{Mapping, Value};
    let from = format!("{}/{name}", k::APP);
    let spec = value.get("spec").cloned().unwrap_or_default();
    let field = |k: &str| spec.get(k).cloned();
    let Some(image) = field("image") else {
        return Err(Error::Invalid(format!("{from}: spec.image is required")));
    };
    let mut buildpack = Mapping::new();
    if let Some(b) = field("builder") {
        buildpack.insert("builder".into(), b);
    }
    if let Some(r) = field("runImage") {
        buildpack.insert("runImage".into(), r);
    }
    let mut build = Mapping::new();
    build.insert("tag".into(), image);
    build.insert(
        "context".into(),
        field("source").unwrap_or_else(|| ".".into()),
    );
    build.insert("buildpack".into(), Value::Mapping(buildpack));
    let mut new_spec = Mapping::new();
    new_spec.insert("build".into(), Value::Mapping(build));
    let api_version = k::facts(k::IMAGE)
        .map(|f| f.api_version.to_string())
        .unwrap_or_else(|| "core.delonix.io/v1beta1".to_string());
    let mut out = Mapping::new();
    out.insert("apiVersion".into(), api_version.into());
    out.insert("kind".into(), k::IMAGE.into());
    out.insert(
        "metadata".into(),
        value.get("metadata").cloned().unwrap_or_default(),
    );
    out.insert("spec".into(), Value::Mapping(new_spec));
    let body = serde_yaml::to_string(&Value::Mapping(out))
        .map_err(|e| Error::Invalid(format!("{from}: {e}")))?;
    let (head, rest) = leading_comments(chunk);
    let (rest, tail) = trailing_comments(rest);
    let note = rest
        .lines()
        .any(|l| l.contains('#'))
        .then(|| super::po::t("the comments inside the document were not kept").to_string());
    Ok(Some((
        format!("{head}{body}{tail}"),
        KindChange {
            from,
            to: Some(format!("{}/{name}", k::IMAGE)),
            note,
        },
    )))
}

fn has_restart_policy(doc: &serde_yaml::Value) -> bool {
    doc.get("spec").is_some_and(has_restart_policy_spec)
}

fn has_restart_policy_spec(spec: &serde_yaml::Value) -> bool {
    spec.get("restartPolicy").is_some() || spec.get("restart").is_some()
}

/// `chunk` with `line` added as the first key of a block-style top-level
/// `spec:`, at the indentation of the keys under it. `None` when the spec is
/// not written as a block (a flow `spec: {…}`), which is left to the author.
fn insert_spec_key(chunk: &str, line: &str) -> Option<String> {
    let lines: Vec<&str> = chunk.split_inclusive('\n').collect();
    let at = lines.iter().position(|l| l.trim_end() == "spec:")?;
    let indent = lines[at + 1..]
        .iter()
        .find(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
        .map(|l| &l[..l.len() - l.trim_start().len()])
        .filter(|i| !i.is_empty())?;
    let mut out = String::with_capacity(chunk.len() + line.len() + 8);
    for (i, l) in lines.iter().enumerate() {
        out.push_str(l);
        if i == at {
            out.push_str(&format!("{indent}{line}\n"));
        }
    }
    Some(out)
}

/// `chunk` with its top-level `kind:` line now naming `to`, keeping any
/// comment on that line. `None` when no such line is found.
fn rename_kind(chunk: &str, to: &str) -> Option<String> {
    let mut done = false;
    let out: String = chunk
        .split_inclusive('\n')
        .map(|line| {
            if done || !line.starts_with("kind:") {
                return line.to_string();
            }
            done = true;
            let rest = &line["kind:".len()..];
            let value_end = rest.find('#').unwrap_or(rest.len());
            let value = &rest[..value_end];
            let lead = &value[..value.len() - value.trim_start().len()];
            let trail = &value[value.trim_end().len()..];
            format!("kind:{lead}{to}{trail}{}", &rest[value_end..])
        })
        .collect();
    done.then_some(out)
}

/// `rest` and the blank and comment lines that close it — a heading the file
/// wrote for the NEXT document sits there, before its `---`.
fn trailing_comments(rest: &str) -> (&str, &str) {
    let mut at = rest.len();
    for line in rest.split_inclusive('\n').rev() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            at -= line.len();
        } else {
            break;
        }
    }
    rest.split_at(at)
}

/// The separator, blank and comment lines that open `chunk`, and the rest.
fn leading_comments(chunk: &str) -> (&str, &str) {
    let mut at = 0;
    for line in chunk.split_inclusive('\n') {
        let t = line.trim();
        if t.is_empty() || t == "---" || t.starts_with('#') {
            at += line.len();
        } else {
            break;
        }
    }
    chunk.split_at(at)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An Application is a Pod by its `kind:` line alone: every other byte —
    /// comments, layout, the `replicas` — stays.
    #[test]
    fn an_application_becomes_a_pod_and_keeps_every_other_byte() {
        let text = "# shop\n---\napiVersion: compute.delonix.io/v1beta1\nkind: Application   # the service\nmetadata: { name: web }\nspec:\n  replicas: 3   # three\n  containers: [{ image: nginx }]\n";
        let (out, ch) = convert_kinds_text(text).unwrap();
        assert_eq!(out, text.replace("kind: Application   #", "kind: Pod   #"));
        assert_eq!(ch.len(), 1);
        assert_eq!(
            (ch[0].from.as_str(), ch[0].to.as_deref().unwrap()),
            ("Application/web", "Pod/web")
        );
        assert!(ch[0].note.is_none());
    }

    /// A Pod-shaped Container becomes a Pod, and the rewrite says that its
    /// container is recreated under another name.
    #[test]
    fn a_pod_shaped_container_becomes_a_pod_and_says_what_changes() {
        let text = "apiVersion: compute.delonix.io/v1beta1\nkind: Container\nmetadata: { name: api }\nspec:\n  containers:\n    - image: api:1\n";
        let (out, ch) = convert_kinds_text(text).unwrap();
        assert!(out.contains("\nkind: Pod\nmetadata: { name: api }\nspec:\n  restartPolicy: Never\n  containers:\n"), "{out}");
        assert!(
            ch[0].note.as_deref().unwrap().contains("api-<member>"),
            "{ch:?}"
        );
        // A flow spec cannot take the line; the note asks for it instead.
        let flow = "apiVersion: compute.delonix.io/v1beta1\nkind: Container\nmetadata: { name: api }\nspec: { containers: [{ image: x }] }\n";
        let (out, ch) = convert_kinds_text(flow).unwrap();
        assert!(out.contains("kind: Pod"), "{out}");
        assert!(
            ch[0]
                .note
                .as_deref()
                .unwrap()
                .contains("restartPolicy: Never"),
            "{ch:?}"
        );
        // Written, it is kept as written.
        let kept = text.replace("spec:\n", "spec:\n  restartPolicy: Always\n");
        let (out, _) = convert_kinds_text(&kept).unwrap();
        assert_eq!(out.matches("restartPolicy").count(), 1, "{out}");
    }

    /// The heading the file wrote for the next document, between this one's
    /// last line and the `---`, is kept where it was.
    #[test]
    fn the_heading_of_the_next_document_survives_a_rewrite() {
        let text = "apiVersion: compute.delonix.io/v1beta1\nkind: Container\nmetadata: { name: a }\nspec: { image: x }\n\n# ── 2. the next one ──\n---\napiVersion: compute.delonix.io/v1beta1\nkind: Container\nmetadata: { name: b }\nspec: { image: y }\n";
        let (out, ch) = convert_kinds_text(text).unwrap();
        assert!(
            out.contains("restartPolicy: Never\n\n# ── 2. the next one ──\n---\n"),
            "{out}"
        );
        assert_eq!(ch.len(), 2);
        // Only a comment INSIDE the document is reported lost.
        assert!(
            !ch[0].note.as_deref().unwrap().contains("comments"),
            "{ch:?}"
        );
    }

    /// An App becomes the Image that builds it: `source` is the `context`,
    /// `image` the `tag`, the builder and run image the `buildpack`; the
    /// defaults stay unwritten.
    #[test]
    fn an_app_becomes_an_image_with_a_buildpack() {
        let text = "apiVersion: core.delonix.io/v1beta1\nkind: App\nmetadata: { name: shop, labels: { app: shop } }\nspec: { source: ./svc, builder: my/builder:1, runImage: my/run:1, image: shop:1 }\n---\napiVersion: core.delonix.io/v1beta1\nkind: App\nmetadata: { name: d }\nspec: { image: d:latest }\n";
        let (out, ch) = convert_kinds_text(text).unwrap();
        let docs: Vec<ManifestDoc> = serde_yaml::Deserializer::from_str(&out)
            .map(|d| serde::Deserialize::deserialize(d).unwrap())
            .collect();
        assert_eq!(docs[0].kind, "Image");
        assert_eq!(
            docs[0].metadata.labels.get("app").map(String::as_str),
            Some("shop")
        );
        let b = &docs[0].spec["build"];
        assert_eq!(b["tag"], "shop:1");
        assert_eq!(b["context"], "./svc");
        assert_eq!(b["buildpack"]["builder"], "my/builder:1");
        assert_eq!(b["buildpack"]["runImage"], "my/run:1");
        let d = &docs[1].spec["build"];
        assert_eq!(d["context"], ".");
        assert!(d["buildpack"].get("builder").is_none(), "{out}");
        assert_eq!(ch[1].to.as_deref(), Some("Image/d"));
    }

    /// The Image an App converts to plans what the App planned — the same
    /// image and the same inputs, converging — so an apply after `convert
    /// --write` finds it built and leaves it.
    #[test]
    fn the_converted_image_plans_what_the_app_planned() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("go.mod"), "module x\n").unwrap();
        let text = format!(
            "apiVersion: core.delonix.io/v1beta1\nkind: App\nmetadata: {{ name: shop }}\nspec: {{ source: '{}', builder: heroku, image: shop:1 }}\n",
            tmp.path().display()
        );
        let app: ManifestDoc = serde_yaml::from_str(&text).unwrap();
        let (out, _) = convert_kinds_text(&text).unwrap();
        let img: ManifestDoc = serde_yaml::from_str(&out).unwrap();
        let a = super::super::app::desired(&app).unwrap();
        let i = super::super::image::desired(&img).unwrap();
        assert_eq!(a.fields, i.fields);
        assert!(i.converges);
    }

    /// A Dockerfile field beside `build.buildpack` is refused, named.
    #[test]
    fn a_dockerfile_field_beside_a_buildpack_is_refused() {
        let doc: ManifestDoc = serde_yaml::from_str(
            "apiVersion: core.delonix.io/v1beta1\nkind: Image\nmetadata: { name: x }\nspec: { build: { tag: 'x:1', file: Dockerfile, noCache: true, buildpack: {} } }\n",
        )
        .unwrap();
        let e = super::super::image::desired(&doc).unwrap_err().to_string();
        assert!(
            e.contains("file, noCache belong to a Dockerfile build"),
            "{e}"
        );
    }

    /// A flat Container becomes a one-member Pod: its spec-level labels join
    /// `metadata.labels`, it keeps not restarting, and the leading comment
    /// stays. One with a field no Pod key carries is left byte for byte, and
    /// the report names the field.
    #[test]
    fn a_storage_pool_stays_and_says_what_moves_to_the_allowlist() {
        let text = "apiVersion: storage.delonix.io/v1beta1\nkind: StoragePool\nmetadata:\n  \
                    name: bulk\nspec:\n  overcommit:\n    maxRatio: 1.5\n  alertPct: 70\n---\n\
                    apiVersion: storage.delonix.io/v1beta1\nkind: StoragePool\nmetadata:\n  \
                    name: fast\nspec: {}\n";
        let (out, changes) = convert_kinds_text(text).unwrap();
        assert_eq!(out, text, "the file is left as written");
        assert_eq!(changes.len(), 2);
        assert!(changes.iter().all(|c| c.to.is_none()));
        let bulk = changes[0].note.as_deref().unwrap();
        assert!(
            bulk.contains("overcommit: {maxRatio: 1.5}, alertPct: 70 to `pools.bulk`"),
            "{bulk}"
        );
        let fast = changes[1].note.as_deref().unwrap();
        assert!(
            fast.contains("a Volume with `pool: fast` uses it"),
            "{fast}"
        );
    }

    #[test]
    fn a_flat_container_becomes_a_pod_or_says_why_not() {
        let text = "# api\napiVersion: compute.delonix.io/v1beta1\nkind: Container\nmetadata: { name: api, labels: { a: b } }\nspec: { image: api:1, labels: [tier=web], ports: ['8080:80'] }\n";
        let (out, ch) = convert_kinds_text(text).unwrap();
        assert!(
            out.starts_with("# api\napiVersion: compute.delonix.io/v1beta1\nkind: Pod\n"),
            "{out}"
        );
        let doc: ManifestDoc = serde_yaml::from_str(&out).unwrap();
        assert_eq!(
            doc.metadata.labels.get("tier").map(String::as_str),
            Some("web")
        );
        assert_eq!(doc.metadata.labels.get("a").map(String::as_str), Some("b"));
        assert_eq!(doc.spec["restartPolicy"], "Never");
        // `private` is a Pod's own default: the default bridge.
        assert!(doc.spec.get("network").is_none(), "{out}");
        assert_eq!(doc.spec["containers"][0]["ports"][0]["hostPort"], 8080);
        assert_eq!(ch[0].to.as_deref(), Some("Pod/api"));
        assert!(
            ch[0].note.as_deref().unwrap().contains("api-<member>"),
            "{ch:?}"
        );

        let named = "apiVersion: compute.delonix.io/v1beta1\nkind: Container\nmetadata: { name: api }\nspec: { image: api:1, user: app }\n";
        let (out, ch) = convert_kinds_text(named).unwrap();
        assert_eq!(out, named);
        assert_eq!(ch[0].to, None);
        assert!(
            ch[0]
                .note
                .as_deref()
                .unwrap()
                .contains("user: `app` is a name"),
            "{ch:?}"
        );
    }

    /// A Workload becomes what the load lowers it to, with the target Kind's
    /// apiVersion, and the documents around it are untouched.
    #[test]
    fn a_workload_becomes_what_the_load_makes_of_it() {
        let text = "# head\napiVersion: networking.delonix.io/v1beta1\nkind: Network\nmetadata: { name: n }\nspec: {}\n---\n# the pod\napiVersion: compute.delonix.io/v1beta1\nkind: Workload\nmetadata: { name: wp, namespace: shop }\nspec:\n  type: pod   # a pod\n  pod:\n    containers: [{ image: nginx }]\n---\napiVersion: compute.delonix.io/v1beta1\nkind: Workload\nmetadata: { name: wv }\nspec: { type: vm, vm: { disk: base, vcpus: 2 } }\n";
        let (out, ch) = convert_kinds_text(text).unwrap();
        assert!(
            out.starts_with("# head\napiVersion: networking.delonix.io/v1beta1\nkind: Network\n"),
            "{out}"
        );
        assert!(out.contains("---\n# the pod\n"), "{out}");
        let to: Vec<&str> = ch.iter().filter_map(|c| c.to.as_deref()).collect();
        assert_eq!(to, ["Pod/wp", "VirtualMachine/wv"]);
        assert!(
            ch[0].note.as_deref().unwrap().contains("comments"),
            "{ch:?}"
        );
        assert!(ch[1].note.is_none(), "{ch:?}");
        // The converted file loads to the same documents the original did.
        let a = super::super::manifest::load_str(text, "a").unwrap();
        let b = super::super::manifest::load_str(&out, "b").unwrap();
        // `restartPolicy` compared as the engine reads it: `Never` IS the
        // `no` a Workload's Pod gets when it says nothing.
        let shape = |d: &[ManifestDoc]| {
            d.iter()
                .map(|x| {
                    let mut spec = x.spec.clone();
                    if x.kind == k::POD {
                        let written = spec
                            .get("restartPolicy")
                            .and_then(serde_yaml::Value::as_str)
                            .map(str::to_string)
                            .unwrap_or_else(delonix_compute::pod::default_restart);
                        let engine =
                            delonix_compute::pod::canonical_restart_policy(&written).to_string();
                        spec.as_mapping_mut()
                            .unwrap()
                            .insert("restartPolicy".into(), engine.into());
                    }
                    (
                        x.kind.clone(),
                        x.metadata.name.clone(),
                        x.metadata.namespace.clone(),
                        spec,
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(shape(&a), shape(&b));
    }

    /// `microvm` carries the backend the load forces into the VM it writes.
    #[test]
    fn a_microvm_workload_keeps_its_forced_backend() {
        let text = "apiVersion: compute.delonix.io/v1beta1\nkind: Workload\nmetadata: { name: m }\nspec: { type: microvm, microvm: { disk: base } }\n";
        let (out, _) = convert_kinds_text(text).unwrap();
        let a = super::super::manifest::load_str(text, "a").unwrap();
        let b = super::super::manifest::load_str(&out, "b").unwrap();
        assert_eq!(a[0].spec, b[0].spec, "{out}");
        assert_eq!(b[0].kind, k::VM);
    }

    /// Nothing to convert leaves the text as it was.
    #[test]
    fn a_file_without_retired_kinds_is_untouched() {
        let text = "apiVersion: compute.delonix.io/v1beta1\nkind: Pod\nmetadata: { name: p }\nspec: { containers: [{ image: x }] }\n";
        assert_eq!(
            convert_kinds_text(text).unwrap(),
            (text.to_string(), vec![])
        );
    }
}
