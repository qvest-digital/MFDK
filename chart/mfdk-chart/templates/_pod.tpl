{{/* Pod and container security, per the pod security baseline, as .uid and .gid. */}}
{{- define "mfdk.podSecurity" -}}
runAsNonRoot: true
runAsUser: {{ .uid }}
runAsGroup: {{ .gid }}
fsGroup: {{ .gid }}
supplementalGroupsPolicy: Strict
seccompProfile:
  type: RuntimeDefault
{{- end -}}

{{/* .caps: the hard-rt capabilities. */}}
{{- define "mfdk.containerSecurity" -}}
allowPrivilegeEscalation: {{ .caps }}
readOnlyRootFilesystem: true
capabilities:
  drop: [ALL]
  {{- if .caps }}
  add: [SYS_NICE, IPC_LOCK]
  {{- end }}
{{- end -}}

{{/* The probes of a container that starts within .seconds and is restarted after .liveness seconds without an answer. */}}
{{- define "mfdk.probes" -}}
startupProbe:
  httpGet: {path: /startupz, port: ops}
  periodSeconds: 2
  timeoutSeconds: 1
  failureThreshold: {{ div (add (int .seconds) 1) 2 }}
readinessProbe:
  httpGet: {path: /readyz, port: ops}
  periodSeconds: 1
  timeoutSeconds: 1
  failureThreshold: 2
livenessProbe:
  httpGet: {path: /livez, port: ops}
  periodSeconds: 10
  timeoutSeconds: 2
  failureThreshold: {{ div (add (int .liveness) 9) 10 }}
{{- end -}}

{{- define "mfdk.identityEnv" -}}
- name: MFDK_POD_NAME
  valueFrom: {fieldRef: {fieldPath: metadata.name}}
- name: MFDK_NAMESPACE
  valueFrom: {fieldRef: {fieldPath: metadata.namespace}}
- name: MFDK_NODE_NAME
  valueFrom: {fieldRef: {fieldPath: spec.nodeName}}
- name: MFDK_POD_IP
  valueFrom: {fieldRef: {fieldPath: status.podIP}}
- name: MFDK_REVISION
  valueFrom: {fieldRef: {fieldPath: "metadata.labels['controller-revision-hash']"}}
- name: MFDK_CHART_CONTRACT
  value: {{ .Values.mfdk.chartContract | quote }}
{{- end -}}

{{/* .term appended to .affinity's required pod (anti-)affinity under .key. */}}
{{- define "mfdk.withTerm" -}}
{{- $outer := get .affinity .key | default dict -}}
{{- $terms := get $outer "requiredDuringSchedulingIgnoredDuringExecution" | default list -}}
{{- $_ := set $outer "requiredDuringSchedulingIgnoredDuringExecution" (append $terms .term) -}}
{{- $_ := set .affinity .key $outer -}}
{{- end -}}

{{/* The engine pod template. */}}
{{- define "mfdk.enginePod" -}}
{{- $mode := include "mfdk.mode" . -}}
{{- $replicated := ne $mode "1" -}}
{{- $hardRt := gt (int .Values.mfdk.hardRtDomains) 0 -}}
{{- $caps := and $hardRt (eq .Values.rt.mode "capabilities") -}}
{{- $m := .Values.mfdk.memory -}}
{{- $signal := mul (ternary 3 1 $replicated) ($m.signalMiB | default 0) -}}
{{- $memory := add .Values.resources.memoryBaseMiB (include "mfdk.ringsMiB" .) $m.heapMiB (ternary $m.storeMiB 0 $replicated) $signal -}}
{{- $disk := ternary "" (printf ", ephemeral-storage: %dMi" (int $m.storeMiB)) (or $replicated .Values.mfdk.profile.persistent) -}}
{{- $engineTerm := dict "labelSelector" (dict "matchLabels" (include "mfdk.engineSelector" . | fromYaml)) -}}
{{- $affinity := deepCopy .Values.affinity -}}
{{- if $replicated -}}
{{- include "mfdk.withTerm" (dict "affinity" $affinity "key" "podAntiAffinity" "term" (merge (dict "topologyKey" "kubernetes.io/hostname") $engineTerm)) -}}
{{- include "mfdk.withTerm" (dict "affinity" $affinity "key" "podAffinity" "term" (merge (dict "topologyKey" "kubernetes.io/arch") $engineTerm)) -}}
{{- end -}}
{{- $nodeSelector := deepCopy .Values.nodeSelector -}}
{{- with .Values.mfdk.arch -}}{{- $_ := set $nodeSelector "kubernetes.io/arch" . -}}{{- end -}}
metadata:
  labels:
    {{- include "mfdk.engineSelector" . | nindent 4 }}
    mfdk.qvest-digital.com/voter: "true"
  annotations:
    mfdk.qvest-digital.com/static-config: {{ include "mfdk.configData" . | sha256sum }}
spec:
  serviceAccountName: {{ include "mfdk.name" . }}
  terminationGracePeriodSeconds: {{ ternary 30 (ternary 736 196 (eq $mode "2w")) (eq $mode "1") }}
  securityContext:
    {{- include "mfdk.podSecurity" .Values.identity | nindent 4 }}
  {{- with .Values.runtimeClassName }}
  runtimeClassName: {{ . }}
  {{- end }}
  {{- with .Values.imagePullSecrets }}
  imagePullSecrets:
    {{- toYaml . | nindent 4 }}
  {{- end }}
  {{- with $nodeSelector }}
  nodeSelector:
    {{- toYaml . | nindent 4 }}
  {{- end }}
  {{- with .Values.tolerations }}
  tolerations:
    {{- toYaml . | nindent 4 }}
  {{- end }}
  {{- with $affinity }}
  affinity:
    {{- toYaml . | nindent 4 }}
  {{- end }}
  {{- if $replicated }}
  topologySpreadConstraints:
    - maxSkew: 1
      topologyKey: topology.kubernetes.io/zone
      whenUnsatisfiable: ScheduleAnyway
      labelSelector:
        matchLabels:
          {{- include "mfdk.engineSelector" . | nindent 10 }}
  {{- end }}
  containers:
    - name: {{ .Values.mfdk.component.name }}
      image: {{ .Values.image }}
      imagePullPolicy: IfNotPresent
      securityContext:
        {{- include "mfdk.containerSecurity" (dict "caps" $caps) | nindent 8 }}
      ports:
        - {name: api, containerPort: 8080}
        - {name: ops, containerPort: 9090}
        {{- if $replicated }}
        - {name: peer, containerPort: 9443}
        - {name: contact, containerPort: 9444}
        {{- end }}
        {{- if .Values.mfdk.nmos }}
        - {name: nmos, containerPort: 8081}
        {{- end }}
      env:
        {{- include "mfdk.identityEnv" . | nindent 8 }}
        - name: MFDK_MARKER
          value: {{ include "mfdk.markerName" . }}
        - name: MFDK_CONFIG_MAP
          value: {{ include "mfdk.configName" . }}
        {{- if $replicated }}
        {{- include "mfdk.replicaEnv" . | nindent 8 }}
        {{- else }}
        - name: MFDK_STORE
          value: /var/lib/mfdk/store
        {{- end }}
        - name: MFDK_STATEFULSET
          value: {{ include "mfdk.name" . }}
        {{- if eq $mode "2w" }}
        - name: MFDK_WITNESS_STATEFULSET
          value: {{ include "mfdk.witnessName" . }}
        {{- end }}
        - name: MFDK_API_LISTEN
          value: "0.0.0.0:8080"
        {{- with include "mfdk.authEnv" . | trim }}{{ . | nindent 8 }}{{- end }}
        - name: MFDK_MODE
          value: {{ $mode | quote }}
        - name: MFDK_ENGINES
          value: {{ include "mfdk.engines" . | quote }}
        - name: MFDK_DESCRIPTOR_DIGEST
          value: {{ .Values.mfdk.descriptorDigest | quote }}
        - name: MFDK_CPU_REQUEST
          valueFrom: {resourceFieldRef: {resource: requests.cpu, divisor: 1m}}
        - name: MFDK_CPU_LIMIT
          valueFrom: {resourceFieldRef: {resource: limits.cpu, divisor: 1m}}
        - name: MFDK_MEMORY_LIMIT
          valueFrom: {resourceFieldRef: {resource: limits.memory}}
        {{- with .Values.mxl.memoryFsTypes }}
        {{- $types := list }}
        {{- range . }}{{ $types = append $types (int64 . | toString) }}{{ end }}
        - name: MFDK_MEMORY_FS
          value: {{ join "," $types | quote }}
        {{- end }}
        {{- if .Values.mfdk.nmos }}
        - name: MFDK_NMOS_REGISTRY
          value: {{ .Values.nmos.registry | quote }}
        - name: MFDK_NMOS_SEED
          value: {{ .Values.nmos.clusterSeed | quote }}
        - name: MFDK_NMOS_NODE_LABEL
          value: {{ printf "%s %s" .Release.Name .Release.Namespace | quote }}
        - name: MFDK_NMOS_INSTANCE
          value: {{ .Release.Name | quote }}
        - name: MFDK_NMOS_CONTROL
          value: {{ printf "http://%s.%s:8080/api/v1" .Release.Name .Release.Namespace | quote }}
        {{- end }}
        {{- with .Values.mfdk.secrets }}
        - name: MFDK_SECRETS
          value: /etc/mfdk/secrets
        {{- end }}
      resources:
        {{- if $caps }}
        {{- $cpu := ternary (add 2 (mul 2 .Values.mfdk.hardRtDomains)) (add 2 .Values.mfdk.hardRtDomains) .Values.rt.smt }}
        requests: {cpu: {{ $cpu | quote }}, memory: {{ printf "%dMi" $memory }}{{ $disk }}}
        limits:
          cpu: {{ $cpu | quote }}
        {{- else }}
        requests: {cpu: {{ .Values.resources.cpu | default "1" | quote }}, memory: {{ printf "%dMi" $memory }}{{ $disk }}}
        limits:
        {{- end }}
          memory: {{ printf "%dMi" $memory }}
          {{- range .Values.mfdk.devices }}
          {{ .resource }}: {{ .count }}
          {{- end }}
      {{- include "mfdk.probes" (dict "seconds" .Values.startup.maxSeconds "liveness" 30) | nindent 6 }}
      volumeMounts:
        - {name: store, mountPath: /var/lib/mfdk/store}
        - {name: config, mountPath: /etc/mfdk/config, readOnly: true}
        - {name: tmp, mountPath: /tmp}
        {{- if $replicated }}
        - {name: peer-ca, mountPath: /etc/mfdk/peer-ca, readOnly: true}
        {{- end }}
        {{- with include "mfdk.authMounts" . | trim }}{{ . | nindent 8 }}{{- end }}
        {{- range $i, $name := keys (.Values.mfdk.secrets | default dict) | sortAlpha }}
        - {name: secret-{{ $i }}, mountPath: {{ printf "/etc/mfdk/secrets/%s" $name | quote }}, readOnly: true}
        {{- end }}
        - {name: mxl, mountPath: /run/mxl}
        {{- if include "mfdk.domainDef" . }}
        - {name: config, mountPath: /run/mxl/domain_def.json, subPath: domain_def.json, readOnly: true}
        {{- end }}
  volumes:
    {{- if and (not $replicated) .Values.mfdk.profile.persistent }}
    - name: store
      persistentVolumeClaim: {claimName: {{ include "mfdk.name" . }}-store}
    {{- else }}
    - name: store
      emptyDir:
        {{- if $replicated }}
        medium: Memory
        {{- end }}
        sizeLimit: {{ printf "%dMi" (int .Values.mfdk.memory.storeMiB) }}
    {{- end }}
    - name: config
      configMap: {name: {{ include "mfdk.configName" . }}}
    - name: tmp
      emptyDir: {sizeLimit: 64Mi}
    {{- if $replicated }}
    - name: peer-ca
      secret: {secretName: {{ include "mfdk.caName" . }}}
    {{- end }}
    {{- with include "mfdk.authVolumes" . | trim }}{{ . | nindent 4 }}{{- end }}
    {{- $secrets := .Values.mfdk.secrets | default dict }}
    {{- range $i, $name := keys $secrets | sortAlpha }}
    {{- $secret := index $secrets $name }}
    {{- if not $secret }}
    {{- fail (printf "mfdk.secrets.%s: the function declares secret %s; name the Secret it is read from" $name $name) }}
    {{- end }}
    - name: secret-{{ $i }}
      secret: {secretName: {{ $secret | quote }}}
    {{- end }}
    - name: mxl
      {{- if .Values.mxl.csi.enabled }}
      csi:
        driver: mxl.qvest-digital.com
        volumeAttributes:
          domain: {{ .Values.mxl.domainName | quote }}
          access: {{ ternary "write" "read" (gt (len .Values.mfdk.outputs) 0) }}
      {{- else if .Values.mxl.volume }}
      {{- toYaml .Values.mxl.volume | nindent 6 }}
      {{- else }}
      {{- fail "mfdk: the MXL domain needs mxl.csi.enabled or an mxl.volume" }}
      {{- end }}
{{- end -}}

{{/*
The witness pod template. It carries MFDK-level settings, witness.* and
affinity only, so a function release leaves it unchanged: its own
identity and probes, and no runtimeClassName.
*/}}
{{- define "mfdk.witnessPod" -}}
{{- $affinity := deepCopy .Values.affinity -}}
{{- $engines := dict "labelSelector" (dict "matchLabels" (include "mfdk.engineSelector" . | fromYaml)) "topologyKey" "kubernetes.io/hostname" -}}
{{- include "mfdk.withTerm" (dict "affinity" $affinity "key" "podAntiAffinity" "term" $engines) -}}
metadata:
  labels:
    {{- include "mfdk.witnessSelector" . | nindent 4 }}
    mfdk.qvest-digital.com/voter: "true"
spec:
  serviceAccountName: {{ include "mfdk.witnessName" . }}
  terminationGracePeriodSeconds: 736
  securityContext:
    {{- include "mfdk.podSecurity" .Values.witness.identity | nindent 4 }}
  {{- with .Values.witness.nodeSelector }}
  nodeSelector:
    {{- toYaml . | nindent 4 }}
  {{- end }}
  {{- with .Values.witness.tolerations }}
  tolerations:
    {{- toYaml . | nindent 4 }}
  {{- end }}
  affinity:
    {{- toYaml $affinity | nindent 4 }}
  containers:
    - name: witness
      image: {{ printf "ghcr.io/qvest-digital/mfdk-witness:%s" .Values.mfdk.chartContract }}
      imagePullPolicy: IfNotPresent
      securityContext:
        {{- include "mfdk.containerSecurity" (dict "caps" false) | nindent 8 }}
      ports:
        - {name: ops, containerPort: 9090}
        - {name: peer, containerPort: 9443}
        - {name: contact, containerPort: 9444}
      env:
        {{- include "mfdk.identityEnv" . | nindent 8 }}
        {{- include "mfdk.replicaEnv" . | nindent 8 }}
        - name: MFDK_STATEFULSET
          value: {{ include "mfdk.witnessName" . }}
      resources:
        requests: {cpu: 50m, memory: 64Mi}
        limits: {memory: 64Mi}
      {{- include "mfdk.probes" (dict "seconds" .Values.witness.startup.maxSeconds "liveness" .Values.witness.liveness.maxSeconds) | nindent 6 }}
      volumeMounts:
        - {name: store, mountPath: /var/lib/mfdk/store}
        - {name: tmp, mountPath: /tmp}
        - {name: peer-ca, mountPath: /etc/mfdk/peer-ca, readOnly: true}
  volumes:
    - name: store
      emptyDir: {medium: Memory, sizeLimit: 32Mi}
    - name: tmp
      emptyDir: {sizeLimit: 64Mi}
    - name: peer-ca
      secret: {secretName: {{ include "mfdk.caName" . }}}
{{- end -}}
