# Restart DocMind's API and time the first questions, with files cached in memory and without.
for disk in cached cold; do
  docker compose restart -t 5 api >/dev/null 2>&1
  [ $disk = cold ] && sync && echo 3 | sudo tee /proc/sys/vm/drop_caches >/dev/null
  s=$(date +%s.%N); until curl -sf -m 2 http://127.0.0.1:8000/health >/dev/null; do sleep 0.2; done
  echo "RESTART $1 $disk ready after $(echo "$(date +%s.%N) - $s" | bc) s"
  for i in 1 2 3; do
    curl -s -o /dev/null -w "RESTART $1 $disk question $i: status %{http_code} after %{time_total} s\n" -m 60 -H 'X-API-Key: local-demo-key' -H 'content-type: application/json' -d '{"question":"Why was redb chosen over LMDB for the event log?"}' http://127.0.0.1:8000/query
  done
done
