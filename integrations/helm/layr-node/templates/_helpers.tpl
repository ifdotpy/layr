{{/*
Expand the name of the chart.
*/}}
{{- define "layr-node.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/*
Create a default fully qualified app name.
*/}}
{{- define "layr-node.fullname" -}}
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
Create chart name and version as used by the chart label.
*/}}
{{- define "layr-node.chart" -}}
{{- printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/*
Common labels.
*/}}
{{- define "layr-node.labels" -}}
helm.sh/chart: {{ include "layr-node.chart" . }}
{{ include "layr-node.selectorLabels" . }}
{{- if .Chart.AppVersion }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
{{- end }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end }}

{{/*
Selector labels for the layr-node DaemonSet.
*/}}
{{- define "layr-node.selectorLabels" -}}
app.kubernetes.io/name: {{ include "layr-node.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/component: node
{{- end }}

{{/*
Common labels for the optional layr-node peer hub StatefulSet.
*/}}
{{- define "layr-node.peerLabels" -}}
helm.sh/chart: {{ include "layr-node.chart" . }}
{{ include "layr-node.peerSelectorLabels" . }}
{{- if .Chart.AppVersion }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
{{- end }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end }}

{{/*
Selector labels for the optional layr-node peer hub StatefulSet.
*/}}
{{- define "layr-node.peerSelectorLabels" -}}
app.kubernetes.io/name: {{ include "layr-node.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/component: peer-hub
{{- end }}

{{/*
Container image reference.
*/}}
{{- define "layr-node.image" -}}
{{- printf "%s:%s" .Values.image.repository (default (printf "v%s" .Chart.AppVersion) .Values.image.tag) }}
{{- end }}

{{/*
Host runtime directory holding the Layr node Unix socket and CoW mounts.
*/}}
{{- define "layr-node.socketDir" -}}
{{- dir .Values.node.socketPath }}
{{- end }}
