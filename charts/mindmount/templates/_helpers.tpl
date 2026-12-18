{{/* Expand the chart name. */}}
{{- define "mindmount.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/* The full name. A release name that holds the chart name is not repeated. */}}
{{- define "mindmount.fullname" -}}
{{- if .Values.fullnameOverride }}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- $name := default .Chart.Name .Values.nameOverride }}
{{- if contains $name .Release.Name }}
{{- .Release.Name | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- printf "%s-%s" .Release.Name $name | trunc 63 | trimSuffix "-" }}
{{- end }}
{{- end }}
{{- end }}

{{/*
A name for a part of the release: the full name, cut short so that the suffix fits in the 63
characters Kubernetes allows for a name and for a label value (the Job name becomes a pod label).
Call it with (dict "root" . "suffix" "-migrate").
*/}}
{{- define "mindmount.componentName" -}}
{{- printf "%s%s" (include "mindmount.fullname" .root | trunc (int (sub 63 (len .suffix))) | trimSuffix "-") .suffix }}
{{- end }}

{{- define "mindmount.chart" -}}
{{- printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/* Selector labels: name and instance only, so an upgrade can change the rest. */}}
{{- define "mindmount.selectorLabels" -}}
app.kubernetes.io/name: {{ include "mindmount.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{- define "mindmount.labels" -}}
helm.sh/chart: {{ include "mindmount.chart" . }}
{{ include "mindmount.selectorLabels" . }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- with .Values.commonLabels }}
{{ toYaml . }}
{{- end }}
{{- end }}

{{- define "mindmount.serviceAccountName" -}}
{{- if .Values.serviceAccount.create }}
{{- default (include "mindmount.fullname" .) .Values.serviceAccount.name }}
{{- else }}
{{- default "default" .Values.serviceAccount.name }}
{{- end }}
{{- end }}

{{/* The image: the repository with a digest, else a tag: the chart's appVersion by default, and
`latest` for a chart from a checkout, whose appVersion is the 0.0.0 placeholder. */}}
{{- define "mindmount.image" -}}
{{- $repository := required "image.repository is required" .Values.image.repository -}}
{{- if .Values.image.digest }}
{{- printf "%s@%s" $repository .Values.image.digest }}
{{- else }}
{{- $appVersion := ternary "latest" .Chart.AppVersion (eq .Chart.AppVersion "0.0.0") }}
{{- printf "%s:%s" $repository (default $appVersion .Values.image.tag) }}
{{- end }}
{{- end }}

{{/* The environment sources shared by one container: the named Secret, then envFrom. */}}
{{- define "mindmount.envFrom" -}}
{{- $root := .root -}}
{{- with .existingSecret }}
{{- if .secretName }}
- secretRef:
    name: {{ tpl .secretName $root }}
{{- end }}
{{- end }}
{{- with .envFrom }}
{{ tpl (toYaml .) $root }}
{{- end }}
{{- end }}
