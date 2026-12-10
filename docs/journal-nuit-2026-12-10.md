# Journal de la nuit du 2026-12-10 — à relire

Périmètre arrêté : DSD et specs seulement, **aucun code**, pour la montée miryad-core 0.5.0, le backend des tableaux de bord,
le chat et la configuration web, les tableaux de bord web, puis des brouillons des Solutions jamais écrites. Un commit par
bloc sur `main`, rien de poussé.

Chaque entrée ci-dessous est un choix pris sans le développeur : **Choix**, pourquoi, comment revenir dessus.

## À trancher (non pris : droits, sécurité, données)

- **T1. Un tableau peut désormais désigner le projet d'autrui.** L'ancienne règle d'écriture le refusait ; la crate n'offre
  pas de contrôle d'écriture sachant qui écrit. Les specs reposent sur la vérification à la lecture et à l'exécution : la
  ligne n'est visible que de son auteur et ne donne accès à rien. Faut-il demander à miryad-core un contrôle d'écriture avec
  l'identité ?

- **T2 — Un utilisateur ordinaire ne peut pas se servir de ses propres toolsets sur le web.** Depuis lymaille 0.4 le droit
  d'accès vit dans le contexte. Les quatre écrans ouvrent `G_home`, `G_config` (catalogue, écriture administrateur) et
  `H_project_*`, `H_sandbox_*` (toolsets fixés dans le code d'`app`). Un toolset privé n'est donc branché nulle part.
  Options : (a) l'accepter : les outils sont une décision d'administrateur ; (b) laisser chaque utilisateur ajouter ses
  toolsets à ses écrans (une préférence que l'hôte ajoute au contexte : touche aux droits) ; (c) permettre d'ouvrir le chat
  sur un contexte privé. Recommandation : (a) pour la v1. Au passage, `configuration.md#OI-4` parle de « fournisseurs
  privés » alors que la ressource est réservée à l'administrateur.

## Choix pris

### Bloc 1 — montée 0.5.0 et toolsets

- **N1. Le toolset `resources` est publié alors qu'il est vide.** `app` construit ses sessions avec un `ResourceRegistry` sans
  aucune entité (`app/src/sessions/mod.rs`) : en 0.4, les agents avaient le module mais il n'exposait rien. La décision de
  parité est appliquée telle quelle. La question posée au développeur laissait entendre que les agents voyaient les projets
  par ce module : c'est faux. Revenir : retirer le toolset du catalogue ; ouvrir des entités aux agents est une décision de
  droits, non prise.
- **N2. Le source du toolset `sandbox` vit dans `vanyline-lib`**, partagé par `app` et la CLI, avec un test côté sandbox qui
  échoue si un outil de `tools/list` n'a pas d'enrobage. Alternative : générer le source depuis `vanyline-tools` (ne couvre
  pas les outils LSP ni `code_health`, déclarés dans la sandbox).
- **N3. Nom du module vu par le LLM** : `G_vanyline_sandbox` dans `app` (le catalogue exige le préfixe `G_`), `sandbox` dans la
  CLI (les scripts `vanyline script` existants continuent de marcher). Revenir : une constante.
- **N4. Dans la CLI, le toolset livré n'est pas surchargeable** par un fichier de `.vanyline/`, contrairement à l'agent livré.
  Choix prudent : le workspace ne doit pas pouvoir changer ce qu'un module accordé fait.

### Bloc 2 — backend des tableaux de bord

- **N5. Chaîne `screen`** : `home`, `project/<id>`, `sandbox/<id du projet>`. L'identifiant de ligne plutôt que le nom : un
  projet renommé garde ses tableaux. Revenir : `app/src/dashboards/screen.sdd` seul, avant tout code.
- **N6. Un `WidgetService` construit par requête.** La crate résout le contexte de script depuis `screen` seul, qui ne dit
  pas quelle sandbox est ouverte. Exécuteur et cache restent communs. Alternative : un écran par sandbox, qui casserait la
  personnalisation partagée par projet.
- **N7. Les codes d'échec d'un widget sont ceux de la crate** (`MRD-DASHBOARDS-*`) au lieu de `VNL-APP-WDG-003` à `010` :
  moins de code, un seul vocabulaire. Revenir : une table de traduction dans `run.sdd`.
- **N8. Les types de domaine tolèrent les clés inconnues** dans leur `config` (comportement actuel conservé).
- Constat : **aucun code de production ne supprime une ligne de projet** (réconciliation non écrite). La cascade des
  tableaux est une fonction (`supprimer_tableaux_du_projet`) que cette réconciliation devra appeler.

### Bloc 3 — chat et configuration web

Les specs web du 17/11 n'avaient jamais été confrontées au serveur réel. Trois défauts auraient bloqué l'implémentation,
indépendamment de la 0.5.0.

- **N9 — Le navigateur envoie l'agent des écrans projet et sandbox.** Un contexte `H_` exige un agent explicite
  (miryad-core répond 422 sinon) et la spec envoyait `agent: null`. La table écran → agent d'`app` n'était appelée que par
  ses tests. Choisi : copie de la table dans le client web, rien à ajouter côté serveur. Aucun droit n'en dépend (le
  navigateur pouvait déjà nommer n'importe quel agent autorisé). Amendement de `DEC-6`.
- **N10 — La session d'un écran est retenue par le navigateur.** La liste des conversations de miryad-core ne rend ni le
  contexte ni une date : impossible de retrouver « la session de ce projet ». Choisi : identifiants mémorisés dans
  `localStorage`. Coût : sur un autre navigateur, l'écran ouvre une session neuve. Le vrai correctif est en amont
  (`context` et date dans `SessionItem`) : **ticket miryad-core à ouvrir si tu es d'accord** ; je n'en ai ouvert aucun.
- **N11 — S'abonner avant d'envoyer.** `app` ne branche pas de journal d'événements : un événement émis hors abonnement est
  perdu et il n'y a pas de reprise de flux. La spec promettait une reprise par `Last-Event-ID` : retirée. Brancher le
  journal côté `app` reste possible plus tard.
- **N12 — Formulaires alignés sur lymaille 0.7.** L'agent perd `modules` ; `toolsets` n'existe plus que pour un
  sous-agent (absent = tous, `[]` = aucun ; lymaille refuse la clé sur un agent `work`/`config`). Le formulaire de
  contexte gagne le champ « toolsets » : sans lui, aucun écran ne permettait de donner un outil à un agent.


### Bloc 4 — tableaux de bord web

Aucun choix de fond : alignement sur le contrat du bloc 2 (lignes `{screen, kind, title, body}`, codes
`MRD-DASHBOARDS-*`, doublon de personnalisation en 409). Un point corrigé au passage : le widget scripté web refusait les
sorties `timeseries`, que le serveur sait produire.

### Bloc 5 — brouillons des Solutions manquantes

Cinq brouillons, rien de décidé, chacun finit par ses questions : `dsd/app/ui-actions.md`, `artifacts.md`, `review.md`,
`workflows.md`, `planning.md`. Ordre de lecture conseillé :

1. `ui-actions` : petit, presque tout existe déjà.
2. `review` : `FR-12` (diff avec `main`) n'est couvert par rien aujourd'hui.
3. `artifacts` : l'isolation de l'`iframe` (`P-2`) est à relire de près.
4. `workflows` : la question de l'identité d'un run sans utilisateur (`Q-2`) touche aux droits.
5. `planning` : le moins défini, il faut d'abord ton intention (`Q-1`).

## Arbitrages du 2026-12-10 (matin)

- Les seize questions des cinq brouillons sont tranchées : voir la section `## Décisions` de chaque Solution. Écarts à ma
  recommandation : navigation **immédiate** ; bouton « Rafraîchir » sur la relecture.
- **T1** : accepté ; ticket miryad-core #115.
- **T2** : ajout par utilisateur, sur les écrans projet et sandbox (`app/sessions#DEC-14`) ; ticket miryad-core #116 pour
  l'accueil et la configuration.
- **N10** : ticket miryad-core #114.

## Descente des Solutions arbitrées (2026-12-10)

Aucun code. Tout dépend d'abord de la montée miryad-core 0.5.0.

| Sujet | Specs principales |
|---|---|
| Actions d'interface | `app/src/sessions/ui_module.sdd`, `frontend/src/uiActions.sdd` |
| Toolsets personnels | `app/src/db/entities/screen_toolsets.sdd`, `sessions/host.sdd`, `ScreenToolsetsScreen.sdd` |
| Relecture avant MR | `sandbox/src/git_compare.sdd`, `frontend/src/components/review/ReviewView.sdd` |
| Artefacts | `app/src/db/entities/artifacts.sdd`, `sessions/artifacts_module.sdd`, `components/artifacts/` |
| Planification des workflows | `app/src/workflow/schedule.sdd`, `app/src/api/schedules.sdd` |
| SpecDD dans l'application | tâches de `sessions/toolsets.sdd`, `health/src/checks.sdd`, `sandbox/src/maint.sdd`, `toolchains.sdd` |

Points ouverts apparus à la descente (marqués `[?]` dans les specs) :

- **Artefacts, sécurité** : la politique de l'`iframe` n'empêche pas l'artefact de naviguer lui-même ; une requête peut
  partir, qui n'emporte que son propre contenu. La fermer demande un en-tête CSP `frame-src` sur l'application.
- **Artefacts, portée** : l'agent d'un projet peut écrire dans un autre projet du même utilisateur.
- **Artefacts** : l'historique des versions (un SHOULD) n'est pas repris en v1.
- **SpecDD** : un dépôt sans JavaScript n'a pas la toolchain node, donc pas `specdd`.
