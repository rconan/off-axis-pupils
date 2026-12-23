#!/usr/bin/env bash
# Deploys the off-axis pupils service: job image to ECR, then the CloudFormation stack
# (Batch job definition, IAM roles, Lambda, HTTP API, Cognito user pool).
#   DOCKER="sudo docker" ./deploy.sh
# Environment:
#   REGION      [us-west-2], must be the region of the job queue and of the bucket
#   STACK       CloudFormation stack name [off-axis-pupils]
#   BUCKET      mode files and results bucket [gmto.im.grim]
#   JOB_QUEUE   Batch GPU job queue [B0Q]
#   DOCKER      docker command [docker], e.g. DOCKER="sudo docker"
#   SKIP_BUILD=1 IMAGE_TAG=<tag> reuses an image already in ECR
set -euo pipefail

REGION=${REGION:-us-west-2}
STACK=${STACK:-off-axis-pupils}
BUCKET=${BUCKET:-gmto.im.grim}
JOB_QUEUE=${JOB_QUEUE:-B0Q}
DOCKER=${DOCKER:-docker}
REPO=gmto.im/off-axis-pupils
HERE=$(cd "$(dirname "$0")" && pwd)
ACCOUNT=$(aws sts get-caller-identity --query Account --output text)
REGISTRY=$ACCOUNT.dkr.ecr.$REGION.amazonaws.com

# the image tag: crseo and off-axis-pupils commits
rev() { git -C "$1" rev-parse --short HEAD; git -C "$1" diff --quiet HEAD -- || echo dirty; }
IMAGE_TAG=${IMAGE_TAG:-$(echo "$(rev "$HERE/../crseo")-$(rev "$HERE")" | tr '\n' '-' | sed 's/-*$//')}
IMAGE=$REGISTRY/$REPO:$IMAGE_TAG

if [ -z "${SKIP_BUILD:-}" ]; then
  aws ecr describe-repositories --region "$REGION" --repository-names $REPO >/dev/null 2>&1 ||
    aws ecr create-repository --region "$REGION" --repository-name $REPO >/dev/null
  aws ecr get-login-password --region "$REGION" | $DOCKER login --username AWS --password-stdin "$REGISTRY"
  $DOCKER build -f "$HERE/Dockerfile" -t "$IMAGE" "$HERE/.."
  $DOCKER push "$IMAGE"
fi

PACKAGED=$(mktemp --suffix .yaml)
trap 'rm -f "$PACKAGED"' EXIT
aws cloudformation package --region "$REGION" --template-file "$HERE/infra/template.yaml" \
  --s3-bucket "$BUCKET" --s3-prefix off-axis-pupils-cfn --output-template-file "$PACKAGED" >/dev/null
aws cloudformation deploy --region "$REGION" --stack-name "$STACK" --template-file "$PACKAGED" \
  --capabilities CAPABILITY_IAM --no-fail-on-empty-changeset \
  --parameter-overrides ImageUri="$IMAGE" Bucket="$BUCKET" JobQueue="$JOB_QUEUE"

out() { aws cloudformation describe-stacks --region "$REGION" --stack-name "$STACK" \
  --query "Stacks[0].Outputs[?OutputKey=='$1'].OutputValue" --output text; }
cat <<MSG

Deployed $IMAGE
Users configure the CLI with:
  off-axis-pupils configure --api-url $(out ApiUrl) --client-id $(out ClientId) --region $REGION
Invite a user with:
  ./add-user.sh <email>
MSG
