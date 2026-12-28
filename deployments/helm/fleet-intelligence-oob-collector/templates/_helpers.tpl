{{/*
Copyright (c) 2025-2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
SPDX-License-Identifier: Apache-2.0
*/}}
{{- define "fleet-intelligence-oob-collector.name" -}}
{{- .Chart.Name | trunc 63 | trimSuffix "-" }}
{{- end }}

{{- define "fleet-intelligence-oob-collector.fullname" -}}
{{- if contains .Chart.Name .Release.Name }}
{{- .Release.Name | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- printf "%s-%s" .Release.Name .Chart.Name | trunc 63 | trimSuffix "-" }}
{{- end }}
{{- end }}

{{- define "fleet-intelligence-oob-collector.labels" -}}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | quote }}
app.kubernetes.io/name: {{ include "fleet-intelligence-oob-collector.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end }}

{{- define "fleet-intelligence-oob-collector.selectorLabels" -}}
app.kubernetes.io/name: {{ include "fleet-intelligence-oob-collector.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{- define "fleet-intelligence-oob-collector.image" -}}
{{- printf "%s:%s" .Values.bmcCollector.image.repository (default .Chart.Version .Values.bmcCollector.image.tag) -}}
{{- end }}

{{- define "fleet-intelligence-oob-collector.nicoHardwareHealthName" -}}
{{- "nico-hardware-health" }}
{{- end }}

{{- define "fleet-intelligence-oob-collector.nicoHardwareHealthSelectorLabels" -}}
app.kubernetes.io/name: {{ include "fleet-intelligence-oob-collector.nicoHardwareHealthName" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{- define "fleet-intelligence-oob-collector.nicoHardwareHealthImage" -}}
{{- printf "%s:%s" .Values.nicoHardwareHealth.image.repository (default .Chart.Version .Values.nicoHardwareHealth.image.tag) -}}
{{- end }}

{{- define "fleet-intelligence-oob-collector.otelGatewayImage" -}}
{{- printf "%s:%s" .Values.otelGateway.image.repository .Values.otelGateway.image.tag -}}
{{- end }}

{{- define "fleet-intelligence-oob-collector.otelGatewayName" -}}
{{- printf "%s-otel-gateway" (include "fleet-intelligence-oob-collector.fullname" .) | trunc 63 | trimSuffix "-" -}}
{{- end }}

{{- define "fleet-intelligence-oob-collector.otelGatewaySelectorLabels" -}}
app.kubernetes.io/name: {{ include "fleet-intelligence-oob-collector.otelGatewayName" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{- define "fleet-intelligence-oob-collector.otelGatewayEnrollEndpoint" -}}
{{- printf "%s/api/v1/health/enroll" (trimSuffix "/" .Values.backend.url) -}}
{{- end }}

{{- define "fleet-intelligence-oob-collector.otelGatewayBackendEndpoint" -}}
{{- printf "%s/api/v1/health" (trimSuffix "/" .Values.backend.url) -}}
{{- end }}

{{- define "fleet-intelligence-oob-collector.serviceKeySecretRef" -}}
{{- with .Values.backend.serviceKey -}}
name: {{ required "backend.serviceKey.existingSecret is required" .existingSecret | quote }}
key: {{ required "backend.serviceKey.secretKey is required" .secretKey | quote }}
{{- else -}}
{{- $legacy := .Values.backend.agentToken | default dict -}}
name: {{ $legacy.existingSecret | default "fleet-intelligence-oob-collector-agent-token" | quote }}
key: {{ $legacy.secretKey | default "agent-token" | quote }}
{{- end -}}
{{- end }}

{{- define "fleet-intelligence-oob-collector.scheduling" -}}
{{- with .nodeSelector }}
nodeSelector:
  {{- toYaml . | nindent 2 }}
{{- end }}
{{- with .tolerations }}
tolerations:
  {{- toYaml . | nindent 2 }}
{{- end }}
{{- with .affinity }}
affinity:
  {{- toYaml . | nindent 2 }}
{{- end }}
{{- end }}

{{- define "fleet-intelligence-oob-collector.proxyEnv" -}}
{{- $settings := .settings -}}
{{- $prefix := .prefix -}}
{{- $bypassAll := regexMatch "(^|,)[[:space:]]*[*][[:space:]]*(,|$)" (default "" $settings.noProxy) -}}
{{- range $name, $value := dict "HTTP_PROXY" (default $settings.allProxy $settings.httpProxy) "HTTPS_PROXY" (default $settings.allProxy $settings.httpsProxy) "NO_PROXY" $settings.noProxy }}
- name: {{ printf "%s%s" $prefix $name }}
  {{- if and $settings.enabled (or (ne $prefix "") (eq $name "NO_PROXY") (not $bypassAll)) }}
  value: {{ $value | quote }}
  {{- else }}
  value: ""
  {{- end }}
{{- end }}
{{- if eq $prefix "" }}
{{/* Native Go/Rust components must not inherit unrelated image proxy values. */}}
{{- range $name := list "ALL_PROXY" "http_proxy" "https_proxy" "all_proxy" "no_proxy" }}
- name: {{ $name }}
  value: ""
{{- end }}
{{- end }}
{{- end }}

{{- define "fleet-intelligence-oob-collector.validate" -}}
{{- if eq (default dict .Values.targetSource).type "nico" -}}
{{- if not .Values.bmcCollector.enabled -}}{{- fail "NICo discovery requires bmcCollector.enabled=true" -}}{{- end -}}
{{- if .Values.inventory.targets -}}{{- fail "NICo discovery requires inventory.targets to be empty" -}}{{- end -}}
{{- if or (trim (.Values.inventory.computeZone | default "")) (trim (.Values.inventory.nodeGroup | default "")) -}}{{- fail "NICo discovery takes compute zone and node group from NICo sites; leave inventory.computeZone and inventory.nodeGroup empty" -}}{{- end -}}
{{- if or .Values.nicoHardwareHealth.enabled .Values.otelGateway.enabled -}}
{{- fail "NICo discovery requires nicoHardwareHealth.enabled=false and otelGateway.enabled=false; use the existing site services" -}}
{{- end -}}
{{- else -}}
{{- if not .Values.inventory.targets -}}{{- fail "inventory.targets must contain at least one BMC for the static source" -}}{{- end -}}
{{- end -}}
{{- if not (or .Values.bmcCollector.enabled .Values.nicoHardwareHealth.enabled) -}}
{{- fail "enable at least one of bmcCollector or nicoHardwareHealth" -}}
{{- end -}}
{{- if and .Values.otelGateway.enabled (not .Values.nicoHardwareHealth.enabled) -}}
{{- fail "otelGateway requires nicoHardwareHealth to be enabled" -}}
{{- end -}}
{{- if and .Values.otelGateway.enabled .Values.telemetry.endpoint -}}
{{- fail "telemetry.endpoint is for an external destination; disable otelGateway to use it" -}}
{{- end -}}
{{- if and .Values.nicoHardwareHealth.enabled (not .Values.otelGateway.enabled) (not .Values.telemetry.endpoint) -}}
{{- fail "telemetry.endpoint is required for OTLP export when otelGateway is disabled" -}}
{{- end -}}
{{- if and .Values.proxy.enabled (not (or .Values.proxy.httpProxy .Values.proxy.httpsProxy .Values.proxy.allProxy)) -}}
{{- fail "proxy.enabled requires at least one proxy URL" -}}
{{- end -}}
{{- $config := default dict .Values.nicoHardwareHealth.config -}}
{{- $initialBackoff := int64 (default 1 $config.logsSseInitialBackoffSeconds) -}}
{{- $maxBackoff := int64 (default 30 $config.logsSseMaxBackoffSeconds) -}}
{{- if gt $initialBackoff $maxBackoff -}}
{{- fail "nicoHardwareHealth.config.logsSseMaxBackoffSeconds must be at least logsSseInitialBackoffSeconds" -}}
{{- end -}}
{{- $seen := dict -}}
{{- range .Values.inventory.targets -}}
{{- $mac := upper (replace "-" "" (replace ":" "" .bmc.mac)) -}}
{{- if hasKey $seen $mac -}}{{- fail "inventory.targets contains a duplicate BMC MAC" -}}{{- end -}}
{{- $_ := set $seen $mac true -}}
{{- end -}}
{{- end }}
