//! ADR-0127 D2: a compose file lowered into the Kinds `stack apply` reads.
//!
//! A `kind: Stack` with `spec.compose: compose.yaml` expands, when it loads,
//! into one `kind: Pod` per service, one `kind: Volume` per volume, one
//! `kind: Network` per network, one `kind: Image` per build and one
//! `kind: Secret` per `env_file`. From there the Stack is an ordinary manifest:
//! `stack plan` shows the services, `manifest convert --to k8s` translates
//! them, and a `GitOpsSource` applies them.
//!
//! `delonix compose up` keeps its own direct path (`translate`). This module
//! reads the file through the SAME loader (`load_compose`: interpolation, the
//! unsupported-key check, `extends:`, the `depends_on` graph) and the same
//! helpers for every value both paths compute (limits, ulimits, the grace
//! period, the health timings, the names of networks and volumes), so the two
//! paths cannot read one file two ways.
//!
//! Every service key `compose up` accepts has a row in
//! [`SERVICE_DESTINATIONS`], and every top-level key a row in
//! [`TOP_DESTINATIONS`]: a test refuses a key the compose loader accepts and
//! this table does not place, so a field added to compose later cannot reach
//! the lowering without a decision.

use super::*;

/// Where each compose SERVICE key goes in the lowered documents.
///
/// «Refused» rows name the values this lowering refuses and why; a value they
/// do not name lowers. The text is the destination as a reader of the Pod
/// would look for it.
///
/// The gate's table, not the product's: the ADR carries the same rows, and
/// [`tests::the_adr_carries_this_table`] keeps the two equal.
#[cfg(test)]
pub(crate) const SERVICE_DESTINATIONS: &[(&str, &str)] = &[
    ("image", "containers[0].image"),
    (
        "build",
        "a `kind: Image` with `build`; its tag is containers[0].image",
    ),
    ("extends", "resolved before the lowering, as `compose up` does"),
    ("environment", "containers[0].env; a name with no value is refused"),
    (
        "env_file",
        "a `kind: Secret` with `fromEnvFile` per file, read with containers[0].envFrom.secretRef",
    ),
    (
        "ports",
        "containers[0].ports (hostIP, hostPort, containerPort, protocol); a port with no host port is refused",
    ),
    (
        "volumes",
        "spec.volumes + containers[0].volumeMounts: a named or anonymous volume is a persistentVolumeClaim, a bind is a hostPath, a tmpfs mount is an emptyDir",
    ),
    ("command", "containers[0].args"),
    (
        "entrypoint",
        "containers[0].command; an empty one (clear the image's) is refused",
    ),
    (
        "depends_on",
        "spec.dependsOn: service_started → Started, service_healthy → Ready, service_completed_successfully → Completed",
    ),
    (
        "healthcheck",
        "containers[0].readinessProbe.exec with the four timings written out; one without `test:` (the image's own) is refused",
    ),
    (
        "restart",
        "spec.restartPolicy (no → Never, always → Always, on-failure → OnFailure, else as written); absent is Never, as in compose",
    ),
    (
        "networks",
        "spec.network (the first); a second network and ipv4_address are refused",
    ),
    ("labels", "metadata.labels of the Pod"),
    ("working_dir", "containers[0].workingDir"),
    (
        "user",
        "containers[0].securityContext.runAsUser/runAsGroup; a user or group by name is refused",
    ),
    ("cap_add", "containers[0].securityContext.capabilities.add"),
    ("cap_drop", "containers[0].securityContext.capabilities.drop"),
    ("privileged", "containers[0].securityContext.privileged"),
    (
        "tmpfs",
        "an emptyDir with medium Memory, mounted there; one with options is refused",
    ),
    ("extra_hosts", "spec.hostAliases"),
    (
        "deploy",
        "deploy.replicas → spec.replicas; deploy.resources.limits → containers[0].resources.limits",
    ),
    ("container_name", "the Pod's name (else `<project>-<service>`)"),
    ("hostname", "spec.hostname"),
    (
        "read_only",
        "containers[0].securityContext.readOnlyRootFilesystem",
    ),
    (
        "profiles",
        "a service with a profile is not lowered: no profile is asked for",
    ),
    (
        "secrets",
        "refused: a `kind: Secret` cannot yet hold a whole file under one key",
    ),
    (
        "configs",
        "refused: a `kind: Secret` cannot yet hold a whole file under one key",
    ),
    (
        "shm_size",
        "refused: an emptyDir has no size here, and compose's /dev/shm has one",
    ),
    (
        "stop_grace_period",
        "spec.terminationGracePeriodSeconds",
    ),
    (
        "stop_signal",
        "refused: a Pod has no `lifecycle.stopSignal` yet (ADR-0135 F1, its Pod half)",
    ),
    (
        "expose",
        "checked and left out, as `compose up` does: every port of a service is reachable on its network",
    ),
    (
        "mem_limit",
        "containers[0].resources.limits.memory, in binary units (512m → 512Mi)",
    ),
    (
        "cpus",
        "containers[0].resources.limits.cpu, in millicores (0.5 → 500m)",
    ),
    ("ulimits", "containers[0].ulimit"),
];

/// Where each compose TOP-LEVEL key goes.
#[cfg(test)]
pub(crate) const TOP_DESTINATIONS: &[(&str, &str)] = &[
    ("version", "ignored, as by `compose up`"),
    (
        "name",
        "the project: the prefix of every lowered name (else the compose file's folder)",
    ),
    ("services", "one `kind: Pod` each"),
    (
        "networks",
        "one `kind: Network` each, `<project>_<key>`; an external one is only referenced",
    ),
    (
        "volumes",
        "one `kind: Volume` each, `<project>_<key>`, with `x-delonix-size` as its `quota`; an external one is only referenced",
    ),
    ("secrets", "refused with the service key that uses one"),
    ("configs", "refused with the service key that uses one"),
];

/// The annotation a lowered document carries: the compose project it came
/// from. Never the label `compose up` stamps (`COMPOSE_PROJECT_LABEL`) — that
/// one makes `compose down` treat a container as its own, and a Stack's Pod is
/// the Stack's.
pub(crate) const LOWERED_PROJECT: &str = "delonix.io/compose-lowered-project";
/// The annotation naming the compose service a `kind: Pod` was lowered from.
pub(crate) const LOWERED_SERVICE: &str = "delonix.io/compose-lowered-service";

/// Lowers the compose file a `kind: Stack` names in `spec.compose`.
///
/// `rel` is the path as written, relative to `stack_dir` — the folder of the
/// `stack.yaml`, which is also what `fromEnvFile` is resolved against when the
/// generated Secrets are applied. `namespace` is the Stack's, given to every
/// document.
pub(crate) fn lower_stack_compose(
    stack: &str,
    rel: &str,
    stack_dir: &Path,
    namespace: Option<&str>,
) -> Result<Vec<ManifestDoc>> {
    let owner = format!("Stack '{stack}': spec.compose");
    let stack_dir = if stack_dir.is_absolute() {
        stack_dir.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(stack_dir))
            .unwrap_or_else(|_| stack_dir.to_path_buf())
    };
    let path = stack_dir.join(rel);
    if !path.is_file() {
        return Err(Error::Invalid(format!(
            "{owner}: '{rel}' is not a file next to the stack ({})",
            path.display()
        )));
    }
    let (compose, project, base_dir, _) = load_compose(vec![path])?;
    if !valid_compose_project_name(&project) {
        return Err(Error::Invalid(format!(
            "{owner}: invalid project name '{project}' (only lowercase letters, digits, '_'/'-', must start with a letter or digit)"
        )));
    }
    check_drivers(&compose)?;
    let active = active_services(&compose, &[]);
    let order = topo_sort(&compose.services, &active)?;
    let network_names = resolve_network_names(&project, &compose);
    let volume_names = resolve_volume_names(&project, &compose);
    let ns = namespace.map(str::to_string);
    let doc = |kind: &str, name: &str, spec: serde_json::Value| -> Result<ManifestDoc> {
        let mut annotations = BTreeMap::new();
        annotations.insert(LOWERED_PROJECT.to_string(), project.clone());
        Ok(ManifestDoc {
            api_version: crate::cmd::kinds::all()
                .find(|f| f.kind == kind)
                .map(|f| f.api_version)
                .unwrap_or("delonix.io/v1")
                .to_string(),
            kind: kind.to_string(),
            metadata: Metadata {
                name: name.to_string(),
                namespace: ns.clone(),
                labels: BTreeMap::new(),
                annotations,
            },
            spec: serde_yaml::to_value(spec).map_err(|e| {
                Error::Invalid(format!(
                    "{owner}: internal error building {kind} '{name}': {e}"
                ))
            })?,
        })
    };

    let mut out: Vec<ManifestDoc> = Vec::new();
    for (key, net) in &compose.networks {
        if !net.external {
            out.push(doc(k::NETWORK, &network_names[key], serde_json::json!({}))?);
        }
    }
    let default_net = network_names["default"].clone();
    // As `compose up` does: only for the services that name no network.
    if uses_default(&compose, &order) && !out.iter().any(|d| d.metadata.name == default_net) {
        out.push(doc(k::NETWORK, &default_net, serde_json::json!({}))?);
    }
    for (key, vol) in &compose.volumes {
        let spec = volume_spec(key, vol)?;
        if !vol.external {
            out.push(doc(k::VOLUME, &volume_names[key], spec)?);
        }
    }

    // One Secret per DISTINCT env file, in first-use order: the templates point
    // every service at the same `.env`, and N copies of one file would be N
    // secrets to rotate.
    let mut env_secrets: Vec<(PathBuf, String)> = Vec::new();
    let mut images: Vec<ManifestDoc> = Vec::new();
    let mut pods: Vec<ManifestDoc> = Vec::new();
    for name in &order {
        let svc = &compose.services[name];
        let svc_owner = format!("compose service '{name}'");
        let pod_name = pod_name_of(&project, name, svc);
        let image = service_image(&project, name, svc, &base_dir, &mut images)?;
        let mut env_from = Vec::new();
        for f in svc.env_file.clone().into_vec() {
            let abs = base_dir.join(&f);
            let secret = match env_secrets.iter().find(|(p, _)| *p == abs) {
                Some((_, s)) => s.clone(),
                None => {
                    let s = env_secret_name(&project, &f);
                    if env_secrets.iter().any(|(_, other)| *other == s) {
                        return Err(Error::Invalid(format!(
                            "{svc_owner}: env_file '{f}' and another env file both become Secret '{s}' — rename one"
                        )));
                    }
                    let from = abs
                        .strip_prefix(&stack_dir)
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|_| abs.clone());
                    out.push(doc(
                        k::SECRET,
                        &s,
                        serde_json::json!({ "fromEnvFile": from.to_string_lossy() }),
                    )?);
                    env_secrets.push((abs, s.clone()));
                    s
                }
            };
            env_from.push(serde_json::json!({ "secretRef": { "name": secret } }));
        }
        let lowered = lower_service(
            &svc_owner,
            &project,
            name,
            svc,
            &compose,
            &base_dir,
            &network_names,
            &volume_names,
            image,
            env_from,
        )?;
        let mut pod = doc(k::POD, &pod_name, lowered)?;
        pod.metadata
            .annotations
            .insert(LOWERED_SERVICE.to_string(), name.clone());
        for kv in svc.labels.to_kv_pairs() {
            let (k, v) = kv.split_once('=').unwrap_or((kv.as_str(), ""));
            pod.metadata.labels.insert(k.to_string(), v.to_string());
        }
        pods.push(pod);
    }
    for mut img in images {
        img.metadata.namespace = ns.clone();
        img.metadata
            .annotations
            .insert(LOWERED_PROJECT.to_string(), project.clone());
        out.push(img);
    }
    out.extend(pods);
    Ok(out)
}

/// The name `compose up` gives the service's first container, which is the
/// name its Pod takes.
fn pod_name_of(project: &str, service: &str, svc: &ComposeService) -> String {
    svc.container_name
        .clone()
        .unwrap_or_else(|| format!("{project}-{service}"))
}

/// A Secret name for an env file: the project, then the path with every run of
/// other characters turned into one `-` (`.env` → `<project>-env`).
fn env_secret_name(project: &str, file: &str) -> String {
    let mut slug = String::new();
    for c in file.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c);
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    format!("{project}-{}", slug.trim_matches('-'))
}

/// The image a service runs, and the `kind: Image` that builds it when it has a
/// `build:` — the same tag and the same one-build-per-tag rule as `translate`.
fn service_image(
    project: &str,
    name: &str,
    svc: &ComposeService,
    base_dir: &Path,
    images: &mut Vec<ManifestDoc>,
) -> Result<String> {
    let Some(build) = &svc.build else {
        return svc.image.clone().ok_or_else(|| {
            Error::Invalid(format!(
                "compose: service '{name}' has neither `image` nor `build`"
            ))
        });
    };
    let tag = svc
        .image
        .clone()
        .unwrap_or_else(|| compose_scoped_name(project, name));
    let mut doc = service_build_to_image_doc(name, build, base_dir, &tag)?;
    doc.metadata.name = format!("{project}-{name}-image");
    let built = |d: &ManifestDoc| d.spec.get("build").and_then(|b| b.get("tag")).cloned();
    match images.iter().find(|d| built(d) == built(&doc)) {
        Some(prev) if prev.spec == doc.spec => {}
        Some(_) => {
            return Err(Error::Invalid(format!(
                "compose: service '{name}': image '{tag}' is also built by another service from \
                 a different build — give each build its own `image:`"
            )))
        }
        None => images.push(doc),
    }
    Ok(tag)
}

/// The `spec` of the Pod one service lowers to.
#[allow(clippy::too_many_arguments)]
fn lower_service(
    owner: &str,
    project: &str,
    name: &str,
    svc: &ComposeService,
    compose: &ComposeFile,
    base_dir: &Path,
    network_names: &BTreeMap<String, String>,
    volume_names: &BTreeMap<String, String>,
    image: String,
    env_from: Vec<serde_json::Value>,
) -> Result<serde_json::Value> {
    use serde_json::{json, Map, Value};
    let refuse = |what: String| Err(Error::Invalid(format!("{owner}: {what}")));
    if !svc.secrets.is_empty() || !svc.configs.is_empty() {
        let key = if svc.secrets.is_empty() {
            "configs"
        } else {
            "secrets"
        };
        return refuse(format!(
            "`{key}:` is not lowered — a `kind: Secret` cannot yet hold a whole file under one \
             key. Use `env_file:`, or run it with `delonix compose up`"
        ));
    }
    if svc.stop_signal.is_some() {
        return refuse(
            "`stop_signal:` is not lowered — a Pod has no `lifecycle.stopSignal` yet \
             (ADR-0135 F1). Run it with `delonix compose up`"
                .to_string(),
        );
    }
    if svc.shm_size.is_some() {
        return refuse(
            "`shm_size:` is not lowered — an emptyDir has no size here, and compose's /dev/shm \
             has one. Run it with `delonix compose up`"
                .to_string(),
        );
    }
    let replicas = svc.deploy.as_ref().and_then(|d| d.replicas).unwrap_or(1);
    if replicas == 0 {
        return refuse("deploy.replicas=0 is not supported — remove the service instead".into());
    }
    if replicas > 1 && svc.container_name.is_some() {
        return refuse(format!(
            "container_name is incompatible with deploy.replicas={replicas} — every replica \
             would collide on that one name"
        ));
    }
    validate_expose(&svc.expose, name)?;

    let mut spec = Map::new();
    let mut c = Map::new();
    c.insert("name".into(), json!(name));
    c.insert("image".into(), json!(image));
    if let Some(ep) = &svc.entrypoint {
        let argv = compose_cmd_argv(ep)?;
        if argv.is_empty() {
            return refuse(
                "an empty `entrypoint:` clears the image's, and a Pod has no way to say so — \
                 write the program to run"
                    .into(),
            );
        }
        c.insert("command".into(), json!(argv));
    }
    if let Some(cmd) = &svc.command {
        let argv = compose_cmd_argv(cmd)?;
        if !argv.is_empty() {
            c.insert("args".into(), json!(argv));
        }
    }
    if let Some(wd) = &svc.working_dir {
        c.insert("workingDir".into(), json!(wd));
    }

    // Ports: a Pod publishes only what names a host port.
    let mut ports = Vec::new();
    for p in &svc.ports {
        let (host_ip, host, target, proto) = match p {
            ComposePort::Short(s) => {
                let (body, proto) = match s.rsplit_once('/') {
                    Some((b, p)) => (b, p.to_string()),
                    None => (s.as_str(), "tcp".to_string()),
                };
                let parts: Vec<&str> = body.rsplitn(3, ':').collect();
                match parts.as_slice() {
                    [target, host] => (None, host.to_string(), target.to_string(), proto),
                    [target, host, ip] => (
                        Some(ip.to_string()),
                        host.to_string(),
                        target.to_string(),
                        proto,
                    ),
                    _ => {
                        return refuse(format!(
                            "port '{s}' names no host port — `compose up` draws a random one, \
                             and a Pod publishes only a hostPort. Write `<host>:{s}`"
                        ))
                    }
                }
            }
            ComposePort::Long {
                target,
                published,
                protocol,
                host_ip,
            } => match published {
                Some(h) => (
                    host_ip.clone(),
                    h.as_string(),
                    target.as_string(),
                    protocol.clone().unwrap_or_else(|| "tcp".into()),
                ),
                None => {
                    return refuse(format!(
                        "port {} has no `published:` — `compose up` draws a random one, and a \
                         Pod publishes only a hostPort",
                        target.as_string()
                    ))
                }
            },
        };
        if replicas > 1 {
            return refuse(format!(
                "deploy.replicas={replicas} with a host port would collide across replicas"
            ));
        }
        let port_number = |v: &str, what: &str| -> Result<u16> {
            v.parse::<u16>().ok().filter(|n| *n > 0).ok_or_else(|| {
                Error::Invalid(format!(
                    "{owner}: port {what} '{v}' is not a port number (a range is not lowered)"
                ))
            })
        };
        let mut port = Map::new();
        port.insert(
            "containerPort".into(),
            json!(port_number(&target, "target")?),
        );
        port.insert("hostPort".into(), json!(port_number(&host, "host")?));
        if proto != "tcp" {
            port.insert("protocol".into(), json!(proto.to_uppercase()));
        }
        if let Some(ip) = host_ip {
            port.insert("hostIP".into(), json!(ip));
        }
        ports.push(Value::Object(port));
    }
    if !ports.is_empty() {
        c.insert("ports".into(), Value::Array(ports));
    }

    let mut env = Vec::new();
    for kv in svc.environment.to_kv_pairs() {
        match kv.split_once('=') {
            Some((k, v)) => env.push(json!({ "name": k, "value": v })),
            None => {
                return refuse(format!(
                    "environment '{kv}' has no value — `compose up` passes nothing for it either; \
                     write `{kv}=<value>`, or put it in the env_file"
                ))
            }
        }
    }
    if !env.is_empty() {
        c.insert("env".into(), Value::Array(env));
    }
    if !env_from.is_empty() {
        c.insert("envFrom".into(), Value::Array(env_from));
    }

    // Volumes and tmpfs.
    let anon_names = anonymous_volume_names(project, name, &svc.volumes);
    let mut anon = anon_names.iter();
    let mut volumes: Vec<Value> = Vec::new();
    let mut mounts: Vec<Value> = Vec::new();
    let mut add = |volume: Value, target: &str, ro: bool| {
        let vname = format!("v{}", volumes.len());
        let mut v = volume;
        v["name"] = json!(vname);
        volumes.push(v);
        let mut m = json!({ "name": vname, "mountPath": target });
        if ro {
            m["readOnly"] = json!(true);
        }
        mounts.push(m);
    };
    let source = |src: &str| -> Result<Value> {
        if src.starts_with('/') || src.starts_with('.') {
            let p = Path::new(src);
            // `./tls` joined as written reads `<dir>/./tls` in every Pod and
            // every translated Deployment. Re-collecting the components drops
            // the `.`: `components()` normalizes it away.
            let abs: PathBuf = base_dir.join(p).components().collect();
            Ok(json!({ "hostPath": { "path": abs.to_string_lossy() } }))
        } else {
            let real = volume_names.get(src).ok_or_else(|| {
                Error::Invalid(format!(
                    "compose: service '{name}' references undefined volume '{src}' (declare it under top-level `volumes:`)"
                ))
            })?;
            Ok(json!({ "persistentVolumeClaim": { "claimName": real } }))
        }
    };
    for m in &svc.volumes {
        match m {
            ComposeVolumeMount::Short(s) if !s.contains(':') => {
                if !s.starts_with('/') {
                    return refuse(format!("volume '{s}': target must be absolute"));
                }
                let real = anon.next().expect("one name per anonymous mount");
                add(
                    json!({ "persistentVolumeClaim": { "claimName": real } }),
                    s,
                    false,
                );
            }
            ComposeVolumeMount::Short(s) => {
                let parts: Vec<&str> = s.splitn(3, ':').collect();
                let ro = parts.get(2).is_some_and(|o| o.contains("ro"));
                add(source(parts[0])?, parts[1], ro);
            }
            ComposeVolumeMount::Long {
                mount_type,
                source: src,
                target,
                read_only,
            } => match mount_type.as_str() {
                "tmpfs" => add(json!({ "emptyDir": { "medium": "Memory" } }), target, false),
                "bind" | "volume" => {
                    let src = src.as_deref().ok_or_else(|| {
                        Error::Invalid(format!(
                            "{owner}: volume mount of type '{mount_type}' needs 'source'"
                        ))
                    })?;
                    add(source(src)?, target, *read_only == Some(true));
                }
                other => {
                    return refuse(format!(
                        "volume mount type '{other}' not supported (only bind/volume/tmpfs)"
                    ))
                }
            },
        }
    }
    for t in svc.tmpfs.clone().into_vec() {
        if t.contains(':') {
            return refuse(format!(
                "tmpfs '{t}' carries options — an emptyDir takes none here. Write the path alone"
            ));
        }
        add(json!({ "emptyDir": { "medium": "Memory" } }), &t, false);
    }
    if !mounts.is_empty() {
        c.insert("volumeMounts".into(), Value::Array(mounts));
        spec.insert("volumes".into(), Value::Array(volumes));
    }

    // Limits, in Kubernetes quantities: compose's `512m` is MiB, and the same
    // string in a Pod would be read by Kubernetes as 0.512 bytes.
    let (memory, cpus) = resolve_limits(svc, name)?;
    let mut limits = Map::new();
    if let Some(m) = memory {
        let bytes = delonix_volume::parse_size_bytes(&m)
            .ok_or_else(|| Error::Invalid(format!("{owner}: memory limit '{m}' is not a size")))?;
        limits.insert("memory".into(), json!(memory_quantity(bytes)));
    }
    if let Some(cpu) = cpus {
        let cores: f64 = cpu
            .trim()
            .parse()
            .ok()
            .filter(|n: &f64| *n > 0.0)
            .ok_or_else(|| {
                Error::Invalid(format!("{owner}: cpus '{cpu}' is not a number of CPUs"))
            })?;
        limits.insert("cpu".into(), json!(cpu_quantity(cores)));
    }
    if !limits.is_empty() {
        c.insert("resources".into(), json!({ "limits": limits }));
    }

    let mut sc = Map::new();
    if svc.privileged {
        sc.insert("privileged".into(), json!(true));
    }
    if svc.read_only {
        sc.insert("readOnlyRootFilesystem".into(), json!(true));
    }
    if let Some(u) = &svc.user {
        let (uid, gid) = u
            .split_once(':')
            .map_or((u.as_str(), None), |(a, b)| (a, Some(b)));
        let id = |v: &str| v.parse::<i64>().ok().filter(|n| *n >= 0);
        match (id(uid), gid.map(id)) {
            (Some(uid), None) => {
                sc.insert("runAsUser".into(), json!(uid));
            }
            (Some(uid), Some(Some(gid))) => {
                sc.insert("runAsUser".into(), json!(uid));
                sc.insert("runAsGroup".into(), json!(gid));
            }
            _ => {
                return refuse(format!(
                    "user '{u}' names a user or group by name — a Pod takes the uid (and gid). \
                     Write the numbers the image gives that name (`id <name>` inside it)"
                ))
            }
        }
    }
    if !svc.cap_add.is_empty() || !svc.cap_drop.is_empty() {
        sc.insert(
            "capabilities".into(),
            json!({ "add": svc.cap_add, "drop": svc.cap_drop }),
        );
    }
    if !sc.is_empty() {
        c.insert("securityContext".into(), Value::Object(sc));
    }

    let ulimits = ulimit_specs(&svc.ulimits, name)?;
    if !ulimits.is_empty() {
        c.insert("ulimit".into(), json!(ulimits));
    }
    if let Some(probe) = readiness_probe(owner, &svc.healthcheck)? {
        c.insert("readinessProbe".into(), probe);
    }
    spec.insert("containers".into(), json!([Value::Object(c)]));

    // The Pod.
    let keys = svc.networks.keys();
    if keys.len() > 1 {
        return refuse(format!(
            "a Pod is on one network, and this service names {} ({}) — keep one",
            keys.len(),
            keys.join(", ")
        ));
    }
    let net_key = keys
        .first()
        .cloned()
        .unwrap_or_else(|| "default".to_string());
    if svc
        .networks
        .entry(&net_key)
        .and_then(|e| e.ipv4_address.as_ref())
        .is_some()
    {
        return refuse(format!(
            "networks.{net_key}.ipv4_address is not lowered — a Pod takes its address from the network"
        ));
    }
    let net = network_names.get(&net_key).ok_or_else(|| {
        Error::Invalid(format!(
            "compose: service '{name}' references undefined network '{net_key}' (declare it under top-level `networks:`)"
        ))
    })?;
    spec.insert("network".into(), json!(net));
    let restart = match svc.restart.as_deref().unwrap_or("no") {
        "no" => "Never".to_string(),
        "always" => "Always".to_string(),
        "on-failure" => "OnFailure".to_string(),
        other => other.to_string(),
    };
    spec.insert("restartPolicy".into(), json!(restart));
    if let Some(h) = &svc.hostname {
        spec.insert("hostname".into(), json!(h));
    }
    let mut aliases = Vec::new();
    for entry in svc.extra_hosts.to_host_pairs() {
        let (host, ip) =
            crate::cmd::container::parse_add_host(&entry).map_err(delonix_model::Error::Invalid)?;
        aliases.push(json!({ "ip": ip, "hostnames": [host] }));
    }
    if !aliases.is_empty() {
        spec.insert("hostAliases".into(), Value::Array(aliases));
    }
    if let Some(g) = stop_grace(svc, name)? {
        spec.insert("terminationGracePeriodSeconds".into(), json!(g));
    }
    let mut deps = Vec::new();
    for (dep, cond) in svc.depends_on.entries()? {
        let condition = match cond {
            DependsCondition::Started => "Started",
            DependsCondition::Healthy => "Ready",
            DependsCondition::CompletedSuccessfully => "Completed",
        };
        deps.push(json!({
            "pod": pod_name_of(project, &dep, &compose.services[&dep]),
            "condition": condition,
        }));
    }
    if !deps.is_empty() {
        spec.insert("dependsOn".into(), Value::Array(deps));
    }
    if replicas > 1 {
        spec.insert("replicas".into(), json!(replicas));
    }
    Ok(Value::Object(spec))
}

/// The healthcheck as a `readinessProbe`, every timing written out so the
/// Kubernetes defaults (10 s period, 1 s timeout) never stand in for compose's
/// (30 s, 30 s). The timings come from `health_params`, the function
/// `compose up` reads them with, rounded the same way.
fn readiness_probe(
    owner: &str,
    hc: &Option<ComposeHealthcheck>,
) -> Result<Option<serde_json::Value>> {
    let Some(h) = hc else {
        return Ok(None);
    };
    let sh = |line: &str| vec!["/bin/sh".to_string(), "-c".to_string(), line.to_string()];
    let argv = match &h.test {
        None => {
            return Err(Error::Invalid(format!(
                "{owner}: a healthcheck with no `test:` runs the image's own HEALTHCHECK, which a \
                 Pod cannot name — write the test"
            )))
        }
        Some(ComposeHealthTest::Shell(s)) => sh(s),
        Some(ComposeHealthTest::List(v)) => match v.first().map(String::as_str) {
            None | Some("NONE") => return Ok(None),
            Some("CMD-SHELL") => sh(v.get(1).map(String::as_str).unwrap_or_default()),
            Some("CMD") => v[1..].to_vec(),
            Some(_) => v.clone(),
        },
    };
    let (interval, timeout, retries, start_period) = health_params(hc)?;
    let mut probe = serde_json::json!({
        "exec": { "command": argv },
        "periodSeconds": ceil_secs(interval).max(1),
        "timeoutSeconds": ceil_secs(timeout).max(1),
        "failureThreshold": retries.max(1),
    });
    let start = ceil_secs(start_period);
    if start > 0 {
        probe["initialDelaySeconds"] = serde_json::json!(start);
    }
    Ok(Some(probe))
}

/// Bytes as a Kubernetes quantity, exact: the largest binary unit that divides
/// it, else plain bytes.
fn memory_quantity(bytes: u64) -> String {
    for (unit, size) in [
        ("Ti", 1u64 << 40),
        ("Gi", 1 << 30),
        ("Mi", 1 << 20),
        ("Ki", 1 << 10),
    ] {
        if bytes.is_multiple_of(size) {
            return format!("{}{unit}", bytes / size);
        }
    }
    bytes.to_string()
}

/// CPUs as a Kubernetes quantity: whole cores as a number, else millicores.
fn cpu_quantity(cores: f64) -> String {
    let milli = (cores * 1000.0).round() as u64;
    if milli.is_multiple_of(1000) {
        (milli / 1000).to_string()
    } else {
        format!("{milli}m")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lower(compose: &str) -> Result<Vec<ManifestDoc>> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("compose.yaml"), compose).unwrap();
        std::fs::write(dir.path().join(".env"), "A=1\n").unwrap();
        let out = lower_stack_compose("s", "compose.yaml", dir.path(), Some("ns"));
        drop(dir);
        out
    }

    fn pod<'a>(docs: &'a [ManifestDoc], name: &str) -> &'a serde_yaml::Value {
        &docs
            .iter()
            .find(|d| d.kind == k::POD && d.metadata.name == name)
            .unwrap_or_else(|| panic!("no Pod '{name}' in {:?}", names(docs)))
            .spec
    }

    fn names(docs: &[ManifestDoc]) -> Vec<String> {
        docs.iter()
            .map(|d| format!("{}/{}", d.kind, d.metadata.name))
            .collect()
    }

    fn y(v: &serde_yaml::Value) -> String {
        serde_yaml::to_string(v).unwrap()
    }

    /// Every key the compose loader accepts has a destination, and no row
    /// places a key the loader would refuse. Adding a field to compose without
    /// deciding where it lowers fails here.
    #[test]
    fn every_compose_key_has_a_destination() {
        let rows: BTreeSet<&str> = SERVICE_DESTINATIONS.iter().map(|(k, _)| *k).collect();
        let accepted: BTreeSet<&str> = SUPPORTED_SERVICE.iter().copied().collect();
        assert_eq!(rows, accepted, "service keys");
        assert_eq!(
            rows.len(),
            SERVICE_DESTINATIONS.len(),
            "a service key placed twice"
        );
        let rows: BTreeSet<&str> = TOP_DESTINATIONS.iter().map(|(k, _)| *k).collect();
        let accepted: BTreeSet<&str> = SUPPORTED_TOP.iter().copied().collect();
        assert_eq!(rows, accepted, "top-level keys");
    }

    /// The ADR's table of destinations is this one, row for row, in order: a
    /// destination changed here and not there (or the reverse) fails.
    #[test]
    fn the_adr_carries_this_table() {
        let adr = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/adr/0127-a-generated-application-is-one-compose-file-a-stack-that-points-at-it-and-a-registered-name.md"
        ))
        .unwrap();
        let rows = |head: &str| -> Vec<String> {
            let at = adr
                .find(head)
                .unwrap_or_else(|| panic!("no «{head}» table in the ADR"));
            adr[at..]
                .lines()
                .skip(2)
                .take_while(|l| l.starts_with("| `"))
                .map(str::to_string)
                .collect()
        };
        let want = |table: &[(&str, &str)]| -> Vec<String> {
            table
                .iter()
                .map(|(k, v)| format!("| `{k}` | {v} |"))
                .collect()
        };
        assert_eq!(
            rows("| Service key | Destination |"),
            want(SERVICE_DESTINATIONS)
        );
        assert_eq!(
            rows("| Top-level key | Destination |"),
            want(TOP_DESTINATIONS)
        );
    }

    #[test]
    fn a_service_lowers_to_a_pod_with_its_network_volumes_and_secret() {
        let docs = lower(
            "name: shop\n\
             services:\n\
             \x20 web:\n\
             \x20   image: nginx:1.27\n\
             \x20   restart: always\n\
             \x20   env_file: [.env]\n\
             \x20   environment: { APP_ENV: production }\n\
             \x20   ports: ['127.0.0.1:8080:80', '9000:9000/udp']\n\
             \x20   volumes: ['data:/data', './conf:/etc/conf:ro', '/cache']\n\
             \x20   tmpfs: [/tmp]\n\
             \x20   user: '65532:65532'\n\
             \x20   read_only: true\n\
             \x20   mem_limit: 512m\n\
             \x20   cpus: 0.5\n\
             \x20   ulimits: { nofile: { soft: 1024, hard: 2048 } }\n\
             \x20   stop_grace_period: 1500ms\n\
             \x20   depends_on: { db: { condition: service_healthy } }\n\
             \x20 db:\n\
             \x20   image: postgres:16\n\
             \x20   container_name: shop-database\n\
             \x20   env_file: .env\n\
             \x20   healthcheck:\n\
             \x20     test: [CMD-SHELL, pg_isready]\n\
             \x20     interval: 10s\n\
             \x20     timeout: 5s\n\
             \x20     retries: 5\n\
             \x20     start_period: 10s\n\
             \x20 sonar:\n\
             \x20   image: sonarqube\n\
             \x20   profiles: [quality]\n\
             volumes:\n\
             \x20 data: {}\n",
        )
        .unwrap();
        assert_eq!(
            names(&docs),
            [
                "Network/shop_default",
                "Volume/shop_data",
                "Secret/shop-env",
                "Pod/shop-database",
                "Pod/shop-web",
            ],
            "the default profile only, one Secret for the shared .env, dependencies first"
        );
        assert!(docs
            .iter()
            .all(|d| d.metadata.namespace.as_deref() == Some("ns")));
        assert_eq!(y(&docs[2].spec), "fromEnvFile: .env\n");

        let web = serde_json::to_value(pod(&docs, "shop-web")).unwrap();
        let at = |v: &serde_json::Value, p: &str| -> serde_json::Value {
            v.pointer(p)
                .cloned()
                .unwrap_or_else(|| panic!("no {p} in {v:#}"))
        };
        assert_eq!(at(&web, "/network"), serde_json::json!("shop_default"));
        assert_eq!(at(&web, "/restartPolicy"), serde_json::json!("Always"));
        assert_eq!(
            at(&web, "/terminationGracePeriodSeconds"),
            serde_json::json!(2)
        );
        assert_eq!(
            at(&web, "/dependsOn"),
            serde_json::json!([{ "pod": "shop-database", "condition": "Ready" }])
        );
        let c = at(&web, "/containers/0");
        assert_eq!(at(&c, "/name"), serde_json::json!("web"));
        assert_eq!(
            at(&c, "/env"),
            serde_json::json!([{ "name": "APP_ENV", "value": "production" }])
        );
        assert_eq!(
            at(&c, "/envFrom"),
            serde_json::json!([{ "secretRef": { "name": "shop-env" } }])
        );
        assert_eq!(
            at(&c, "/ports"),
            serde_json::json!([
                { "containerPort": 80, "hostPort": 8080, "hostIP": "127.0.0.1" },
                { "containerPort": 9000, "hostPort": 9000, "protocol": "UDP" },
            ])
        );
        assert_eq!(
            at(&c, "/resources/limits"),
            serde_json::json!({ "memory": "512Mi", "cpu": "500m" })
        );
        assert_eq!(
            at(&c, "/securityContext"),
            serde_json::json!({ "runAsUser": 65532, "runAsGroup": 65532, "readOnlyRootFilesystem": true })
        );
        assert_eq!(at(&c, "/ulimit"), serde_json::json!(["nofile=1024:2048"]));
        let volumes = at(&web, "/volumes");
        let mounts = at(&c, "/volumeMounts");
        let backing = |path: &str| -> (serde_json::Value, serde_json::Value) {
            let m = mounts
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["mountPath"] == path)
                .unwrap_or_else(|| panic!("no mount at {path}: {mounts:#}"));
            let v = volumes
                .as_array()
                .unwrap()
                .iter()
                .find(|v| v["name"] == m["name"])
                .unwrap()
                .clone();
            (v, m["readOnly"].clone())
        };
        assert_eq!(
            backing("/data").0["persistentVolumeClaim"]["claimName"],
            "shop_data"
        );
        assert_eq!(
            backing("/cache").0["persistentVolumeClaim"]["claimName"],
            "shop_web--anon1"
        );
        assert_eq!(
            backing("/tmp").0["emptyDir"],
            serde_json::json!({ "medium": "Memory" })
        );
        let (conf, ro) = backing("/etc/conf");
        let conf_path = conf["hostPath"]["path"].as_str().unwrap();
        assert!(
            conf_path.ends_with("/conf") && !conf_path.contains("/./"),
            "{conf}"
        );
        assert_eq!(ro, serde_json::json!(true));

        let db = serde_json::to_value(pod(&docs, "shop-database")).unwrap();
        assert_eq!(at(&db, "/restartPolicy"), serde_json::json!("Never"));
        assert_eq!(
            at(&db, "/containers/0/readinessProbe"),
            serde_json::json!({
                "exec": { "command": ["/bin/sh", "-c", "pg_isready"] },
                "periodSeconds": 10,
                "timeoutSeconds": 5,
                "failureThreshold": 5,
                "initialDelaySeconds": 10,
            })
        );
    }

    /// A lowered Pod loads as a written one would: through the Stack, the
    /// whole set passes the Pod's own parse (field names, the probe, the
    /// dependency shape).
    #[test]
    fn the_lowered_stack_loads() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("compose.yaml"),
            "name: shop\nservices:\n  web:\n    image: nginx\n    ports: ['8080:80']\n    \
             healthcheck: { test: [CMD, curl, -f, localhost], interval: 5s }\n    \
             depends_on: [db]\n  db:\n    image: postgres\n",
        )
        .unwrap();
        let stack = dir.path().join("stack.yaml");
        std::fs::write(
            &stack,
            "apiVersion: core.delonix.io/v1alpha1\nkind: Stack\nmetadata: { name: shop, namespace: shop }\nspec:\n  compose: compose.yaml\n",
        )
        .unwrap();
        let docs = crate::cmd::manifest::load(&stack).unwrap();
        let pods: Vec<&str> = docs
            .iter()
            .filter(|d| d.kind == k::POD)
            .map(|d| d.metadata.name.as_str())
            .collect();
        assert_eq!(pods, ["shop-db", "shop-web"]);
        let web = docs.iter().find(|d| d.metadata.name == "shop-web").unwrap();
        assert_eq!(
            web.metadata
                .annotations
                .get(LOWERED_SERVICE)
                .map(String::as_str),
            Some("web")
        );
    }

    /// The 13 templates `init -t` ships, each loaded through the `stack.yaml`
    /// it ships beside its `compose.yaml` (ADR-0127 F3): every service of the
    /// default profile becomes a Pod that passes the whole load (unknown fields
    /// refused), in the namespace the Stack names.
    #[test]
    fn the_templates_lower_through_a_stack() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("templates");
        let mut seen = 0;
        for entry in std::fs::read_dir(&root).unwrap() {
            let src = entry.unwrap().path().join("compose.yaml");
            let Ok(text) = std::fs::read_to_string(&src) else {
                continue;
            };
            let template = src
                .parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            seen += 1;
            let text = text
                .replace("__NAME__", "app")
                .replace("__TLS_PORT__", "8443")
                .replace("__PORT__", "8080")
                .replace("__TEMPLATE_VERSION__", "1");
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("compose.yaml"), &text).unwrap();
            std::fs::write(dir.path().join(".env"), "A=1\n").unwrap();
            let stack = dir.path().join("stack.yaml");
            let shipped = std::fs::read_to_string(src.with_file_name("stack.yaml"))
                .unwrap_or_else(|e| panic!("{template}: no stack.yaml: {e}"))
                .replace("__NAME__", "app");
            std::fs::write(&stack, shipped).unwrap();
            let docs =
                crate::cmd::manifest::load(&stack).unwrap_or_else(|e| panic!("{template}: {e}"));
            assert!(
                docs.iter()
                    .all(|d| d.metadata.namespace.as_deref() == Some("app")),
                "{template}: every document in the Stack's namespace"
            );
            let raw: serde_yaml::Value = serde_yaml::from_str(&text).unwrap();
            let want: BTreeSet<String> = raw["services"]
                .as_mapping()
                .unwrap()
                .iter()
                .filter(|(_, s)| s.get("profiles").is_none())
                .map(|(k, _)| k.as_str().unwrap().to_string())
                .collect();
            let got: BTreeSet<String> = docs
                .iter()
                .filter_map(|d| d.metadata.annotations.get(LOWERED_SERVICE).cloned())
                .collect();
            assert_eq!(
                got, want,
                "{template}: one Pod per service of the default profile"
            );
        }
        assert_eq!(seen, 13, "the templates directory");
    }

    /// Every template's own `stack.yaml` translates with `manifest convert --to
    /// k8s` and no refusal — the one it had was the size every PVC needs and a
    /// compose volume cannot say, which `x-delonix-size` now says (owner
    /// decision of 2026-12-13).
    #[test]
    fn every_template_stack_translates_to_kubernetes() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("templates");
        let mut seen = 0;
        for entry in std::fs::read_dir(&root).unwrap() {
            let tdir = entry.unwrap().path();
            let (Ok(compose), Ok(stack)) = (
                std::fs::read_to_string(tdir.join("compose.yaml")),
                std::fs::read_to_string(tdir.join("stack.yaml")),
            ) else {
                continue;
            };
            let template = tdir.file_name().unwrap().to_string_lossy().into_owned();
            seen += 1;
            let render = |t: &str| {
                t.replace("__NAME__", "app")
                    .replace("__TLS_PORT__", "8443")
                    .replace("__PORT__", "8080")
                    .replace("__TEMPLATE_VERSION__", "1")
            };
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("compose.yaml"), render(&compose)).unwrap();
            std::fs::write(dir.path().join(".env"), "A=1\n").unwrap();
            let docs =
                crate::cmd::manifest::raw_docs(&render(&stack), "stack.yaml", Some(dir.path()))
                    .unwrap_or_else(|e| panic!("{template}: {e}"));
            let out = crate::cmd::k8s_convert::translate(&docs);
            let refused: Vec<String> = out
                .notes
                .iter()
                .filter(|n| n.refused)
                .map(|n| format!("{} `{}`: {}", n.doc, n.field, n.text))
                .collect();
            assert!(refused.is_empty(), "{template}:\n{}", refused.join("\n"));
        }
        assert_eq!(seen, 13, "the templates directory");
    }

    #[test]
    fn what_a_pod_cannot_say_is_refused_by_name() {
        for (body, says) in [
            ("user: app", "user 'app' names a user or group by name"),
            ("user: '1000:staff'", "names a user or group by name"),
            ("ports: ['80']", "port '80' names no host port"),
            ("ports: [{ target: 80 }]", "port 80 has no `published:`"),
            (
                "tmpfs: ['/tmp:size=64m']",
                "tmpfs '/tmp:size=64m' carries options",
            ),
            ("shm_size: 64m", "`shm_size:` is not lowered"),
            ("stop_signal: SIGQUIT", "`stop_signal:` is not lowered"),
            ("entrypoint: []", "an empty `entrypoint:`"),
            ("environment: [FOO]", "environment 'FOO' has no value"),
            (
                "healthcheck: { interval: 5s }",
                "a healthcheck with no `test:`",
            ),
            ("secrets: [k]", "`secrets:` is not lowered"),
            ("networks: [a, b]", "a Pod is on one network"),
            (
                "networks: { a: { ipv4_address: 10.0.0.5 } }",
                "networks.a.ipv4_address is not lowered",
            ),
        ] {
            let text = format!(
                "name: p\nservices:\n  web:\n    image: x\n    {body}\n\
                 networks: {{ a: {{}}, b: {{}} }}\nsecrets: {{ k: {{ file: ./k }} }}\n"
            );
            let err = lower(&text).expect_err(body).to_string();
            assert!(
                err.contains("compose service 'web': ") && err.contains(says),
                "{body}: {err}"
            );
        }
    }

    /// `x-delonix-size` sizes the volume the same way on both paths — the
    /// quota of the `kind: Volume` `compose up` creates and of the one the Stack
    /// lowers to — in the engine's spelling whatever the file wrote.
    #[test]
    fn x_delonix_size_sizes_the_volume_on_both_paths() {
        let text = "name: p\nservices:\n  web: { image: x, volumes: ['data:/d', 'logs:/l', 'bare:/b'] }\n\
                    volumes:\n  data: { x-delonix-size: 1Gi }\n  logs: { x-delonix-size: 512m }\n  bare: {}\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("compose.yaml");
        std::fs::write(&path, text).unwrap();
        let (compose, project, base_dir, _) = load_compose(vec![path]).unwrap();
        let up = translate_with(&compose, &project, &base_dir, &[], HostPorts::Declared).unwrap();
        let lowered = lower_stack_compose("s", "compose.yaml", dir.path(), None).unwrap();
        let quotas = |docs: &[ManifestDoc]| -> Vec<(String, String)> {
            docs.iter()
                .filter(|d| d.kind == k::VOLUME)
                .map(|d| (d.metadata.name.clone(), y(&d.spec).trim().to_string()))
                .collect()
        };
        let want = [
            ("p_bare".to_string(), "{}".to_string()),
            ("p_data".to_string(), "quota: 1g".to_string()),
            ("p_logs".to_string(), "quota: 512m".to_string()),
        ];
        assert_eq!(quotas(&up.volume_docs), want, "compose up");
        assert_eq!(quotas(&lowered), want, "the Stack");

        for (vol, says) in [
            (
                "{ external: true, x-delonix-size: 1Gi }",
                "on an external volume",
            ),
            (
                "{ x-delonix-size: lots }",
                "`x-delonix-size: lots` is not a size",
            ),
        ] {
            let text = format!("name: p\nservices:\n  web: {{ image: x }}\nvolumes:\n  v: {vol}\n");
            let err = lower(&text).unwrap_err().to_string();
            assert!(
                err.contains("volume 'v'") && err.contains(says),
                "{vol}: {err}"
            );
        }
    }

    #[test]
    fn quantities_are_exact_and_kubernetes_shaped() {
        assert_eq!(memory_quantity(512 << 20), "512Mi");
        assert_eq!(memory_quantity(2 << 30), "2Gi");
        assert_eq!(memory_quantity(1536 << 20), "1536Mi");
        assert_eq!(memory_quantity(1000), "1000");
        assert_eq!(cpu_quantity(0.5), "500m");
        assert_eq!(cpu_quantity(2.0), "2");
        assert_eq!(cpu_quantity(1.25), "1250m");
        assert_eq!(env_secret_name("shop", ".env"), "shop-env");
        assert_eq!(
            env_secret_name("shop", "config/App.env"),
            "shop-config-app-env"
        );
    }

    /// The service a lowered Pod's readinessProbe is checked against is the
    /// same timing `compose up` gives its monitor: compose's defaults are
    /// 30 s/30 s/3, never Kubernetes' 10 s/1 s/3.
    #[test]
    fn a_healthcheck_with_no_timings_keeps_compose_defaults() {
        let probe = readiness_probe(
            "o",
            &Some(ComposeHealthcheck {
                test: Some(ComposeHealthTest::List(vec!["CMD".into(), "true".into()])),
                ..Default::default()
            }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(probe["periodSeconds"], 30);
        assert_eq!(probe["timeoutSeconds"], 30);
        assert_eq!(probe["failureThreshold"], 3);
        assert!(probe.get("initialDelaySeconds").is_none());
        assert_eq!(probe["exec"]["command"], serde_json::json!(["true"]));
    }
}
