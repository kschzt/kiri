#!/usr/bin/env bash
# Start NativeLink in DIR for remote_runs.py: on port 50051 with a worker, on 50061 without, on
# 50071 with one that takes a single action at a time and is of the kind `single`, and on 50081
# with one of another architecture.
set -euo pipefail
mkdir -p "$1"; cd "$1"
version=1.10.3
case $(uname -m) in
  x86_64) sum=3385b09797af75c4e53d5a61c24662e909ffa8096e1942d781bd21e67095eda7 ;;
  aarch64) sum=d8a53a461f4d736515c6f1d990db3a6f91a4f59210177f310096701840822074 ;;
esac
file=nativelink-$version-$(uname -m)-unknown-linux-musl.tar.gz
curl -fsSL --retry 3 -o "$file" "https://github.com/TraceMachina/nativelink/releases/download/v$version/$file"
echo "$sum  $file" | sha256sum -c --quiet
tar xf "$file"
program=$(find "$PWD" -name nativelink -type f | head -1)
ulimit -n "$(ulimit -Hn)"
start() { # NAME PORT WORKERS
  mkdir -p "$1"
  cat > "$1.json5" <<X
{ stores: [
    { name: 'cas', filesystem: { content_path: '$PWD/$1/cas', temp_path: '$PWD/$1/cas-tmp', eviction_policy: { max_bytes: 10000000000 } } },
    { name: 'ac', filesystem: { content_path: '$PWD/$1/ac', temp_path: '$PWD/$1/ac-tmp', eviction_policy: { max_bytes: 1000000000 } } },
    { name: 'files', fast_slow: {
        fast: { filesystem: { content_path: '$PWD/$1/fast', temp_path: '$PWD/$1/fast-tmp', eviction_policy: { max_bytes: 5000000000 } } },
        slow: { ref_store: { name: 'cas' } } } } ],
  schedulers: [ { name: 's', simple: { supported_platform_properties: { kind: 'exact' } } } ],
  workers: [ $3 ],
  servers: [
    { name: 'clients', listener: { http: { socket_address: '127.0.0.1:$2', tcp_nodelay: true } }, services: {
        cas: [ { instance_name: 'main', cas_store: 'cas' } ], ac: [ { instance_name: 'main', ac_store: 'ac' } ],
        bytestream: [ { instance_name: 'main', cas_store: 'cas' } ],
        execution: [ { instance_name: 'main', cas_store: 'cas', scheduler: 's' } ],
        capabilities: [ { instance_name: 'main', remote_execution: { scheduler: 's' } } ] } },
    { name: 'workers', listener: { http: { socket_address: '127.0.0.1:$(($2 + 1))' } }, services: { worker_api: { scheduler: 's' } } } ] }
X
  nohup "$program" "$1.json5" > "$1.log" 2>&1 < /dev/null &
  for _ in $(seq 100); do
    (: < "/dev/tcp/127.0.0.1/$2") 2>/dev/null && return
    sleep 0.1
  done
  cat "$1.log"; exit 1
}
worker() { # NAME PORT MOST [ENTRYPOINT]
  echo "{ local: { worker_api_endpoint: { uri: 'grpc://127.0.0.1:$(($2 + 1))' }, cas_fast_slow_store: 'files',
    upload_action_result: { ac_store: 'ac' }, work_directory: '$PWD/$1/actions', platform_properties: { kind: { values: ['$1'] } },
    max_inflight_tasks: $3, entrypoint: '${4:-}' } }"
}
start with 50051 "$(worker with 50051 0)"
start without 50061 ''
start single 50071 "$(worker single 50071 1)"
# There the programs of this machine are those of a processor that does not exist. With
# foreign.once only for the first action.
cat > foreign.sh <<'X'
#!/bin/sh
me=${0%.sh}
echo >> "$me.actions"
[ -e "$me.once" ] && [ "$(wc -l < "$me.actions")" -gt 1 ] && exec "$@"
cp .kiri/kiri .kiri/other && chmod u+w .kiri/other && printf '\377\377' | dd of=.kiri/other bs=1 seek=18 conv=notrunc 2>/dev/null
mv -f .kiri/other .kiri/kiri
exec "$@"
X
chmod +x foreign.sh
start foreign 50081 "$(worker foreign 50081 0 "$PWD/foreign.sh")"
