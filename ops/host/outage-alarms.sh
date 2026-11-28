#!/usr/bin/env bash
# R55: the outage alert's AWS side (ops/host/ARMED.md §6g), in us-east-1 of
# the host's account. Run from the operator's machine with profile apex-us;
# running it again changes nothing. Run it once the host's heartbeat runs
# (apex-outage.timer): apex-canary-down counts a missing heartbeat as down.
#
#   ops/host/outage-alarms.sh              the topic, the role's permission, the alarms
#   ops/host/outage-alarms.sh EMAIL        and subscribe EMAIL (AWS mails a link to confirm)
#
# - SNS topic apex-outage.
# - On role apex-shadow-ssm, inline policy apex-outage-metrics:
#   cloudwatch:PutMetricData, only to the namespace APEX.
# - Three alarms, each mailing the topic once when it starts and once when it
#   clears. Every reading is the minimum over 5 minutes; the heartbeat sends
#   one every 2.
#   - apex-canary-down: CanaryUp under 1 in 2 of the last 3 periods. A missing
#     heartbeat counts as down, so a host that stops is caught.
#   - apex-book-frozen: BookLive under 1 for 2 periods. A missing reading
#     leaves the alarm as it is.
#   - apex-blockpi-failing: KeyedRpcOk under 1 for 2 periods: the heartbeat
#     asks BlockPI itself (R55.1). A missing reading leaves the alarm as it is.
set -euo pipefail
export PATH="$HOME/.local/bin:$PATH" AWS_PAGER=""
aws() { command aws --profile apex-us --region us-east-1 "$@"; }
topic="$(aws sns create-topic --name apex-outage --query TopicArn --output text)"
echo "topic $topic"
aws iam put-role-policy --role-name apex-shadow-ssm --policy-name apex-outage-metrics --policy-document '{
  "Version": "2012-10-17",
  "Statement": [{"Effect": "Allow", "Action": "cloudwatch:PutMetricData", "Resource": "*",
                 "Condition": {"StringEquals": {"cloudwatch:namespace": "APEX"}}}]
}'
echo "role apex-shadow-ssm: apex-outage-metrics"
alarm() { # name metric evaluate datapoints missing description
  aws cloudwatch put-metric-alarm --alarm-name "$1" --namespace APEX --metric-name "$2" --statistic Minimum \
    --period 300 --evaluation-periods "$3" --datapoints-to-alarm "$4" --threshold 1 --comparison-operator LessThanThreshold \
    --treat-missing-data "$5" --alarm-actions "$topic" --ok-actions "$topic" --alarm-description "$6"
  echo "alarm $1"
}
alarm apex-canary-down CanaryUp 3 2 breaching \
  "APEX canary down: no fresh report on the host for 10 minutes, or no heartbeat at all (host down). Check apex-canary (ops/host/ARMED.md 6g)."
alarm apex-book-frozen BookLive 2 2 ignore \
  "APEX book frozen: the feed applies no pool events, so nothing arms on either lane. Usually BlockPI is out (ops/host/ARMED.md 6e, 6g)."
alarm apex-blockpi-failing KeyedRpcOk 2 2 ignore \
  "APEX keyed endpoint failing: BlockPI did not answer the heartbeat (three tries) in each of the last two 5-minute periods. Top up BlockPI (ops/host/ARMED.md 6g)."
if [ -n "${1:-}" ]; then
  aws sns subscribe --topic-arn "$topic" --protocol email --notification-endpoint "$1" --query SubscriptionArn --output text
  echo "subscribed: confirm from the email AWS sends"
fi
