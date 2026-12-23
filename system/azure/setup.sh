#!/usr/bin/env bash
# Run this once in Azure's own shell, https://shell.azure.com (choose Bash):
#
#   curl -sL https://raw.githubusercontent.com/ananyat6979-commits/stratum/main/system/azure/setup.sh | bash
#
# It makes one resource group and lets this repository's workflow work inside it, and
# nowhere else in the account. No password is made: GitHub signs a short-lived proof of
# which repository is asking. Running it again does no harm. This removes all of it:
#
#   az group delete --name stratum-docmind
set -euo pipefail

repository=${REPOSITORY:-ananyat6979-commits/stratum}
location=${LOCATION:-centralindia}
group=stratum-docmind
subscription=$(az account show --query id --output tsv)
# Registries and storage accounts need a name that nobody else in Azure has.
name=stratum$(printf %s "$subscription" | sha256sum | cut -c1-12)

echo "1/4 Allowing the Azure services that are used. This takes a few minutes."
# GitHub's identity may not do this later. Container Apps needs ContainerService for its network.
for service in App ContainerRegistry ContainerService DBforPostgreSQL ManagedIdentity Network OperationalInsights Storage; do
    az provider register --namespace "Microsoft.$service" --wait &
    jobs+=($!)
done
for job in "${jobs[@]}"; do wait "$job"; done

echo "2/4 Making a place for the images and for Terraform's records"
az group create --name "$group" --location "$location" --output none
az acr show --name "$name" --output none 2> /dev/null \
    || az acr create --resource-group "$group" --name "$name" --sku Basic --output none
az storage account create --resource-group "$group" --name "$name" --sku Standard_LRS \
    --min-tls-version TLS1_2 --allow-blob-public-access false --output none
az storage container-rm create --resource-group "$group" --storage-account "$name" --name state --output none

echo "3/4 Making one identity for GitHub and one for the running containers"
for identity in github apps; do
    az identity create --resource-group "$group" --name "$identity" --output none
done
az identity federated-credential create --resource-group "$group" --identity-name github \
    --name github-actions --issuer https://token.actions.githubusercontent.com \
    --subject "repo:$repository:environment:azure" --audiences api://AzureADTokenExchange --output none

echo "4/4 Giving them their rights, inside this resource group only"
allow() {
    local principal scope
    principal=$(az identity show --resource-group "$group" --name "$1" --query principalId --output tsv)
    scope=$(az group show --name "$group" --query id --output tsv)
    # Azure needs up to a few minutes to know a new identity everywhere.
    for _ in $(seq 20); do
        az role assignment create --assignee-object-id "$principal" \
            --assignee-principal-type ServicePrincipal --role "$2" --scope "$scope" \
            --output none 2> /dev/null && return
        sleep 10
    done
    echo "could not give $1 the role $2" >&2
    return 1
}
allow github Contributor
allow apps AcrPull

echo
echo "Done. Save the next line as a repository secret with the name AZURE:"
echo "https://github.com/$repository/settings/secrets/actions/new"
echo
az account show --output json --query "{subscription: id, tenant: tenantId}" \
    | jq -c --arg client "$(az identity show --resource-group "$group" --name github --query clientId --output tsv)" \
        --arg name "$name" --arg group "$group" '. + {client: $client, name: $name, group: $group}'
