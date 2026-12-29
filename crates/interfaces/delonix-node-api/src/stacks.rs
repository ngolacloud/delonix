//! `StackService`: `PlanStack`, `ApplyStack`, `DestroyStack`.
//!
//! All three take a multi-document manifest (bytes, YAML or JSON) and run the
//! `delonix stack` verb that composes them in a fresh process (re-exec; the CLI
//! orders the kinds Network→Volume→Image→Vm→Container and owns them by the
//! `delonix.io/stack` label). The manifest is written to a temp file for the
//! `-f` flag and removed after.
//!
//! `PlanStack` parses the CLI's `-o json` into a `StackPlan` (it changes
//! nothing). `ApplyStack`/`DestroyStack` return a terminal `Operation` through
//! the operation ledger (replay/begin/finish), the same as the other mutations.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use delonix_stack::reconcile::{API_SHARED_STACK, TAKE_OVER_ENV};
use tonic::Status;

use crate::operations::{self, Begun};
use crate::proto::v1::{
    ApplyStackRequest, ChangeAction, DestroyStackRequest, Operation, PlanStackRequest,
    PlannedChange, StackPlan,
};

/// Writes the manifest to a temp file (`-f` takes a path). The caller removes it.
fn write_manifest(root: &Path, manifest: &[u8]) -> Result<PathBuf, Status> {
    write_private_manifest(root, "stack", manifest)
}

/// A manifest handed to the CLI by path, written where only this uid can
/// read it: a 0700 directory under the state root, a 0600 file created with
/// `O_EXCL` (a planted name or symlink is refused, never followed).
///
/// It went to the shared `/tmp` with the umask's 0644 under a guessable name,
/// and a manifest can carry a `kind: Secret`'s `stringData` — readable by
/// every local user for the length of the apply.
pub(crate) fn write_private_manifest(
    root: &Path,
    what: &str,
    manifest: &[u8],
) -> Result<PathBuf, Status> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let dir = root.join("node-api").join("manifests");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .map_err(|e| Status::internal(format!("preparing the manifest: {e}")))?;
    for _ in 0..16 {
        let path = dir.join(format!(
            "{what}-{}-{}.yaml",
            std::process::id(),
            delonix_host::unique_tmp_suffix()
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
        {
            Ok(mut f) => {
                f.write_all(manifest)
                    .map_err(|e| Status::internal(format!("writing the manifest: {e}")))?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(Status::internal(format!("preparing the manifest: {e}"))),
        }
    }
    Err(Status::internal("preparing the manifest: no free name"))
}

/// The stack this request acts on. It decides what `prune` and `destroy` may
/// delete (ADR-0106 D7), so it is never guessed and never contradicts the
/// manifest.
fn checked_stack<'a>(what: &str, stack: &'a str, manifest: &[u8]) -> Result<&'a str, Status> {
    let refuse = |why: String| Err(Status::invalid_argument(format!("{what}: {why}")));
    if stack.is_empty() {
        return refuse("stack is required".into());
    }
    let ok = stack.len() <= 63
        && stack.starts_with(|c: char| c.is_ascii_alphanumeric())
        && stack
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !ok {
        return refuse(format!(
            "stack '{}' is not a valid name: up to 63 letters, digits, '.', '_' or '-', \
             starting with a letter or a digit",
            stack.escape_debug()
        ));
    }
    // One is the mark of what every project applied before; the other names the
    // stacks of the GitOps passes.
    if stack == API_SHARED_STACK || stack.starts_with("gitops.") {
        return refuse(format!("the stack name '{stack}' is reserved"));
    }
    match stack_kind_name(manifest) {
        Some(n) if n != stack => refuse(format!(
            "the request names the stack '{stack}' and the manifest's `kind: Stack` names '{n}'"
        )),
        _ => Ok(stack),
    }
}

/// The name of the manifest's `kind: Stack`, if it has one. A manifest that does
/// not parse is left to the CLI, which says where.
fn stack_kind_name(manifest: &[u8]) -> Option<String> {
    use serde::Deserialize;
    serde_yaml::Deserializer::from_slice(manifest)
        .map_while(|d| serde_yaml::Value::deserialize(d).ok())
        .find(|v| {
            v.get("kind")
                .and_then(|k| k.as_str())
                .is_some_and(|k| k.eq_ignore_ascii_case("Stack"))
        })
        .and_then(|v| v.get("metadata")?.get("name")?.as_str().map(String::from))
}

/// Runs `delonix <args>` to completion, capturing stdout and stderr. The store
/// root and the grouped-commands barrier are set the same way the other
/// re-execs do.
fn run(root: &Path, args: &[String]) -> std::io::Result<std::process::Output> {
    Command::new(delonix_host::dispatch::cli_bin())
        .env("DELONIX_ROOT", root)
        .env("DELONIX_INTERNAL", "1")
        .env("NO_COLOR", "1")
        .env(TAKE_OVER_ENV, "1")
        .args(args)
        .output()
}

fn action_of(s: &str) -> ChangeAction {
    match s {
        "create" => ChangeAction::Create,
        "update" => ChangeAction::Update,
        "replace" => ChangeAction::Replace,
        "delete" => ChangeAction::Delete,
        "adopt" => ChangeAction::Adopt,
        "conflict" => ChangeAction::Conflict,
        "no_op" => ChangeAction::NoOp,
        _ => ChangeAction::Unspecified,
    }
}

/// One row of `stack plan -o json` (`{kind,name,action,diffs,changed}`) → a
/// `PlannedChange` (`target = "Kind/name"`, the fields are the diffs).
fn to_change(v: &serde_json::Value) -> PlannedChange {
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or_default();
    let fields = v
        .get("diffs")
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .map(|d| {
                    d.as_str()
                        .map(String::from)
                        .unwrap_or_else(|| d.to_string())
                })
                .collect()
        })
        .unwrap_or_default();
    PlannedChange {
        target: format!("{}/{}", s("kind"), s("name")),
        action: action_of(s("action")) as i32,
        fields,
        reason: s("reason").to_string(),
    }
}

/// `PlanStack` — what an apply WOULD change, touching nothing.
pub fn plan_in(root: &Path, req: &PlanStackRequest) -> Result<StackPlan, Status> {
    if req.manifest.is_empty() {
        return Err(Status::invalid_argument("PlanStack: manifest is required"));
    }
    let stack = checked_stack("PlanStack", &req.stack, &req.manifest)?;
    let manifest = write_manifest(root, &req.manifest)?;
    let mut args = vec![
        "stack".to_string(),
        "plan".to_string(),
        format!("--name={stack}"),
        "-f".to_string(),
        manifest.display().to_string(),
        "-o".to_string(),
        "json".to_string(),
    ];
    if req.prune {
        args.push("--prune".to_string());
    }
    let out = run(root, &args);
    let _ = std::fs::remove_file(&manifest);
    let out =
        out.map_err(|e| Status::internal(format!("could not run `delonix stack plan`: {e}")))?;
    // `stack plan -o json` prints the plan array on stdout; `--detailed-exitcode`
    // makes it exit non-zero WHEN THERE ARE CHANGES, so the exit code is not a
    // failure — the JSON is. Parse from the first `[`.
    let stdout = String::from_utf8_lossy(&out.stdout);
    let start = stdout.find('[').ok_or_else(|| {
        let why = String::from_utf8_lossy(&out.stderr);
        Status::internal(format!("PlanStack: {}", why.trim()))
    })?;
    let items: Vec<serde_json::Value> = serde_json::from_str(&stdout[start..])
        .map_err(|e| Status::internal(format!("PlanStack: parsing the plan: {e}")))?;
    let changes: Vec<PlannedChange> = items.iter().map(to_change).collect();
    let has_changes = changes.iter().any(|c| {
        c.action != ChangeAction::NoOp as i32 && c.action != ChangeAction::Unspecified as i32
    });
    Ok(StackPlan {
        changes,
        has_changes,
    })
}

/// Fingerprint of a mutation's content (the manifest + its flags).
fn mutation_fp(manifest: &[u8], extra: &[(&str, &str)]) -> String {
    let manifest = String::from_utf8_lossy(manifest);
    let mut parts: Vec<(&str, &str)> = vec![("manifest", &manifest)];
    parts.extend_from_slice(extra);
    operations::fingerprint_of(&parts)
}

fn stack_target(stack: &str) -> String {
    format!("Stack/{stack}")
}

fn stack_href(stack: &str) -> String {
    format!("/v1/stacks/{}", crate::page::escape(stack))
}

/// `ApplyStack` — materialises the manifest (re-exec of `delonix stack apply`).
pub fn apply_in(root: &Path, req: &ApplyStackRequest) -> Result<Operation, Status> {
    if req.manifest.is_empty() {
        return Err(Status::invalid_argument("ApplyStack: manifest is required"));
    }
    checked_stack("ApplyStack", &req.stack, &req.manifest)?;
    let target = stack_target(&req.stack);
    let replace = req.replace.join(",");
    let fp = mutation_fp(
        &req.manifest,
        &[
            ("prune", if req.prune { "1" } else { "" }),
            ("replace", &replace),
        ],
    );
    if let Some(found) = operations::replay(root, "apply", &target, &req.request_id, &fp)? {
        return Ok(operations::message(&found));
    }
    let rec = match operations::begin(root, "apply", &target, &req.request_id, &fp)? {
        Begun::Replay(found) => return Ok(operations::message(&found)),
        Begun::New(rec) => rec,
    };
    let outcome = apply_work(root, req).map(|()| stack_href(&req.stack));
    Ok(operations::message(&operations::finish(
        root, rec, outcome,
    )?))
}

fn apply_work(root: &Path, req: &ApplyStackRequest) -> delonix_model::Result<()> {
    let manifest = write_manifest(root, &req.manifest)
        .map_err(|e| delonix_model::Error::Invalid(e.message().to_string()))?;
    let mut args = vec![
        "stack".to_string(),
        "apply".to_string(),
        format!("--name={}", req.stack),
        "-f".to_string(),
        manifest.display().to_string(),
    ];
    if req.prune {
        args.push("--prune".to_string());
    }
    for r in &req.replace {
        args.push("--replace".to_string());
        args.push(r.clone());
    }
    let outcome = finish_status(root, &args, "stack apply");
    let _ = std::fs::remove_file(&manifest);
    outcome?;
    delonix_node::events::emit(root, "stack", "apply", &req.stack, &req.stack, None);
    Ok(())
}

/// `DestroyStack` — removes everything the stack owns (re-exec of `destroy`).
pub fn destroy_in(root: &Path, req: &DestroyStackRequest) -> Result<Operation, Status> {
    if req.manifest.is_empty() {
        return Err(Status::invalid_argument(
            "DestroyStack: manifest is required",
        ));
    }
    checked_stack("DestroyStack", &req.stack, &req.manifest)?;
    let target = stack_target(&req.stack);
    let fp = mutation_fp(&req.manifest, &[("verb", "destroy")]);
    if let Some(found) = operations::replay(root, "destroy", &target, &req.request_id, &fp)? {
        return Ok(operations::message(&found));
    }
    let rec = match operations::begin(root, "destroy", &target, &req.request_id, &fp)? {
        Begun::Replay(found) => return Ok(operations::message(&found)),
        Begun::New(rec) => rec,
    };
    let outcome = destroy_work(root, req).map(|()| stack_href(&req.stack));
    Ok(operations::message(&operations::finish(
        root, rec, outcome,
    )?))
}

fn destroy_work(root: &Path, req: &DestroyStackRequest) -> delonix_model::Result<()> {
    let manifest = write_manifest(root, &req.manifest)
        .map_err(|e| delonix_model::Error::Invalid(e.message().to_string()))?;
    let args = vec![
        "stack".to_string(),
        "destroy".to_string(),
        format!("--name={}", req.stack),
        "-f".to_string(),
        manifest.display().to_string(),
    ];
    let outcome = finish_status(root, &args, "stack destroy");
    let _ = std::fs::remove_file(&manifest);
    outcome?;
    delonix_node::events::emit(root, "stack", "destroy", &req.stack, &req.stack, None);
    Ok(())
}

/// Runs a mutation and turns a non-zero exit into a `delonix_model::Error` with
/// the captured stderr (the apply/destroy failure the caller reads).
fn finish_status(root: &Path, args: &[String], what: &str) -> delonix_model::Result<()> {
    match run(root, args) {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => {
            let why = String::from_utf8_lossy(&o.stderr);
            let why = why.trim();
            Err(delonix_model::Error::Invalid(if why.is_empty() {
                format!("`delonix {what}` exited {}", o.status)
            } else {
                why.to_string()
            }))
        }
        Err(e) => Err(delonix_model::Error::Invalid(format!(
            "could not run `delonix {what}`: {e}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STACK: &[u8] =
        b"kind: Volume\nmetadata: {name: v}\n---\nkind: Stack\nmetadata: {name: web}\n";

    #[test]
    fn a_stack_name_is_refused_before_anything_is_written() {
        let root = tempfile::tempdir().unwrap();
        let long = "a".repeat(64);
        for bad in [
            "",
            "manifests",
            "gitops.default.web",
            "-x",
            "../x",
            "a b",
            &long,
        ] {
            let plan = PlanStackRequest {
                stack: bad.into(),
                manifest: b"kind: Volume".to_vec(),
                ..Default::default()
            };
            let apply = ApplyStackRequest {
                stack: bad.into(),
                manifest: b"kind: Volume".to_vec(),
                ..Default::default()
            };
            let destroy = DestroyStackRequest {
                stack: bad.into(),
                manifest: b"kind: Volume".to_vec(),
                ..Default::default()
            };
            for err in [
                plan_in(root.path(), &plan).unwrap_err(),
                apply_in(root.path(), &apply).unwrap_err(),
                destroy_in(root.path(), &destroy).unwrap_err(),
            ] {
                assert_eq!(err.code(), tonic::Code::InvalidArgument, "{bad}: {err}");
            }
        }
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }

    /// The CLI writes the plan and this reads it: one spelling.
    #[test]
    fn the_plans_actions_are_read_as_the_cli_writes_them() {
        use delonix_stack::reconcile::Action;
        for (cli, ours) in [
            (Action::NoOp, ChangeAction::NoOp),
            (Action::Create, ChangeAction::Create),
            (Action::Update, ChangeAction::Update),
            (Action::Replace, ChangeAction::Replace),
            (Action::Delete, ChangeAction::Delete),
            (Action::Adopt, ChangeAction::Adopt),
            (Action::Conflict, ChangeAction::Conflict),
        ] {
            let written = serde_json::to_value(cli).unwrap();
            assert_eq!(action_of(written.as_str().unwrap()), ours, "{written}");
        }
    }

    #[test]
    fn the_manifests_own_stack_name_has_to_agree() {
        assert_eq!(checked_stack("t", "web", STACK).unwrap(), "web");
        assert!(checked_stack("t", "other", STACK).is_err());
        assert!(checked_stack("t", "other", b"kind: Volume").is_ok());
        // Not YAML: the CLI is the one that says where.
        assert!(checked_stack("t", "other", b"a: [").is_ok());
    }
}
