#!/usr/bin/env bash
# Starts four machines as containers on this computer (kind), and the system on them.
#
#   system/kubernetes/start.sh             with a real model
#   system/kubernetes/start.sh stand-in    with workers that run no model, for load tests
#
# Needs Docker, kind, kubectl, jq, openssl and Python, 12 GB of memory and 30 GB of disk.
# To remove all of it: docker rm -f stratum-load-balancer; kind delete cluster --name stratum
set -euo pipefail
cd "$(dirname "$0")"
variant=${1:-base}
worker=$([ "$variant" = base ] && echo model || echo "$variant")

echo "1/3 Building the images"
docker compose --file ../compose.yml build --quiet gateway-0 api
docker build --quiet --tag "$worker:system" --target "$worker" --file ../worker.Dockerfile .. > /dev/null
# The release test rolls out the same images under a new name.
images=()
for image in docmind stratum-gateway "$worker"; do
    docker tag "$image:system" "$image:system-next"
    images+=("$image:system" "$image:system-next")
done

echo "2/3 Starting the machines"
mkdir -p /tmp/stratum-uploads && chmod 777 /tmp/stratum-uploads
kind create cluster --config kind/cluster.yaml --wait 2m
machines=$(kubectl get nodes --selector '!node-role.kubernetes.io/control-plane' -o jsonpath='{.items[*].metadata.name}')
kind load docker-image --name stratum --nodes "${machines// /,}" "${images[@]}"
# Does what a cloud's load balancer does: it has an address of its own, outside of the machines.
docker run --detach --name stratum-load-balancer --network kind --restart unless-stopped \
    --volume /var/run/docker.sock:/var/run/docker.sock \
    registry.k8s.io/cloud-provider-kind/cloud-controller-manager:v0.12.0 > /dev/null
kubectl apply --filename kind/uploads.yaml > /dev/null

echo "3/3 Starting the system"
./deploy.sh "$variant"
