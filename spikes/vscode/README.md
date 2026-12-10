# Essai : code-server derrière un relais `/vscode/`, home partagé

Fait le 2026-12-10 pour `dsd/sandbox/vscode.md`. Code jetable, à ne pas réutiliser en production.
code-server 4.150.0 (VS Code 1.150.0), `linux-amd64`, sha256 `d3f85e16…4ff210`, en local, sans Kubernetes.

## Résultats

| Question | Résultat |
|---|---|
| Socket Unix `0600`, aucun port TCP | Oui |
| `--disable-proxy` ferme `/proxy/<port>/` et `/absproxy/<port>/` | Oui, 403 |
| Servi sous `/vscode/` avec préfixe retiré | Oui : redirections et ressources relatives |
| Navigateur réel : éditeur, explorateur, terminal, WebSocket | Oui. Seuls 404 : le module `vsda` de Microsoft, absent, sans effet |
| `Origin` étranger sur un WebSocket | Refusé par code-server lui-même (403). **Un `Origin` absent est accepté** |
| Installations d'extensions simultanées, répertoire commun | 5 tours, 4 extensions sur 4 à chaque fois |
| Deux instances en marche, même `--user-data-dir` | Se disputent `code-server-ipc.sock` (`connect ENOENT`) |
| Deux instances, données séparées, `User/settings.json` en lien commun | Pas d'erreur liée au partage, lien préservé après écriture |
| Rechargement à chaud des réglages dans l'autre éditeur | Non constaté |
| Base SQLite hors `--user-data-dir` | `~/.vscode-oss-shared/sharedStorage/state.vscdb` |
| La déplacer | `--shared-data-dir` inconnu de code-server ; `VSCODE_PORTABLE=<rép>` fonctionne (déplace aussi journaux et caches) |
| Mémoire (PSS) | 106 Mo au repos, 856 Mo avec un éditeur et un terminal ouverts, sans extension ajoutée |
| Taille | 212 Mo compressé, 609 Mo décompressé |

## Non couvert

- Un vrai volume réseau `RWX` et deux nœuds : les verrous de fichiers n'ont pas été éprouvés.
- TLS, Ingress, cookie de session : le relais d'essai n'authentifie pas.
- Les vues web des extensions (elles exigent HTTPS).

## Fichiers

- `relay.py` : relais HTTP et WebSocket vers la socket Unix.
- `browser.js` : ouvre l'éditeur dans Chromium, vérifie explorateur et terminal.
- `shared-extensions.sh` : installations simultanées.
- `two-servers.sh`, `two-servers.js` : deux instances, modes `shared` et `split`.

Les scripts `.js` demandent Playwright et Chromium.
