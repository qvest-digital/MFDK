{{/*
The parameter set and the instance's io, by file name, as the runtime reads
them at start. They stand in the engine pod template as annotations, which a
downwardAPI volume shows as files: a pod keeps the settings it was made with,
also when its container restarts beside a refused upgrade.
*/}}
{{- define "mfdk.configData" -}}
{{- $parameters := deepCopy .Values.config -}}
{{- with .Values.redundancy }}{{ $_ := set $parameters "redundancy" . }}{{ end -}}
{{- with .Values.timing }}{{ $_ := set $parameters "timing" . }}{{ end -}}
{{- with .Values.metrics }}{{ $_ := set $parameters "metrics" . }}{{ end -}}
parameters.json: {{ toJson $parameters | quote }}
io.json: {{ toJson .Values.mfdk.io | quote }}
{{- with include "mfdk.domainDef" . }}
domain_def.json: {{ . | quote }}
{{- end }}
{{- end -}}

{{/*
mfdk.configData as pod annotations. Kubernetes takes 256 KiB of annotations on
a pod, keys and values; 16 KiB of them stay free for what a cluster adds.
*/}}
{{- define "mfdk.configAnnotations" -}}
{{- $bytes := 0 -}}
{{- range $file, $text := include "mfdk.configData" . | fromYaml }}
{{- $key := printf "mfdk.qvest-digital.com/%s" $file }}
{{- $bytes = add $bytes (len $key) (len $text) }}
{{ $key }}: {{ $text | quote }}
{{- end }}
{{- if gt $bytes 245760 }}{{ fail (printf "mfdk: config and mfdk.io take %d bytes as pod annotations, more than 245760; shorten them" $bytes) }}{{ end }}
{{- end -}}

{{/* .Values.mfdk.outputs entry a configured output port belongs to: its name, else the first matching family. */}}
{{- define "mfdk.outputOf" -}}
{{- $port := .port -}}
{{- $found := "" -}}
{{- range .outputs -}}{{- if and (not $found) (eq .name $port) -}}{{- $found = toJson . -}}{{- end -}}{{- end -}}
{{- range .outputs -}}{{- if and (not $found) .pattern (regexMatch (printf "^(?:%s)$" .pattern) $port) -}}{{- $found = toJson . -}}{{- end -}}{{- end -}}
{{- $found -}}
{{- end -}}

{{/* A StatefulSet. .pod: its pod template; .name, .replicas, .readyMin, .selector, .replicated, .minReady. */}}
{{- define "mfdk.statefulSet" -}}
{{- $root := .root -}}
apiVersion: apps/v1
kind: StatefulSet
metadata:
  name: {{ .name }}
  namespace: {{ $root.Release.Namespace | quote }}
  labels:
    {{- merge (include "mfdk.labels" $root | fromYaml) (.selector | fromYaml) | toYaml | nindent 4 }}
  annotations:
    mfdk.qvest-digital.com/ready-min: {{ .readyMin | quote }}
    mfdk.qvest-digital.com/template: {{ .pod | sha256sum }}
spec:
  replicas: {{ .replicas }}
  serviceName: {{ .serviceName | quote }}
  podManagementPolicy: Parallel
  minReadySeconds: {{ .minReady }}
  updateStrategy:
    type: RollingUpdate
    {{- if .replicated }}
    rollingUpdate: {maxUnavailable: 1}
    {{- end }}
  selector:
    matchLabels:
      {{- .selector | nindent 6 }}
  template:
    {{- .pod | nindent 4 }}
{{- end -}}

{{/* Every object of a function chart. */}}
{{- define "mfdk.function" -}}
{{- include "mfdk.checks" . -}}
{{- $mode := include "mfdk.mode" . -}}
{{- $replicated := ne $mode "1" -}}
{{- $parked := eq (int .Values.replicaCount) 0 -}}
{{- $engines := int (include "mfdk.engines" .) }}
{{- $name := include "mfdk.name" . }}
{{- /* Empty: its UID, new at each install and kept by an upgrade, is the instance's identity. */}}
apiVersion: v1
kind: ConfigMap
metadata:
  name: {{ include "mfdk.configName" . }}
  namespace: {{ .Release.Namespace | quote }}
  labels:
    {{- include "mfdk.labels" . | nindent 4 }}
---
{{ include "mfdk.statefulSet" (dict "root" . "name" $name "pod" (include "mfdk.enginePod" .) "replicas" (include "mfdk.engineReplicas" .) "readyMin" (include "mfdk.readyMin" .) "selector" (include "mfdk.engineSelector" .) "replicated" $replicated "minReady" (ternary (int (include "mfdk.engineMinReady" .)) 0 $replicated) "serviceName" (ternary (include "mfdk.peersName" .) .Release.Name $replicated)) }}
---
apiVersion: v1
kind: Service
metadata:
  name: {{ .Release.Name | quote }}
  namespace: {{ .Release.Namespace | quote }}
  labels:
    {{- include "mfdk.labels" . | nindent 4 }}
    mfdk.qvest-digital.com/service: client
spec:
  selector:
    {{- include "mfdk.selector" . | nindent 4 }}
    mfdk.qvest-digital.com/role: engine
  ports:
    - {name: api, port: 8080, targetPort: api}
    - {name: ops, port: 9090, targetPort: ops}
---
apiVersion: v1
kind: ServiceAccount
metadata:
  name: {{ $name }}
  namespace: {{ .Release.Namespace | quote }}
  labels:
    {{- include "mfdk.labels" . | nindent 4 }}
---
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata:
  name: {{ $name }}
  namespace: {{ .Release.Namespace | quote }}
  labels:
    {{- include "mfdk.labels" . | nindent 4 }}
rules:
  - apiGroups: [apps]
    resources: [statefulsets]
    verbs: [get]
    resourceNames: [{{ $name }}{{ if eq $mode "2w" }}, {{ include "mfdk.witnessName" . }}{{ end }}]
  - apiGroups: [""]
    resources: [configmaps]
    verbs: [get, delete]
    resourceNames: [{{ include "mfdk.markerName" . }}]
  - apiGroups: [""]
    resources: [configmaps]
    verbs: [get]
    resourceNames: [{{ include "mfdk.configName" . }}]
  - apiGroups: [""]
    resources: [configmaps]
    verbs: [create]
  {{- if eq $mode "2w" }}
  - apiGroups: [""]
    resources: [pods]
    verbs: [get, delete]
    resourceNames: [{{ $name }}-0, {{ $name }}-1, {{ include "mfdk.witnessName" . }}-0]
  {{- end }}
---
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata:
  name: {{ $name }}
  namespace: {{ .Release.Namespace | quote }}
  labels:
    {{- include "mfdk.labels" . | nindent 4 }}
roleRef: {apiGroup: rbac.authorization.k8s.io, kind: Role, name: {{ $name }}}
subjects:
  - {kind: ServiceAccount, name: {{ $name }}, namespace: {{ .Release.Namespace | quote }}}
{{- if and (not $replicated) .Values.mfdk.profile.persistent }}
---
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: {{ $name }}-store
  namespace: {{ .Release.Namespace | quote }}
  labels:
    {{- include "mfdk.labels" . | nindent 4 }}
spec:
  accessModes: [ReadWriteOnce]
  resources:
    requests: {storage: {{ printf "%dMi" (int .Values.mfdk.memory.storeMiB) }}}
{{- end }}
{{- if $replicated }}
---
apiVersion: v1
kind: Service
metadata:
  name: {{ include "mfdk.peersName" . }}
  namespace: {{ .Release.Namespace | quote }}
  labels:
    {{- include "mfdk.labels" . | nindent 4 }}
    mfdk.qvest-digital.com/service: peers
spec:
  clusterIP: None
  publishNotReadyAddresses: true
  selector:
    {{- include "mfdk.voterSelector" . | nindent 4 }}
  ports:
    - {name: peer, port: 9443, targetPort: peer}
    - {name: contact, port: 9444, targetPort: contact}
    - {name: ops, port: 9090, targetPort: ops}
---
apiVersion: policy/v1
kind: PodDisruptionBudget
metadata:
  name: {{ $name }}
  namespace: {{ .Release.Namespace | quote }}
  labels:
    {{- include "mfdk.labels" . | nindent 4 }}
spec:
  minAvailable: {{ ternary 2 (add (div (int (include "mfdk.running" .)) 2) 1) (eq $mode "2w") }}
  unhealthyPodEvictionPolicy: IfHealthyBudget
  selector:
    matchLabels:
      {{- include "mfdk.voterSelector" . | nindent 6 }}
---
{{- /*
The instance CA, which every voter issues its own peer leaf from. Only an
install renders it; an upgrade renders none, and the keep policy holds
the Secret, so no upgrade replaces the CA a running set trusts.
*/}}
{{- if .Release.IsInstall }}
{{- $ca := genCAWithKey $name 1826 (genPrivateKey "ecdsa") }}
apiVersion: v1
kind: Secret
metadata:
  name: {{ include "mfdk.caName" . }}
  namespace: {{ .Release.Namespace | quote }}
  labels:
    {{- include "mfdk.labels" . | nindent 4 }}
  annotations:
    helm.sh/resource-policy: keep
type: Opaque
data:
  ca.crt: {{ $ca.Cert | b64enc }}
  ca.key: {{ $ca.Key | b64enc }}
{{- end }}
{{- range .Values.mfdk.io }}
{{- if and (eq .direction "Output") (eq .type "MxlFlow") }}
{{- $out := include "mfdk.outputOf" (dict "port" (.port | default "") "outputs" $.Values.mfdk.outputs) }}
{{- if not $out }}{{ fail (printf "mfdk: the output port %q matches no declared output" .port) }}{{ end }}
{{- $out = fromJson $out }}
{{- if and .domain $.Values.mxl.domainName (ne .domain $.Values.mxl.domainName) }}{{ fail (printf "mfdk: the output %s is on domain %s, not the primary domain %s" .port .domain $.Values.mxl.domainName) }}{{ end }}
{{- $flow := .id }}
{{- $domain := "" }}
{{- with $.Values.mxl.domainName }}{{ $domain = printf ", domain: %s" (quote .) }}{{ end }}
---
apiVersion: mxl.qvest-digital.com/v1alpha1
kind: MxlFlowRedundancySet
metadata:
  name: {{ printf "%s.%s.%s" $.Release.Namespace $.Release.Name .port }}
  labels:
    {{- include "mfdk.labels" $ | nindent 4 }}
spec:
  output: {flowID: {{ $flow }}{{ $domain }}}
  members:
    {{- range $slot := until $engines }}
    - {flowID: {{ include "mfdk.memberFlow" (dict "flow" $flow "slot" $slot) }}{{ $domain }}}
    {{- end }}
  preference: {{ $out.preference }}
  {{- with $out.skewBudget }}
  skewBudget: {{ . }}
  {{- end }}
{{- end }}
{{- end }}
{{- end }}
{{- include "mfdk.authObjects" . }}
{{- if eq $mode "2w" }}
---
{{ include "mfdk.statefulSet" (dict "root" . "name" (include "mfdk.witnessName" .) "pod" (include "mfdk.witnessPod" .) "replicas" (ternary 0 1 $parked) "readyMin" 0 "selector" (include "mfdk.witnessSelector" .) "replicated" true "minReady" 0 "serviceName" (include "mfdk.peersName" .)) }}
---
apiVersion: v1
kind: Service
metadata:
  name: {{ include "mfdk.witnessName" . }}
  namespace: {{ .Release.Namespace | quote }}
  labels:
    {{- include "mfdk.labels" . | nindent 4 }}
    mfdk.qvest-digital.com/service: witness
spec:
  clusterIP: None
  publishNotReadyAddresses: true
  selector:
    {{- include "mfdk.witnessSelector" . | nindent 4 }}
  ports:
    - {name: ops, port: 9090, targetPort: ops}
---
apiVersion: v1
kind: ServiceAccount
metadata:
  name: {{ include "mfdk.witnessName" . }}
  namespace: {{ .Release.Namespace | quote }}
  labels:
    {{- include "mfdk.labels" . | nindent 4 }}
---
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata:
  name: {{ include "mfdk.witnessName" . }}
  namespace: {{ .Release.Namespace | quote }}
  labels:
    {{- include "mfdk.labels" . | nindent 4 }}
rules:
  - apiGroups: [apps]
    resources: [statefulsets]
    verbs: [get]
    resourceNames: [{{ include "mfdk.witnessName" . }}]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata:
  name: {{ include "mfdk.witnessName" . }}
  namespace: {{ .Release.Namespace | quote }}
  labels:
    {{- include "mfdk.labels" . | nindent 4 }}
roleRef: {apiGroup: rbac.authorization.k8s.io, kind: Role, name: {{ include "mfdk.witnessName" . }}}
subjects:
  - {kind: ServiceAccount, name: {{ include "mfdk.witnessName" . }}, namespace: {{ .Release.Namespace | quote }}}
{{- end }}
{{- include "mfdk.optional" . }}
{{- include "mfdk.rollGate" . }}
{{- end -}}
