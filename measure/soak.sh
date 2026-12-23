# Steady load for $1 seconds. A sample every five minutes shows whether anything keeps growing.
mkdir -p after
docker compose up --build --wait --wait-timeout 900 || exit 1
SECONDS=0
uv run system/bench.py ramp --mode stand-in --rates 8 --seconds $1 --out after/stand-in-soak.json & load=$!
while kill -0 $load 2>/dev/null; do
  at="SOAK $((SECONDS / 60))"
  docker stats --no-stream --format "$at memory {{.Name}} {{.MemUsage}}"
  for service in api gateway-0 postgres telemetry; do
    for pid in $(docker top stratum-docmind-$service-1 -eo pid | tail -n +2); do sudo ls /proc/$pid/fd 2>/dev/null; done | wc -l | sed "s/^/$at open_files $service /"
  done
  sudo du -sb /var/lib/docker/volumes/stratum-docmind_*/_data | sed "s/^/$at stored_bytes /"
  timeout ${2:-300} tail --pid=$load -f /dev/null
done
wait $load
