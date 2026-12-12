//! The 1:N lowering of a `kind: Pod` with `replicas`, and of the deprecated
//! `kind: Application` (ADR-0123 D1/D2).
//!
//! A `Pod` that writes `replicas: N` lowers at load into N `kind: Pod`
//! INSTANCES named `<name>-<i>`, the same way `kind: Workload` lowers into its
//! child (ADR-0001); a `Pod` without `replicas` is its own single instance and
//! keeps its name. Reusing the Pod executor means `replicas` needs no apply,
//! stamp or presence of its own: each instance flows through the normal
//! per-Kind apply like any other Pod.
//!
//! Scaling is a re-apply with a different `replicas`: the instances that fall
//! away become `Delete`s the normal `--prune` removes, so there is no new
//! reconcile path — the property the lowering approach buys.
//!
//! `kind: Application` was the Kind written for a container service until
//! ADR-0123 reversed ADR-0086 D4. It still loads — as a `Pod` with `replicas`
//! defaulting to 1, so its instances keep the `<name>-<i>` names they already
//! run under — and `manifest::load` says once that it is deprecated.

use delonix_model::{Error, Result};
use serde::Deserialize;

use super::kinds as k;
use super::manifest::ManifestDoc;

/// A guard against a typo (`replicas: 1000000`) turning into a million Pod
/// documents at load. Not a product limit — a sanity ceiling.
const MAX_REPLICAS: u32 = 1024;

/// `spec` of a `kind: Pod` (and of the deprecated `kind: Application`): a
/// [`super::container::PodSpec`] (`containers[]`, `network`, …) plus
/// `replicas`. Each instance is one `kind: Pod` whose spec is this one with
/// `replicas` removed — so `replicas` never reaches the Pod executor, and a
/// `kind: Job` or a `kind: Container`, which take the bare `PodSpec`, never
/// accept it.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub(crate) struct ReplicatedPodSpec {
    /// How many Pod instances to run. With it, each instance is a
    /// `<name>-<i>` Pod; without it, the Pod is its one instance and keeps its
    /// name. Kubernetes: `Deployment.spec.replicas`.
    #[serde(default)]
    pub replicas: Option<u32>,
    /// How a changed spec replaces the instances (ADR-0123 D2). Kubernetes:
    /// `Deployment.spec.strategy`.
    #[serde(default)]
    pub strategy: Option<PodStrategy>,
    /// The rest of the spec IS a `PodSpec`. Read by serde to VALIDATE it on
    /// `lower_pod` (so a missing `containers[]` is caught at load) and to
    /// shape the schema via `#[serde(flatten)]`; the lowering copies the raw spec
    /// (minus `replicas`), so the parsed value itself is never read back.
    #[serde(flatten)]
    pub pod: super::container::PodSpec,
}

/// k8s `Deployment.spec.strategy`, as this engine honours it.
///
/// `Recreate` is what a replace always did here: every instance goes, then
/// every instance comes back. `RollingUpdate` (the default, as in Kubernetes)
/// replaces `maxUnavailable` instances at a time and waits for them to be
/// ready before the next ones go. `maxSurge` has no effect: the instances are
/// `<name>-<i>`, replaced in place, so there is no extra one to surge into —
/// written above 0 it is announced, and kept for the translation.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PodStrategy {
    /// `RollingUpdate` (the default) or `Recreate`.
    #[serde(rename = "type", default)]
    pub kind: Option<String>,
    #[serde(rename = "rollingUpdate", default)]
    pub rolling_update: Option<RollingUpdate>,
}

/// k8s `rollingUpdate`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct RollingUpdate {
    /// Instances replaced at a time: a number, or a percentage of `replicas`
    /// rounded down (default `25%`, never less than 1).
    #[serde(default)]
    pub max_unavailable: Option<IntOrPercent>,
    /// Kept for the translation; no effect on this engine.
    #[serde(default)]
    pub max_surge: Option<IntOrPercent>,
}

/// A count or a percentage, as Kubernetes writes `maxUnavailable`.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub(crate) enum IntOrPercent {
    Int(u32),
    Percent(String),
}

/// The annotation an instance carries naming the Pod it is an instance of.
pub(crate) const REPLICA_OF: &str = "delonix.io/replica-of";
/// The annotation an instance carries saying how a replace treats it:
/// `recreate`, or `rolling:<n>` for `n` instances at a time.
pub(crate) const ROLLOUT: &str = "delonix.io/rollout";

/// How many instances a replace takes down at a time, or `None` for
/// `Recreate` (all of them). Refuses what Kubernetes refuses, and what this
/// engine cannot do: `maxUnavailable: 0`, which only a surge makes safe.
fn rollout_batch(
    kind: &str,
    name: &str,
    spec: &ReplicatedPodSpec,
    replicas: u32,
) -> Result<Option<u32>> {
    let Some(st) = &spec.strategy else {
        return Ok(Some(percent_of(25, replicas).max(1)));
    };
    let bad = |why: &str| {
        Err(Error::Invalid(super::po::tf(
            "{kind} '{name}': spec.strategy: {why}",
            &[("kind", kind), ("name", name), ("why", why)],
        )))
    };
    match st.kind.as_deref().unwrap_or("RollingUpdate") {
        "Recreate" if st.rolling_update.is_some() => bad(super::po::t(
            "`rollingUpdate` goes with `type: RollingUpdate`, not `Recreate`",
        )),
        "Recreate" => Ok(None),
        "RollingUpdate" => {
            let ru = st.rolling_update.as_ref();
            let batch = match ru.and_then(|r| r.max_unavailable.clone()) {
                None => percent_of(25, replicas).max(1),
                // Only a zero WRITTEN is refused: a percentage that rounds
                // down to 0 takes 1 at a time, as Kubernetes' fenceposts do.
                Some(v) => match resolve(&v, replicas) {
                    Some(0) if written_zero(&v) => {
                        return bad(super::po::t(
                            "`maxUnavailable: 0` needs a surge instance, and this engine replaces instances in place — use 1 or more, or `type: Recreate`",
                        ))
                    }
                    Some(n) => n.max(1),
                    None => return bad(super::po::t("`maxUnavailable` is a number or a percentage (`25%`)")),
                },
            };
            if let Some(v) = ru.and_then(|r| r.max_surge.clone()) {
                match resolve(&v, replicas) {
                    None => return bad(super::po::t("`maxSurge` is a number or a percentage (`25%`)")),
                    Some(0) => {}
                    Some(_) => super::output::warn(&super::po::tf(
                        "{kind} '{name}': spec.strategy.rollingUpdate.maxSurge has no effect on this engine — the instances are replaced in place, {n} at a time; the Kubernetes translation keeps it",
                        &[("kind", kind), ("name", name), ("n", &batch.to_string())],
                    )),
                }
            }
            Ok(Some(batch))
        }
        _ => bad(super::po::t("`type` is `RollingUpdate` or `Recreate`")),
    }
}

/// `0` or `0%` as written, as opposed to a percentage that rounds down to 0.
fn written_zero(v: &IntOrPercent) -> bool {
    match v {
        IntOrPercent::Int(n) => *n == 0,
        IntOrPercent::Percent(p) => {
            p.strip_suffix('%')
                .and_then(|p| p.trim().parse::<u32>().ok())
                == Some(0)
        }
    }
}

/// `pct`% of `n`, rounded down.
fn percent_of(pct: u32, n: u32) -> u32 {
    (u64::from(pct) * u64::from(n) / 100) as u32
}

/// A count as written, or a percentage of `replicas` rounded down. `None`
/// when it is neither.
fn resolve(v: &IntOrPercent, replicas: u32) -> Option<u32> {
    match v {
        IntOrPercent::Int(n) => Some(*n),
        IntOrPercent::Percent(p) => {
            let pct: u32 = p.strip_suffix('%')?.trim().parse().ok()?;
            Some(percent_of(pct, replicas))
        }
    }
}

/// Known `spec` keys of a `kind: Pod`: `replicas` plus every `PodSpec` key.
/// Hand-written because a `&'static` list cannot concatenate `POD_SPEC_FIELDS`
/// at compile time; a test below keeps it in step with that list so the two
/// cannot drift.
pub const REPLICATED_POD_SPEC_FIELDS: &[&str] = &[
    "replicas",
    "strategy",
    "containers",
    "initContainers",
    "volumes",
    "network",
    "restartPolicy",
    "hostname",
    "expose",
    "detach",
    "secretFiles",
    "configFiles",
    "shareProcessNamespace",
    "hostAliases",
    "hostPID",
    "hostIPC",
    "hostUsers",
    "cgroupParent",
    "securityContext",
    "networkAlias",
    "knows",
    "netBps",
    "netBurst",
    "terminationGracePeriodSeconds",
    "nodeSelector",
    "tolerations",
    "dependsOn",
];

/// Lowers a written `kind: Pod`: `restartPolicy` defaults to `Always` (a Pod
/// is a service, ADR-0123 D2; a run-to-completion workload is a `kind: Job`),
/// and `replicas: N` becomes N `<name>-<i>` instances. Without `replicas` the
/// Pod is returned as its own single instance, name unchanged.
pub fn lower_pod(doc: &ManifestDoc) -> Result<Vec<ManifestDoc>> {
    let spec: ReplicatedPodSpec = super::manifest::spec_of(doc)?;
    match spec.replicas {
        None => {
            let mut one = doc.clone();
            // A single instance has nothing to roll: replacing it is replacing
            // it. The strategy is checked all the same, so a typo is not kept.
            rollout_batch(&doc.kind, &doc.metadata.name, &spec, 1)?;
            if let Some(m) = one.spec.as_mapping_mut() {
                m.remove(serde_yaml::Value::from("strategy"));
            }
            default_restart_always(&mut one.spec);
            Ok(vec![one])
        }
        Some(n) => lower_instances(doc, n, &spec),
    }
}

/// Lowers a deprecated `kind: Application` as the `Pod` it now is, with
/// `replicas` defaulting to 1 so its instances keep the `<name>-<i>` names they
/// already run under. The deprecation is announced by `manifest::load`, once
/// per load and not once per document.
pub fn lower_application(doc: &ManifestDoc) -> Result<Vec<ManifestDoc>> {
    let spec: ReplicatedPodSpec = super::manifest::spec_of(doc)?;
    lower_instances(doc, spec.replicas.unwrap_or(1), &spec)
}

/// `restartPolicy: Always` when the author wrote none (ADR-0123 D2). Only a
/// written `Pod` or `Application` gets it: `PodSpec`'s own default stays `no`,
/// because a `kind: Container` in Pod shape reads the same struct.
fn default_restart_always(spec: &mut serde_yaml::Value) {
    if let Some(m) = spec.as_mapping_mut() {
        let key = serde_yaml::Value::from("restartPolicy");
        if !m.contains_key(&key) {
            m.insert(key, serde_yaml::Value::from("Always"));
        }
    }
}

/// The 1:N lowering itself: `replicas` `<name>-<i>` instances (`i` from 0),
/// each inheriting the document's namespace/labels/annotations and carrying
/// its spec minus `replicas` — which is exactly a `PodSpec`.
fn lower_instances(
    doc: &ManifestDoc,
    replicas: u32,
    spec: &ReplicatedPodSpec,
) -> Result<Vec<ManifestDoc>> {
    let name = &doc.metadata.name;
    let kind = doc.kind.as_str();
    if replicas == 0 {
        return Err(Error::Invalid(super::po::tf(
            "{kind} '{name}': replicas must be at least 1",
            &[("kind", kind), ("name", name)],
        )));
    }
    if replicas > MAX_REPLICAS {
        return Err(Error::Invalid(super::po::tf(
            "{kind} '{name}': replicas {n} exceeds the limit of {max}",
            &[
                ("kind", kind),
                ("name", name),
                ("n", &replicas.to_string()),
                ("max", &MAX_REPLICAS.to_string()),
            ],
        )));
    }
    // `networkAlias` with more than one replica is REFUSED, not shared.
    //
    // Measured, not assumed: the holder's DNS index inserts an alias with
    // `or_insert` (`infra`, «so an alias can never displace a container that
    // genuinely owns that name»). Each replica is its own pod with its own
    // address, so N replicas writing one alias means the FIRST one to be indexed
    // keeps it and the rest are ignored — in silence. That is not round-robin,
    // it is a single point of failure wearing the name of a load-balanced one.
    //
    // Measured, and NOT the stronger claim that first suggested itself: the
    // alias pass sits behind `dns_state_serves` (`Running|Paused|Created`), so a
    // REMOVED replica does fall out of the index and another replica's alias
    // then wins. What the alias cannot do is spread load at all, and — unlike
    // the Service pass, which uses `service_member_ready` — it is not
    // readiness-aware: it will hand out the address of an instance that is
    // Paused, merely Created, or Running but Unhealthy.
    //
    // `kind: Service` is the thing that actually balances across instances (it
    // has a VIP and picks backends by label), which is why the refusal names it
    // instead of just saying no.
    if replicas > 1 && !spec.pod.network_alias.is_empty() {
        return Err(Error::Invalid(format!(
            "{kind} '{name}': spec.networkAlias cannot be used with replicas {n} — each \
             replica is a pod with its own address, and an alias resolves to exactly ONE of \
             them (the first the holder indexes), so the name would NOT balance across the \
             instances. Declare a `kind: Service` with `selector.matchLabels` instead, or drop \
             to `replicas: 1`",
            n = replicas,
        )));
    }
    // The instance spec is the Application spec minus `replicas` — a `PodSpec`.
    let rollout = match rollout_batch(kind, name, spec, replicas)? {
        None => "recreate".to_string(),
        Some(n) => format!("rolling:{n}"),
    };
    let mut pod_spec = doc.spec.clone();
    if let Some(m) = pod_spec.as_mapping_mut() {
        m.remove(serde_yaml::Value::from("replicas"));
        m.remove(serde_yaml::Value::from("strategy"));
    }
    default_restart_always(&mut pod_spec);
    let mut out = Vec::with_capacity(replicas as usize);
    for i in 0..replicas {
        let mut metadata = doc.metadata.clone();
        metadata.name = format!("{name}-{i}");
        metadata
            .annotations
            .insert(REPLICA_OF.to_string(), name.clone());
        metadata
            .annotations
            .insert(ROLLOUT.to_string(), rollout.clone());
        out.push(ManifestDoc {
            api_version: doc.api_version.clone(),
            kind: k::POD.to_string(),
            metadata,
            spec: pod_spec.clone(),
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(yaml: &str) -> ManifestDoc {
        serde_yaml::from_str(yaml).unwrap()
    }

    /// The hand-written field list is exactly `replicas` + every `PodSpec` key,
    /// so the unknown-field check cannot drift from what a Pod instance accepts.
    #[test]
    fn the_field_list_is_replicas_plus_the_pod_fields() {
        let mut want: Vec<&str> = ["replicas", "strategy"]
            .into_iter()
            .chain(delonix_compute::pod::POD_SPEC_FIELDS.iter().copied())
            .collect();
        want.sort_unstable();
        let mut got: Vec<&str> = REPLICATED_POD_SPEC_FIELDS.to_vec();
        got.sort_unstable();
        assert_eq!(got, want);
    }

    /// An alias shared by N replicas would resolve to exactly ONE of them.
    ///
    /// Not a style rule: the holder's DNS index uses `or_insert`, so the first
    /// replica indexed keeps the name and the rest are ignored in silence. The
    /// manifest would read like round-robin and spread nothing, and the alias
    /// pass is not readiness-aware the way the Service pass is.
    #[test]
    fn an_alias_with_several_replicas_is_refused_and_names_the_service() {
        let d = doc(
            "apiVersion: compute.delonix.io/v1beta1\nkind: Application\nmetadata:\n  name: web\nspec:\n  replicas: 3\n  networkAlias: [web.internal]\n  containers:\n    - name: app\n      image: nginx\n",
        );
        let e = lower_application(&d).expect_err("must refuse").to_string();
        assert!(e.contains("networkAlias"), "{e}");
        // The refusal has to point at the thing that DOES balance, or the author
        // is left with a no and no way forward.
        assert!(e.contains("kind: Service"), "{e}");
    }

    /// One replica is one pod with one address: nothing to collide with.
    #[test]
    fn an_alias_with_one_replica_is_fine() {
        let d = doc(
            "apiVersion: compute.delonix.io/v1beta1\nkind: Application\nmetadata:\n  name: web\nspec:\n  replicas: 1\n  networkAlias: [web.internal]\n  containers:\n    - name: app\n      image: nginx\n",
        );
        let pods = lower_application(&d).expect("one replica");
        assert_eq!(pods.len(), 1);
        // And the alias travels into the instance's spec, rather than being
        // dropped on the way down.
        assert!(pods[0].spec.get("networkAlias").is_some());
    }

    /// The netns fields that have no collision are NOT refused with replicas:
    /// each replica is its own pod with its own address and its own veth, so an
    /// allowlist and a bandwidth cap mean the same thing on each of them.
    #[test]
    fn knows_and_the_cap_are_per_replica_and_not_refused() {
        let d = doc(
            "apiVersion: compute.delonix.io/v1beta1\nkind: Application\nmetadata:\n  name: web\nspec:\n  replicas: 3\n  knows: [db]\n  netBps: 10mbit\n  containers:\n    - name: app\n      image: nginx\n",
        );
        let pods = lower_application(&d).expect("not refused");
        assert_eq!(pods.len(), 3);
        for p in &pods {
            assert!(p.spec.get("knows").is_some());
            assert!(p.spec.get("netBps").is_some());
        }
    }

    /// Default `replicas` is 1 — one Pod instance `<name>-0`, carrying the spec
    /// with `replicas` gone, the Kind flipped to `Pod`, and the metadata inherited.
    #[test]
    fn a_single_replica_lowers_to_one_pod_instance() {
        let pods = lower_application(&doc("apiVersion: compute.delonix.io/v1beta1\n\
             kind: Application\n\
             metadata: { name: web, namespace: shop }\n\
             spec: { containers: [{ name: web, image: nginx }] }\n"))
        .unwrap();
        assert_eq!(pods.len(), 1);
        assert_eq!(pods[0].kind, k::POD);
        assert_eq!(pods[0].metadata.name, "web-0");
        assert_eq!(pods[0].metadata.namespace.as_deref(), Some("shop"));
        assert!(pods[0].spec.get("replicas").is_none());
        assert!(pods[0].spec.get("containers").is_some());
    }

    /// `replicas: N` lowers to N instances `<name>-0..N-1`.
    #[test]
    fn n_replicas_lower_to_n_numbered_instances() {
        let pods = lower_application(&doc("apiVersion: compute.delonix.io/v1beta1\n\
             kind: Application\n\
             metadata: { name: api }\n\
             spec: { replicas: 3, containers: [{ name: api, image: nginx }] }\n"))
        .unwrap();
        let names: Vec<&str> = pods.iter().map(|p| p.metadata.name.as_str()).collect();
        assert_eq!(names, ["api-0", "api-1", "api-2"]);
        assert!(pods.iter().all(|p| p.kind == k::POD));
    }

    /// `replicas: 0` is a mistake, refused — never a silent no-op.
    #[test]
    fn zero_replicas_is_refused() {
        assert!(
            lower_application(&doc("apiVersion: compute.delonix.io/v1beta1\n\
             kind: Application\n\
             metadata: { name: x }\n\
             spec: { replicas: 0, containers: [{ name: x, image: a }] }\n",))
            .is_err()
        );
    }

    fn pod(yaml_spec: &str) -> ManifestDoc {
        doc(&format!(
            "apiVersion: compute.delonix.io/v1beta1\nkind: Pod\n\
             metadata: {{ name: web, namespace: shop }}\nspec: {yaml_spec}\n"
        ))
    }

    /// A Pod without `replicas` is its own single instance: same name, same
    /// Kind, and `restartPolicy: Always` because a Pod is a service now.
    #[test]
    fn a_pod_without_replicas_keeps_its_name_and_restarts_always() {
        let pods = lower_pod(&pod("{ containers: [{ name: web, image: nginx }] }")).unwrap();
        assert_eq!(pods.len(), 1);
        assert_eq!(pods[0].kind, k::POD);
        assert_eq!(pods[0].metadata.name, "web");
        assert_eq!(
            pods[0].spec.get("restartPolicy").and_then(|v| v.as_str()),
            Some("Always")
        );
    }

    /// A restart policy the author wrote is theirs: the default fills a gap,
    /// it never overrides.
    #[test]
    fn a_written_restart_policy_is_kept() {
        let pods = lower_pod(&pod(
            "{ restartPolicy: OnFailure, containers: [{ name: web, image: nginx }] }",
        ))
        .unwrap();
        assert_eq!(
            pods[0].spec.get("restartPolicy").and_then(|v| v.as_str()),
            Some("OnFailure")
        );
    }

    /// `replicas` on a Pod is the same 1:N lowering the Application had, and
    /// every instance restarts `Always` without `replicas` in its spec.
    #[test]
    fn a_pod_with_replicas_lowers_to_numbered_instances() {
        let pods = lower_pod(&pod(
            "{ replicas: 2, terminationGracePeriodSeconds: 30, containers: [{ name: web, image: nginx }] }",
        ))
        .unwrap();
        let names: Vec<&str> = pods.iter().map(|p| p.metadata.name.as_str()).collect();
        assert_eq!(names, ["web-0", "web-1"]);
        for p in &pods {
            assert!(p.spec.get("replicas").is_none());
            assert_eq!(
                p.spec.get("restartPolicy").and_then(|v| v.as_str()),
                Some("Always")
            );
            assert_eq!(
                p.spec
                    .get("terminationGracePeriodSeconds")
                    .and_then(|v| v.as_u64()),
                Some(30)
            );
        }
    }

    /// `replicas: 0` on a Pod is refused and names the Kind it was written as.
    #[test]
    fn zero_replicas_on_a_pod_is_refused_by_kind() {
        let e = lower_pod(&pod(
            "{ replicas: 0, containers: [{ name: web, image: nginx }] }",
        ))
        .unwrap_err()
        .to_string();
        assert!(e.contains("Pod 'web'"), "{e}");
    }

    /// The deprecated Application now restarts `Always` too: it loads as the
    /// Pod it became.
    #[test]
    fn an_application_instance_restarts_always() {
        let pods = lower_application(&doc("apiVersion: compute.delonix.io/v1beta1\n\
             kind: Application\n\
             metadata: { name: web }\n\
             spec: { containers: [{ name: web, image: nginx }] }\n"))
        .unwrap();
        assert_eq!(pods[0].metadata.name, "web-0");
        assert_eq!(
            pods[0].spec.get("restartPolicy").and_then(|v| v.as_str()),
            Some("Always")
        );
    }

    fn strategy(yaml: &str, replicas: u32) -> Result<Option<u32>> {
        let spec: ReplicatedPodSpec = serde_yaml::from_str(yaml).unwrap();
        rollout_batch("Pod", "web", &spec, replicas)
    }

    /// The batch is what Kubernetes would take down: 25% by default, a count
    /// or a percentage rounded down, never 0; `Recreate` takes all.
    #[test]
    fn the_rollout_batch_reads_like_kubernetes_reads_it() {
        let ok = |y: &str, r| strategy(y, r).unwrap();
        assert_eq!(ok("{ containers: [] }", 8), Some(2));
        assert_eq!(
            ok("{ containers: [] }", 3),
            Some(1),
            "25% of 3 rounds to 0, kept at 1"
        );
        assert_eq!(
            ok("{ strategy: { type: Recreate }, containers: [] }", 8),
            None
        );
        let ru = |v: &str| {
            format!(
                "{{ strategy: {{ rollingUpdate: {{ maxUnavailable: {v} }} }}, containers: [] }}"
            )
        };
        assert_eq!(ok(&ru("3"), 8), Some(3));
        assert_eq!(ok(&ru("'50%'"), 8), Some(4));
        assert_eq!(ok(&ru("'10%'"), 8), Some(1), "rounds to 0, takes 1");
        assert!(strategy(&ru("'0%'"), 8).is_err(), "0% written is a zero");
    }

    /// What the engine cannot honour is refused by field, not run differently.
    #[test]
    fn a_strategy_the_engine_cannot_run_is_refused() {
        for (y, needle) in [
            (
                "{ strategy: { rollingUpdate: { maxUnavailable: 0 } }, containers: [] }",
                "maxUnavailable: 0",
            ),
            (
                "{ strategy: { type: Recreate, rollingUpdate: {} }, containers: [] }",
                "rollingUpdate",
            ),
            ("{ strategy: { type: Canary }, containers: [] }", "`type`"),
            (
                "{ strategy: { rollingUpdate: { maxUnavailable: half } }, containers: [] }",
                "percentage",
            ),
        ] {
            let e = strategy(y, 4).unwrap_err().to_string();
            assert!(e.contains("Pod 'web': spec.strategy"), "{e}");
            assert!(e.contains(needle), "{y}: {e}");
        }
    }

    /// Every instance names its Pod and its batch, and none keeps `strategy`
    /// in its spec: the replace reads the annotations, `PodSpec` refuses it.
    #[test]
    fn instances_carry_their_rollout_and_not_the_strategy() {
        let pods = lower_pod(&pod(
            "{ replicas: 4, strategy: { rollingUpdate: { maxUnavailable: 2 } }, containers: [{ name: web, image: nginx }] }",
        ))
        .unwrap();
        assert_eq!(pods.len(), 4);
        for p in &pods {
            assert!(p.spec.get("strategy").is_none());
            assert_eq!(
                p.metadata.annotations.get(REPLICA_OF).map(String::as_str),
                Some("web")
            );
            assert_eq!(
                p.metadata.annotations.get(ROLLOUT).map(String::as_str),
                Some("rolling:2")
            );
        }
        let pods = lower_pod(&pod(
            "{ replicas: 2, strategy: { type: Recreate }, containers: [{ name: web, image: nginx }] }",
        ))
        .unwrap();
        assert_eq!(
            pods[0]
                .metadata
                .annotations
                .get(ROLLOUT)
                .map(String::as_str),
            Some("recreate")
        );
    }

    /// One Pod without `replicas` is one Pod: the strategy is checked, then
    /// dropped, so a bad one is refused even where it would change nothing.
    #[test]
    fn a_single_pod_checks_its_strategy_and_drops_it() {
        let pods = lower_pod(&pod(
            "{ strategy: { type: Recreate }, containers: [{ name: web, image: nginx }] }",
        ))
        .unwrap();
        assert!(pods[0].spec.get("strategy").is_none());
        assert!(lower_pod(&pod(
            "{ strategy: { rollingUpdate: { maxUnavailable: 0 } }, containers: [{ name: web, image: nginx }] }",
        ))
        .is_err());
    }
}
