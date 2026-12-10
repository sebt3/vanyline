# toolchains/vscode/Dockerfile
# Image toolchain "vscode" : la release officielle autonome de code-server, extraite
# telle quelle.
#
# code-server est livré au pod sandbox en volume `volumes[].image`, monté en LECTURE
# SEULE sur /toolchains/vscode (dsd/sandbox/vscode.md FR-2 ; chemin consommé par
# controller/src/sandbox.sdd :
# /toolchains/vscode/usr/local/lib/code-server/bin/code-server). Comme pour les autres
# toolchains, rien ne s'installe au runtime : le volume est en lecture seule (EROFS),
# la release officielle est extraite au BUILD de l'image.
#
# La release est épinglée (ARG CODE_SERVER_VERSION + CODE_SERVER_SHA256 ci-dessous) :
# changer de version = modifier ces deux lignes. La somme SHA-256 est vérifiée au
# build ; un désaccord fait échouer le build. La somme épinglée porte sur l'archive
# linux-amd64 — seule plateforme construite par release.yml (linux/amd64).
#
# Aucune extension, aucune configuration code-server n'est embarquée (Must de
# toolchains.sdd) : l'image est la release nue, rien d'autre.
#
# Build depuis la racine du repo :
#   podman build -f toolchains/vscode/Dockerfile -t vanyline-toolchains-vscode:dev .
#
# Publiée sous le composant toolchains-vscode avec le même tag que app/sandbox/controller
# et les autres toolchains (cf. .github/workflows/release.yml).
# Vérification post-build : ./test-toolchain-vscode.sh.
FROM docker.io/library/debian:trixie-slim AS fetch

ARG CODE_SERVER_VERSION=4.150.0
ARG CODE_SERVER_SHA256=d3f85e164e984c41c763fe15583a3c12644849fa353f10a04c48e96a5a4ff210

# Outils de téléchargement dans ce stage de build SEULEMENT : l'image finale ci-dessous
# n'ajoute aucun paquet. curl et ca-certificates manquent à la base trixie-slim ;
# tar et sha256sum y sont déjà.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*

# Téléchargement de l'archive officielle, vérification de sa somme SHA-256 (un
# désaccord fait échouer le build — jamais `|| true`), extraction TELLE QUELLE sous
# /usr/local/lib/code-server. `--strip-components=1` : l'archive porte un répertoire
# de premier niveau code-server-<version>-linux-amd64/.
RUN set -eux; \
    curl -fsSL -o /tmp/code-server.tar.gz \
        "https://github.com/coder/code-server/releases/download/v${CODE_SERVER_VERSION}/code-server-${CODE_SERVER_VERSION}-linux-amd64.tar.gz"; \
    echo "${CODE_SERVER_SHA256}  /tmp/code-server.tar.gz" | sha256sum -c -; \
    mkdir -p /usr/local/lib/code-server; \
    tar --strip-components=1 -xzf /tmp/code-server.tar.gz -C /usr/local/lib/code-server; \
    rm -f /tmp/code-server.tar.gz

FROM docker.io/library/debian:trixie-slim
# Aucun paquet ajouté : le volume est exécuté par le loader et les bibliothèques de
# l'image de base de la sandbox, pas par ceux de cette image (Must de
# toolchains.sdd). code-server embarque son propre runtime node (lib/node) — la base
# ne fournit que le loader et la glibc (même famille de distro : trixie).
COPY --from=fetch /usr/local/lib/code-server /usr/local/lib/code-server