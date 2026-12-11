# Chantier : descente du DSD sur miryad-core 0.5.0

Préparé le 2026-12-10. Versions visées : `miryad-core` 0.5.0 (+ feature `dashboards`), `lymaille` 0.7, `vynil-core` 0.10.1.
Les règles de `docs/chantier-lymaille.md` s'appliquent, dont l'interdiction de modifier `miryad-core`, `lymaille` ou
`vynil-core`.

## Décisions (2026-12-10)

1. **Accès des agents : parité avec la 0.4.** `app` publie deux toolsets de catalogue : `resources` pour les agents de tous
   les écrans, `sandbox` pour l'agent de l'écran sandbox seulement. Aucun resserrement des droits dans ce chantier.
2. **Tableaux de bord : bascule dans ce chantier**, avant le code frontend.
3. Les capacités neuves de la 0.5.0 (events, triggers, notifications, feeds, embedding, délégation) sont **hors chantier**.

## Mesure de la montée

Essai du 2026-12-10 sur une copie jetable, à `7d23266`.

| Crate | Constat |
|---|---|
| `app` | `SubagentDeps` gagne `upstream` (`workflow/runtime.rs`, valeur `Default`) ; deux littéraux de test de `StepDefinition` gagnent `when`, `run_if_skipped`, `exports`, `on_failure`. Ensuite 411 tests sur 412. |
| `app`, test restant | `openapi_spec_exposes_all_twelve_resources_without_duplicate_security_scheme` attend un schéma nommé `Model` : l'amont ne fait plus se télescoper les noms. Amender le test et la note de `main.sdd`. |
| `cli` | `Grants` et `GrantedModule` n'existent plus (`session_open.rs`) ; `Message::User` gagne `at` (`chat.rs`). Les erreurs cachées derrière la première ne sont pas mesurées. |
| `utoipa` | reste en 5. |
| Non mesuré | `cargo test` de la CLI et du workspace entier, clippy, types TypeScript régénérés, frontend. |

**Le point que la compilation ne montre pas.** En 0.4, les modules des rôles MCP (`sandbox`) et `resources` étaient donnés
directement au moteur de session. En 0.5, une capacité n'est jamais présentée à un LLM : seul un toolset du contexte qui la
déclare en dépendance y donne accès (`miryad-core/lymaille#DEC-32`). vanyline ne publie aucun toolset : une montée sans eux
donne des agents sans aucun outil, tests verts.

## Lot 1 — montée et parité des agents

Un seul lot : la montée sans les toolsets n'est pas livrable.

DSD à amender :

- `dsd/app/sessions.md` : nouvelle décision « les agents agissent par des toolsets publiés par `app` », avec la table
  écran → toolsets.
- `dsd/cli/hote.md`, `dsd/cli/chat.md`, `dsd/cli/batch.md` : le module `sandbox` passe par un toolset ; `script` garde les
  mêmes modules que la session (`cli#BR-3`).

Specs à amender : `app/src/sessions/{catalog,host,mod}.sdd` (publication par `ensure_toolset`, `with_toolset` sur les
contextes `G_home`, `G_config`, `H_…`), `app/src/workflow/runtime.sdd`, `app/src/main.sdd`, `cli/src/session_open.sdd`,
`cli/src/script.sdd`, `cli/src/chat.sdd`.

Acceptation, par des tests qui assemblent une vraie session (c'est ce qui manque aujourd'hui) :

- sur chaque écran, l'agent appelle une fonction de `resources` ;
- sur l'écran sandbox seulement, il appelle une fonction de la sandbox ;
- `vanyline chat --sandbox` et `vanyline script` atteignent la sandbox ; sans sandbox, rien ne l'expose.

**À vérifier avant d'écrire les specs.** Un toolset est un source Rhai : ses dépendances sont importées, pas réexportées.
La parité demande donc une fonction d'enrobage par fonction exposée (`resources` et chaque outil MCP de la sandbox), et les
noms appelés par le LLM changent de préfixe. À établir : s'il existe un moyen de réexporter un module entier ; sinon,
comment un test détecte qu'un outil de la sandbox manque au toolset.

## Constats de la validation du lot 1 (2026-12-11)

**Bloquant : faille dans miryad-core 0.5.0.** Un utilisateur non administrateur peut déclarer le module brut `host`
en dépendance d'un toolset privé et lire l'environnement du processus `app`. La correction est en amont
(sebt3/miryad-core#118). **La montée se livre avec une version de miryad-core qui corrige toutes les issues trouvées
en chemin** ; ni fusion ni déploiement avant. Ensuite : monter la version, ajouter un test qu'un non-admin ne peut pas assembler un toolset dépendant de `host`.

**Accès nouveau.** L'agent de l'écran sandbox n'avait pas, en 0.4, accès à la sandbox. Il l'a désormais en entier
(`dsd/app/sessions.md#DEC-12`).

**À savoir pour la mise à jour d'une instance :**

- Les étapes « agent » des workflows ne reçoivent plus les serveurs MCP liés sous le contexte utilisateur
  `workflow_subagent`. Il faut y nommer un toolset : `G_vanyline_sandbox` pour la sandbox (le rôle lié doit
  s'appeler `sandbox`), ou un toolset à soi qui enrobe les outils d'un autre serveur. vanyline ne le fait pas à la
  place de l'utilisateur.
- De même, un contexte personnel, ou un `G_home` / `G_config` modifié par un administrateur, ne gagne aucun toolset :
  il faut les y ajouter à la main.
- Les contextes publiés ne reçoivent leurs toolsets que si la version de `app` augmente : ne pas redéployer la montée
  sous un numéro déjà installé.
- Un sous-agent enregistré avant la montée porte une liste de toolsets vide, ce qui signifie désormais « aucun »
  (sebt3/miryad-core#119) : à rouvrir et corriger tant que la correction n'est pas livrée.

**Issues miryad-core ouvertes pour vanyline :** #118 (faille, bloquante), #119 (agents stockés), et pour les lots
suivants #114 (liste des conversations), #115 (contrôle d'écriture des tableaux de bord), #116 (toolsets ajoutés à un
contexte stocké).
Côté lymaille : sebt3/lymaille#40 (documentation des fonctions sur plusieurs lignes ; contournée en mettant `Usage:`
en première ligne).

## Lot 2 — tableaux de bord sur `miryad_core::dashboards`

| Aujourd'hui dans `app` | Après |
|---|---|
| `dashboards/model.rs` | supprimé (types de la crate) |
| `dashboards/registry.rs` | enregistre les seuls types de domaine : schéma JSON, `scriptable`, contrôle de contexte |
| `dashboards/defaults.rs` | gardé, implémente `DashboardDefaults` |
| `dashboards/resolve.rs` | route gardée, appelle `dashboards::resolve` |
| `dashboards/mod.rs` | appelle `dashboards::configure` une fois au démarrage |
| `db/entities/dashboards.rs`, migration `m20261113_000001` | supprimés (table `miryad_dashboards`) |
| `widgets/{model,output,cache}.rs` | supprimés |
| `widgets/runtime.rs` | réduit à ce que l'hôte fournit : contexte d'écran, droits, plafonds `VNL_WIDGET_*` |
| `widgets/run.rs` | route gardée, appelle le service de widget scripté |

DSD à amender :

- `app/dashboards` : `FR-1` (`{scope, project}` devient `screen`, chaîne construite par `app`), `FR-3` et `FR-11` (erreurs
  `MRD-DASHBOARDS-*`), `CON-5` (l'extraction est faite), `DEC-2`, `DEC-3`, « Réalisation SpecDD ». La colonne informative
  `sandbox` disparaît ; supprimer un projet appelle `delete_by_screen` pour chacun de ses écrans.
- `app/widgets` : `CON-1`, `DEC-2`, `DEC-3`, `DEC-7`, `OI-7` (soldé amont : schéma JSON plus contrôle Rust).

Format de `screen` proposé, à arrêter dans la spec : `home`, `project/<id>`, `sandbox/<id du projet>` (la personnalisation
de la vue sandbox reste celle du projet).

Les tâches ouvertes de `dashboards/registry.sdd` et `widgets/output.sdd` sur `timeseries` sont couvertes par la crate : elles
se ferment par suppression, pas par implémentation.

## Lot 3 — frontend

Reprend G3b, G6 et G7 de `docs/chantier-lymaille.md`, contre les types écrits par `dashboards::export_typescript`.

Specs à relire pour la nouvelle forme : `frontend/src/api/dashboardClient.sdd`, `frontend/src/router.sdd`, les specs de
`frontend/src/components/dashboards/`. `SandboxesWidget.sdd` exige la case et le bouton VS Code : à honorer à son
implémentation.
