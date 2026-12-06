{{/* The release's base name, and the labels every object carries. */}}

{{- define "app.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{- define "app.fullname" -}}
{{- if .Values.fullnameOverride -}}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" -}}
{{- else if contains (include "app.name" .) .Release.Name -}}
{{- .Release.Name | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- printf "%s-%s" .Release.Name (include "app.name" .) | trunc 63 | trimSuffix "-" -}}
{{- end -}}
{{- end -}}

{{- define "app.labels" -}}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{ include "app.selectorLabels" . }}
app.kubernetes.io/version: {{ .Values.image.tag | default .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end -}}

{{- define "app.selectorLabels" -}}
app.kubernetes.io/name: {{ include "app.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end -}}

{{/*
The labels that pick out THIS application's own pods — the web replicas — and
nothing else in the release.

`app.selectorLabels` alone is not enough, because the PostgreSQL StatefulSet's
pods and the migrate Job's pod carry those same two labels (plus a
`component`), and a selector matches on a SUBSET: a Service, Deployment or PDB
that selects on `app.selectorLabels` selects the database too. Measured on
Kubernetes 1.37 with this chart before the component label existed:

  - `kubectl port-forward svc/<name>` resolves the Service's SELECTOR to a pod
    (not its endpoints) and picked the database: `error: Pod
    '<name>-postgresql-0' does not have a named port 'http'`. That is the
    tunnel `delonix app deploy` holds open, so the deploy printed a public URL
    that answered nothing.
  - the PodDisruptionBudget reported `expectedPods: 4` — the two replicas plus
    the database and the finished migrate pod — so the budget was computed over
    the wrong set and node drains with it.

Real Service traffic was NOT misrouted: the endpoint controller puts a pod with
no port named `http` in its own EndpointSlice with `ports: null`, which
kube-proxy ignores (30/30 in-cluster requests were served by the application).
The two faults above are enough.
*/}}
{{- define "app.serverSelectorLabels" -}}
{{ include "app.selectorLabels" . }}
app.kubernetes.io/component: server
{{- end -}}

{{- define "app.serviceAccountName" -}}
{{- if .Values.serviceAccount.create -}}
{{- default (include "app.fullname" .) .Values.serviceAccount.name -}}
{{- else -}}
{{- default "default" .Values.serviceAccount.name -}}
{{- end -}}
{{- end -}}

{{- define "app.postgresFullname" -}}
{{- printf "%s-postgresql" (include "app.fullname" .) | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{/*
A value that must survive `helm upgrade`. A generated password re-randomised on
every upgrade would lock the app out of its own database and invalidate every
session; `lookup` reads the value already in the cluster and reuses it. `lookup`
returns nothing during `helm template` and `--dry-run`, which is why the
generated branch is last and not the only one.
  args: (dict "ctx" $ "secret" <name> "key" <key> "value" <from values>)
*/}}
{{- define "app.keepSecret" -}}
{{- $v := .value -}}
{{- if $v -}}
{{- $v -}}
{{- else -}}
{{- $found := (lookup "v1" "Secret" .ctx.Release.Namespace .secret) -}}
{{- if and $found (index $found.data .key) -}}
{{- index $found.data .key | b64dec -}}
{{- else -}}
{{- randAlphaNum 50 -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{/*
The generated database password, produced at most ONCE per render.

Two templates need it: the Secret the application reads (DATABASE_URL, through
`app.databaseUrl`) and the Secret the postgres StatefulSet reads
(POSTGRES_PASSWORD). On a FRESH install `app.keepSecret` has nothing to reuse —
`lookup` finds no Secret — so each of those two calls falls through to
`randAlphaNum 50` and returns a DIFFERENT password: the application ends up
holding a password the database never had, and `helm install` dies with a
migrate Job that cannot authenticate. Measured on a real cluster before this
helper existed, and visible offline in `helm template`, where the two Secrets
carry two unrelated strings.

Memoised in `.Values` — the one map every template of a render shares — so the
first caller generates and the second reads what the first generated. On
`helm upgrade` the two calls already agreed, because `lookup` returns the
stored value; this fixes the first install.
*/}}
{{- define "app.dbPassword" -}}
{{- if not (hasKey .Values "_dbPassword") -}}
{{- $_ := set .Values "_dbPassword" (include "app.keepSecret" (dict "ctx" . "secret" (printf "%s-db" (include "app.fullname" .)) "key" "POSTGRES_PASSWORD" "value" .Values.postgresql.auth.password)) -}}
{{- end -}}
{{- index .Values "_dbPassword" -}}
{{- end -}}

{{/* The DATABASE_URL the app reads: external if given, otherwise the chart's own. */}}
{{- define "app.databaseUrl" -}}
{{- if .Values.externalDatabase.url -}}
{{- .Values.externalDatabase.url -}}
{{- else if .Values.postgresql.enabled -}}
{{- $pw := include "app.dbPassword" . -}}
{{- printf "postgres://%s:%s@%s:5432/%s" .Values.postgresql.auth.username $pw (include "app.postgresFullname" .) .Values.postgresql.auth.database -}}
{{- end -}}
{{- end -}}

{{/*
Every name this service legitimately answers on, for a framework that validates
the Host header (Django's ALLOWED_HOSTS, Rails' hosts, Laravel's APP_URL check).

It has to include `localhost`: the kubelet sends the POD IP as the Host of a
probe request, which no list can know in advance, so the probes in
deployment.yaml override the header to `localhost` and this list accepts it.
Then the in-cluster Service names, for callers inside the cluster, and last the
public host when there is an Ingress. Never `*` — that is the setting whose
absence the host check exists to catch.
*/}}
{{- define "app.allowedHosts" -}}
{{- $n := include "app.fullname" . -}}
{{- $hosts := list "localhost" "127.0.0.1" $n (printf "%s.%s" $n .Release.Namespace) (printf "%s.%s.svc" $n .Release.Namespace) (printf "%s.%s.svc.cluster.local" $n .Release.Namespace) -}}
{{- if .Values.ingress.host -}}
{{- $hosts = append $hosts .Values.ingress.host -}}
{{- end -}}
{{- join "," (uniq $hosts) -}}
{{- end -}}

{{/*
Refuses to render when the chart is asked for no database at all and the
application needs one. Rendering happily and letting the pod crash on its
first query moves the error from `helm install` (where it is one line) to a
CrashLoopBackOff (where it is a log dig).
*/}}
{{- define "app.requireDatabase" -}}
{{- if .Values.databaseRequired -}}
{{- if not (or .Values.postgresql.enabled .Values.externalDatabase.url .Values.externalDatabase.existingSecret) -}}
{{- fail "this application needs a database: set postgresql.enabled=true, or externalDatabase.url, or externalDatabase.existingSecret (or databaseRequired=false if it really needs none)" -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{/*
Does this release have a Secret of its own at all?

A chart whose application reads no secret and whose database is external (or
absent) renders a Secret with an empty `stringData:`. Kubernetes accepts it,
but it is an object that means nothing, and the obvious cleanup — dropping the
Secret — breaks the pods instead: the Deployment's `envFrom` would name a
Secret that does not exist and every container fails with
`CreateContainerConfigError`. So the Secret and the reference to it are gated
on the SAME predicate, which is what this define exists to be.
*/}}
{{- define "app.hasSecret" -}}
{{- if or .Values.secrets (and (not .Values.externalDatabase.existingSecret) (include "app.databaseUrl" .)) -}}
yes
{{- end -}}
{{- end -}}
