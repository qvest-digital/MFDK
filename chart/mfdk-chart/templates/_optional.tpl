{{/* Objects a cluster value turns on: the route, the NetworkPolicy and the ServiceMonitors. */}}
{{- define "mfdk.optional" -}}
{{- $mode := include "mfdk.mode" . -}}
{{- if .Values.ingress.httproute.enabled }}
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata:
  name: {{ .Release.Name | quote }}
  namespace: {{ .Release.Namespace | quote }}
  labels:
    {{- include "mfdk.labels" . | nindent 4 }}
spec:
  parentRefs:
    {{- toYaml .Values.ingress.httproute.parentRefs | nindent 4 }}
  hostnames: [{{ include "mfdk.routeHost" . | quote }}]
  rules:
    - backendRefs:
        - {name: {{ .Release.Name | quote }}, port: 8080}
{{- end }}
{{- if .Values.networkPolicy.enabled }}
{{- $np := .Values.networkPolicy }}
{{- if and .Values.mfdk.nmos (not $np.nmosFrom) }}{{ fail "mfdk: networkPolicy.nmosFrom is empty while NMOS is on; list the namespaces that may reach the port, also those a NetworkPolicy of your own admits" }}{{ end }}
{{- if and .Values.ingress.httproute.enabled (not $np.apiFrom) }}{{ fail "mfdk: networkPolicy.apiFrom is empty while the route is on; list the namespaces that may reach the port, also those a NetworkPolicy of your own admits" }}{{ end }}
{{- if and .Values.monitoring.serviceMonitor.enabled (not $np.opsFrom) }}{{ fail "mfdk: networkPolicy.opsFrom is empty while the ServiceMonitor is on; list the namespaces that may reach the port, also those a NetworkPolicy of your own admits" }}{{ end }}
---
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: {{ include "mfdk.name" . }}
  namespace: {{ .Release.Namespace | quote }}
  labels:
    {{- include "mfdk.labels" . | nindent 4 }}
spec:
  podSelector:
    matchLabels:
      {{- include "mfdk.selector" . | nindent 6 }}
  policyTypes: [Ingress]
  ingress:
    {{- if ne $mode "1" }}
    - ports: [{port: peer}, {port: contact}]
      from:
        - podSelector:
            matchLabels:
              {{- include "mfdk.selector" . | nindent 14 }}
    {{- end }}
    - ports: [{port: ops}]
      from:
        - podSelector:
            matchLabels:
              {{- include "mfdk.selector" . | nindent 14 }}
        {{- with $np.opsFrom }}
        - namespaceSelector:
            matchExpressions: [{key: kubernetes.io/metadata.name, operator: In, values: {{ toJson . }}}]
        {{- end }}
    {{- with $np.apiFrom }}
    - ports: [{port: api}]
      from:
        - namespaceSelector:
            matchExpressions: [{key: kubernetes.io/metadata.name, operator: In, values: {{ toJson . }}}]
    {{- end }}
    {{- if .Values.mfdk.nmos }}
    - ports: [{port: nmos}]
      from:
        - namespaceSelector:
            matchExpressions: [{key: kubernetes.io/metadata.name, operator: In, values: {{ toJson $np.nmosFrom }}}]
    {{- end }}
{{- else }}
{{- range list "apiFrom" "nmosFrom" "opsFrom" }}
{{- if index $.Values.networkPolicy . }}{{ fail (printf "mfdk: networkPolicy.%s is set while networkPolicy.enabled is false, which leaves every port open; set networkPolicy.enabled, or empty networkPolicy.%s" . .) }}{{ end }}
{{- end }}
{{- end }}
{{- if .Values.monitoring.serviceMonitor.enabled }}
{{- range $role := ternary (list "client" "witness") (list "client") (eq $mode "2w") }}
---
apiVersion: monitoring.coreos.com/v1
kind: ServiceMonitor
metadata:
  name: {{ ternary $.Release.Name (include "mfdk.witnessName" $) (eq $role "client") | quote }}
  namespace: {{ $.Release.Namespace | quote }}
  labels:
    {{- include "mfdk.labels" $ | nindent 4 }}
    {{- with $.Values.monitoring.serviceMonitor.labels }}
    {{- toYaml . | nindent 4 }}
    {{- end }}
spec:
  selector:
    matchLabels:
      {{- include "mfdk.selector" $ | nindent 6 }}
      mfdk.qvest-digital.com/service: {{ $role }}
  endpoints:
    - port: ops
      path: /metrics
      relabelings:
        - {targetLabel: function, replacement: {{ $.Values.mfdk.function }}}
        - {targetLabel: release, replacement: {{ $.Release.Name | quote }}}
        - {targetLabel: component, replacement: {{ ternary "engine" "witness" (eq $role "client") }}}
{{- end }}
{{- end }}
{{- if .Values.monitoring.prometheusRule.enabled }}
---
apiVersion: monitoring.coreos.com/v1
kind: PrometheusRule
metadata:
  name: {{ $.Release.Name }}-mfdk
  namespace: {{ $.Release.Namespace | quote }}
  labels:
    {{- include "mfdk.labels" $ | nindent 4 }}
    {{- with $.Values.monitoring.prometheusRule.labels }}
    {{- toYaml . | nindent 4 }}
    {{- end }}
spec:
  {{- $.Files.Get "files/mfdk.rules.yaml" | fromYaml | toYaml | nindent 2 }}
{{- end }}
{{- if .Values.monitoring.dashboard.enabled }}
---
apiVersion: v1
kind: ConfigMap
metadata:
  name: {{ $.Release.Name }}-mfdk-dashboard
  namespace: {{ $.Release.Namespace | quote }}
  labels:
    {{- include "mfdk.labels" $ | nindent 4 }}
    {{- with $.Values.monitoring.dashboard.labels }}
    {{- toYaml . | nindent 4 }}
    {{- end }}
data:
  mfdk-function.json: {{ $.Files.Get "files/mfdk-function.json" | quote }}
{{- end }}
{{- end -}}
