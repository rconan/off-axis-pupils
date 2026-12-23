#!/usr/bin/env bash
# Invites a user: Cognito emails them a temporary password, changed at the first `off-axis-pupils login`
#   ./add-user.sh someone@example.org
set -euo pipefail
EMAIL=${1:?usage: $0 <email>}
REGION=${REGION:-us-west-2}
STACK=${STACK:-off-axis-pupils}
POOL=$(aws cloudformation describe-stacks --region "$REGION" --stack-name "$STACK" \
  --query "Stacks[0].Outputs[?OutputKey=='UserPoolId'].OutputValue" --output text)
aws cognito-idp admin-create-user --region "$REGION" --user-pool-id "$POOL" --username "$EMAIL" \
  --user-attributes Name=email,Value="$EMAIL" Name=email_verified,Value=true \
  --desired-delivery-mediums EMAIL --query 'User.[Username,UserStatus]' --output text
