{{/* The engine StatefulSet, and the stem of every other name: <release>-<component>. */}}
{{- define "mfdk.name" -}}
{{- printf "%s-%s" .Release.Name .Values.mfdk.component.name -}}
{{- end -}}

{{- define "mfdk.witnessName" -}}{{ include "mfdk.name" . }}-w{{- end -}}
{{- define "mfdk.peersName" -}}{{ include "mfdk.name" . }}-peers{{- end -}}
{{- define "mfdk.markerName" -}}{{ include "mfdk.name" . }}-bootstrap{{- end -}}
{{- define "mfdk.configName" -}}{{ .Release.Name }}-config{{- end -}}
{{- define "mfdk.caName" -}}{{ include "mfdk.name" . }}-peer-ca{{- end -}}
{{- define "mfdk.gateName" -}}{{ include "mfdk.name" . }}-mfdk-gate{{- end -}}

{{/*
The mode an instance runs in: 1 (singleton), n (lockstep N) or 2w (two
engines and a witness). A mode key the profile does not render takes the
one value its modes give it; enabled false is the singleton whatever
witness says.
*/}}
{{- define "mfdk.mode" -}}
{{- $p := .Values.mfdk.profile -}}
{{- $r := .Values.redundancy | default dict -}}
{{- $enabled := true -}}
{{- if and $p.singleton (or $p.lockstep $p.witness) -}}
{{- $enabled = $r.enabled -}}
{{- else if $p.singleton -}}
{{- $enabled = false -}}
{{- end -}}
{{- $witness := false -}}
{{- if and $p.witness $p.lockstep -}}
{{- $witness = $r.witness -}}
{{- else if $p.witness -}}
{{- $witness = true -}}
{{- end -}}
{{- if not $enabled -}}1{{- else if $witness -}}2w{{- else -}}n{{- end -}}
{{- end -}}

{{/* Engines of the mode, parked or not: 1, N or 2. */}}
{{- define "mfdk.engines" -}}
{{- $mode := include "mfdk.mode" . -}}
{{- if eq $mode "1" -}}1{{- else if eq $mode "2w" -}}2{{- else -}}{{ .Values.mfdk.component.replicas }}{{- end -}}
{{- end -}}

{{/* The engines that run while the instance is not parked: replicaCount above 1, else the mode's. */}}
{{- define "mfdk.running" -}}
{{- if gt (int .Values.replicaCount) 1 -}}{{ .Values.replicaCount }}{{- else -}}{{ include "mfdk.engines" . }}{{- end -}}
{{- end -}}

{{/*
spec.replicas of the engine set: 0 parked, else the engines that run.
*/}}
{{- define "mfdk.engineReplicas" -}}
{{- if eq (int .Values.replicaCount) 0 -}}0
{{- else -}}{{ include "mfdk.running" . }}
{{- end -}}
{{- end -}}

{{/* Ready pods needed for readiness: q of the running engines, 1 engine at 2 + W. */}}
{{- define "mfdk.readyMin" -}}
{{- $mode := include "mfdk.mode" . -}}
{{- if eq $mode "n" -}}{{ add (div (int (include "mfdk.running" .)) 2) 1 }}{{- else -}}1{{- end -}}
{{- end -}}

{{/*
toYaml quotes the release's name only where YAML reads it as no string:
quote would change the text, and with it the hash, of every pod template.
*/}}
{{- define "mfdk.selector" -}}
app.kubernetes.io/name: {{ .Values.mfdk.function }}
app.kubernetes.io/instance: {{ .Release.Name | toYaml }}
{{- end -}}

{{- define "mfdk.engineSelector" -}}
{{ include "mfdk.selector" . }}
mfdk.qvest-digital.com/role: engine
mfdk.qvest-digital.com/mode: {{ include "mfdk.mode" . | quote }}
{{- end -}}

{{- define "mfdk.witnessSelector" -}}
{{ include "mfdk.selector" . }}
mfdk.qvest-digital.com/role: witness
{{- end -}}

{{- define "mfdk.voterSelector" -}}
{{ include "mfdk.selector" . }}
mfdk.qvest-digital.com/voter: "true"
{{- end -}}

{{/* Labels of every object; nothing derived from a chart version. */}}
{{- define "mfdk.labels" -}}
{{ include "mfdk.selector" . }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end -}}

{{/*
The version 5 UUID (RFC 9562) over the string given in the namespace
8ff3673d-e110-4192-97ee-847aa91e0b3c, whose 16 bytes are the base64 below.
*/}}
{{- define "mfdk.uuid" -}}
{{- $h := sha1sum (printf "%s%s" (b64dec "j/NnPeEQQZKX7oR6qR4LPA==") .) -}}
{{- $variant := dict "0" "8" "1" "9" "2" "a" "3" "b" "4" "8" "5" "9" "6" "a" "7" "b" "8" "8" "9" "9" "a" "a" "b" "b" "c" "8" "d" "9" "e" "a" "f" "b" -}}
{{- printf "%s-%s-5%s-%s%s-%s" (substr 0 8 $h) (substr 8 12 $h) (substr 13 16 $h) (get $variant (substr 16 17 $h)) (substr 17 20 $h) (substr 20 32 $h) -}}
{{- end -}}

{{/* The member flow slot .slot writes for the output flow .flow: over <flow> NUL "replica-" <slot>. */}}
{{- define "mfdk.memberFlow" -}}
{{- include "mfdk.uuid" (printf "%s\x00replica-%d" .flow (int .slot)) -}}
{{- end -}}

{{/*
The definition of an MXL domain the pod makes itself, an emptyDir: NMOS
connections name the domain by its id, and nobody else writes one there.
Empty without NMOS or with a domain from elsewhere, which holds its own.
*/}}
{{- define "mfdk.domainDef" -}}
{{- if and .Values.mfdk.nmos (not .Values.mxl.csi.enabled) (hasKey (.Values.mxl.volume | default dict) "emptyDir") -}}
{{- toJson (dict "id" (include "mfdk.uuid" (printf "domain\x00%s\x00%s" .Release.Namespace .Release.Name)) "label" .Release.Name "description" "" "tags" dict) -}}
{{- end -}}
{{- end -}}

{{/* The route host: ingress.hostname, else <release>-<namespace><suffix>.<clusterDomain>. */}}
{{- define "mfdk.routeHost" -}}
{{- if .Values.ingress.hostname -}}{{ .Values.ingress.hostname }}
{{- else -}}
{{- $label := printf "%s-%s%s" .Release.Name .Release.Namespace .Values.ingress.hostnameSuffix -}}
{{- if gt (len $label) 63 -}}{{ fail (printf "mfdk: the route host label %s is longer than 63 characters; set ingress.hostname" $label) }}{{- end -}}
{{- if not .Values.ingress.clusterDomain -}}{{ fail "mfdk: the HTTPRoute needs ingress.hostname or ingress.clusterDomain" }}{{- end -}}
{{- printf "%s.%s" $label .Values.ingress.clusterDomain -}}
{{- end -}}
{{- end -}}

{{/*
Refusals before anything renders: a function chart generated for another
library version, a name past what its objects allow, a replica count the
profile does not take, and a change of mode in place.
*/}}
{{- define "mfdk.checks" -}}
{{- $library := (index .Subcharts "mfdk-chart").Chart.Version -}}
{{- if ne $library .Values.mfdk.chartContract -}}
{{- fail (printf "mfdk: the function chart was generated for mfdk-chart %s, this is mfdk-chart %s" .Values.mfdk.chartContract $library) -}}
{{- end -}}
{{- $mode := include "mfdk.mode" . -}}
{{- /* A StatefulSet's controller-revision-hash label is its name, a dash and up to 10 characters. */ -}}
{{- $longest := ternary (include "mfdk.witnessName" .) (include "mfdk.name" .) (eq $mode "2w") -}}
{{- if gt (len $longest) 52 -}}
{{- fail (printf "mfdk: the StatefulSet name %s is longer than 52 characters; shorten the release name" $longest) -}}
{{- end -}}
{{- $n := int (include "mfdk.engines" .) -}}
{{- $running := int (include "mfdk.running" .) -}}
{{- if and (gt (int .Values.replicaCount) 1) (ne $mode "n") -}}
{{- fail (printf "mfdk: replicaCount %d counts the engines of lockstep; mode %s takes 0 or 1" $running $mode) -}}
{{- end -}}
{{- /* Its leader leads only while the voters are a majority of the slots the pod template names. */ -}}
{{- if or (gt $running $n) (le (mul 2 $running) $n) -}}
{{- fail (printf "mfdk: replicaCount %d is neither 0, 1 nor a majority of the %d engines of mfdk.component.replicas" $running $n) -}}
{{- end -}}
{{- with lookup "apps/v1" "StatefulSet" .Release.Namespace (include "mfdk.name" .) -}}
{{- $live := dig "metadata" "labels" "mfdk.qvest-digital.com/mode" "" . -}}
{{- if and $live (ne $live $mode) -}}
{{- fail (printf "mfdk: the instance runs in mode %s and the values ask for %s; a mode change needs a fresh install" $live $mode) -}}
{{- end -}}
{{- /*
An engine dials the voters its own pod template names, and the StatefulSet
replaces no old engine while a new one is unready: new engines start only once
every live one runs on a template that names them.
*/ -}}
{{- $live = int (dig "spec" "replicas" 0 .) -}}
{{- if and (eq $mode "n") $live (lt $live $running) (gt (int $.Values.replicaCount) 0) -}}
{{- $named := false -}}
{{- range (first (dig "spec" "template" "spec" "containers" (list dict) .)).env -}}{{- if and (eq .name "MFDK_ENGINES") (eq (.value | default "") (toString $n)) -}}{{- $named = true -}}{{- end -}}{{- end -}}
{{- $seen := eq (int (dig "metadata" "generation" 0 .)) (int (dig "status" "observedGeneration" 0 .)) -}}
{{- $rolled := eq (dig "status" "currentRevision" "" .) (dig "status" "updateRevision" "" .) -}}
{{- if not (and $named $seen $rolled) -}}
{{- if le (mul 2 $live) $n -}}
{{- fail (printf "mfdk: %d live engines are no majority of %d; grow the set to %d engines first" $live $n (sub (mul 2 $live) 1)) -}}
{{- end -}}
{{- fail (printf "mfdk: not every one of the %d live engines names %d engines yet; upgrade to mfdk.component.replicas %d with replicaCount %d, wait until that rolled out, then raise replicaCount" $live $n $n $live) -}}
{{- end -}}
{{- end -}}
{{- /*
The engines scaled in leave at once, while the log still counts them as
voters. With no more ready than stay, the others never joined.
*/ -}}
{{- if and (eq $mode "n") (gt (int (dig "status" "readyReplicas" 0 .)) $running) (le (mul 2 $running) $live) (gt (int $.Values.replicaCount) 0) -}}
{{- $next := sub $live 2 -}}
{{- fail (printf "mfdk: %d engines are no majority of the %d live ones; upgrade to mfdk.component.replicas %d with replicaCount %d first, and wait until every engine is ready" $running $live $next $next) -}}
{{- end -}}
{{- end -}}
{{- if and (gt (int .Values.mfdk.hardRtDomains) 0) (eq .Values.rt.mode "capabilities") .Values.resources.cpu -}}
{{- fail "mfdk: the CPU of a hard-rt component is derived; resources.cpu must stay empty" -}}
{{- end -}}
{{- end -}}

{{/*
The output rings with a tenth on top, in MiB: one ring per output, and one
per configured port of an output family.
*/}}
{{- define "mfdk.ringsMiB" -}}
{{- $bytes := 0 -}}
{{- range $out := .Values.mfdk.outputs -}}
{{- $flows := 1 -}}
{{- if $out.pattern -}}
{{- $flows = 0 -}}
{{- range $.Values.mfdk.io -}}
{{- if and (eq .direction "Output") (regexMatch (printf "^(?:%s)$" $out.pattern) (.port | default "")) -}}
{{- $flows = add1 $flows -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- $bytes = add $bytes (mul $flows $out.ringBytes) -}}
{{- end -}}
{{- div (add (mul $bytes 11) 10485759) 10485760 -}}
{{- end -}}

{{/* Pod .pod's stable name under the peer Service. */}}
{{- define "mfdk.peerHost" -}}
{{- printf "%s.%s.%s.svc" .pod (include "mfdk.peersName" .root) .root.Release.Namespace -}}
{{- end -}}

{{/* The voters' pods, engines first, then the witness at 2 + W: a list of [slot, pod]. */}}
{{- define "mfdk.voterPods" -}}
{{- $name := include "mfdk.name" . -}}
{{- $pods := list -}}
{{- range $k := until (int (include "mfdk.engines" .)) -}}
{{- $pods = append $pods (list (toString $k) (printf "%s-%d" $name $k)) -}}
{{- end -}}
{{- if eq (include "mfdk.mode" .) "2w" -}}
{{- $pods = append $pods (list "w" (printf "%s-0" (include "mfdk.witnessName" .))) -}}
{{- end -}}
{{- toJson $pods -}}
{{- end -}}

{{/*
A voter's replica environment: its listeners, store, instance id, every
voter, itself included, as <slot>=<log address>/<contact address>, its
peer CA and its host. Engines and the witness read the same list.
*/}}
{{- define "mfdk.replicaEnv" -}}
{{- $root := . -}}
{{- $peers := list -}}
{{- range fromJsonArray (include "mfdk.voterPods" $root) -}}
{{- $host := include "mfdk.peerHost" (dict "root" $root "pod" (index . 1)) -}}
{{- $peers = append $peers (printf "%s=%s:9443/%s:9444" (index . 0) $host $host) -}}
{{- end -}}
- name: MFDK_PEER_LISTEN
  value: "0.0.0.0:9443"
- name: MFDK_CONTACT_LISTEN
  value: "0.0.0.0:9444"
- name: MFDK_STORE
  value: /var/lib/mfdk/store
- name: MFDK_CLUSTER_ID
  value: {{ printf "%s/%s" $root.Release.Namespace (include "mfdk.name" $root) }}
- name: MFDK_PEERS
  value: {{ join "," $peers | quote }}
- name: MFDK_PEER_CA
  value: /etc/mfdk/peer-ca
- name: MFDK_PEER_HOST
  value: {{ include "mfdk.peerHost" (dict "root" $root "pod" "$(MFDK_POD_NAME)") }}
{{- end -}}

{{/* The engines' minReadySeconds in a set; the roll gate waits until each engine has been ready that long. */}}
{{- define "mfdk.engineMinReady" -}}10{{- end -}}
