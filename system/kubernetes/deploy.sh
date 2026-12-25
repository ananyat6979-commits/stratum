#!/usr/bin/env bash
# Starts the system on the machines that kubectl is connected to: the operator of the
# database, the passwords, every part, and the library. start.sh and the workflow for AWS
# both use it.
#
#   system/kubernetes/deploy.sh FOLDER    such as stand-in or base
set -euo pipefail
folder=$(cd "$1" && pwd)
cd "$(dirname "$0")"

echo "Starting the operator of the database"
kubectl apply --server-side --kustomize operator > /dev/null
kubectl --namespace cnpg-system rollout status deployment/cnpg-controller-manager --timeout 5m

echo "Making the passwords and starting the system"
kubectl apply --filename base/access.yaml --namespace stratum > /dev/null
key=$(openssl rand -hex 24)
[ -z "${GITHUB_ACTIONS:-}" ] || echo "::add-mask::$key" # keeps it out of the public log
credentials=$(jq --arg hash "$(printf %s "$key" | sha256sum | cut -d ' ' -f 1)" \
    '.[0].key_sha256 = $hash' ../credentials.json)
kubectl --namespace stratum create secret generic docmind --from-literal=api-key="$key" \
    --from-literal=credentials.json="$credentials" --from-literal=database-password="$(openssl rand -hex 24)"
kubectl apply --kustomize "$folder" > /dev/null
kubectl --namespace stratum wait cluster/database --for=condition=Ready --timeout 15m
for part in statefulset/worker statefulset/gateway deployment/api; do
    kubectl --namespace stratum rollout status "$part" --timeout 15m
done

echo "Loading the library"
if [ -z "${API_URL:-}" ]; then
    API_URL=http://$(kubectl --namespace stratum get service api -o jsonpath='{.status.loadBalancer.ingress[0].ip}')
fi
timeout 3m sh -c 'until curl --silent --fail --output /dev/null "$0/health"; do sleep 1; done' "$API_URL"
DOCMIND_API_URL=$API_URL DOCMIND_KEY=$key python3 ../load_library.py ../../docs

echo "Ready at $API_URL, with the key $key"
