{{/* The parameter set and the instance's io, as the runtime reads them at start. */}}
{{- define "mfdk.configData" -}}
{{- $parameters := deepCopy .Values.config -}}
{{- with .Values.redundancy }}{{ $_ := set $parameters "redundancy" . }}{{ end -}}
{{- with .Values.timing }}{{ $_ := set $parameters "timing" . }}{{ end -}}
{{- with .Values.metrics }}{{ $_ := set $parameters "metrics" . }}{{ end -}}
parameters.json: {{ toJson $parameters | quote }}
io.json: {{ toJson .Values.mfdk.io | quote }}
{{- end -}}

{{/* .Values.mfdk.outputs entry a configured output port belongs to: its name, else the first matching family. */}}
{{- define "mfdk.outputOf" -}}
{{- $port := .port -}}
{{- $found := "" -}}
{{- range .outputs -}}{{- if and (not $found) (eq .name $port) -}}{{- $found = toJson . -}}{{- end -}}{{- end -}}
{{- range .outputs -}}{{- if and (not $found) .pattern (regexMatch (printf "^(?:%s)$" .pattern) $port) -}}{{- $found = toJson . -}}{{- end -}}{{- end -}}
{{- $found -}}
{{- end -}}

{{/* A StatefulSet. .pod: its pod template; .name, .replicas, .readyMin, .selector, .parallel, .minReady. */}}
{{- define "mfdk.statefulSet" -}}
{{- $root := .root -}}
apiVersion: apps/v1
kind: StatefulSet
metadata:
  name: {{ .name }}
  namespace: {{ $root.Release.Namespace }}
  labels:
    {{- merge (include "mfdk.labels" $root | fromYaml) (.selector | fromYaml) | toYaml | nindent 4 }}
  annotations:
    mfdk.qvest-digital.com/ready-min: {{ .readyMin | quote }}
    mfdk.qvest-digital.com/template: {{ .pod | sha256sum }}
spec:
  replicas: {{ .replicas }}
  serviceName: {{ .serviceName }}
  podManagementPolicy: {{ ternary "Parallel" "OrderedReady" .parallel }}
  minReadySeconds: {{ .minReady }}
  updateStrategy:
    type: RollingUpdate
    {{- if .parallel }}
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
apiVersion: v1
kind: ConfigMap
metadata:
  name: {{ include "mfdk.configName" . }}
  namespace: {{ .Release.Namespace }}
  labels:
    {{- include "mfdk.labels" . | nindent 4 }}
data:
  {{- include "mfdk.configData" . | nindent 2 }}
---
{{ include "mfdk.statefulSet" (dict "root" . "name" $name "pod" (include "mfdk.enginePod" .) "replicas" (include "mfdk.engineReplicas" .) "readyMin" (include "mfdk.readyMin" .) "selector" (include "mfdk.engineSelector" .) "parallel" $replicated "minReady" (ternary (int (include "mfdk.engineMinReady" .)) 0 $replicated) "serviceName" (ternary (include "mfdk.peersName" .) .Release.Name $replicated)) }}
---
apiVersion: v1
kind: Service
metadata:
  name: {{ .Release.Name }}
  namespace: {{ .Release.Namespace }}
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
  namespace: {{ .Release.Namespace }}
  labels:
    {{- include "mfdk.labels" . | nindent 4 }}
---
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata:
  name: {{ $name }}
  namespace: {{ .Release.Namespace }}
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
  namespace: {{ .Release.Namespace }}
  labels:
    {{- include "mfdk.labels" . | nindent 4 }}
roleRef: {apiGroup: rbac.authorization.k8s.io, kind: Role, name: {{ $name }}}
subjects:
  - {kind: ServiceAccount, name: {{ $name }}, namespace: {{ .Release.Namespace }}}
{{- if and (not $replicated) .Values.mfdk.profile.persistent }}
---
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: {{ $name }}-store
  namespace: {{ .Release.Namespace }}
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
  namespace: {{ .Release.Namespace }}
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
  namespace: {{ .Release.Namespace }}
  labels:
    {{- include "mfdk.labels" . | nindent 4 }}
spec:
  minAvailable: {{ ternary 2 (add (div $engines 2) 1) (eq $mode "2w") }}
  unhealthyPodEvictionPolicy: IfHealthyBudget
  selector:
    matchLabels:
      {{- include "mfdk.voterSelector" . | nindent 6 }}
---
{{- $ca := lookup "v1" "Secret" .Release.Namespace (include "mfdk.caName" .) }}
{{- $data := dig "data" dict $ca }}
{{- if not $data }}
{{- $new := genCAWithKey $name 1826 (genPrivateKey "ecdsa") }}
{{- $data = dict "ca.crt" ($new.Cert | b64enc) "ca.key" ($new.Key | b64enc) }}
{{- end }}
apiVersion: v1
kind: Secret
metadata:
  name: {{ include "mfdk.caName" . }}
  namespace: {{ .Release.Namespace }}
  labels:
    {{- include "mfdk.labels" . | nindent 4 }}
  annotations:
    helm.sh/resource-policy: keep
type: Opaque
data:
  ca.crt: {{ get $data "ca.crt" }}
  ca.key: {{ get $data "ca.key" }}
---
{{- /*
Each voter's leaf, signed by the kept CA, for its name under the peer
Service. A leaf a previous render signed with the same CA is kept.
*/}}
{{- $signer := buildCustomCert (get $data "ca.crt") (get $data "ca.key") }}
{{- $leaves := dict }}
{{- if $ca }}
{{- $leaves = dig "data" dict (lookup "v1" "Secret" .Release.Namespace (include "mfdk.tlsName" .)) }}
{{- end }}
apiVersion: v1
kind: Secret
metadata:
  name: {{ include "mfdk.tlsName" . }}
  namespace: {{ .Release.Namespace }}
  labels:
    {{- include "mfdk.labels" . | nindent 4 }}
type: Opaque
data:
  {{- range fromJsonArray (include "mfdk.voterPods" .) }}
  {{- $host := include "mfdk.peerHost" (dict "root" $ "pod" (index . 1)) }}
  {{- $crt := printf "%s.crt" (index . 1) }}
  {{- $key := printf "%s.key" (index . 1) }}
  {{- if and (hasKey $leaves $crt) (hasKey $leaves $key) }}
  {{ $crt }}: {{ get $leaves $crt }}
  {{ $key }}: {{ get $leaves $key }}
  {{- else }}
  {{- $leaf := genSignedCertWithKey $host nil (list $host) 1826 $signer (genPrivateKey "ecdsa") }}
  {{ $crt }}: {{ $leaf.Cert | b64enc }}
  {{ $key }}: {{ $leaf.Key | b64enc }}
  {{- end }}
  {{- end }}
{{- include "mfdk.authObjects" . }}
{{- range .Values.mfdk.io }}
{{- if and (eq .direction "Output") (eq .type "MxlFlow") }}
{{- $out := include "mfdk.outputOf" (dict "port" (.port | default "") "outputs" $.Values.mfdk.outputs) }}
{{- if not $out }}{{ fail (printf "mfdk: the output port %q matches no declared output" .port) }}{{ end }}
{{- $out = fromJson $out }}
{{- if and .domain $.Values.mxl.domainName (ne .domain $.Values.mxl.domainName) }}{{ fail (printf "mfdk: the output %s is on domain %s, not the primary domain %s" .port .domain $.Values.mxl.domainName) }}{{ end }}
{{- $flow := .id }}
---
apiVersion: mxl.qvest-digital.com/v1alpha1
kind: MxlFlowRedundancySet
metadata:
  name: {{ printf "%s.%s.%s" $.Release.Namespace $.Release.Name .port }}
  labels:
    {{- include "mfdk.labels" $ | nindent 4 }}
spec:
  output: {flowID: {{ $flow }}}
  members:
    {{- range $slot := until $engines }}
    - flowID: {{ include "mfdk.memberFlow" (dict "flow" $flow "slot" $slot) }}
    {{- end }}
  preference: {{ $out.preference }}
  {{- with $out.skewBudget }}
  skewBudget: {{ . }}
  {{- end }}
{{- end }}
{{- end }}
{{- end }}
{{- if eq $mode "2w" }}
---
{{ include "mfdk.statefulSet" (dict "root" . "name" (include "mfdk.witnessName" .) "pod" (include "mfdk.witnessPod" .) "replicas" (ternary 0 1 $parked) "readyMin" 0 "selector" (include "mfdk.witnessSelector" .) "parallel" true "minReady" 0 "serviceName" (include "mfdk.peersName" .)) }}
---
apiVersion: v1
kind: Service
metadata:
  name: {{ include "mfdk.witnessName" . }}
  namespace: {{ .Release.Namespace }}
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
  namespace: {{ .Release.Namespace }}
  labels:
    {{- include "mfdk.labels" . | nindent 4 }}
---
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata:
  name: {{ include "mfdk.witnessName" . }}
  namespace: {{ .Release.Namespace }}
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
  namespace: {{ .Release.Namespace }}
  labels:
    {{- include "mfdk.labels" . | nindent 4 }}
roleRef: {apiGroup: rbac.authorization.k8s.io, kind: Role, name: {{ include "mfdk.witnessName" . }}}
subjects:
  - {kind: ServiceAccount, name: {{ include "mfdk.witnessName" . }}, namespace: {{ .Release.Namespace }}}
{{- end }}
{{- include "mfdk.optional" . }}
{{- include "mfdk.rollGate" . }}
{{- end -}}
