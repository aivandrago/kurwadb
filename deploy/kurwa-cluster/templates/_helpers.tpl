{{- define "kurwa.name" -}}{{ .Release.Name | trunc 50 | trimSuffix "-" }}{{- end -}}
{{- define "kurwa.labels" -}}
app.kubernetes.io/name: kurwa-cluster
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
helm.sh/chart: {{ .Chart.Name }}-{{ .Chart.Version }}
{{- end -}}
{{- define "kurwa.selector" -}}
app.kubernetes.io/name: kurwa-cluster
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end -}}
{{- /* resources: with sizing.dataMi > 0 the memory request and limit come from the sizing rule (README), else as given */ -}}
{{- define "kurwa.resources" -}}
{{- $r := deepCopy .Values.resources -}}
{{- $d := int (.Values.sizing.dataMi | default 0) -}}
{{- if gt $d 0 -}}
{{- $steady := div (mul $d 18) 10 -}}
{{- $_ := set $r "requests" (merge (dict "memory" (printf "%dMi" (add $steady 64))) (omit ($r.requests | default dict) "memory")) -}}
{{- $_ := set $r "limits" (merge (dict "memory" (printf "%dMi" (add (div (mul $steady 13) 10) 64))) (omit ($r.limits | default dict) "memory")) -}}
{{- end -}}
{{- toYaml $r -}}
{{- end -}}
{{- /* TLS: the replicas' certificate names, the names let in on the peer and client ports */ -}}
{{- define "kurwa.tlsNames" -}}
{{- $n := include "kurwa.name" . -}}{{- $ns := .Release.Namespace -}}
{{- $l := list (printf "*.%s-peers.%s.svc.cluster.local" $n $ns) (printf "*.%s-peers.%s.svc" $n $ns) (printf "*.%s-peers.%s" $n $ns) $n (printf "%s.%s" $n $ns) (printf "%s.%s.svc" $n $ns) (printf "%s.%s.svc.cluster.local" $n $ns) "localhost" -}}
{{- join "," (concat $l .Values.tls.extraNames) -}}
{{- end -}}
{{- define "kurwa.tlsPeers" -}}{{ printf "*.%s-peers.%s.svc.cluster.local" (include "kurwa.name" .) .Release.Namespace }}{{- end -}}
{{- define "kurwa.tlsClients" -}}{{ join "," (default .Values.tls.clients .Values.tls.allowClients) }}{{- end -}}

{{/* Object storage flags of backups and restores. */}}
{{- define "kurwa.s3Args" -}}
{{- with .Values.backup.endpoint }}
- --backup-endpoint={{ . }}
{{- end }}
- --backup-region={{ .Values.backup.region }}
{{- if .Values.backup.pathStyle }}
- --backup-path-style
{{- end }}
- --backup-part-mb={{ int64 .Values.backup.partMi }}
{{- if .Values.backup.caSecret }}
- --backup-ca=/backup-ca/ca.crt
{{- end }}
{{- end }}

{{/* Mounts of the backup recipients, the storage CA and the restore identity (those that are set). */}}
{{- define "kurwa.s3Mounts" -}}
{{- if and .Values.backup.to .Values.backup.recipientsSecret }}
- { name: backup-recipients, mountPath: /backup-recipients, readOnly: true }
{{- end }}
{{- if .Values.backup.caSecret }}
- { name: backup-ca, mountPath: /backup-ca, readOnly: true }
{{- end }}
{{- if and (hasPrefix "s3://" .Values.initFrom) .Values.restore.identitySecret }}
- { name: restore-identity, mountPath: /restore-identity, readOnly: true }
{{- end }}
{{- end }}

{{- define "kurwa.s3Volumes" -}}
{{- if and .Values.backup.to .Values.backup.recipientsSecret }}
- name: backup-recipients
  secret: { secretName: {{ .Values.backup.recipientsSecret }}, defaultMode: 0440, items: [{ key: recipients, path: recipients }] }
{{- end }}
{{- if .Values.backup.caSecret }}
- name: backup-ca
  secret: { secretName: {{ .Values.backup.caSecret }}, defaultMode: 0440, items: [{ key: ca.crt, path: ca.crt }] }
{{- end }}
{{- if and (hasPrefix "s3://" .Values.initFrom) .Values.restore.identitySecret }}
- name: restore-identity
  secret: { secretName: {{ .Values.restore.identitySecret }}, defaultMode: 0440, items: [{ key: identity, path: identity }] }
{{- end }}
{{- end }}
