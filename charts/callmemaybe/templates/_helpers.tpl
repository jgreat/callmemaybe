{{- define "callmemaybe.fullname" -}}
{{- if contains .Chart.Name .Release.Name -}}
{{- .Release.Name | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- printf "%s-%s" .Release.Name .Chart.Name | trunc 63 | trimSuffix "-" -}}
{{- end -}}
{{- end -}}

{{- define "callmemaybe.selectorLabels" -}}
app.kubernetes.io/name: {{ .Chart.Name }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end -}}

{{/*
Label values can't contain "+" (semver build metadata, e.g. 0.0.11+abc123)
and are limited to 63 characters.
*/}}
{{- define "callmemaybe.labelValue" -}}
{{- . | replace "+" "_" | trunc 63 | trimSuffix "-" | trimSuffix "_" | trimSuffix "." -}}
{{- end -}}

{{- define "callmemaybe.labels" -}}
{{ include "callmemaybe.selectorLabels" . }}
helm.sh/chart: {{ include "callmemaybe.labelValue" (printf "%s-%s" .Chart.Name .Chart.Version) }}
app.kubernetes.io/version: {{ include "callmemaybe.labelValue" .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end -}}

{{/*
Container port, taken from config.server.listen ("host:port" or "[::]:port")
so the probes and Service follow whatever the app actually binds.
The default matches the app's own default listen address.
*/}}
{{- define "callmemaybe.port" -}}
{{- $listen := dig "server" "listen" "0.0.0.0:8080" .Values.config -}}
{{- $port := splitList ":" $listen | last | atoi -}}
{{- if or (lt $port 1) (gt $port 65535) -}}
{{- fail (printf "config.server.listen %q must end in :<port>" $listen) -}}
{{- end -}}
{{- $port -}}
{{- end -}}

{{- define "callmemaybe.secretName" -}}
{{- .Values.secret.existingSecret | default (include "callmemaybe.fullname" .) -}}
{{- end -}}
