#!/usr/bin/env bash
# Run this once in Google's own shell, https://shell.cloud.google.com:
#
#   curl -sL https://raw.githubusercontent.com/ananyat6979-commits/stratum/main/system/kubernetes/google/setup.sh | bash
#
# It lets this repository's workflow work in the project, with the services that it needs.
# The workflow cannot make accounts or change what anybody may do. No password is made:
# GitHub signs a short-lived proof of which repository is asking. Running it again does no
# harm. To remove everything, delete the project: https://console.cloud.google.com/iam-admin/settings
set -euo pipefail
export CLOUDSDK_CORE_DISABLE_PROMPTS=1

repository=${REPOSITORY:-ananyat6979-commits/stratum}
region=${REGION:-us-central1} # close to GitHub's machines, which send the questions
project=${PROJECT:-$(gcloud config get-value project 2> /dev/null)}
project=${project:-$(gcloud projects list --format 'value(projectId)' --limit 1)}
gcloud config set project "$project" 2> /dev/null
number=$(gcloud projects describe "$project" --format 'value(projectNumber)')
if [ "$(gcloud billing projects describe "$project" --format 'value(billingEnabled)')" != True ]; then
    echo "The project $project has no credit yet. Finish the sign-up at https://cloud.google.com/free first." >&2
    exit 1
fi

echo "1/3 Turning on the services (this takes two minutes)"
gcloud services enable artifactregistry.googleapis.com cloudresourcemanager.googleapis.com \
    compute.googleapis.com container.googleapis.com file.googleapis.com iamcredentials.googleapis.com \
    sts.googleapis.com

echo "2/3 Making a place for the images and one for Terraform's records"
bucket=stratum-$number
gcloud artifacts repositories describe stratum --location "$region" > /dev/null 2>&1 \
    || gcloud artifacts repositories create stratum --location "$region" --repository-format docker
gcloud storage buckets describe "gs://$bucket" > /dev/null 2>&1 \
    || gcloud storage buckets create "gs://$bucket" --location "$region" \
        --uniform-bucket-level-access --public-access-prevention

echo "3/3 Making one account for the machines and one for GitHub"
again() { # Google needs up to a minute until a new account can be given a role.
    for _ in 1 2 3 4 5 6 7; do "$@" > /dev/null 2>&1 && return; sleep 10; done
    "$@" > /dev/null
}
account() { # name, roles in the project
    gcloud iam service-accounts describe "$1@$project.iam.gserviceaccount.com" > /dev/null 2>&1 \
        || gcloud iam service-accounts create "$1"
    for role in "${@:2}"; do
        again gcloud projects add-iam-policy-binding "$project" --role "roles/$role" --condition None \
            --member "serviceAccount:$1@$project.iam.gserviceaccount.com"
    done
}
account stratum-machines container.defaultNodeServiceAccount artifactregistry.reader
account stratum-github container.admin compute.admin file.editor artifactregistry.writer
github=stratum-github@$project.iam.gserviceaccount.com
again gcloud storage buckets add-iam-policy-binding "gs://$bucket" --role roles/storage.objectAdmin \
    --member "serviceAccount:$github"
again gcloud iam service-accounts add-iam-policy-binding "stratum-machines@$project.iam.gserviceaccount.com" \
    --role roles/iam.serviceAccountUser --member "serviceAccount:$github"

# Only this repository, by its number, and only jobs that name the environment "google".
id=$(curl -sSf "https://api.github.com/repos/$repository" | jq .id)
pool=projects/$number/locations/global/workloadIdentityPools/github
gcloud iam workload-identity-pools describe github --location global > /dev/null 2>&1 \
    || gcloud iam workload-identity-pools create github --location global
gcloud iam workload-identity-pools providers describe github --location global \
    --workload-identity-pool github > /dev/null 2>&1 \
    || gcloud iam workload-identity-pools providers create-oidc github --location global \
        --workload-identity-pool github --issuer-uri https://token.actions.githubusercontent.com \
        --attribute-mapping "google.subject=assertion.sub,attribute.repository=assertion.repository_id" \
        --attribute-condition "assertion.repository_id == '$id' && assertion.environment == 'google'"
again gcloud iam service-accounts add-iam-policy-binding "$github" --role roles/iam.workloadIdentityUser \
    --member "principalSet://iam.googleapis.com/$pool/attribute.repository/$id"

echo
echo "Done. Save the next line as a repository secret with the name GOOGLE:"
echo "https://github.com/$repository/settings/secrets/actions/new"
echo
echo '{"project": "'"$project"'", "provider": "'"$pool"'/providers/github", "region": "'"$region"'", "bucket": "'"$bucket"'"}'
