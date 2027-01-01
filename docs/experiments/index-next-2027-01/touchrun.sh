#!/usr/bin/env bash
# Pages read per search, schema 10 then schema 9. One reader, its own cgroup.
# Lab script: run as root from /data/lab with nothing else using the index files.
# Read-ahead is copied into a file when it is opened, so it is turned off before the reader starts.
set -uo pipefail
cd /data/lab
python3 -I mkextra.py reader-requests.txt wide.txt touch-requests.txt | tee step9.log
for schema in 10 9; do
  if [ $schema = 10 ]; then index=/data/lab/index10; binary=bin/reader-master; else index=/data/generations/00000000000000024579; binary=bin/reader-prod; fi
  group=/sys/fs/cgroup/memory/lab-touch$schema; mkdir -p $group
  echo 0 > /sys/block/vdc/queue/read_ahead_kb
  rm -f out/touch$schema-reader.log out/touch$schema.jsonl
  sync; echo 3 > /proc/sys/vm/drop_caches
  ( echo $BASHPID > $group/cgroup.procs
    exec env RAW_SEARCH_BIND="[::1]:18210" RAW_SEARCH_API_KEY=perf-local RAW_SEARCH_MAX_CONCURRENT_SEARCHES=2 $binary serve $index > out/touch$schema-reader.log 2>&1 ) &
  pid=$!
  sleep 2
  until grep -q 'warmed raw generation' out/touch$schema-reader.log; do sleep 0.5; done
  sleep 3
  grep -E '^RssAnon' /proc/$pid/status | tee -a step9.log
  python3 -I touch.py $group 18210 touch-requests.txt $index out/touch$schema.jsonl | tee -a step9.log
  grep -E '^RssAnon' /proc/$pid/status | tee -a step9.log
  kill $pid; wait $pid 2>/dev/null
  echo 512 > /sys/block/vdc/queue/read_ahead_kb
  rmdir $group 2>/dev/null
done
echo STEP9_DONE | tee -a step9.log
