{{/*
The roll gate: a pre-upgrade hook Job that runs `--mfdk-gate` from the
image of the live set, the witness's at 2 + W and the engines' at N, as
the ControllerRevision of its current revision holds it, so a broken new
image cannot fail it. A set rolls when its live
mfdk.qvest-digital.com/template differs from the rendered one. No Job
renders for a singleton, for values that park the instance, when no set
runs or none rolls, or when mfdk.rollGate.skipOnce is the chart version
being rendered.
*/}}
{{- define "mfdk.rollGate" -}}
{{- $mode := include "mfdk.mode" . -}}
{{- $name := include "mfdk.name" . -}}
{{- $ns := .Release.Namespace -}}
{{- if and (ne $mode "1") (ne (int .Values.replicaCount) 0) (ne .Values.mfdk.rollGate.skipOnce .Chart.Version) -}}
{{- $engines := lookup "apps/v1" "StatefulSet" $ns $name -}}
{{- $witness := dict -}}
{{- if eq $mode "2w" -}}
{{- $witness = lookup "apps/v1" "StatefulSet" $ns (include "mfdk.witnessName" .) -}}
{{- end -}}
{{- $live := int (dig "spec" "replicas" 0 $engines) -}}
{{- $rolling := list -}}
{{- if and $live (ne (dig "metadata" "annotations" "mfdk.qvest-digital.com/template" "" $engines) (include "mfdk.enginePod" . | sha256sum)) -}}
{{- $rolling = append $rolling "engines" -}}
{{- end -}}
{{- if and (int (dig "spec" "replicas" 0 $witness)) (ne (dig "metadata" "annotations" "mfdk.qvest-digital.com/template" "" $witness) (include "mfdk.witnessPod" . | sha256sum)) -}}
{{- $rolling = append $rolling "witness" -}}
{{- end -}}
{{- if $rolling -}}
{{- $source := ternary $witness $engines (eq $mode "2w") -}}
{{- $revision := lookup "apps/v1" "ControllerRevision" $ns (dig "status" "currentRevision" "" $source) -}}
{{- $pod := dig "data" "spec" "template" "spec" dict $revision -}}
{{- $container := first (dig "containers" (list dict) $pod) -}}
{{- $image := $container.image | default (ternary (printf "ghcr.io/qvest-digital/mfdk-witness:%s" .Values.mfdk.chartContract) .Values.image (eq $mode "2w")) -}}
{{- $identity := .Values.identity -}}
{{- if eq $mode "2w" -}}{{- $identity = .Values.witness.identity -}}{{- end -}}
{{- $addrs := list -}}
{{- range $k := until (ternary 2 $live (eq $mode "2w")) -}}
{{- $addrs = append $addrs (printf "%s:9090" (include "mfdk.peerHost" (dict "root" $ "pod" (printf "%s-%d" $name $k)))) -}}
{{- end }}
---
apiVersion: batch/v1
kind: Job
metadata:
  name: {{ include "mfdk.gateName" . }}
  namespace: {{ $ns | quote }}
  labels:
    {{- include "mfdk.labels" . | nindent 4 }}
    mfdk.qvest-digital.com/gate: {{ .Release.Name | quote }}
  annotations:
    helm.sh/hook: pre-upgrade
    helm.sh/hook-delete-policy: before-hook-creation
  {{- /* Helm does not uninstall a hook's Job; the live set takes it along. */}}
  {{- $owner := coalesce $engines $witness }}
  ownerReferences:
    - apiVersion: apps/v1
      kind: StatefulSet
      name: {{ $owner.metadata.name }}
      uid: {{ $owner.metadata.uid }}
spec:
  backoffLimit: 0
  activeDeadlineSeconds: 300
  template:
    metadata:
      labels:
        {{- include "mfdk.selector" . | nindent 8 }}
        mfdk.qvest-digital.com/gate: {{ .Release.Name | quote }}
    spec:
      restartPolicy: Never
      automountServiceAccountToken: false
      securityContext:
        {{- include "mfdk.podSecurity" $identity | nindent 8 }}
      {{- with $pod.imagePullSecrets }}
      imagePullSecrets:
        {{- toYaml . | nindent 8 }}
      {{- end }}
      {{- with dig "nodeSelector" "kubernetes.io/arch" "" $pod }}
      nodeSelector: {kubernetes.io/arch: {{ . }}}
      {{- end }}
      {{- with $pod.tolerations }}
      tolerations:
        {{- toYaml . | nindent 8 }}
      {{- end }}
      {{- with $pod.runtimeClassName }}
      runtimeClassName: {{ . }}
      {{- end }}
      containers:
        - name: gate
          image: {{ $image }}
          imagePullPolicy: IfNotPresent
          args:
            - --mfdk-gate
            - --rolling={{ join "," $rolling }}
            - --engines={{ join "," $addrs }}
            {{- if eq $mode "2w" }}
            - --witness={{ include "mfdk.peerHost" (dict "root" . "pod" (printf "%s-0" (include "mfdk.witnessName" .))) }}:9090
            {{- end }}
            - --voters={{ ternary 3 $live (eq $mode "2w") }}
            - --min-ready={{ include "mfdk.engineMinReady" . }}
            {{- /* What this version's pods speak and read; a test of mfdk-replica holds both to the build. */}}
            - --wire=5-5
            - --snapshot=14
          securityContext:
            {{- include "mfdk.containerSecurity" (dict "caps" false) | nindent 12 }}
          resources:
            requests: {cpu: 10m, memory: 64Mi}
            limits: {memory: 64Mi}
{{- end -}}
{{- end -}}
{{- end -}}
