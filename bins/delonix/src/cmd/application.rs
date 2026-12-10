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
    /// The rest of the spec IS a `PodSpec`. Read by serde to VALIDATE it on
    /// `lower_pod` (so a missing `containers[]` is caught at load) and to
    /// shape the schema via `#[serde(flatten)]`; the lowering copies the raw spec
    /// (minus `replicas`), so the parsed value itself is never read back.
    #[serde(flatten)]
    pub pod: super::container::PodSpec,
}

/// Known `spec` keys of a `kind: Pod`: `replicas` plus every `PodSpec` key.
/// Hand-written because a `&'static` list cannot concatenate `POD_SPEC_FIELDS`
/// at compile time; a test below keeps it in step with that list so the two
/// cannot drift.
pub const REPLICATED_POD_SPEC_FIELDS: &[&str] = &[
    "replicas",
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
    let mut pod_spec = doc.spec.clone();
    if let Some(m) = pod_spec.as_mapping_mut() {
        m.remove(serde_yaml::Value::from("replicas"));
    }
    default_restart_always(&mut pod_spec);
    let mut out = Vec::with_capacity(replicas as usize);
    for i in 0..replicas {
        let mut metadata = doc.metadata.clone();
        metadata.name = format!("{name}-{i}");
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
        let mut want: Vec<&str> = std::iter::once("replicas")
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
}
