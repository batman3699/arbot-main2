#!/usr/bin/env bash
# R55: the outage alert's heartbeat (ops/host/ARMED.md §6g). apex-outage.timer
# runs it every two minutes.
#
# `apex outage-status` judges the canary's newest report line, and asks the
# canary's keyed endpoint (rpc.http[0], from /etc/apex/shadow.env) directly
# (R55.1). Its readings go to CloudWatch as APEX/CanaryUp, APEX/BookLive and
# APEX/KeyedRpcOk: 1 good, 0 bad, and a reading it cannot judge is left out.
# Three alarms on them email the operator through the SNS topic apex-outage,
# once when one starts and once when it clears; a heartbeat that stops (the
# host down) is a canary down.
#
# The call is signed with the instance role's credentials from IMDSv2. They
# reach curl on its standard input, never its arguments, and nothing prints
# them.
set -euo pipefail
cd /opt/apex
status="$(bin/apex outage-status --report var/apex/shadow.report.jsonl --config ops/canary.base.yaml)"
body="$(python3 -c '
import json, sys
s = json.loads(sys.argv[1])
names = [("CanaryUp", s["canary_up"]), ("BookLive", s["book_live"]), ("KeyedRpcOk", s["keyed_ok"])]
form = ["Action=PutMetricData", "Version=2010-08-01", "Namespace=APEX"]
for i, (name, value) in enumerate([(n, v) for n, v in names if v is not None], 1):
    form += [f"MetricData.member.{i}.MetricName={name}", f"MetricData.member.{i}.Value={int(bool(value))}", f"MetricData.member.{i}.Unit=None"]
print("&".join(form))
' "$status")"
imds=http://169.254.169.254/latest
token="$(curl -fsS -X PUT -H "X-aws-ec2-metadata-token-ttl-seconds: 300" "$imds/api/token")"
role="$(curl -fsS -H "X-aws-ec2-metadata-token: $token" "$imds/meta-data/iam/security-credentials/")"
creds="$(curl -fsS -H "X-aws-ec2-metadata-token: $token" "$imds/meta-data/iam/security-credentials/$role")"
# printf is the shell's own: the credentials pass through no command line.
printf '%s' "$creds" | python3 -c '
import json, sys
c = json.load(sys.stdin)
key, secret, token = c["AccessKeyId"], c["SecretAccessKey"], c["Token"]
print(f"user = \"{key}:{secret}\"")
print(f"header = \"x-amz-security-token: {token}\"")
' | curl -fsS --config - --aws-sigv4 "aws:amz:us-east-1:monitoring" --data "$body" -o /dev/null https://monitoring.us-east-1.amazonaws.com/
echo "$status"
