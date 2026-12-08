//! Re-pointing a `kind: Bucket` onto another backend or another S3 `uid` must be
//! REFUSED, not converged in silence.
//!
//! THE DEFECT THIS LOCKS. `reconcile::hot_fields` listed every compared field of
//! this Kind as hot, on the written premise that «an object store has no identity
//! to destroy and no data on the node». It has one: the `cephRgw` backend
//! provisions a tenant S3 user with `radosgw-admin` and hands its keys back in a
//! generated `kind: Secret`, and the node's record is the ONLY handle to it —
//! `objectstorage::Rm` removes that user only when the record still says
//! `backend == cephRgw` AND still carries its `uid`. `converge_doc` re-materializes
//! WHOLE, so a changed `backend` or `uid` overwrote exactly those two fields.
//!
//! Measured on `main` (f36e7969) against a seeded `cephRgw` record:
//! `backend: cephRgw → external` planned as an ordinary live update, printed
//! `uid: loja → ∅` while doing it, applied with rc=0 and «updating 4 field(s)
//! live», left `uid` out of the record and left the generated `secret/loja-s3`
//! behind with its access key and secret key and no user. `bucket rm` then
//! answered «removed (record only — the external store and its Secret are left as
//! they were)» — true of the external store, and silently false of the Ceph
//! identity, which stays live on the gateway with nothing on the node able to
//! name it.
//!
//! THE SHAPE OF THE FIX is the one `Volume`'s `parent` already documents four
//! arms above in the same table: a re-point whose predecessor cannot be reached
//! afterwards is COLD, «which turns a silent move into a refused `Replace`».
//! This Kind has no teardown (ADR-0081: a tenant's objects are not the engine's
//! to delete), so the refusal is the «remove it on purpose» sentence of
//! `stack::no_teardown_reason` — and it is refused BEFORE the apply starts, not
//! from inside `destroy_for_replace` after it has announced «recreating».
//!
//! WHY THE CONTROLS MATTER AS MUCH. Making the whole Kind cold would pass every
//! regression test above and break every legitimate change: the endpoint a
//! consumer reads, the quota ceiling, the bucket name. `bucket` is deliberately
//! still hot — the old bucket keeps the same owner and the same keys, so nothing
//! becomes unreachable — and the two controls below are the ones that would fail
//! if the fix were «refuse more».
//!
//! No Ceph is needed: every refusal lands before the gateway is reached, and the
//! controls use the `external` backend, which provisions nothing.

use std::path::PathBuf;
use std::process::{Command, Output};

struct Node {
    dir: tempfile::TempDir,
}

impl Node {
    fn new() -> Self {
        Node {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn root(&self) -> PathBuf {
        self.dir.path().join("root")
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_delonix"))
            .env("NO_COLOR", "1")
            .env("DELONIX_ROOT", self.root())
            .env("DELONIX_NET_RUNTIME_DIR", self.dir.path().join("net"))
            .args(args)
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "`{}` failed:\n{}{}",
            args.join(" "),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// A node that ALREADY has a provisioned `cephRgw` store: the record the
    /// engine itself writes (read back by `bucket inspect` in every test below),
    /// plus the generated Secret, created through the real `secret create` so the
    /// vault's own encryption writes it.
    fn with_provisioned_store(&self) -> &Self {
        self.ok(&[
            "secret",
            "create",
            "loja-s3",
            "--from-literal",
            "accessKey=AKIAFAKE0001",
            "--from-literal",
            "secretKey=chave-viva",
            "--from-literal",
            "bucket=fotos",
        ]);
        let dir = self.root().join("objectstores");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("loja.json"),
            r#"{ "record_format": 1, "name": "loja", "backend": "cephRgw",
                 "bucket": "fotos", "uid": "loja",
                 "endpoint": "http://rgw.local:8080",
                 "credentials_secret_out": "loja-s3", "owner": "lojastack",
                 "last_applied": { "backend": "cephRgw", "bucket": "fotos",
                                   "uid": "loja",
                                   "endpoint": "http://rgw.local:8080" },
                 "protect": false, "generation": 1, "observed_generation": 1,
                 "stored_version": "storage.delonix.io/v1beta1" }"#,
        )
        .unwrap();
        self
    }

    fn manifest(&self, name: &str, body: &str) -> PathBuf {
        let p = self.dir.path().join(name);
        std::fs::write(&p, body).unwrap();
        p
    }

    fn plan(&self, body: &str) -> Output {
        let f = self.manifest("plan.yaml", body);
        self.run(&[
            "stack",
            "plan",
            "--name",
            "lojastack",
            "-f",
            f.to_str().unwrap(),
        ])
    }

    fn apply(&self, body: &str, flags: &[&str]) -> Output {
        let f = self.manifest("apply.yaml", body);
        let mut args = vec!["stack", "apply", "--name", "lojastack", "-f"];
        args.push(f.to_str().unwrap());
        args.extend_from_slice(flags);
        self.run(&args)
    }

    /// The S3 user id the RECORD still names — the engine's only handle to the
    /// identity on the gateway, and the thing this whole file is about. No `-o`
    /// view exposes it (`bucket inspect` shows what a consumer needs), so it is
    /// read where the engine keeps it.
    fn record_uid(&self) -> Option<String> {
        let raw = std::fs::read_to_string(self.root().join("objectstores/loja.json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        v.get("uid").and_then(|u| u.as_str()).map(str::to_owned)
    }

    /// The value `bucket inspect` prints for a field, by the line that carries it.
    fn inspected(&self, field: &str) -> String {
        let out = self.ok(&["bucket", "inspect", "loja"]);
        let line = out
            .lines()
            .find(|l| l.starts_with(field))
            .unwrap_or_else(|| panic!("no `{field}` line in:\n{out}"));
        line.split_once(':').unwrap().1.trim().to_owned()
    }
}

const TO_EXTERNAL: &str = "\
apiVersion: storage.delonix.io/v1beta1
kind: Bucket
metadata: { name: loja }
spec:
  backend: external
  bucket: fotos
  external:
    endpoint: https://s3.outro.example
    credentialsSecret: chaves-do-inquilino
";

const ANOTHER_UID: &str = "\
apiVersion: storage.delonix.io/v1beta1
kind: Bucket
metadata: { name: loja }
spec:
  backend: cephRgw
  bucket: fotos
  cephRgw:
    uid: loja-nova
    endpoint: http://rgw.local:8080
";

/// The row the plan prints for the resource, so an assertion cannot be satisfied
/// by the legend, the summary or the advice paragraph below them.
fn row<'a>(plan: &'a str, name: &str) -> &'a str {
    plan.lines()
        .find(|l| l.contains(name))
        .unwrap_or_else(|| panic!("no row for `{name}` in:\n{plan}"))
}

#[test]
fn the_plan_calls_a_backend_repoint_a_replace_and_names_both_cold_fields() {
    let n = Node::new();
    n.with_provisioned_store();
    let out = n.plan(TO_EXTERNAL);
    let plan = String::from_utf8_lossy(&out.stdout);
    let r = row(&plan, "Bucket/loja");
    assert!(r.contains("-/+"), "not planned as a replace: {r}");
    assert!(r.contains("backend"), "the cold field is not named: {r}");
    assert!(r.contains("uid"), "the cold field is not named: {r}");
    assert!(
        plan.contains("Summary: 1 to replace"),
        "the summary still counts it as an update:\n{plan}"
    );
}

#[test]
fn an_apply_that_would_abandon_the_identity_is_refused() {
    let n = Node::new();
    n.with_provisioned_store();
    let out = n.apply(TO_EXTERNAL, &[]);
    assert!(!out.status.success(), "the apply did NOT refuse");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("nothing was changed"),
        "the refusal does not promise it changed nothing:\n{err}"
    );
    // The handle is the point: both halves of it survive.
    assert_eq!(n.record_uid().as_deref(), Some("loja"));
    assert_eq!(n.inspected("Backend"), "cephRgw");
    assert_eq!(n.inspected("Secret"), "loja-s3");
    // And so does the Secret those keys live in.
    assert!(n.ok(&["secret", "ls"]).contains("loja-s3"));
}

#[test]
fn naming_the_resource_does_not_authorise_abandoning_it() {
    let n = Node::new();
    n.with_provisioned_store();
    for flags in [["--replace", "Bucket/loja"], ["--replace", "all"]] {
        let out = n.apply(TO_EXTERNAL, &flags);
        assert!(
            !out.status.success(),
            "`{}` authorised the re-point",
            flags.join(" ")
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("Remove the S3 identity on purpose"),
            "`{}` did not answer with the on-purpose path:\n{err}",
            flags.join(" ")
        );
        // Refused BEFORE the apply starts: `destroy_for_replace` used to print
        // this first and fail afterwards, which reads as a recreate that broke.
        let out_s = String::from_utf8_lossy(&out.stdout);
        assert!(
            !out_s.contains("recreating"),
            "`{}` announced a recreate it then refused:\n{out_s}",
            flags.join(" ")
        );
        assert_eq!(n.record_uid().as_deref(), Some("loja"));
    }
}

#[test]
fn re_pointing_only_the_uid_is_refused_too() {
    let n = Node::new();
    n.with_provisioned_store();
    let plan = String::from_utf8_lossy(&n.plan(ANOTHER_UID).stdout).into_owned();
    let r = row(&plan, "Bucket/loja");
    assert!(r.contains("-/+"), "a uid re-point still plans as live: {r}");
    let out = n.apply(ANOTHER_UID, &[]);
    assert!(!out.status.success(), "the apply did NOT refuse");
    assert_eq!(n.record_uid().as_deref(), Some("loja"));
}

/// CONTROL. The quota ceiling of a `cephRgw` store is set on an identity that
/// already exists, so it must stay a live update — this is the assertion that
/// fails if the fix is «make the Kind cold» instead of «make the handle cold».
#[test]
fn a_quota_change_is_still_a_live_update() {
    let n = Node::new();
    n.with_provisioned_store();
    let plan = String::from_utf8_lossy(
        &n.plan(
            "\
apiVersion: storage.delonix.io/v1beta1
kind: Bucket
metadata: { name: loja }
spec:
  backend: cephRgw
  bucket: fotos
  cephRgw:
    uid: loja
    endpoint: http://rgw.local:8080
    quota:
      maxSize: 100G
",
        )
        .stdout,
    )
    .into_owned();
    let r = row(&plan, "Bucket/loja");
    assert!(
        r.contains('~'),
        "a quota change no longer converges live: {r}"
    );
    assert!(
        plan.contains("Summary: 1 to update"),
        "a quota change is no longer an update:\n{plan}"
    );
}

/// CONTROL, applied for real. An `external` store provisions nothing, so its
/// whole surface — the bucket included — still converges live, end to end.
#[test]
fn an_external_store_still_converges_live_bucket_and_all() {
    let n = Node::new();
    let first = "\
apiVersion: storage.delonix.io/v1beta1
kind: Bucket
metadata: { name: loja }
spec:
  backend: external
  bucket: fotos
  external:
    endpoint: https://s3.outro.example
    credentialsSecret: chaves-do-inquilino
";
    let out = n.apply(first, &[]);
    assert!(
        out.status.success(),
        "the first apply failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let changed = "\
apiVersion: storage.delonix.io/v1beta1
kind: Bucket
metadata: { name: loja }
spec:
  backend: external
  bucket: frios
  external:
    endpoint: https://s3.outro.example
    region: eu-west-1
    credentialsSecret: chaves-do-inquilino
";
    let plan = String::from_utf8_lossy(&n.plan(changed).stdout).into_owned();
    let r = row(&plan, "Bucket/loja");
    assert!(
        r.contains('~'),
        "an external change no longer converges live: {r}"
    );
    let out = n.apply(changed, &[]);
    assert!(
        out.status.success(),
        "the live change was refused:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(n.inspected("Bucket"), "frios");
    assert_eq!(n.inspected("Region"), "eu-west-1");
}
