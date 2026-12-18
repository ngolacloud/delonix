# ADR-0127: A generated application is one `compose.yaml`, a `Stack` that points at it, and a name the node registers

- **Status:** Accepted (2026-12-11, by the owner) — the seven decisions and the six
  recommendations of «Open questions» were accepted together. **Measured 2026-12-15: «nothing
  built» is stale.** On `develop`: F2 (`d6dd40f43` #1401, `b6210969b` #1405, `351ecc71e` #1408),
  F3 (`afd38923e` #1418, `9949ba2d5` #1413), F4 (`3054e0e8f` #1433), F5 (`bd4259efd` #1432),
  F6 (`ec8bc4dca` #1434, preview) and F7 (`9f343d06f` #1429). The phases at the end stay as the
  order of the work. F4b (`target: vm`, ADR-0130 P3) is built since 2026-12-15; F5's `env_file`
  question is what remains open.
- **Date:** 2026-12-11
- **Deciders:** Walter Angolar (owner)
- **Supersedes:** in part, the owner decision of 2026-12-02 (#1116, «the stack comes
  up from `compose.yaml` alone; no template ships the Delonix glue»): a template ships a
  `stack.yaml` again, but one that carries only what `compose.yaml` cannot say. The test that
  enforces #1116 becomes the gate of D2.
- **Relates to:**
  - ADR-0123: `Pod` is the Kind written for a container service, `kind: App` stops being written
    (it becomes `kind: Image` with `build.buildpack`), and `manifest convert --to k8s` translates a
    file. This ADR is what makes a template's own `compose.yaml` something that translation reads.
  - ADR-0061: the application-template contract (D1 a small complete service, D12 VM support).
  - ADR-0021: `kind: GitOpsSource`, the pull reconciler.
  - ADR-0010, ADR-0114 D1: tenants, identity and the fleet live above the engine.
  - ADR-0042, ADR-0106, ADR-0107: one engine API in gRPC and REST, `ApplyStack` bound to its plan,
    and the stability tiers of `delonix.node.v1`.
  - `kind: Environment` (#1233) and the F0 of this work, `app deploy --name` (#1342).

## Context

The owner's direction, 2026-12-10: `init -t` should produce the manifests a project really needs
(`compose.yaml`, `stack.yaml`, `cluster.yaml`, `vm.yaml`) and a folder of artifacts they use, so a
developer gets real IaC and one command deploys the application and publishes it through a
tunnel; decide whether the template belongs in `init -t` or in an `app new`, so the engine starts
carrying an embedded PaaS; let a `GitOpsSource` produce an application that enters the same deploy
path; and have the engine API ready to hand all of it to ngolacloud over REST and gRPC.

Measured on `origin/develop` at `8e71edd3f` (2026-12-11):

- **`init` generates nothing itself.** It detects the project, says why, and hands over to
  `stack init --template` or `vm init`. The 13 templates live in `bins/delonix/templates/`.
- **What the templates ship.** 8 of the 13 (django, fastapi, go, laravel, nestjs, nextjs, node,
  rust) ship `compose.yaml`, `compose.dev.yaml`, `Dockerfile.prod`, `vm.yaml` with its `VMfile`,
  `cloud-init/user-data`, a `gateway.yaml` (a `kind: Gateway` on cloudflare) and a hand-written
  Helm chart under `deploy/helm/<name>/`. The other 5 (haproxy, httpd, nginx, odoo, wordpress) ship
  `compose.yaml` and the `Dockerfile` it builds. None ships a `stack.yaml` or a `cluster.yaml`.
- **#1116 and its test.** `no_template_ships_the_delonix_glue` (`scaffold.rs`) refuses a
  `Delonixfile`, a `delonix-manifest*` or a `delonix-tunnel.yaml`, and any body that says
  `stack apply`. The reason the owner gave: those files were «a second description of the same
  project». `gateway.yaml` arrived after #1116 and passes the test, because it describes nothing
  `compose.yaml` describes.
- **The same project is described twice today anyway.** The `compose.yaml` and the chart under
  `deploy/helm/` both say what runs, with which ports, limits and health checks, and nothing keeps
  them in step. That is the failure #1116 removed for the delonix manifests, still present for the
  chart.
- **`compose` never becomes a manifest.** `delonix compose up` translates each service straight
  into the engine's run options (`compose.rs`), the way `kube play` does for a Kubernetes pod. So
  `stack plan` cannot show a compose service, `manifest convert --to k8s` cannot translate one
  (ADR-0123 D6 reads manifests only), and a `GitOpsSource` cannot deploy one: a pass loads the
  YAML under its `path` as manifests (`gitops.rs`, step 5).
- **`app deploy`** (`appdeploy.rs`, 1409 lines) deploys one way: build `Dockerfile.prod`, find or
  create a Kubernetes cluster, `cluster load` the image, `helm install` the chart, and publish it
  through `net tunnel expose --service`, whose port-forward the node's supervisor holds, so the URL
  outlives the terminal. With no healthy cluster it creates one, which takes minutes. `--name`
  replaced the positional name in the F0 (#1342); `-e` reads a `kind: Environment` from
  `cluster.yaml`, else from `delonix-manifest.yaml`.
- **`kind: Environment`** carries `cluster` or `kubeconfigSecretRef`, `namespace`, `registry`,
  `values` and `set`: it can only name a Kubernetes target.
- **No application exists as a record.** A deploy is addressed by a directory. There is nothing
  `app ls` could list, and nothing an API caller could name.
- **The API.** `StackService` (`PlanStack`, `ApplyStack`, `DestroyStack`) is served in gRPC and
  REST from one proto (`proto/delonix/node/v1/infra.proto`), with an operation record per apply.
  There is no `AppService`.

## Decision

The rule every decision below follows: **each file answers one question no other file answers.**
`compose.yaml` says what runs. Everything else points at it, or says something it cannot.

### D1 — The layout of a generated application

```
loja/
├── compose.yaml        WHAT runs: services, ports, volumes, health checks, limits
├── compose.dev.yaml    the development overlay (bind mounts, the dev image)
├── Dockerfile, Dockerfile.prod
├── stack.yaml          the delonix entry: a `kind: Stack` that points at compose.yaml and holds
│                       only what compose cannot say — the image's build, the Gateway, routes,
│                       references to Secrets
├── cluster.yaml        a `kind: KubernetesCluster` with a pinned `k8sVersion`, and the
│                       `kind: Environment` documents (staging, production)
├── vm.yaml             the VM image (ADR-0061 D12; unchanged)
└── artifacts/          what the manifests above read, never a description of its own:
    ├── cloud-init/user-data
    ├── VMfile
    └── values-staging.yaml, values-production.yaml
```

- The 5 service templates (haproxy, httpd, nginx, odoo, wordpress) get `compose.yaml` and
  `stack.yaml` only. A `cluster.yaml` with nothing behind it to deploy would be configuration for
  show, which ADR-0061 D1 already refuses.
- `cluster.yaml` pins the Kubernetes version, so `cluster create` stops fetching whatever version
  the network serves when it runs.

### D2 — The index of an application is its `kind: Stack`, which gains `spec.compose`

ADR-0123 retired `kind: App`, so the index cannot be an `App`. It does not need a new Kind either:
`kind: Stack` is already «the aggregate that groups a whole app in one document». It gains one
field, `compose: <path>`, relative to the `stack.yaml`, read when the Stack loads.

- **Each compose service lowers to a `kind: Pod`** (its container as the one member,
  `deploy.replicas` as `replicas`), each named volume to a `kind: Volume`, each network to a
  `kind: Network`. From then on the Stack is an ordinary manifest: `stack plan` shows the services,
  `manifest convert --to k8s` translates them (ADR-0123 D6), and a `GitOpsSource` applies them.
- **Every compose field gets a destination**, the way ADR-0123 D3 did for the `Pod`: copied,
  translated, left out with a warning that names it, or refused. A table and a parity test, so a
  field compose adds later cannot reach the lowering without a decision.
- **`delonix compose up` keeps its direct path.** It is the Docker-compatible verb, and it stays
  byte-for-byte what it is. A gate runs both paths over the 13 templates and compares the run
  options each produces, so the two cannot drift.
- **The #1116 test becomes this gate:** no `stack.yaml` a template ships declares a `Pod`,
  `Volume` or `Network` that its `compose.yaml` already declares, and `stack plan` and
  `compose config` both pass on all 13 templates.

### D3 — The chart stops being hand-written when the translation covers it

With D2, `manifest convert --to k8s -f stack.yaml` produces the Deployments, Services, claims and
classes of the application from the same `compose.yaml` the developer runs locally. The
hand-written chart is then a second description again, and it goes.

- **Not before the translation covers it.** A gate compares, per template, the objects the chart
  renders (`helm template`) with the objects the translation prints: same kinds, names, ports,
  probes and limits. The chart under `deploy/helm/` stays until that gate is green for the
  template, then is deleted in the same PR that switches `app deploy` to the translated YAML.
- **What staging and production change moves to the `Environment`.** `values` and `set` are Helm
  concepts; once there is no chart, an Environment carries the few fields that differ (replicas,
  host, image tag, resources) as a patch over the translated objects. The patch's field list is a
  table, refused by name outside it.

### D4 — `app new` creates the project and registers it; `init -t` hands over to it

- **`app new -t <template> <name>`** writes the layout of D1 and records the application on the
  node: its name, its directory (or its `GitOpsSource`, D6) and the targets its `cluster.yaml`
  names. The family is `app new | ls | get | deploy | logs | rm`; `app rm` forgets the record and
  never touches the directory.
- **The record is per node and carries no tenant** (guard-rail 2, ADR-0010, ADR-0114 D1). Which
  tenant owns which node and namespace is ngolacloud's, above the engine.
- **`init -t <template>` keeps working** and hands over to `app new`, saying so in one line, as it
  already does with `stack init`. `init` keeps its contract: detect, say why, hand over.
  `stack init` keeps the generic scaffold.

### D5 — `app deploy` deploys to a target the `Environment` names, and a local one by default

- **The name is found in this order:** `--name`, then the node's record (D4), then the
  `stack.yaml` of the directory.
- **`kind: Environment` gains `target: compose | cluster | vm`.** `cluster` is today's path.
  `compose` applies the Stack on this node and publishes its Gateway. `vm` boots the `vm.yaml`
  image and applies the Stack inside it.
- **With no `-e`, the target is `compose` on this node, published through the template's
  Gateway.** From one command to a public URL in seconds, with no cluster to create. Today's
  default, which creates a cluster when none is healthy, becomes `-e` with `target: cluster`.

### D6 — An application can come from git, and a build from git is refused by default

- **A `GitOpsSource` whose `path` holds an application's `stack.yaml` deploys that application.**
  Nothing new in the reconciler: with D2 the Stack, its compose services, its Gateway and its
  Image are manifests the pass already loads, plans and applies. Applying it also registers the
  application (D4).
- **`app new --git <url>`** writes that `GitOpsSource` instead of a directory.
- **Building a `Dockerfile` that came from a repository runs that repository's code on the node.**
  A pass refuses an `Image` with a `build` unless the source's `spec.safety.allow` names `Build`,
  the same way it already refuses the actions it does not list.

### D7 — `AppService` in `delonix.node.v1`, at the alpha tier

- **Methods:** `CreateApp`, `GetApp`, `ListApps`, `DeleteApp`, `DeployApp` (returns an
  `Operation`) and `StreamAppLogs`.
- **`DeployApp` reuses `ApplyStack`**, with its operation record and its binding to the plan
  (ADR-0106). There is no second deploy path behind the API.
- **One definition, both encodings:** the REST routes come from the same `google.api.http`
  annotations as the gRPC service (ADR-0042), under `buf breaking` at the alpha tier (ADR-0107).
- **No tenant field.** The caller that knows tenants is ngolacloud.

## Alternatives considered

- **A new Kind as the index** (`Application`, `Project`). Rejected: `Application` was just retired
  by ADR-0123, and a `Stack` already groups a whole application; a second aggregate would be the
  «pile of disconnected Kinds» ADR-0123 removes.
- **The `Pod` in `stack.yaml` as the single description, and `compose.yaml` generated from it.**
  Rejected: `compose.yaml` is what `docker compose` and every developer tool read, and #1116 chose
  it as the one description for that reason. Generating it would make the file people edit a
  build output.
- **Keep the hand-written chart.** Rejected as the destination, kept as the transition (D3): it is
  the second description #1116 removed elsewhere, and nothing keeps it in step with the compose
  file.
- **Keep the template in `init -t`.** Rejected: a directory cannot be registered, so `app deploy
  --name` from anywhere and a `DeployApp` over the API have nothing to name.

## Consequences

- A template ships a `stack.yaml` again. The owner's 2026-12-02 objection is answered by D2's
  gate, not by trust: the file cannot repeat what `compose.yaml` says.
- `delonix compose up` and `stack apply` of an application's Stack run the same services by two
  paths, and a gate keeps them equal.
- `app deploy` with no `-e` stops creating a Kubernetes cluster. A script that relied on that adds
  `-e` with a `target: cluster` Environment. Nothing has been released since v0.2.1, and `app
  deploy` is not in v0.2.1.
- The `deploy/helm/` chart of each template is deleted when D3's gate is green for it, not before.

## Open questions for the owner

Answered on 2026-12-11: the owner accepted each recommendation as written.

1. **#1116, in part** (D1, D2). Does a template ship a `stack.yaml` again, holding only what
   `compose.yaml` cannot say, with the #1116 test turned into D2's gate? **Recommended: yes.**
2. **The index** (D2). A `kind: Stack` with `spec.compose`, or a new Kind? **Recommended: the
   `Stack`.**
3. **`init -t`** (D4). A shortcut that hands over to `app new`, or a refusal that names the new
   command? **Recommended: the shortcut.**
4. **`app deploy` without `-e`** (D5). Local `compose` target with the Gateway, or a Kubernetes
   cluster as today? **Recommended: local.**
5. **The chart** (D3). Generated by the translation once the parity gate is green, or kept by
   hand? **Recommended: generated, template by template.**
6. **A build from git** (D6). Refused unless `safety.allow` names `Build`? **Recommended: yes.**

## Field decisions for F2 (owner, 2026-12-11)

Measured on the 13 templates before F2 began: four compose fields they use have no destination in
the `kind: Pod`. The owner accepted the recommendation for each.

| Compose field | Services using it | Destination |
|---|---|---|
| `healthcheck` | 41 of 53 | The Pod container gains `readinessProbe`, in Kubernetes' spelling and with its defaults (`exec`, `httpGet`, `tcpSocket`; `periodSeconds`, `timeoutSeconds`, `failureThreshold`, `initialDelaySeconds`). The engine runs it as the container's healthcheck; `manifest convert --to k8s` copies it. |
| `env_file` | 42 | A `kind: Secret` generated when the Stack loads, the way `compose` already turns `secrets:` into one, read with `envFrom: secretRef`. The Pod keeps refusing `envFile`. |
| `depends_on` | 22 (all `service_healthy`) | The Pod gains `dependsOn: [{pod, condition}]` (`Ready`, `Started`, `Completed`), which `stack apply` waits on; `manifest convert --to k8s` lists it as left out, like `knows`. |
| a named `user` | 3 (laravel `app` ×2, odoo `odoo`) | Refused by the lowering, which asks for the uid; F3 writes the measured uid into those templates. |

Without a profile asked for, only the services with no `profiles:` lower, as `compose up` runs them.

## The lowering, field by field (F2)

`spec.compose` lowers every compose key `compose up` accepts to the destination below; a test
(`the_adr_carries_this_table`) keeps this table equal to the one in `compose_lower.rs`, and
another (`every_compose_key_has_a_destination`) refuses a key the compose loader accepts and the
table does not place.

| Service key | Destination |
|---|---|
| `image` | containers[0].image |
| `build` | a `kind: Image` with `build`; its tag is containers[0].image |
| `extends` | resolved before the lowering, as `compose up` does |
| `environment` | containers[0].env; a name with no value is refused |
| `env_file` | a `kind: Secret` with `fromEnvFile` per file, read with containers[0].envFrom.secretRef |
| `ports` | containers[0].ports (hostIP, hostPort, containerPort, protocol); a port with no host port is refused |
| `volumes` | spec.volumes + containers[0].volumeMounts: a named or anonymous volume is a persistentVolumeClaim, a bind is a hostPath, a tmpfs mount is an emptyDir |
| `command` | containers[0].args |
| `entrypoint` | containers[0].command; an empty one (clear the image's) is refused |
| `depends_on` | spec.dependsOn: service_started → Started, service_healthy → Ready, service_completed_successfully → Completed |
| `healthcheck` | containers[0].readinessProbe.exec with the four timings written out; one without `test:` (the image's own) is refused |
| `restart` | spec.restartPolicy (no → Never, always → Always, on-failure → OnFailure, else as written); absent is Never, as in compose |
| `networks` | spec.network (the first); a second network and ipv4_address are refused |
| `labels` | metadata.labels of the Pod |
| `working_dir` | containers[0].workingDir |
| `user` | containers[0].securityContext.runAsUser/runAsGroup; a user or group by name is refused |
| `cap_add` | containers[0].securityContext.capabilities.add |
| `cap_drop` | containers[0].securityContext.capabilities.drop |
| `privileged` | containers[0].securityContext.privileged |
| `tmpfs` | an emptyDir with medium Memory, mounted there; one with options is refused |
| `extra_hosts` | spec.hostAliases |
| `deploy` | deploy.replicas → spec.replicas; deploy.resources.limits → containers[0].resources.limits |
| `container_name` | the Pod's name (else `<project>-<service>`) |
| `hostname` | spec.hostname |
| `read_only` | containers[0].securityContext.readOnlyRootFilesystem |
| `profiles` | a service with a profile is not lowered: no profile is asked for |
| `secrets` | refused: a `kind: Secret` cannot yet hold a whole file under one key |
| `configs` | refused: a `kind: Secret` cannot yet hold a whole file under one key |
| `shm_size` | refused: an emptyDir has no size here, and compose's /dev/shm has one |
| `stop_grace_period` | spec.terminationGracePeriodSeconds |
| `stop_signal` | refused: a Pod has no `lifecycle.stopSignal` yet (ADR-0135 F1, its Pod half) |
| `expose` | checked and left out, as `compose up` does: every port of a service is reachable on its network |
| `mem_limit` | containers[0].resources.limits.memory, in binary units (512m → 512Mi) |
| `cpus` | containers[0].resources.limits.cpu, in millicores (0.5 → 500m) |
| `ulimits` | containers[0].ulimit |

| Top-level key | Destination |
|---|---|
| `version` | ignored, as by `compose up` |
| `name` | the project: the prefix of every lowered name (else the compose file's folder) |
| `services` | one `kind: Pod` each |
| `networks` | one `kind: Network` each, `<project>_<key>`; an external one is only referenced |
| `volumes` | one `kind: Volume` each, `<project>_<key>`, with `x-delonix-size` as its `quota`; an external one is only referenced |
| `secrets` | refused with the service key that uses one |
| `configs` | refused with the service key that uses one |

`stack apply` creates a lowered Pod with what `compose up` gives the same service: the other
services of the project by service name, as `hostAliases` at the address each one's pod has (what
`compose up` writes into `/etc/hosts`; not a `networkAlias`, because the engine's DNS answers names
node-wide), and `environment:` winning over `env_file:` (a variable the operator wrote is never
replaced by the vault, `Container.env_explicit`).

The gate of D2 is `compose_up_and_the_lowered_stack_run_the_same_containers`: over the templates, it
serializes the run options each path produces for every service and compares them field by field.
A field the two paths write differently by construction is listed with its reason and compared
through a normalization (the member's name and netns, the env file read directly or through its
Secret, `512m` against `512Mi`); every other field, including one added to the run options later,
must be equal as it stands. It covers the 33 default-profile services of the 13 templates: F3 wrote
the uid laravel and odoo named by user (`10001:10001`, from `Dockerfile.prod`; `100:101`, measured
in the odoo:20.0 image's `/etc/passwd`).

## Decisions for F4 (owner, 2026-12-13)

Two questions D5 left open, answered with the recommendation:

1. **On the local target, `app deploy` publishes, never the Stack.** `app deploy` applies the
   project's `stack.yaml` and then opens the tunnel itself, to the host port the application's own
   service publishes (`--no-tunnel` skips it). A `stack apply` — and so a `GitOpsSource` pass —
   runs the application and never puts it on the internet. This departs from the letter of D1,
   which puts the Gateway in `stack.yaml`: there, every `stack apply` would open an anonymous
   public URL. `gateway.yaml` stays the cluster target's file.
2. **An Environment with no `target:` is `cluster`**, so every Environment written before the field
   keeps its meaning. `target: compose` (and `vm`) refuses the cluster fields — `cluster`,
   `kubeconfigSecretRef`, `namespace`, `registry`, `values`, `set` — by name.

Following from D5's «today's default becomes `-e` with `target: cluster`»: an Environment that says
`target: cluster` and names neither a cluster nor a kubeconfig deploys into the first healthy
cluster this engine made, or creates one (`--no-create-cluster` refuses that). Without `-e`,
`--cluster <name>` still deploys into that cluster; every other cluster flag on a local deploy is
refused by name. `target: vm` is refused until F4b builds it.

## F4b (2026-12-15)

`target: vm` is built, as ADR-0130 D4 lays it out — the native image the owner chose on
2026-12-13, not the engine inside the VM, so D5's «applies the Stack inside it» does not hold:

1. The image is the one the project's `vm.yaml` declares, by its `tag:` (with several images, the
   one keyed by the application's name). `app deploy` builds it with `vm image build -f vm.yaml`
   only when `vm image ls` does not hold it, and before building refuses, naming them, the paths
   the image copies in that nothing has written yet — the `dist/` or `vmdist/` a toolchain step
   (`make dist`, `pnpm vmdist`, `composer vmdist`) writes, which the deploy does not run.
2. The VM is named after the application. Absent, it is created from the image with
   `--publish 127.0.0.1:<port>:<port>` for the `containerPort` of the application's own Pod;
   stopped, it is started; running, it is left alone. A VM of that name that boots another disk,
   or does not publish the port, is refused by name with the command that fixes it — never
   destroyed to make the deploy fit.
3. The tunnel goes to `localhost:<port>`, the same step the local target takes.

The cluster flags are refused by name, as on the local target. An image already built is not
rebuilt: the deploy says so and names `vm image rm <tag>`.

Measured in a throwaway VM (2026-12-15): the image is built, the VM created with
`127.0.0.1:<port>` bound, a second deploy builds and creates nothing, a stopped VM is started, a VM
that does not publish the port is refused and kept, and the tunnel comes up with a public URL. What
does **not** answer is the guest's service, and the cause is outside this phase: the user-data
`vm create` generates (`delonix-vm`'s `cloudinit::build_user_data`) carries its own `write_files`
and `runcmd`, and cloud-init lets user-data replace those keys of the image's
`/etc/cloud/cloud.cfg.d` — so the `runcmd` a template's `cloud_init:` bakes never runs. The same
user-data passed with `--user-data` to a VM of the base image serves through the published port.
It hits every application template's VM image booted by `vm create`, with or without `app deploy`.

## F5, first part (2026-12-14)

D6's guard is built: a pass applies an `Image` with `build:` only when the source's
`spec.safety.allow` names `Build`, and refuses it by name otherwise.

What D6 assumed and does not hold yet — «nothing new in the reconciler» for a `stack.yaml` in a
repository: every template's compose reads an `env_file`, which lowers to a `kind: Secret` with
`fromEnvFile`, and a pass never applies a `Secret` (a credential does not come from the repository
it unlocks). The `.env` is not in the repository either. Open for the owner: where an
application deployed from git takes its environment — the node's vault (`spec.safety.secrets`,
named by the source), or the lowering skipping `env_file` under GitOps.

## F6, first part (2026-12-14)

`AppService` in `proto/delonix/node/v1/apps.proto`, preview: `ListApps` (`GET /v1/apps`, paged),
`GetApp` (`GET /v1/apps/{name}`, with whether the project's directory still exists) and
`DeleteApp` (`DELETE /v1/apps/{name}`, which forgets the record, never the directory, and replays
by `request_id`). They read the record `app new` writes through `delonix_model::app_record`, the
same module the CLI uses.

What `DeployApp` needs that D7 did not say: `ApplyStack` writes the manifest it receives to a
temporary file and re-runs `stack apply -f` on it, so a `Stack` with `spec.compose` sent through
the API looks for `compose.yaml` beside the temporary file. `DeployApp` therefore deploys from
the application's registered directory (`app deploy --name`), not through `ApplyStack`'s
manifest. `CreateApp`, `DeployApp` and `StreamAppLogs` are the next part.

## F7: the chart/translation gate (2026-12-14)

`scripts/chart_parity.py` is D3's gate. Per template with a chart, it generates the project
(isolated `DELONIX_ROOT`), runs `helm template` and `manifest convert --to k8s -f stack.yaml`,
and records each difference as a sentence in `scripts/chart_parity_baseline.json`. It fails when
a difference appears (drift) or disappears unrecorded (a gain to write down); a template with
none is green, and its chart goes in the PR that switches `app deploy` to the translated YAML.
The CI has no `helm`, so it is a local gate, like the ones that need the binary.

The first measurement: 140 differences over the 8 templates, of five kinds —

* objects only the chart renders: the `Service`, `Ingress`, `ConfigMap`, `PodDisruptionBudget`
  and `ServiceAccount` of the application, and the chart's own database (django, laravel);
* workloads only the translation renders: the compose services the chart leaves to the
  cluster (redis, rabbitmq, the consumer/worker), and a `PersistentVolumeClaim` for every
  top-level volume, the quality profile's included;
* the readiness probe: an HTTP probe on `/api/v1/health/ready` in the chart, the compose
  healthcheck's `exec` in the translation; and the liveness probe, which only the chart has;
* the limits: the chart sets memory only, compose sets CPU too, and the go and rust charts ask
  for twice the memory;
* the claim names: `<project>_<key>` keeps parity with `compose up`, and `_` is not valid in a
  Kubernetes name — the translation has to make it one.

## Phases

| # | Delivers | Needs |
|---|---|---|
| F2 | D2: `Stack.spec.compose`, the compose → `Pod`/`Volume`/`Network` lowering with its field table, the parity gate against `compose up` | this ADR |
| F3 | D1 and D4: the templates' `stack.yaml` and `cluster.yaml`, `artifacts/`, `app new` with the record, `init -t` handing over, the #1116 test replaced by D2's gate | F2 |
| F4 | D5: `Environment.target`, the `compose` and `vm` targets, the local default | F3 |
| F5 | D6: a `GitOpsSource` that deploys and registers an application, `app new --git`, `Build` in `safety.allow` | F2 |
| F6 | D7: `AppService` in proto and REST, alpha | F3 |
| F7 | D3: the chart/translation parity gate, then the chart deleted template by template | F2, F4 |
