#!/usr/bin/env bash
# toolchains/vscode/test-toolchain-vscode.sh
# Vérification post-build de l'image toolchain vscode — les deux Scenarios de
# toolchains/toolchains.sdd :
#
#   code_server_demarre_depuis_une_base_nue :
#     l'image `vscode` montée en LECTURE SEULE sur /toolchains/vscode d'un conteneur
#     debian:trixie-slim sans paquet ajouté, --read-only, utilisateur 65534, tmpfs ;
#     `code-server --version` avec un HOME sur le tmpfs réussit et imprime la version
#     épinglée dans le Dockerfile (lue ici, jamais dupliquée en dur dans ce script).
#
#   code_server_sert_sur_une_socket_unix :
#     mêmes conditions ; code-server lancé avec `--auth none --socket <tmpfs>/cs.sock`,
#     `--user-data-dir` et `--extensions-dir` sur le tmpfs ; `GET /healthz` envoyé sur
#     la socket rend 200.
#
# Conditions du pod sandbox (dsd/sandbox/vscode.md FR-2, controller/src/sandbox.sdd) :
# volume d'image en lecture seule, process non-root, rien installé au runtime :
#
#   podman run --rm --read-only --tmpfs /tmp:rw,mode=1777 -u 65534 \
#     --mount type=image,src=<image>,destination=/toolchains/vscode \
#     docker.io/library/debian:trixie-slim sh -euc <script>
#
# debian:trixie-slim n'a AUCUN client HTTP (ni curl, wget, python3, nc, busybox) :
# le GET /healthz du scenario 2 est envoyé par le node embarqué dans l'image même
# (`lib/node`) — le runtime qui exécute code-server — donc aucun paquet n'est ajouté
# à la base et le test reste autonome. code-server est lancé sous `env -i` (env
# propre, comme l'essai spikes/vscode) : son wrapper tranche parent/enfant sur
# CODE_SERVER_PARENT_PID et échoue en « not spawned with IPC » si cette variable est
# déjà présente dans l'environnement.
#
# Succès = CODE_SERVER_VERSION_OK puis HEALTHZ_200_OK imprimés, exit 0.
#
# Usage : ./test-toolchain-vscode.sh [image]   (défaut : vanyline-toolchains-vscode:dev)
set -euo pipefail

image="${1:-vanyline-toolchains-vscode:dev}"
dockerfile="$(dirname "$0")/Dockerfile"
base="docker.io/library/debian:trixie-slim"

# Version épinglée : ligne `ARG CODE_SERVER_VERSION=X.Y.Z` du Dockerfile, jamais
# dupliquée ici. `|| pin=""` : l'absence du Dockerfile (avant implémentation) doit
# tomber sur le contrôle PIN_MISSING ci-dessous, pas sur set -e.
pin="$(awk -F= '/^ARG CODE_SERVER_VERSION=/ { print $2; exit }' "$dockerfile")" || pin=""
if [ -z "$pin" ]; then
    echo "PIN_MISSING: aucune version CODE_SERVER_VERSION épinglée dans $dockerfile" >&2
    exit 1
fi

# Scenario code_server_demarre_depuis_une_base_nue.
# Programme exécuté dans le conteneur par `sh -euc` (dash : pas de pipefail, étapes
# simples). Heredoc quoté ('SH') : aucun échappement à faire.
script_version="$(cat <<'SH'
export HOME=/tmp/home
mkdir -p "$HOME"
v="$(env -i HOME="$HOME" PATH=/usr/bin:/bin \
    /toolchains/vscode/usr/local/lib/code-server/bin/code-server --version)"
echo "CS_VERSION: $v"
SH
)"

rc=0
out="$(podman run --rm --read-only --tmpfs /tmp:rw,mode=1777 -u 65534 \
    --mount "type=image,src=$image,destination=/toolchains/vscode" \
    "$base" sh -euc "$script_version")" || rc=$?
printf '%s\n' "$out"
if [ "$rc" -ne 0 ]; then
    echo "PODMAN_RUN_FAIL: scenario code_server_demarre_depuis_une_base_nue, podman run exit $rc" >&2
    exit 1
fi

case "$out" in
    *"$pin"*) echo CODE_SERVER_VERSION_OK ;;
    *)
        echo "CODE_SERVER_VERSION_FAIL: version épinglée $pin absente de la sortie de code-server --version" >&2
        exit 1
        ;;
esac

# Scenario code_server_sert_sur_une_socket_unix.
# Le GET est envoyé par le node embarqué de l'image (lib/node) : aucun autre client
# HTTP n'existe dans debian:trixie-slim. Le JS est passé littéral (heredoc quoté).
script_socket="$(cat <<'SH'
export HOME=/tmp/home
mkdir -p "$HOME" /tmp/cs-data /tmp/cs-ext
CS=/toolchains/vscode/usr/local/lib/code-server/bin/code-server
NODE=/toolchains/vscode/usr/local/lib/code-server/lib/node
env -i HOME="$HOME" PATH=/usr/bin:/bin "$CS" \
    --auth none --socket /tmp/cs.sock \
    --user-data-dir /tmp/cs-data --extensions-dir /tmp/cs-ext &
pid=$!
i=0
while [ ! -S /tmp/cs.sock ]; do
    i=$((i + 1))
    if [ "$i" -gt 120 ]; then
        echo "SOCKET_TIMEOUT: /tmp/cs.sock non créée en 60 s" >&2
        kill "$pid" 2>/dev/null || true
        exit 1
    fi
    sleep 0.5
done
"$NODE" -e '
const http = require("node:http");
const req = http.request({ socketPath: "/tmp/cs.sock", path: "/healthz" }, (res) => {
    console.log("HEALTHZ: " + res.statusCode);
    res.resume();
});
req.on("error", (e) => {
    console.error("GET_ERROR: " + e.message);
    process.exit(1);
});
req.end();
'
status=$?
kill "$pid" 2>/dev/null || true
wait "$pid" 2>/dev/null || true
exit "$status"
SH
)"

rc=0
out="$(podman run --rm --read-only --tmpfs /tmp:rw,mode=1777 -u 65534 \
    --mount "type=image,src=$image,destination=/toolchains/vscode" \
    "$base" sh -euc "$script_socket")" || rc=$?
printf '%s\n' "$out"
if [ "$rc" -ne 0 ]; then
    echo "PODMAN_RUN_FAIL: scenario code_server_sert_sur_une_socket_unix, podman run exit $rc" >&2
    exit 1
fi

case "$out" in
    *"HEALTHZ: 200"*) echo HEALTHZ_200_OK ;;
    *)
        echo "HEALTHZ_FAIL: GET /healthz sur la socket n'a pas rendu 200" >&2
        exit 1
        ;;
esac