# Solution Design: Relecture d'une sandbox avant la MR

**Statut : arbitrée avec le développeur le 2026-12-10 (`## Décisions`). Le texte complet reste à relire ; rien n'est codé.**

## Résumé

L'utilisateur relit le travail d'une sandbox avant de demander la MR (`app#BO-1`) : dans l'IDE web (`app#FR-11`) et par une vue
de **tout ce que la branche change par rapport à `main`** (`app#FR-12`).

## Ce qui existe déjà

- L'IDE web, avec un panneau Git (`frontend/src/components/panels/GitPanel.vue`) et une vue de diff d'un fichier
  (`DiffView.vue`). `FR-11` est donc essentiellement couvert.
- La sandbox expose `GET /git/diff?path=` : **un fichier**, working tree ou index. Aucune route ne compare avec `main`, ni ne
  liste les fichiers changés par la branche. `FR-12` n'est pas couvert et demande une route neuve.

## Périmètre

Couvert : la comparaison d'une sandbox avec la branche de base du projet, sa route, son relais, son écran.

Hors périmètre : commenter ligne à ligne, approuver, ouvrir la MR : la revue relève de la forge (`app#DEC-4`).

## Exigences proposées

- **FR-1 - MUST:** L'utilisateur voit la liste des fichiers que la sandbox change par rapport à la base, travail non commité et
  fichiers non suivis compris (`DEC-1`) : pour chaque fichier, ajouté, modifié, supprimé ou renommé, lignes +/−, puis son
  diff.
    - **Source:** `app#FR-12`
- **FR-2 - MUST:** La comparaison part du **point de divergence** (`merge-base`) : les commits arrivés sur `main` depuis ne
  comptent pas comme des changements de la sandbox.
- **FR-3 - MUST:** L'écran dit à quelle base il compare et quand elle a été rafraîchie ; un bouton « Rafraîchir » relance un
  `fetch` à la demande (`DEC-2`).
- **FR-4 - MUST:** Un diff trop gros ou binaire est annoncé comme tel, jamais tronqué en silence.
- **FR-5 - SHOULD:** Depuis un fichier du diff, l'utilisateur l'ouvre dans l'IDE.
- **FR-6 - MUST:** L'écran est atteignable depuis la sandbox sans conversation (`app#BR-7`) ; il exige un écran d'ordinateur
  (`app#CON-3`).

## Conception proposée

- **P-1 - Trois routes de sandbox :** `GET /git/compare` (base résolue, `merge-base`, liste des fichiers),
  `GET /git/compare/diff?path=` (patch d'un fichier) et `POST /git/compare/refresh` (`fetch` de la base). Argv structuré, chemins confinés, comme les routes existantes.
- **P-2 - Le relais d'`app` existant** les expose au navigateur, qui ne voit jamais le jeton de l'Owner.
- **P-3 - Un écran `/p/:projet/s/:sandbox/review`**, hors modèle de tableau de bord (`app#DEC-5`). Il rend le patch lui-même : `DiffView` dépend du
  système de fichiers ouvert par l'IDE.
- **P-4 - L'outil MCP équivalent** n'est pas nécessaire : l'agent a déjà git par `execute_command`.

## Acceptation

- **AC-1:** Sur une sandbox avec un commit et une modification non commitée, les deux apparaissent ; un commit arrivé sur `main`
  après le point de divergence n'apparaît pas.
- **AC-2:** Un fichier binaire et un diff au-delà du plafond sont signalés.
- **AC-3:** L'écran s'ouvre depuis la vue de la sandbox et mène au fichier dans l'IDE (`app#AC-8`).

## Décisions

- **DEC-1 - On compare tout le travail** : commits, modifications non commitées et fichiers non suivis, depuis le point de
  divergence (développeur, 2026-12-10).
- **DEC-2 - Dernier `fetch` connu à l'ouverture, bouton « Rafraîchir » à la demande** (développeur, 2026-12-10).
- **DEC-3 - Pas de diff par commit en v1** (développeur, 2026-12-10).
