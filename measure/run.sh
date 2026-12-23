# One version, measured. $1 = before or after. Each fault is its own file, so that
# one that never settles does not take the others with it.
mkdir -p $1
python3 measure/probe.py $1 & probe=$!
trap 'kill -TERM $probe; wait $probe' EXIT
docker compose up --build --wait --wait-timeout 900 || exit 1
docker compose ps --format '{{.Name}} {{.Image}} {{.Status}}'
docker compose exec -T gateway-0 /usr/local/bin/stratum-gateway healthcheck
docker inspect stratum-docmind-gateway-0-1 --format '{{range .Config.Env}}{{println .}}{{end}}' | grep STRATUM_ | sed "s/^/SETTING $1 /"
failed=0
if [ -n "$RATES" ]; then
  uv run system/bench.py ramp --mode $MODE --rates $RATES --seconds $STEP --out $1/$MODE-ramp-$SEED.json || failed=1
fi
for fault in $ONLY; do
  uv run system/bench.py faults --mode $MODE --capacity $CAPACITY --seed $SEED --only $fault --out $1/$MODE-faults-$SEED-$fault.json --questions $1/$MODE-questions-$SEED-$fault.json || failed=1
  docker compose logs --no-color --since 20m gateway-0 gateway-1 | grep -E "removed from routing|readmitted" | sed "s/^/ROUTING $1 $fault /" | tail -40
done
if [ $MODE = stand-in ]; then bash measure/restart.sh $1; fi
for port in 8080 8081; do
  curl -s localhost:$port/metrics | grep -E "^stratum_(decision|gateway_overhead|first_token)_seconds_(bucket|sum|count)" | sed "s/^/HISTOGRAM $1 $port /"
done
exit $failed
