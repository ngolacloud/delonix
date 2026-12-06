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

{{- define "app.serviceAccountName" -}}
{{- if .Values.serviceAccount.create -}}
{{- default (include "app.fullname" .) .Values.serviceAccount.name -}}
{{- else -}}
{{- default "default" .Values.serviceAccount.name -}}
{{- end -}}
{{- end -}}

{{/* The claim the SQLite file lives on: an existing one, or this release's. */}}
{{- define "app.claimName" -}}
{{- if .Values.persistence.existingClaim -}}
{{- .Values.persistence.existingClaim -}}
{{- else -}}
{{- printf "%s-data" (include "app.fullname" .) | trunc 63 | trimSuffix "-" -}}
{{- end -}}
{{- end -}}

{{/*
A value that must survive `helm upgrade`. A generated secret re-randomised on
every upgrade would invalidate every encrypted value and every signed URL;
`lookup` reads the value already in the cluster and reuses it. `lookup`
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
APP_KEY, in the one format the application accepts: `base64:` followed by 32
random bytes (App\Support\ConfigValidator refuses anything else, and
production refuses an empty one). `randBytes` already returns base64, so this
is the whole generator — `randAlphaNum 50`, which the generic `app.keepSecret`
produces, would be rejected at startup with "APP_KEY: must be base64:...".

Kept across upgrades through the same `lookup` as the rest: a new APP_KEY
would make every encrypted column and every signed URL from the old one
unreadable.
*/}}
{{- define "app.appKey" -}}
{{- if .Values.appKey -}}
{{- .Values.appKey -}}
{{- else -}}
{{- $found := (lookup "v1" "Secret" .Release.Namespace (include "app.fullname" .)) -}}
{{- if and $found (index $found.data "APP_KEY") -}}
{{- index $found.data "APP_KEY" | b64dec -}}
{{- else -}}
{{- printf "base64:%s" (randBytes 32) -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{/*
The base URL Laravel builds absolute links from (the `Location` header of a
created note). The framework's default is http://localhost, which is wrong the
moment there is an Ingress in front.
*/}}
{{- define "app.appUrl" -}}
{{- if .Values.appUrl.value -}}
{{- .Values.appUrl.value -}}
{{- else if and .Values.appUrl.fromIngress .Values.ingress.enabled .Values.ingress.host -}}
{{- printf "http%s://%s" (ternary "s" "" .Values.ingress.tls.enabled) .Values.ingress.host -}}
{{- end -}}
{{- end -}}
