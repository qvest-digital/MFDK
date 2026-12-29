{{/* Who may use the command API: auth.mode and the oidc values. */}}
{{- define "mfdk.authName" -}}{{ include "mfdk.name" . }}-auth{{- end -}}
{{- define "mfdk.sessionKeyName" -}}{{ include "mfdk.name" . }}-session-key{{- end -}}
{{- define "mfdk.apiTokenName" -}}{{ include "mfdk.name" . }}-api{{- end -}}

{{/* "true" when browsers sign in: OIDC and a route to the public host. */}}
{{- define "mfdk.signIn" -}}
{{- and (eq .Values.auth.mode "oidc") .Values.ingress.httproute.enabled -}}
{{- end -}}

{{/* "true" when the instance token is the operator: always in the token
mode, in the oidc mode with auth.token. */}}
{{- define "mfdk.apiToken" -}}
{{- or (eq .Values.auth.mode "token") (and (eq .Values.auth.mode "oidc") .Values.auth.token) -}}
{{- end -}}

{{- define "mfdk.authEnv" -}}
{{- $mode := .Values.auth.mode -}}
{{- $o := .Values.oidc -}}
{{- if $mode }}
- name: MFDK_AUTH_MODE
  value: {{ $mode | quote }}
{{- end }}
{{- if eq (include "mfdk.apiToken" .) "true" }}
- name: MFDK_API_TOKEN
  valueFrom: {secretKeyRef: {name: {{ include "mfdk.apiTokenName" . }}, key: token}}
- name: MFDK_API_TOKEN_PREVIOUS
  valueFrom: {secretKeyRef: {name: {{ include "mfdk.apiTokenName" . }}, key: previous, optional: true}}
{{- end }}
{{- if eq $mode "oidc" }}
- {name: MFDK_OIDC_ISSUER, value: {{ $o.issuer | quote }}}
- {name: MFDK_OIDC_CLIENT_ID, value: {{ $o.clientId | quote }}}
- {name: MFDK_OIDC_ROLE_CLAIM, value: {{ $o.roleClaim | quote }}}
- {name: MFDK_OIDC_ROLE_MAP, value: {{ $o.roleMap | toJson | quote }}}
- {name: MFDK_OIDC_DEFAULT_ROLE, value: {{ $o.defaultRole | quote }}}
- {name: MFDK_OIDC_ALLOWED_CLIENTS, value: {{ join "," $o.allowedClients | quote }}}
- {name: MFDK_OIDC_AGGREGATOR_AUDIENCE, value: {{ $o.aggregatorAudience | quote }}}
- {name: MFDK_OIDC_AUDIENCE, value: {{ $o.audience | quote }}}
{{- if $o.trustBundle }}
- {name: MFDK_OIDC_TRUST, value: /etc/mfdk/oidc/trust.pem}
{{- end }}
{{- if eq (include "mfdk.signIn" .) "true" }}
- {name: MFDK_PUBLIC_ORIGIN, value: {{ printf "https://%s" (include "mfdk.routeHost" .) | quote }}}
- {name: MFDK_OIDC_SCOPES, value: {{ $o.scopes | quote }}}
- name: MFDK_OIDC_CLIENT_SECRET
  valueFrom: {secretKeyRef: {name: {{ include "mfdk.authName" . }}, key: client-secret}}
- {name: MFDK_SESSION_KEYS, value: /etc/mfdk/session-keys}
{{- end }}
{{- end }}
{{- end -}}

{{- define "mfdk.authMounts" -}}
{{- if and (eq .Values.auth.mode "oidc") .Values.oidc.trustBundle }}
- {name: oidc, mountPath: /etc/mfdk/oidc, readOnly: true}
{{- end }}
{{- if eq (include "mfdk.signIn" .) "true" }}
- {name: session-keys, mountPath: /etc/mfdk/session-keys, readOnly: true}
{{- end }}
{{- end -}}

{{- define "mfdk.authVolumes" -}}
{{- if and (eq .Values.auth.mode "oidc") .Values.oidc.trustBundle }}
- name: oidc
  secret: {secretName: {{ include "mfdk.authName" . }}, items: [{key: trust.pem, path: trust.pem}]}
{{- end }}
{{- if eq (include "mfdk.signIn" .) "true" }}
- name: session-keys
  secret: {secretName: {{ include "mfdk.sessionKeyName" . }}}
{{- end }}
{{- end -}}

{{/* A Secret kept across upgrades and uninstalls, its data generated once. */}}
{{- define "mfdk.keptSecret" -}}
{{- $kept := lookup "v1" "Secret" .root.Release.Namespace .name }}
{{- $data := dig "data" dict $kept }}
{{- if not $data }}{{ $data = dict .key (randAlphaNum 48 | b64enc) }}{{ end }}
---
apiVersion: v1
kind: Secret
metadata:
  name: {{ .name }}
  namespace: {{ .root.Release.Namespace | quote }}
  labels:
    {{- include "mfdk.labels" .root | nindent 4 }}
  annotations:
    helm.sh/resource-policy: keep
type: Opaque
data:
  {{- range $k, $v := $data }}
  {{ $k }}: {{ $v }}
  {{- end }}
{{- end -}}

{{- define "mfdk.authObjects" -}}
{{- $mode := .Values.auth.mode -}}
{{- $o := .Values.oidc -}}
{{- if and (eq $mode "off") .Values.ingress.httproute.enabled }}
{{- fail "mfdk: auth.mode off with an HTTPRoute admits everybody as the admin" }}
{{- end }}
{{- if eq $mode "oidc" }}
{{- if not (and $o.issuer $o.clientId) }}{{ fail "mfdk: auth.mode oidc needs oidc.issuer and oidc.clientId" }}{{ end }}
{{- $signIn := eq (include "mfdk.signIn" .) "true" }}
{{- if and $signIn (not $o.clientSecret) }}{{ fail "mfdk: browser sign-in needs oidc.clientSecret" }}{{ end }}
{{- if or $signIn $o.trustBundle }}
---
apiVersion: v1
kind: Secret
metadata:
  name: {{ include "mfdk.authName" . }}
  namespace: {{ .Release.Namespace | quote }}
  labels:
    {{- include "mfdk.labels" . | nindent 4 }}
type: Opaque
data:
  {{- if $signIn }}
  client-secret: {{ $o.clientSecret | b64enc }}
  {{- end }}
  {{- with $o.trustBundle }}
  trust.pem: {{ . | b64enc }}
  {{- end }}
{{- end }}
{{- if $signIn }}
{{ include "mfdk.keptSecret" (dict "root" . "name" (include "mfdk.sessionKeyName" .) "key" "k1") }}
{{- end }}
{{- end }}
{{- if eq (include "mfdk.apiToken" .) "true" }}
{{ include "mfdk.keptSecret" (dict "root" . "name" (include "mfdk.apiTokenName" .) "key" "token") }}
{{- end }}
{{- end -}}
