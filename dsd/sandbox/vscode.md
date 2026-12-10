# Solution Design: VS Code dans la sandbox

## Résumé

La Solution `sandbox/vscode` offre VS Code dans le navigateur sur le workspace d'une sandbox, en option, par
code-server. Le binaire arrive par une image montée en volume, comme une toolchain. code-server n'écoute que dans le
pod ; le serveur de la sandbox le relaie sur son port principal sous `/vscode/`, après avoir échangé un ticket à usage
unique contre un cookie de session.

Statut : **proposition** (2026-12-10). Image, CRD, controller et serveur de la sandbox implémentés ; les specs de
l'app et du frontend sont rédigées, à relire.

## Problème et objectif

Le développeur dispose aujourd'hui de l'éditeur web de vanyline (`sandbox/editor`). Il veut aussi pouvoir travailler
dans VS Code, avec ses extensions et ses réglages, sur le même workspace et avec les mêmes toolchains, sans rien
installer sur son poste (`sandbox#BO-1`).

## Périmètre et non-objectifs

Couvert :

- l'activation par sandbox et la livraison de code-server dans le pod ;
- le lancement du processus et son relais HTTP et WebSocket par le serveur de la sandbox ;
- la session navigateur propre à ce relais ;
- la conservation des réglages et des extensions ;
- l'entrée depuis l'interface web (« Ouvrir dans VS Code »).

Hors périmètre, par décision :

- le remplacement de l'éditeur web : il reste en place ;
- VS Code installé sur le poste (tunnel Microsoft, Remote-SSH) ;
- le VS Code Server et la marketplace de Microsoft, que leurs licences ne permettent pas d'utiliser ici ; les
  extensions viennent d'Open VSX ;
- openvscode-server, sans release depuis le 2026-02-20.

## Contexte applicable du domaine

- `sandbox#BR-1` : accès tout ou rien, par le jeton d'Owner. La session de cette Solution en dérive et n'ajoute ni
  niveau ni groupe.
- `sandbox#BR-3` : le navigateur ne voit jamais le jeton d'Owner.
- `sandbox#BR-4` : le port d'exploitation n'est pas concerné.
- `sandbox#BR-5` : les toolchains sont utilisables par injection d'environnement ; code-server et son terminal en
  héritent.
- `sandbox#BR-9` : les effets sont bornés au niveau du pod. VS Code et ses extensions n'ont pas plus de droits que le
  terminal existant.
- `sandbox#CON-1` : image volume et même famille de distribution (trixie).
- `workspaces#CON-2` : le workspace est un volume local `RWO`, les surveillances de fichiers y fonctionnent.
- `workspaces/sandboxes#FR-8` : l'Ingress public n'existe que si l'Owner référence une Application.
- `workspaces/sandboxes#FR-11` : le Pod est immuable.

## Acteurs

- **Développeur :** active l'option, ouvre VS Code, installe des extensions.
- **`app` :** vérifie le lien utilisateur↔Owner et obtient le ticket (relais existant,
  `POST /sandboxes/{name}/ws-ticket`).
- **Controller :** monte l'image et pose l'environnement quand l'option est active.
- **Serveur de la sandbox :** authentifie, lance code-server et relaie.
- **Extension VS Code :** code tiers exécuté dans le pod avec les droits du développeur.

## État actuel et état cible

- **Actuel (Observed in: `crds/src/lib.rs`, `docs/architecture.md`) :** `SandboxSpec` n'a aucun champ d'éditeur, et
  l'architecture consigne « pas d'openvscode-server dans le pod ». Le stockage du workspace en bloc local avait déjà
  été choisi en prévision d'un éditeur à surveillance de fichiers.
- **Cible :** les exigences ci-dessous.

## Hypothèses, contraintes et dépendances

- **CON-1:** Le navigateur ne peut pas ajouter d'en-tête `Authorization` à une navigation, et VS Code web enchaîne de
  nombreuses requêtes HTTP et WebSocket. Un ticket à usage unique ne suffit donc pas : il faut une session.
    - **Source:** `sandbox/access#CON-1`, `sandbox/access#FR-10`
- **CON-2:** Un volume d'image est en lecture seule. Tout ce que code-server écrit est hors de ce volume.
    - **Source:** propriété de l'API Kubernetes, constatée sur les toolchains (2026-08-20)
- **CON-3:** Toutes les sandboxes partagent le même site (`<nom>.sandboxes.<hôte>`). `SameSite` ne protège donc pas
  une sandbox contre une page servie par la sandbox d'un autre Owner.
    - **Source:** `workspaces/sandboxes#FR-8` pour l'adressage
- **CON-4:** VS Code web exige un contexte sécurisé (HTTPS) pour ses vues web. L'Ingress pose TLS.
    - **Source:** SpecDD /controller/src/sandbox.sdd (Construire l'Ingress)
- **CON-5:** Le home de l'Owner est un volume partagé (`RWX`) entre toutes ses sandboxes.
    - **Source:** `docs/architecture.md`, répartition du stockage
- **Dépendances :** code-server (MIT), releases `linux-amd64` et `linux-arm64` ; le registre Open VSX, joignable
  depuis le pod.

## Exigences fonctionnelles

- **FR-1 - MUST:** VS Code est activé par Sandbox, par un champ de sa spec, faux par défaut. Sans ce champ, le Pod
  produit est identique à celui d'aujourd'hui et les routes `/vscode/` répondent 404.
    - **Source:** décision du développeur, 2026-12-10
    - **Verified by:** `AC-1`

- **FR-2 - MUST:** Quand l'option est active, le controller monte l'image `vscode` en volume sur `/toolchains/vscode`.
  L'image est publiée avec les autres images du monorepo, sur base trixie, avec une version de code-server épinglée et
  sa somme de contrôle vérifiée. L'image de base de la sandbox ne l'embarque pas.
    - **Source:** décision du développeur, 2026-12-10 ; `sandbox#CON-1`
    - **Verified by:** `AC-1`

- **FR-3 - MUST:** Le serveur de la sandbox lance code-server à la première requête authentifiée, une seule instance
  par pod, ouverte sur la racine du workspace, avec l'environnement des toolchains. S'il meurt, la requête suivante en
  lance un neuf.
    - **Source:** proposition ; même cycle de vie que les serveurs de langage (`sandbox/editor#DEC-1`)
    - **Verified by:** `AC-2`

- **FR-4 - MUST:** code-server écoute sur une socket Unix lisible du seul utilisateur du pod, jamais sur un port
  réseau. Il est lancé sans authentification propre, avec son relais de ports désactivé, sans télémétrie ni
  vérification de mise à jour.
    - **Source:** relais de ports : décision du développeur, 2026-12-10 (`DEC-4`). Le reste : proposition
      (`--socket`, `--socket-mode`, `--auth none`, `--disable-telemetry`, `--disable-update-check`)
    - **Verified by:** `AC-3`

- **FR-5 - MUST:** Le serveur de la sandbox relaie sous `/vscode/` les requêtes HTTP et les WebSocket vers
  code-server, sur le port principal. Le Service, l'Ingress et les NetworkPolicy ne changent pas. Son propre cookie de
  session n'est pas transmis à code-server.
    - **Source:** décision du développeur, 2026-12-10
    - **Verified by:** `AC-2`

- **FR-6 - MUST:** `GET /vscode/?ticket=<ticket>` consomme un ticket émis par `POST /ws/ticket`, ouvre une session,
  pose son cookie et redirige vers `/vscode/` sans le ticket dans l'URL. Un ticket refusé rend 401 sans cookie.
    - **Source:** décision du développeur, 2026-12-10 ; réutilise `sandbox/access#FR-9` et `FR-10`
    - **Verified by:** `AC-4`

- **FR-7 - MUST:** Toute autre requête sous `/vscode/` sans session valide rend 401. Le cookie ne donne accès à aucune
  route hors de `/vscode/`.
    - **Source:** `sandbox#BR-1`
    - **Verified by:** `AC-4`

- **FR-8 - MUST:** Le cookie est `__Host-`, `Secure`, `HttpOnly`, `SameSite=Lax`, de valeur aléatoire opaque. La
  session vit en mémoire du serveur, expire après 12 h sans requête et au plus tard 7 jours après son ouverture, et
  disparaît avec le pod. Un WebSocket déjà ouvert n'est pas coupé à l'expiration.
    - **Source:** durée absolue : décision du développeur, 2026-12-10. Le reste : proposition ; le préfixe `__Host-` empêche une sandbox voisine de poser un cookie pour celle-ci
      (CON-3)
    - **Verified by:** `AC-4`

- **FR-9 - MUST:** Toute requête sous `/vscode/` qui ouvre un WebSocket ou qui modifie un état est refusée si son
  en-tête `Origin` n'est pas celui de la sandbox.
    - **Source:** proposition ; conséquence de CON-3
    - **Verified by:** `AC-5`

- **FR-10 - MUST:** Les extensions et les réglages utilisateur (`settings.json`) sont conservés sur le home de
  l'Owner, communs à toutes ses sandboxes : ils survivent à la suppression du pod. Le reste de l'état (répertoire de
  données, bases SQLite, y compris celle que `VSCODE_PORTABLE` déplace) est propre à chaque sandbox, sur ce même home,
  sous `.local/share/vanyline-vscode/sandboxes/<sandbox>`. Les sockets sont dans `/tmp`, locales au pod : leur chemin
  est limité à 108 octets, et code-server ne crée pas sa socket IPC au-delà (constaté le 2026-12-10).
    - **Source:** décision du développeur, 2026-12-10 ; essai `spikes/vscode/`
    - **Verified by:** `AC-6`

- **FR-11 - MUST:** L'interface web propose « Ouvrir dans VS Code » sur une sandbox en cours d'exécution dont l'option
  est active, et ouvre VS Code dans un nouvel onglet avec un ticket frais. Comme l'IDE, le bouton est désactivé sous
  1024 px de large. L'option se choisit à la création de la sandbox.
    - **Source:** décision du développeur, 2026-12-10
    - **Verified by:** `AC-7`

## Sécurité

- **Ce qui ne change pas :** VS Code offre un terminal et l'édition de fichiers, que le ticket ouvre déjà
  (`/ws/terminal`, `/ws/fs`). Les extensions exécutent du code arbitraire dans le pod, borné comme le reste
  (`sandbox/threat-model`).
- **Ce qui change :** une capacité de 30 s à usage unique est remplacée, pour cette voie, par une session de longue
  durée portée par un cookie. D'où `__Host-`, `HttpOnly`, la vérification d'`Origin`, l'expiration d'inactivité et la
  durée de vie absolue.
- **Pas de révocation :** retirer à un utilisateur son lien avec un Owner ne ferme pas une session déjà ouverte avant
  son expiration (7 jours au plus) ou la suppression du pod, et un WebSocket déjà ouvert lui survit (`OI-3`).
- **Socket locale :** tout processus du pod peut parler à code-server. Il a déjà les mêmes droits.
- **Journalisation :** ni le ticket ni le cookie ne sont journalisés (`sandbox/access`, Sécurité).

## Conception

```text
Navigateur --(cookie OIDC)--> app --(jeton Owner)--> POST /ws/ticket
           <--(ticket)--------'
Navigateur --GET /vscode/?ticket=--> sandbox : consomme le ticket, pose le cookie, 302 /vscode/
Navigateur --HTTP + WS (cookie)----> sandbox /vscode/* --socket Unix--> code-server
                                                                         |-- /toolchains/vscode  (lecture seule)
                                                                         |-- workspace           (RWO)
                                                                         `-- home de l'Owner     (réglages, extensions)
```

Le préfixe `/vscode` est retiré avant transmission : code-server sait être servi sous un sous-chemin. L'en-tête `Host`
est conservé, code-server comparant lui aussi l'`Origin`.

## Décisions

- **DEC-1 - code-server**
    - **Context:** le VS Code Server de Microsoft, qu'utilise GitHub Codespaces, ne peut pas être hébergé pour des
      tiers. openvscode-server n'est plus maintenu.
    - **Decision:** code-server. Écartés : che-code (couplé à Eclipse Che), la variante web de VSCodium (moins outillée
      côté serveur), Theia (pas VS Code).
    - **Consequences:** extensions d'Open VSX seulement ; Pylance et les autres extensions réservées à Microsoft sont
      absentes.
    - **Source:** décision du développeur, 2026-12-10

- **DEC-2 - En option, à côté de l'éditeur web**
    - **Context:** les sandboxes qui ne servent qu'aux LLM n'ont pas à payer la mémoire et la surface d'attaque.
    - **Decision:** `FR-1`.
    - **Consequences:** activer l'option sur une sandbox existante exige de recréer son Pod
      (`workspaces/sandboxes#FR-11`).
    - **Source:** décision du développeur, 2026-12-10

- **DEC-3 - Un relais dans le serveur de la sandbox, pas un port de plus**
    - **Context:** exposer code-server directement demanderait un second mécanisme d'authentification
      (`sandbox#DEC-1`) et de nouveaux objets réseau.
    - **Decision:** `FR-4` et `FR-5`.
    - **Consequences:** le serveur de la sandbox porte un relais HTTP et WebSocket.
    - **Source:** décision du développeur, 2026-12-10

- **DEC-4 - Pas de relais de ports en v1**
    - **Context:** `/proxy/<port>` montrerait un serveur de développement dans le navigateur, mais sur la même origine
      que VS Code : son JavaScript agirait avec la session, terminal compris.
    - **Decision:** désactivé (`--disable-proxy`).
    - **Consequences:** pas d'aperçu web depuis VS Code ; à reprendre avec une origine séparée.
    - **Source:** décision du développeur, 2026-12-10

- **DEC-5 - Extensions et réglages communs, état séparé**
    - **Context:** le home est partagé (CON-5). Deux instances sur le même répertoire de données se disputent sa socket
      IPC ; avec les seules extensions et `settings.json` en commun, l'essai fonctionne.
    - **Decision:** `FR-10`.
    - **Consequences:** un réglage modifié dans une sandbox est visible des autres, sans rechargement à chaud constaté.
      Les verrous de fichiers sur un volume réseau entre deux nœuds n'ont pas été éprouvés.
    - **Source:** décision du développeur, 2026-12-10 ; essai `spikes/vscode/`

- **DEC-6 - Workspace Trust conservé**
    - **Context:** un dépôt cloné peut déclarer des tâches lancées à l'ouverture, avec accès au home partagé de l'Owner.
    - **Decision:** code-server est lancé sans `--disable-workspace-trust`.
    - **Consequences:** un dossier encore jamais approuvé s'ouvre en « Restricted Mode » (tâches et débogage
      désactivés), avec un bandeau et un bouton « Trust » ; aucune fenêtre ne s'impose au démarrage (constaté avec
      code-server 4.150.0 le 2026-12-10).
    - **Source:** décision du développeur, 2026-12-10

## Réalisation SpecDD

Dans l'ordre. Les points 1 à 4 sont implémentés.

1. Image : `toolchains/toolchains.sdd` et sa publication (`/.github/workflows/workflows.sdd`).
2. CRD : `crds/src/lib.sdd` (`SandboxSpec.vscode`).
3. Controller : `controller/src/sandbox.sdd` (volume, environnement, empreinte) et `controller/src/main.sdd`
   (`--vscode-image`).
4. Sandbox : `sandbox/src/vscode/` (`mod.sdd`, `session.sdd`, `process.sdd`, `proxy.sdd`) ; amendements de
   `sandbox/src/lib.sdd`, `config.sdd` et `main.sdd`.
5. App : `app/src/api/sandboxes.sdd` (champ à la création et dans la lecture ; le relais de ticket existant suffit).
6. Frontend : `frontend/src/api/vscode.sdd` (ouverture) ; case et bouton dans `components/dashboards/dashboards.sdd` et
   `components/sandbox/sandbox-overview.sdd`, reportés dans `widgets/SandboxesWidget.sdd` qui les remplacera.

`sandbox/access` gagne une voie d'entrée : à mettre à jour avec les specs.

## Acceptation et vérification

- **AC-1:** Une Sandbox sans l'option produit le même Pod qu'avant et `/vscode/` rend 404. Avec l'option, le Pod monte
  l'image sur `/toolchains/vscode`.
- **AC-2:** Après ouverture, VS Code affiche le workspace, son terminal trouve `cargo` quand la toolchain `rust` est
  montée, et deux onglets partagent un seul processus code-server. Après un kill, le rechargement fonctionne.
- **AC-3:** Aucun port TCP n'est ouvert par code-server, et `/vscode/proxy/<port>/` ne relaie rien.
- **AC-4:** Un ticket valide donne un cookie et une redirection ; le même ticket une seconde fois rend 401. Sans
  cookie, `/vscode/` rend 401. Le cookie sur `/mcp` ou `/git/status` rend 401.
- **AC-5:** Un WebSocket sous `/vscode/` avec un cookie valide et l'`Origin` d'une autre sandbox est refusé.
- **AC-6:** Une extension installée et un réglage modifié sont présents après suppression et recréation du Pod, et
  dans une autre sandbox du même Owner. Deux sandboxes ouvertes en même temps fonctionnent sans erreur de socket.
- **AC-7:** Le bouton n'apparaît que pour une sandbox en cours d'exécution avec l'option, et ouvre VS Code connecté.

## Risques

- **Mémoire :** mesurée à 106 Mo au repos et 856 Mo avec un éditeur et un terminal ouverts, sans extension ajoutée
  (`spikes/vscode/`, 2026-12-10). S'y ajoutent les extensions de langage, et les serveurs de langage de l'éditeur web
  s'il sert en même temps.
- **Open VSX :** dépendance externe pour installer des extensions ; une règle `egress` restrictive l'empêche.

## Open Issues

- **OI-1 - Volume réseau:** `DEC-5` a été essayé sur un disque local, et l'état propre à chaque sandbox vit sur le
  home (décision du développeur, 2026-12-10). **TBD :** vérifier avec deux sandboxes sur deux nœuds.
- **OI-6 - État des sandboxes supprimées:** il reste sur le home, personne ne le nettoie. **TBD.**
- **OI-2 - Serveurs de langage:** les extensions apportent les leurs. **TBD :** faire pointer les réglages par défaut
  vers les binaires des toolchains (`rust-analyzer`, `pyright`).
- **OI-3 - Révocation:** pas de révocation immédiate ; la durée de vie de 7 jours borne les nouvelles requêtes, pas un
  WebSocket resté ouvert. **TBD** si ce n'est pas assez.
- **OI-7 - TLS dans le serveur de la sandbox:** `--tls-cert` fait paniquer le serveur au démarrage (fournisseur
  cryptographique rustls non choisi), indépendamment de VS Code. Sans effet en production, où l'Ingress termine TLS.
  **TBD.**
- **OI-4 - Extensions préinstallées:** **TBD :** aucune, ou un jeu par toolchain embarqué dans l'image.
- **OI-5 - Accès sans Application:** sans Ingress, pas de VS Code (`sandbox/editor#OI-7`). **TBD.**

## Références

- `sandbox` (`BO-1`, `BR-1`, `BR-3`, `BR-4`, `BR-5`, `BR-9`, `CON-1`, `DEC-1`) ; `sandbox/access` ; `sandbox/editor` ;
  `sandbox/threat-model` ; `workspaces` (`CON-2`) ; `workspaces/sandboxes` (`FR-8`, `FR-11`).
- [code-server](https://github.com/coder/code-server), options vérifiées dans `src/node/cli.ts` le 2026-12-10.
- [Licence du VS Code Server](https://code.visualstudio.com/license/server).
