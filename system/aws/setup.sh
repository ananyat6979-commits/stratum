#!/usr/bin/env bash
# Run this once in AWS's own shell, https://console.aws.amazon.com/cloudshell:
#
#   curl -sL https://raw.githubusercontent.com/ananyat6979-commits/stratum/main/system/aws/setup.sh | bash
#
# It lets this repository's workflow work in the account, with the services that it needs,
# in one region. The workflow cannot make users or roles, or change what it may do. No
# password is made: GitHub signs a short-lived proof of which repository is asking.
# Running it again does no harm. This removes all of it:
#
#   curl -sL https://raw.githubusercontent.com/ananyat6979-commits/stratum/main/system/aws/setup.sh | bash -s remove
set -euo pipefail
export AWS_PAGER=""

repository=${REPOSITORY:-ananyat6979-commits/stratum}
region=${AWS_REGION:?}
account=$(aws sts get-caller-identity --query Account --output text)
github=arn:aws:iam::$account:oidc-provider/token.actions.githubusercontent.com
# A bucket needs a name that nobody else in AWS has.
bucket=stratum-$(printf %s "$account" | sha256sum | cut -c1-12)

if [ "${1:-}" = remove ]; then
    aws s3 rm --quiet --recursive "s3://$bucket" && aws s3api delete-bucket --bucket "$bucket"
    aws ecr delete-repository --repository-name stratum --force > /dev/null
    aws iam delete-role-policy --role-name stratum-tasks --policy-name secrets
    aws iam detach-role-policy --role-name stratum-tasks \
        --policy-arn arn:aws:iam::aws:policy/service-role/AmazonECSTaskExecutionRolePolicy
    aws iam delete-role-policy --role-name stratum-github --policy-name system
    for role in stratum-tasks stratum-github; do aws iam delete-role --role-name $role; done
    aws iam delete-open-id-connect-provider --open-id-connect-provider-arn "$github"
    echo "Removed."
    exit
fi

echo "1/3 Making a place for the images and one for Terraform's records"
aws ecr describe-repositories --repository-names stratum > /dev/null 2>&1 \
    || aws ecr create-repository --repository-name stratum > /dev/null
aws s3api head-bucket --bucket "$bucket" > /dev/null 2>&1 || aws s3 mb "s3://$bucket" > /dev/null

echo "2/3 Making one role for the running containers"
role() { # name, who may use it
    aws iam get-role --role-name "$1" > /dev/null 2>&1 \
        || aws iam create-role --role-name "$1" --assume-role-policy-document "$2" > /dev/null
    aws iam update-assume-role-policy --role-name "$1" --policy-document "$2"
}
role stratum-tasks '{"Version": "2012-10-17", "Statement": [{
    "Effect": "Allow", "Action": "sts:AssumeRole", "Principal": {"Service": "ecs-tasks.amazonaws.com"},
    "Condition": {"StringEquals": {"aws:SourceAccount": "'"$account"'"}}}]}'
aws iam attach-role-policy --role-name stratum-tasks \
    --policy-arn arn:aws:iam::aws:policy/service-role/AmazonECSTaskExecutionRolePolicy
aws iam put-role-policy --role-name stratum-tasks --policy-name secrets --policy-document '{
    "Version": "2012-10-17", "Statement": [{"Effect": "Allow", "Action": "ssm:GetParameters",
    "Resource": "arn:aws:ssm:'"$region:$account"':parameter/stratum/*"}]}'

echo "3/3 Making one role for GitHub"
# GitHub's proof names a repository made since July 2026 with its numbers, an older one without.
subjects=$(curl -sSf "https://api.github.com/repos/$repository" | jq -c '(.full_name / "/") as [$owner, $name]
    | ["repo:\($owner)/\($name)", "repo:\($owner)@\(.owner.id)/\($name)@\(.id)"] | map(. + ":environment:aws")')
aws iam get-open-id-connect-provider --open-id-connect-provider-arn "$github" > /dev/null 2>&1 \
    || aws iam create-open-id-connect-provider --client-id-list sts.amazonaws.com \
        --url https://token.actions.githubusercontent.com > /dev/null
role stratum-github '{"Version": "2012-10-17", "Statement": [{
    "Effect": "Allow", "Action": "sts:AssumeRoleWithWebIdentity", "Principal": {"Federated": "'"$github"'"},
    "Condition": {"StringEquals": {
        "token.actions.githubusercontent.com:aud": "sts.amazonaws.com",
        "token.actions.githubusercontent.com:sub": '"$subjects"'}}}]}'
aws iam update-role --role-name stratum-github --max-session-duration 14400
aws iam put-role-policy --role-name stratum-github --policy-name system --policy-document '{
    "Version": "2012-10-17", "Statement": [
    {"Effect": "Allow", "Resource": "*",
     "Action": ["acm:*", "ec2:*", "ecs:*", "elasticfilesystem:*", "elasticloadbalancing:*", "logs:*",
                "rds:*", "servicediscovery:*", "servicequotas:*", "ssm:*Parameter*", "ssm:*Tags*"],
     "Condition": {"StringEquals": {"aws:RequestedRegion": "'"$region"'"}}},
    {"Effect": "Allow", "Resource": "*",
     "Action": ["ecr:GetAuthorizationToken", "route53:ChangeResourceRecordSets", "route53:CreateHostedZone",
                "route53:DeleteHostedZone", "route53:Get*", "route53:List*"]},
    {"Effect": "Allow", "Action": "ecr:*", "Resource": "arn:aws:ecr:'"$region:$account"':repository/stratum"},
    {"Effect": "Allow", "Action": ["s3:ListBucket", "s3:GetObject", "s3:PutObject", "s3:DeleteObject"],
     "Resource": ["arn:aws:s3:::'"$bucket"'", "arn:aws:s3:::'"$bucket"'/*"]},
    {"Effect": "Allow", "Action": ["iam:GetRole", "iam:PassRole"],
     "Resource": "arn:aws:iam::'"$account"':role/stratum-tasks"},
    {"Effect": "Allow", "Action": "iam:CreateServiceLinkedRole",
     "Resource": "arn:aws:iam::'"$account"':role/aws-service-role/*"}]}'

echo
echo "Done. Save the next line as a repository secret with the name AWS:"
echo "https://github.com/$repository/settings/secrets/actions/new"
echo
echo '{"role": "arn:aws:iam::'"$account"':role/stratum-github", "region": "'"$region"'", "bucket": "'"$bucket"'"}'
