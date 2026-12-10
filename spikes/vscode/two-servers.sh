#!/usr/bin/env bash
# Lance deux code-server et leurs relais sur un même home, puis two-servers.js.
#   mode "shared" : même --user-data-dir
#   mode "split"  : un --user-data-dir par instance, User/settings.json en lien vers un fichier commun
# Usage (depuis un répertoire où `require("playwright")` résout) :
#   two-servers.sh <bin/code-server> <répertoire-jetable> <shared|split> <dossier-du-spike>
set -u
CS=$1 W=$2 MODE=$3 SPIKE=$4
rm -rf "$W" && mkdir -p "$W/home" "$W/ext" "$W/common"
echo '{}' >"$W/common/settings.json"
pids=()
trap 'kill "${pids[@]}" 2>/dev/null; wait 2>/dev/null' EXIT

start() { # <nom> <port>
  local who=$1 port=$2 data
  mkdir -p "$W/ws-$who" && echo 'fn main(){}' >"$W/ws-$who/main.rs"
  if [ "$MODE" = shared ]; then
    data="$W/data"
  else
    data="$W/data-$who"
    mkdir -p "$data/User" && ln -s "$W/common/settings.json" "$data/User/settings.json"
  fi
  env -i HOME="$W/home" PATH=/usr/bin:/bin "$CS" --auth none --socket "$W/$who.sock" --socket-mode 600 \
    --disable-proxy --disable-telemetry --disable-update-check --disable-workspace-trust \
    --user-data-dir "$data" --extensions-dir "$W/ext" >"$W/$who.log" 2>&1 &
  pids+=($!)
  python3 -I "$SPIKE/relay.py" "$port" "$W/$who.sock" >"$W/relay-$who.log" 2>&1 &
  pids+=($!)
  timeout 30 bash -c "until [ -S '$W/$who.sock' ] && ss -ltn | grep -q ':$port '; do read -t 0.3 <> <(:); done"
}

start a 18951
start b 18952
if [ "$MODE" = shared ]; then SA="$W/data/User/settings.json"; SB=$SA; else SA="$W/data-a/User/settings.json"; SB="$W/data-b/User/settings.json"; fi
cp "$SPIKE/two-servers.js" ./two-servers.js
timeout 200 node two-servers.js http://127.0.0.1:18951/vscode "$W/ws-a" "$SA" http://127.0.0.1:18952/vscode "$W/ws-b" "$SB" 2>&1 | grep -v '\[pid'
echo "--- erreurs dans les journaux"
grep -rhiE 'SQLITE|EEXIST|ENOENT|locked|corrupt|\berror\b|could not' "$W"/a.log "$W"/b.log "$W"/data*/logs 2>/dev/null | cut -c1-220 | sort | uniq -c | head -20
