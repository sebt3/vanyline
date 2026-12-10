#!/usr/bin/env bash
# Essai jetable (dsd/sandbox/vscode.md, OI-1) : deux installations simultanées dans un même
# répertoire d'extensions, comme deux sandboxes d'un Owner sur son home partagé.
# Usage : shared-extensions.sh <bin/code-server> <répertoire-de-travail-jetable> [tours]
set -u
CS=$1 W=$2 ROUNDS=${3:-5}
A=(EditorConfig.EditorConfig redhat.vscode-yaml)
B=(tamasfe.even-better-toml usernamehw.errorlens)

install() { # <nom-instance> <extensions...>
  local who=$1; shift
  local args=()
  for e in "$@"; do args+=(--install-extension "$e"); done
  env -i HOME="$W/home" PATH=/usr/bin:/bin "$CS" --user-data-dir "$W/data-$who" \
    --extensions-dir "$W/ext" "${args[@]}" >"$W/$who.log" 2>&1
}

lost=0
for i in $(seq "$ROUNDS"); do
  rm -rf "$W" && mkdir -p "$W/home" "$W/ext"
  install a "${A[@]}" & pa=$!
  install b "${B[@]}" & pb=$!
  wait $pa; ra=$?
  wait $pb; rb=$?
  dirs=$(find "$W/ext" -mindepth 1 -maxdepth 1 -type d ! -name '.*' | wc -l)
  listed=$(python3 -I -c 'import json,sys; print(len(json.load(open(sys.argv[1]))))' "$W/ext/extensions.json" 2>/dev/null || echo illisible)
  echo "tour $i : sorties $ra/$rb, dossiers=$dirs, inscrites dans extensions.json=$listed (attendu 4)"
  [ "$listed" = 4 ] || lost=$((lost + 1))
done
echo "tours avec perte : $lost/$ROUNDS"
