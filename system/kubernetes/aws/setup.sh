#!/usr/bin/env bash
# Run this once in AWS's own shell, https://console.aws.amazon.com/cloudshell:
#
#   curl -sL https://raw.githubusercontent.com/ananyat6979-commits/stratum/main/system/kubernetes/aws/setup.sh | bash
#
# It lets this repository's workflow work in the account, with the services that it needs,
# in one region. The workflow cannot make users or roles, or change what it may do. No
# password is made: GitHub signs a short-lived proof of which repository is asking.
# Running it again does no harm. This removes all of it:
#
#   curl -sL https://raw.githubusercontent.com/ananyat6979-commits/stratum/main/system/kubernetes/aws/setup.sh | bash -s remove
set -euo pipefail
export AWS_PAGER=""

repository=${REPOSITORY:-ananyat6979-commits/stratum}
region=${AWS_REGION:?}
account=$(aws sts get-caller-identity --query Account --output text)
github=arn:aws:iam::$account:oidc-provider/token.actions.githubusercontent.com
managed=arn:aws:iam::aws:policy
# A bucket needs a name that nobody else in AWS has.
bucket=stratum-$(printf %s "$account" | sha256sum | cut -c1-12)

# What Kubernetes, the machines and the part that makes the database's drives may do.
declare -A who=(
    [kubernetes]='"Principal": {"Service": "eks.amazonaws.com"}, "Action": "sts:AssumeRole"'
    [machines]='"Principal": {"Service": "ec2.amazonaws.com"}, "Action": "sts:AssumeRole"'
    [drives]='"Principal": {"Service": "pods.eks.amazonaws.com"}, "Action": ["sts:AssumeRole", "sts:TagSession"]'
)
declare -A may=(
    [kubernetes]=AmazonEKSClusterPolicy
    [machines]="AmazonEKSWorkerNodePolicy AmazonEKS_CNI_Policy AmazonEC2ContainerRegistryPullOnly"
    [drives]=AmazonEBSCSIDriverPolicyV2
)

if [ "${1:-}" = remove ]; then
    aws s3 rm --quiet --recursive "s3://$bucket" && aws s3api delete-bucket --bucket "$bucket"
    aws ecr delete-repository --repository-name stratum --force > /dev/null
    for name in "${!may[@]}"; do
        for policy in ${may[$name]}; do
            aws iam detach-role-policy --role-name "stratum-$name" --policy-arn "$managed/$policy"
        done
        aws iam delete-role --role-name "stratum-$name"
    done
    aws iam delete-role-policy --role-name stratum-github --policy-name system
    aws iam delete-role --role-name stratum-github
    aws iam delete-open-id-connect-provider --open-id-connect-provider-arn "$github"
    echo "Removed."
    exit
fi

echo "1/3 Making a place for the images and one for Terraform's records"
aws ecr describe-repositories --repository-names stratum > /dev/null 2>&1 \
    || aws ecr create-repository --repository-name stratum > /dev/null
aws s3api head-bucket --bucket "$bucket" > /dev/null 2>&1 || aws s3 mb "s3://$bucket" > /dev/null

echo "2/3 Making the roles for Kubernetes and for GitHub"
role() { # name, who may use it
    aws iam get-role --role-name "$1" > /dev/null 2>&1 \
        || aws iam create-role --role-name "$1" --assume-role-policy-document "$2" > /dev/null
    aws iam update-assume-role-policy --role-name "$1" --policy-document "$2"
}
for name in "${!may[@]}"; do
    role "stratum-$name" '{"Version": "2012-10-17", "Statement": [{"Effect": "Allow", '"${who[$name]}"'}]}'
    for policy in ${may[$name]}; do
        aws iam attach-role-policy --role-name "stratum-$name" --policy-arn "$managed/$policy"
    done
done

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
     "Action": ["acm:*", "autoscaling:*", "ec2:*", "eks:*", "elasticfilesystem:*", "elasticloadbalancing:*",
                "servicequotas:*"],
     "Condition": {"StringEquals": {"aws:RequestedRegion": "'"$region"'"}}},
    {"Effect": "Allow", "Action": "ecr:GetAuthorizationToken", "Resource": "*"},
    {"Effect": "Allow", "Action": "ecr:*", "Resource": "arn:aws:ecr:'"$region:$account"':repository/stratum"},
    {"Effect": "Allow", "Action": ["s3:ListBucket", "s3:GetObject", "s3:PutObject", "s3:DeleteObject"],
     "Resource": ["arn:aws:s3:::'"$bucket"'", "arn:aws:s3:::'"$bucket"'/*"]},
    {"Effect": "Allow",
     "Action": ["iam:GetRole", "iam:ListAttachedRolePolicies", "iam:ListRolePolicies", "iam:PassRole"],
     "Resource": ["arn:aws:iam::'"$account"':role/stratum-kubernetes",
                  "arn:aws:iam::'"$account"':role/stratum-machines", "arn:aws:iam::'"$account"':role/stratum-drives"]},
    {"Effect": "Allow", "Action": "iam:CreateServiceLinkedRole",
     "Resource": "arn:aws:iam::'"$account"':role/aws-service-role/*"}]}'

echo "3/3 Looking how many CPUs the account may use"
# The three machines have 6 together, and a new account usually gets 5.
quota=(--service-code ec2 --quota-code L-1216C47A)
cpus=$(aws service-quotas get-service-quota "${quota[@]}" --query Quota.Value --output text 2> /dev/null \
    || aws service-quotas get-aws-default-service-quota "${quota[@]}" --query Quota.Value --output text 2> /dev/null \
    || echo 0)
if [ "${cpus%.*}" -lt 6 ]; then
    aws service-quotas request-service-quota-increase "${quota[@]}" --desired-value 8 > /dev/null 2>&1 || true
    echo "It is ${cpus%.*}, and 6 are needed. AWS has been asked for 8, which is free and can take a day or two."
fi

echo
echo "Done. Save the next line as a repository secret with the name AWS:"
echo "https://github.com/$repository/settings/secrets/actions/new"
echo
echo '{"role": "arn:aws:iam::'"$account"':role/stratum-github", "region": "'"$region"'", "bucket": "'"$bucket"'"}'
