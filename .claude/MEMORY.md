# Mémoire du projet

Ce fichier est un **index synthétique**, pas le détail — à la manière d'un `llm.txt` :
une vue d'ensemble courte de là où va le projet, plus des pointeurs vers des fichiers
dédiés sous `.claude/memory/` où vit le contenu complet (décisions, leçons, pièges
techniques, chiffres). Maintenu par Claude au fil des sessions ; les développeurs
peuvent le lire, le corriger ou le compléter à tout moment.

---

## Identité du projet

**Nom** : vanyline (de "vaniline" — addictif, universellement aimé, 'y' inséré pour l'inverse-SEO)
**But** : Environnement de développement cloud-native, multi-utilisateur, piloté par l'IA pour Kubernetes
**Licence** : BSD-3, public sur GitHub
**Gitea** : shuss/vanyline (privé, solo pour l'instant)
**Stack** : Rust (app, sandbox, controller) + TypeScript/Vue 3/CodeMirror 6 (frontend)
**Monorepo** : Cargo workspace racine + package.json racine, chaque composant Rust a son sous-workspace

---

## Direction actuelle (synthèse)

Depuis le **2026-08-09**, le projet ajuste sa méthode et étend son périmètre — **ce n'est
pas un abandon du web IDE**, qui reste utile et voulu.

- **Ce qui change en méthode** : on n'invente plus, on assemble sur étagère (principe
  transversal — la seule vraie invention du projet reste la gestion des pods K8s, déjà
  faite) ; l'UI (IDE compris) vise une densité et une esthétique **desktop** (type
  VSCode/Figma), pas un site adaptatif mobile-first. Concrètement pour l'UI : Bits
  UI/Melt UI (primitives headless) + shadcn-svelte (style visuel dense déjà pris) +
  coquille CSS Grid desktop écrite à la main, plutôt que le maquettage Penpot + Svelte
  brut d'avant.
- **Ce qui change en fonctionnel, de façon ciblée** : le webchat (hub de conversation
  LLM web) passe en **priorité très basse** ; une capacité **workflow/batch/DAG** est
  **ajoutée** — état en Postgres (`app/`), vrai modèle de DAG dès le départ, sandboxes
  existantes comme seule surface d'exécution (pas de Job K8s par étape), worker
  Deployment(+HPA) séparé de l'UI. Orchestrateurs du marché écartés après examen (Argo,
  Tekton, n8n, Prefect, Grafana comme UI) — raisons vécues, pas des préférences vagues.
- **Ce qui ne change pas** : le web IDE, gardé comme composant utile ; l'architecture
  quatre composants ; le rôle interactif-only de Claude (`kubectl exec` dans les
  sandboxes, pas de rôle headless dans les workflows).

Raisons détaillées de chaque choix/rejet, correction d'une première synthèse trop large
écrite en cours de session, actions déjà exécutées (reset des 11 commits `front-crud`
pilotés par une session DeepSeek mal configurée, retrait du MCP Penpot, suppression du
design doc `app-harness-parity`) et travail restant :
**`.claude/memory/reorientation-2026-08-09.md`**.

**Mise à jour (2026-08-12)** : le web IDE mentionné ci-dessus comme "gardé, pas
abandonné" est maintenant réellement branché sur une sandbox K8s (Explorer/Editor/
Terminal, plus CRD Application/Ingress par sandbox côté controller) — cf.
`.claude/memory/arrimage-fonctionnel-2026-08.md`. Le choix UI concret qui a émergé du
POC diffère de la piste envisagée ici le 2026-08-09 (Bits UI/Melt UI + shadcn-svelte) :
Vue 3 + dockview-vue + Element Plus + Reka UI, cf. `docs/architecture.md` section
"Frontend — shell IDE Vue" pour le détail et les raisons. Le webchat (priorité basse) et
le workflow/DAG (ajouté) restent non démarrés — cette famille de features n'a touché
que le web IDE et ses prérequis d'infra.

**Mise à jour (2026-08-18)** : le webchat, classé "priorité très basse" ci-dessus, a
finalement été traité — cf. `.claude/memory/chat-app-fonctionnel.md`. Décision prise
directement avec le développeur en session, pas une reprise planifiée de la
réorientation. Le workflow/DAG, lui, reste non démarré.

**Mise à jour (2026-10-05)** : méthode SpecDD + TTD en vigueur (agents spec-dd /
implementer / validator) ; lot de specs « état final » gelé sur
`docs/specs-etat-final-2026-10` et son implantation engagée — étapes 1-3 closes
(suppression `ext/`, miryad-core 0.1.5, crate `vanyline-health`) : détail, arbitrages
et suite de séquence dans `.claude/memory/migration-etat-final-2026-10.md`.

**Mise à jour (2026-10-14)** : la séquence état-final est avancée jusqu'à l'étape 8 —
étapes 4 (Owner=namespace), 5 (auth Owner-SA + `/code-health/*`, dette harnais workspace
zéro), 6 (workflows Restate W0→M1), 7 (TUI cli), 8 (agents système) commitées sur la
branche (~32 commits, rien poussé). Étape 9 `llm-config` en attente d'une décision de
périmètre `[?]`. La **passe d'arbitrage Sébastien** sur les `[?]` (liste dans le fichier
mémoire, E1 jeton sandbox MCP en tête) conditionne les dernières tâches `[ ]` restantes.

**Mise à jour (2026-11-03) — réorientation du harnais LLM** : le tooling LLM d'état-final
(`lib`, agents système, `llm-config`) ne répond pas à la base de harness voulue. Direction :
**lymaille** (crate publiée, `~/projets/lymaille`) devient le cœur générique, intégré dans `app`
(miryad-core l'intègre aussi) ; vanyline reste le harnais dédié au code (sandbox, controller,
health inchangés). Pas d'approbation en session, limites posées avant par le **contexte**
(Project/Sandbox) et non par un choix d'agent. **DSD** (Domain Definition → Solution Design) à
installer dans vanyline : **c'est le chantier de la prochaine session**, rien n'est encore écrit
côté specs ni code. Un spike (`spikes/lymaille-sandbox/`, non suivi) a validé que le setup marche
sur une sandbox réelle avec Qwen3.6 (la syntaxe Rhai s'apprend par le prompt ; la persistance du
pad reste à mesurer). Détail, décisions, résultats des essais, reste à faire et nettoyage :
`.claude/memory/reorientation-lymaille-dsd-2026-11.md`. La branche état-final (étapes 8 et 9)
est à trier avant tout push.

---

## Index — fondations et features livrées

Chaque entrée ci-dessous est **terminée et close** (tests verts, design doc supprimé
le cas échéant) sauf mention contraire. Le détail (décisions, chiffres, pièges
techniques, leçons de délégation Qwen) vit dans le fichier pointé, pas ici.

| Fichier | Contenu |
|---|---|
| `.claude/memory/reorientation-lymaille-dsd-2026-11.md` | **Réorientation du harnais LLM (2026-11-03), ouverte.** lymaille = cœur générique intégré dans `app`, vanyline = harnais dédié code ; contexte (Project/Sandbox) comme seul sélecteur de session, pas d'approbation en session ; modèle de menace de l'agent de code (effets bornés au niveau du pod) ; séparation stricte des rôles config/production. Spike lymaille×sandbox : le setup marche (données brutes non conservées, issues lymaille #1–#4 ouvertes). DSD installé, **ébauche `dsd/app.md` écrite (domaine `app` seul)**. **Domaine `cli` complet le 2026-11-07 : `dsd/cli.md` + 5 Solutions `dsd/cli/*` (hôte lymaille permanent, TUI conservé, `script`, `sync` de `.vanyline/`), inventaire dans `inventaire-vanyline-lymaille-2026-11.md`.** **Reste : discuter `dsd/app.md` puis écrire ses Solutions une à une**, session miryad-core (note de cadrage dans son dépôt), domaines sandbox (dont outillage SpecDD dans la toolbox JS)/controller/health plus tard, inventaire vanyline↔lymaille, tri de la branche état-final |
| `.claude/memory/inventaire-vanyline-lymaille-2026-11.md` | **Inventaire vanyline↔lymaille (2026-11-07, à confirmer).** ~18 k lignes à retirer (lib sauf `k8s.rs`, cfgstore, agents système, ws/chat, conversations…), à conserver (sandbox, controller, crds, health, tools, mcp_domain), à réaligner (entités DB LLM, protocol, ui). **`lib` reste, allégée de sa partie LLM : c'est la librairie d'interface cluster/sandboxes (`k8s.rs`), décision du 2026-11-07 ; piste : y mettre aussi le client de la sandbox, partagé cli/app.** |
| `.claude/memory/session-2026-11-13-specs-widgets-config-miryad.md` | **Session du 2026-11-13 — où reprendre.** Specs du cœur soldées, DSD `widgets` et `configuration`, specs `widgets` ; les miroirs ts-rs `definitions` sont supprimés (export amont, #72) ; les 11 tickets miryad-core sont livrés et les contournements retirés (voir « Stack posée »), règles de méthode confirmées (décisions dans les `.sdd`, chantier = pointeurs, spikes jetables). |
| `.claude/memory/architecture-fondations.md` | Quatre composants, auth sandbox (JWT/SA TokenReview), toolchains K8s image volumes, kydah-code comme client |
| `.claude/memory/harness-core.md` | Cœur LLM/MCP name-keyed de `vanyline-lib` (`ConfigStore`, `ChatEvent`, `SessionContext`) |
| `.claude/memory/cli-harness.md` | Stockage CLI natif YAML deux couches (global + workspace) |
| `.claude/memory/cli-rpc-stdio.md` | `vanyline serve --stdio`, JSON-RPC 2.0 |
| `.claude/memory/outillage-llm-exec.md` | Délégation à Qwen via `llm-exec` — règles stabilisées, modes d'échec connus, agent opencode `cadence` |
| `.claude/memory/ws09-sandbox-maint-agent.md` | Binaire `vanyline-maint` (init/fetch/purge/checkout/remove) |
| `.claude/memory/ws11-sandbox-git.md` | Endpoints `/git/status`, `/git/unpushed` sur la sandbox |
| `.claude/memory/controller-bootstrap.md` | `vanyline-controller` (WS-4) — CRDs Owner/Project/Sandbox |
| `.claude/memory/initial-app-frontend-sandbox-bootstrap.md` | MVP app, sandbox-bootstrap (WS-3), et clôture d'app-harness-parity (WS-2, méthode revue — cf. réorientation) |
| `.claude/memory/ws12-sandbox-clients.md` | Client K8s CLI (`vanyline-crds`, `VnlK8sClient`), toolbox `--toolbox` |
| `.claude/memory/ws15-quality-hygiene.md` | Gouvernance qualité CI (doc-lint, deny unwrap/expect, clippy-pedantic, coverage) |
| `.claude/memory/ws13-sandbox-runtime.md` | Socle CLI sandbox, egress NetworkPolicy trois niveaux, suspension manuelle |
| `.claude/memory/ws14-cli-backend-llm-exec.md` | Flags `run` `-m/-t/-j`, builtin todo, mapping agents ; correction svelte-check/storybook |
| `.claude/memory/reorientation-2026-08-09.md` | Pivot stratégique complet (cf. "Direction actuelle" ci-dessus) |
| `.claude/memory/arrimage-fonctionnel-2026-08.md` | 7 features (2026-08-10 → 08-12) : web IDE Vue réellement branché sur une sandbox K8s — ticket WS, CRD Application, Ingress par sandbox, todo persistant, config réelle. Process Claude/Cadence/Qwen qui a fonctionné, motif récurrent de doc drift trouvé 4 fois, décisions actées, pièges techniques |
| `.claude/memory/v0.1.1-first-live-deploy.md` | Premier déploiement réel de la CRD Application (media-test, 2026-08-13) : 5 bugs trouvés en live (caCert PEM inline, TLS cert-manager absent, clé DB `uri` vs `databaseUrl`, dependabot npm mal ciblé sous workspaces, frontend sans redirect 401→login) → release v0.1.1, v0.1.2 en attente (tests en cours avant publication) |
| `.claude/memory/frontend-dashboards-nav.md` | Navigation à 3 niveaux (`/` → `/p/:project` → `/p/:project/s/:sandbox`), dashboards Projets/Sandboxes sortis des Settings, Settings restant regroupé (Modèles/Outils/Agents/Skills/Compte) + converti en modales reka-ui, champs relationnels (provider→profil→agent, mcp discovery, local-tools) remplacent le texte libre, 2 endpoints backend ajoutés |
| `.claude/memory/ws10-language-support.md` | Détection Rust/JS-TS (présence seulement, pas de version) → `Project.status.languages` (patch dédié, pas le reconciler) → toolchains Sandbox auto-dérivées si `spec.toolchains` vide (tout ou rien). Livré par l'agent opencode `cadence` plutôt que Qwen/`.tasks/` ; review Claude a trouvé RBAC trop large + bug de chemin relatif + `fmt` non lancé, tous corrigés avant clôture. Tool `validate` (scope originel plus large) non démarré, laissé de côté |
| `.claude/memory/editing-context-menus.md` | Menu Édition (Rechercher/Remplacer), menus contextuels (arbre/éditeur/terminal/onglets), icônes de fichier, CRUD complet sur l'arbre (mkdir/rename/root ajoutés côté sandbox). Livré par Cadence (2ᵉ feature sur ce mode, même motif que WS-10) ; review Claude a trouvé un pan du design jamais câblé (copier chemin sur l'arbre, malgré l'op backend construit pour ça), Coller qui ne remplaçait pas la sélection, suppression sans confirmation, `fmt` non lancé (3ᵉ occurrence) — et un claim de Cadence sur un "crash" de test jsdom non reproduit en review |
| `.claude/memory/chat-app-fonctionnel.md` | Chat de l'app rendu fonctionnel (3 axes) : contexte de conversation polymorphe (`chat_contexts`, extensible au-delà de sandbox), tools sandbox réellement utilisables (`extra_mcp` résolu dynamiquement, jusque-là `Vec::new()` en dur), options avancées de `ModelProfile` éditables côté web, `vue-advanced-chat` remplacé par Nuxt UI Chat (Tailwind CSS global accepté après correction d'une annonce erronée). Implémenté directement par Claude (pas Qwen/`.tasks/`) à la demande du développeur. Review Phase 3 a trouvé une faille de scoping owner réelle (sandbox d'un autre utilisateur résolvable via le contexte), corrigée avant clôture ; `fmt` non lancé (4ᵉ occurrence du motif) |
| `.claude/memory/lsp-integration.md` | LSP par toolchain dans la sandbox : process unique partagé entre l'éditeur (CodeMirror `@codemirror/lsp-client` via `/ws/lsp/:toolchain`) et le LLM (tools MCP `lsp_*`, additifs). Livré par `cadence`, mais avec trois escalades explicites (forme de `Toolchain.lsp`, traduction d'URIs relatif↔absolu côté bridge WS, limite du helper `renameSymbol` du package pour le cross-file) résolues en session plutôt que découvertes en review — contraste avec WS-10/editing-context-menus. `fmt` lancé cette fois (5ᵉ feature déléguée, 1ʳᵉ où c'est fait). Review Phase 3 a trouvé un message de rename trompeur, corrigé. Suivi same-day (`fix/lsp-toolchain-images`) : images LSP réelles construites et publiées (`toolchains/rust/`, `toolchains/node/Dockerfile`) après un premier défaut non fonctionnel |
| `.claude/memory/git-integration.md` | Git complet dans l'IDE (statut/diff/staging/commit/branches/merge/push/clé SSH), demandé en priorité explicite par le développeur. Rouvre volontairement les exclusions de WS-11. Décision structurante du développeur (corrigeant le premier jet de Claude) : clé SSH dans le PVC Owner déjà monté, pas un Secret K8s dédié — zéro nouvelle capacité pour `app`. Deux escalades Cadence résolues avant implémentation (sémantique HTTP du conflit de merge, canal d'auth frontend→sandbox). Review Phase 3 : premier écart de gravité net du projet — traversal de chemin + injection d'argument + fail-open sur un check de sécurité, tous corrigés par Claude directement (accord explicite), pas des coquilles habituelles. Diagnostic discuté avec le développeur : pas une baisse de fiabilité du modèle (DeepSeek v4 flash via Cadence), deux trous de configuration réels (cargo fmt permis mais jamais dans les commandes de validation ; mandat d'escalade de Cadence limité aux ambiguïtés visibles, pas aux contraintes de sécurité implicites) — corrigés dans `.opencode/agents/cadence.md`/`AGENTS.md`/`.claude/config.md` (`fix/cadence-validation-gaps`). Un commit portait un trailer avec le nom/email personnel du développeur, corrigé par réécriture d'historique avant tout push |
| `.claude/memory/miryad-core-integration.md` | Bascule complète de `app` sur `miryad-core` (crate publique du développeur, auth/RBAC/CRUD générique) — sqlx→SeaORM, `Uuid`→`i32`, six entités sur le CRUD générique, le reste (CRDs K8s, Conversation/Message custom) en handlers maison rebranchés. Blocage Cadence en Phase 2 (3 ambiguïtés non couvertes par le design, résolues développeur+Claude). Review Phase 3 : deux bugs critiques rendaient la feature non fonctionnelle malgré des tests tous verts (chat cassé dès le 2ᵉ message — `id: Set(0)` au lieu de `NotSet` ; CRUD générique cassé en 400 — `#[serde(default)]` manquant sur `id`/`owner_id`), plus un troisième trouvé en creusant le premier, plus grave : un index non-UNIQUE mal chaîné cassait les migrations aussi bien sur SQLite que sur Postgres — jamais testé contre une vraie base avant cette revue. Tous corrigés par Claude directement (le développeur a demandé "corriges toi-même"), avec un harnais de test sqlite-en-mémoire réutilisable. Mergé avec `git-integration` (conflits réels sur 3 fichiers touchés par les deux branches, résolus) |
| `.claude/memory/sandbox-state-ws.md` | Push temps réel des phases de sandbox (`GET /api/ws/sandbox-state`) : un watch kube-runtime unique dans `app`, partagé, scopé par owner ; hub front singleton avec back-off, consommé comme simple signal de refetch par `ProjectDashboard`. Implémenté directement par Claude. Review Phase 3 (Claude sur son propre code) : RBAC `watch` manquant (bloquant), course sur le spawn du watch_loop, `allow(unwrap_used)` global, zéro test — tous corrigés avant clôture. Contient aussi : le réglage `temperature` de `cadence` remis au point de fonctionnement de DeepSeek-V4-Flash (était 0.2 → 1.0/top_p 0.95/reasoning high) et le nouvel agent opencode `release` (workflow `docs/release-runbook.md`) |
| `.claude/memory/lsp-agent-interface.md` | Interface `lsp_*` v2 orientée boucle agent (suite de `lsp-integration`) : 8 tools (retrait `lsp_hover`, ajout `lsp_document_symbols`/`lsp_workspace_symbols`/`inspect_symbol`/`edit_and_check`), modèle de position par nom de symbole 1-based, `edit_and_check` (diff de diagnostics, cas A/B selon éditeur navigateur), autosave éditeur (debounce 300 ms) + frames de push `/ws/fs` (`file-changed`, `flush-request`/`flush-ack`). Livré par Cadence, 3 escalades résolues en session (contraste WS-10 ; comme `lsp-integration`), `fmt` lancé. Design doc annonçait de faux codes d'erreur (007/008 déjà pris) → réels : `VNL-SBX-LSP-010`/`-011`. Review Phase 3 : **1 bloquant** — `did_change` non conforme (`textDocumentVersion` au lieu de `textDocument.version`), droppé par un vrai serveur → `edit_and_check` cas A cassé, CI verte (fakes echo) ; même motif que `miryad-core`. + 1 mineur (chemin `lsp_diagnostics` absolu, homogénéisé). Corrigés par Claude avant merge. |
| `.claude/memory/editor-syntax-highlighting.md` | Coloration syntaxique éditeur (Vue `@codemirror/lang-vue`, Dockerfile/Containerfile par nom de base via helper `dockerfileName` partagé, rhai + handlebars en modes `StreamLanguage` maison « coloration seule »). 100 % `frontend/`, aucun LSP. Livré par Cadence (`qwen3.8-flash-next`), review Phase 3 : 0 bug bloquant, 1 doc-drift mineur attendu (migration doc = Phase 3 par design). Suite : `feat/vue-lsp`. |
| `.claude/memory/vue-lsp.md` | LSP `.vue` réel via **multiplexeur composite** dans `LspSession` (API publique inchangée) : Volar v3 mode hybride, primaire `vue-language-server` + aux `tsserver-forward` (`typescript-language-server`+`@vue/typescript-plugin`). Routage par méthode (barrière fusion primary-first pour hover/def/refs/completion/rename ; primaire seul pour le reste dont `semanticTokens`), forwarding `tsserver/request`→`executeCommand`, fondu `publishDiagnostics` avant cache, provenance `completionItem/resolve`. `aux` vide ⟹ mono-process strictement inchangé. Preset-only (`node` dérivé d'un projet `vue`), marqueur détection `vue`, image node gagne Volar 3.3.11 (`--install-links` obligatoire). Livré par Cadence (DeepSeek-V4-Flash), `fmt` lancé, 4 écarts arbitrés en cadence tous OK. Review Phase 3 : **1 bloquant** — `location` du plugin sans `usr/local/` (chemin faux **dans le fichier de tâche** écrit par Claude, suivi par Cadence, verrouillé par test — même classe que F5) → plugin ne charge pas, intelligence `<script>` morte, CI verte. Corrigé par Claude. `tsdk` primaire + capabilities `initialize` + round-trip réel = passe cluster. |
| `.claude/memory/docker-lsp.md` | LSP Dockerfile réel : toolchain `docker` auto-dérivée (marqueur `dockerfile` = nom Dockerfile/Containerfile dans l'arbre HEAD, helper `is_dockerfile_path` miroir de `dockerfileName.ts`) avec **composite `diagnostics-merge`** — 2ᵉ consommateur de l'ossature multiplexeur de [[vue-lsp]], rôle le plus simple : primaire `docker-langserver`, aux `vnl-hadolint-lsp` (3ᵉ binaire du crate sandbox) qui ne répond à aucune requête, juste fan-out doc-sync + `publishDiagnostics` fusionnées avant cache. Nouvelle porte `aux_answers_requests` : composite 100 % `diagnostics-merge` ⟹ toutes requêtes (resolve compris) par le chemin primaire historique. Wrapper : `didOpen`+`didSave` immédiats / `didChange` 500 ms, `hadolint -` sur stdin (jamais argv/shell), cwd hérité pour `.hadolint.yaml`. Image `toolchains/docker/` (hadolint v2.15.1 checksum vérifié upstream, ~55 Mo). Livré par Cadence, `fmt` lancé, 0 escalade. **Review Phase 3 : 0 bug bloquant — 1ʳᵉ feature composite sans blocker** (rôle trivial + ossature éprouvée). 7 interprétations cadence validées avant Phase 3 (3 = trous du design). Pas testé cluster (image à rebuild au prochain tag). |
| `.claude/memory/python-support.md` | Support Python bas en haut : toolchain `python` auto-dérivée (`python:3.13-slim-trixie`, marqueur `*.py`/`*.pyi`/`pyproject.toml`/`setup.cfg`, **pas de helper miroir frontend** — extension triviale), LSP **composite pyright + ruff** (3ᵉ consommateur de l'ossature [[vue-lsp]], rôle `diagnostics-merge` comme [[docker-lsp]]), mapping `.py`/`.pyi`, coloration (`@codemirror/lang-python` était déjà là, alias `pyi` ajouté). **Activation `.venv/`** : `venv_overlay(sandbox_root)` (marqueur `pyvenv.cfg` fichier, recalculé à chaque spawn, racine seule) appliqué au **PTY + `execute_command`** (nouveau champ `ExecuteCommandOptions.envs` **`#[serde(skip)]`** — non injectable par le LLM), **pas** au LSP (pyright auto-découvre). `vnl-ruff-lsp` = **4ᵉ binaire** du crate sandbox (clone de `vnl-hadolint-lsp`), `ruff check --output-format json -` sur stdin, IDs `VNL-SBX-LSP-012`/`-013`. Preset `python` : `PYTHONUSERBASE=/home/vanyline/.local` (PVC Owner, partagé) + `PIP_USER=1` ; cache `pip` ajouté aux défauts. Image : `pyright-langserver` en **symlink relatif** (`MODULE_NOT_FOUND` sinon), `libatomic1` pour le `node` copié, `ruff` 0.16.6 checksum tarball vérifié. Livré par **Cadence, 0 escalade** — les découvertes runtime (symlink, libatomic, `--version` inexistant) attrapées **pendant l'implémentation via smoke tests**, pas en review. **Review Phase 3 : 0 bug bloquant** (2ᵉ feature composite sans blocker). 1 correctif développeur : **relayer la severity ruff** (`error`→1…`hint`→4, défaut Warning) — le design disait « tout Warning » à tort. Pas testé cluster. Suivi hors feature : `chore/dependabot-coverage` (écosystème `docker` + npm `packages/*`/`ext/`). |
| `.claude/memory/vscode-ext-sequence.md` | **F1→F5 toutes closes — séquence VS Code terminée.** Extension VS Code `vanyline` : composant utilisable (chat + config + sandboxes) réutilisant le frontend via `packages/protocol` + `packages/ui`. **5 features**, ordre F1→F2→F3→(F4‖F5). Ce fichier porte les décisions structurantes, l'état d'avancement et la procédure de reprise. Remplace `ws06-vscode-ext-bootstrap`. |
| `.claude/memory/F1-vscode-ext-foundations.md` | **F1 (close 2026-08-31).** `@vanyline/protocol` (ts-rs `ChatEvent` + enveloppes RPC + `RpcConnection` + `config-domain.ts` miroir manuel de `domain.rs`) et `@vanyline/ui` (chat + 6 écrans config + `ConfigShell`, agnostiques du backend via 3 ports injectés `ChatTransport`/`ChatBackend`/`ConfigRepo`) extraits du frontend. `frontend/` implémente les ports (`httpConfigRepo` traduit REST↔canonique : `type`↔`provider_type`, FK id↔nom). 2 blocages Phase 2 tranchés en session. Délégation Qwen sur task 06 : timeout à ~70 %, fini par Claude. Review Phase 3 : propre. |
| `.claude/memory/F3-vscode-ext-chat.md` | **F3 (close 2026-09-03, mergée+poussée).** L'extension VS Code `vanyline` elle-même : `ext/` dans le workspace npm (racine → `vanyline-workspace`), host esbuild (extension/`cli-provisioning`/`rpc`/`supervisor`/pont whitelisté) + webview Vite-Vue montant `ChatWindow` de `@vanyline/ui`. Provisioning CLI : SHA256 obligatoire (`VNL-EXT-005` si absent), HTTPS + allowlist d'hôte après redirects, install atomique, `~/.local/bin` only. Jobs CI `ext` (`test.yml` + `release.yml` `.vsix` + `checksum: sha256`), `install:local`, `docs/ext-install.md`. **Livré par Cadence sans escalade, 0 bug bloquant en review Phase 3** (contraste net avec git-integration/miryad-core). 6 findings mineurs corrigés (nonce `Math.random`→crypto, fuite d'abonnement du transport, `conversations/delete` retiré de la whitelist, runbook bumps manuels, sourcemap du vsix) + fix adjacent `chatEventsToUIStream`. e2e code-server : `VNL-EXT-005` (release antérieure à `checksum: sha256`) → `.sha256` attachés à la main à `v0.0.11-alpha.5`. |
| `.claude/memory/F4-vscode-ext-config-ui.md` | **F4 (close 2026-09-03, mergée+poussée).** Onglet éditeur `vanyline.config` (panel unique) montant `ConfigShell` + les 6 écrans `@vanyline/ui`, `rpcConfigRepo` pass-through pont→RPC (seule traduction `profiles↔models`/`mcp↔mcpServers`). 1 bundle webview, routé par `<meta name="vanyline-view">`. 2 ajouts CLI/RPC tranchés : `config/skills/get` (seule lecture du `body` — sans elle l'édition d'un skill écrase le body) + champ additif `source` sur les lectures → badge de couche `SourceBadge` sur les 6 écrans. `config/changed` diffusé par `extension.ts` à toutes les webviews après tout write → sélecteur d'agent du chat refetch sans reload. `RELAY_WHITELIST` 4→31 entrées. **Livré par Cadence sans escalade, 0 bug bloquant — 2ᵉ propre consécutive** (Cadence+implement sur `qwen3.8-flash-next`). Review : 1 fix code (`App.vue` `agentsUnavailable`), reste noté. |
| `.claude/memory/F2-vscode-ext-cli-rpc.md` | **F2 (close 2026-09-02, mergée+poussée).** Nouveau crate feuille `vanyline-cfgstore` (sans harness) : `domain` + `store::ConfigStore` déplacés de `lib` (re-exportés), `Layers` + `FsConfigStore` déplacés de `cli` (`cli/src/fs_store.rs` supprimé). `ConfigStore` = un seul trait, lecture **et** écriture (`create_*`/`update_*`/`delete_*` + `set_default_agent`, cible de couche explicite, défaut `ReadOnly`). RPC : `config/<domain>/{create,update,delete}` × 6 domaines, actions `config/{providers,mcpServers}/test` (timeout 10 s) + `config/localTools`, codes `VNL-RPC-011..015`. `validate_name` anti-traversal dans le crate. Bascule modèle Cadence en cours de feature (deepseek → qwen3.8-flash-next) ; `cadence`+`implement` sur le même modèle → validation croisée faible. Review Phase 3 : **3 bugs corrigés** (update mal typé empoisonnait le domaine ; `config/mcpServers/test` sans timeout gelait le serveur ; 0 test sur les actions réseau) + rouge CI clippy (`mod tests` sans `#![allow(unwrap_used)]`, invisible sans `--all-targets` — `AGENTS.md` aligné). |
| `.claude/memory/migration-etat-final-2026-10.md` | **Migration état-final 2026-10 (branche `docs/specs-etat-final-2026-10`, ~32 commits locaux non poussés).** Étapes closes : 1 `ext/`, 2 miryad 0.1.5, 3 `vanyline-health`, 4 Owner=namespace, 5 auth Owner-SA + `/code-health/*` (code close, harnais workspace ZÉRO), 6 workflows (W0→M1), 7 TUI cli, 8 agents système ; dettes de tests soldées (from_env ×16, one-shot cli ×5, ws/chat.sdd ressynchronisé). Étape 9 `llm-config` `[?]` (aucune spec). Contient la **passe d'arbitrage Sébastien** (liste `[?]` : E1-S8 jeton sandbox en tête) et les leçons de délégation (rapports fantômes, implémenter ET validator, arbre = seule vérité). |
| `.claude/memory/release-alpha-6-9-2026-10-19.md` | **Premier déploiement cluster de l'état final (2026-10-19)** : `alpha.9` = première version testable sur `media-test`. Défauts de frontière entre composants (Dockerfiles, timeout watch kube 4, NetworkPolicy inter-namespaces, port workflow Restate, lien Owner périmé, PUT partiel 422, dockview enterprise), méthode spec→Haiku→batterie, OOM, runbook §8-9. |
| `.claude/memory/F5-vscode-ext-sandboxes.md` | **F5 (close 2026-09-04) — dernière, séquence VS Code terminée.** `TreeView` native `vanyline.resources` (Owners › Projects › Sandboxes, 100 % host, parle au `RpcConnection` en direct — pas de webview, rien à ajouter à `RELAY_WHITELIST`) + 6 commandes `vanyline.{project,sandbox}.{create,delete,stop,start}` + refresh. Logique pure `ext/src/resources.ts` (168 tests), colle vscode `ext/src/panels/resources.ts` (sans test). Risque design n° 1 (`sandboxes/stop|start` RPC câblés ?) **levé sans code** : `handlers.rs` → `set_sandbox_suspended` (`lib/src/k8s.rs:90`) merge-patche déjà `spec.suspended`. **Review Phase 3 : 1 bug bloquant** — `treeView.refresh()` (API inexistante) **hallucinée dans le fichier de tâche `task-01`**, suivie fidèlement par Cadence + commentaire justificatif inventé ; l'arbre ne se rafraîchissait jamais, `attachServer` levait une exception à chaque `ready`. Corrigé en `EventEmitter`/`onDidChangeTreeData`. + 1 mineur (InputBox « branche optionnelle » refusant `''`). 3ᵉ feature `ext/` par Cadence (F3/F4 étaient « 0 bug »), le bug venait de la spec pas du modèle. |

---

## Contexte et philosophie

Projet né de deux tentatives précédentes (kydah-ai, kydah-code) qui ont montré les limites
des environnements LLM contraints en RAM/CPU. Philosophie : les langages interprétés vont
devoir réduire de voilure — Rust est un choix délibéré pour la maîtrise des ressources.
vanyline est une couche d'exécution gérée et K8s-native que plusieurs outils peuvent consommer.

---

## Statut actuel

- **tools-v2** (refonte SLM-friendly de `vanyline-tools`, 8 outils finaux) avance en parallèle.
- **Extension VS Code `vanyline`** — **F1 (2026-08-31), F2 (2026-09-02), F3 et F4
  (2026-09-03), F5 (2026-09-04) closes. Séquence VS Code terminée.** F1→F4 mergées dans
  `main` et poussées ; F5 close en Phase 3 sur sa branche (merge/push à faire).
  F1 : `@vanyline/protocol` + `@vanyline/ui` extraits du frontend (chat + 6 écrans config
  + `ConfigShell`, agnostiques du backend via ports injectés).
  F2 : crate feuille `vanyline-cfgstore` (config extraite de `lib`+`cli`, partageable
  sandbox), `ConfigStore` lecture→lecture/écriture, RPC `config/<domain>/{create,update,
  delete}` + actions test/localTools. Review Phase 3 : 3 bugs corrigés.
  F3 : l'extension elle-même — `ext/` dans le workspace npm, host esbuild + webview
  Vite-Vue (`ChatWindow` de `@vanyline/ui`), provisioning CLI SHA256-vérifié + install
  atomique, jobs CI `ext`, `install:local`, `docs/ext-install.md`. Livrée par Cadence
  sans escalade, 0 bug bloquant en review ; 6 findings mineurs corrigés + fix adjacent
  `chatEventsToUIStream`. e2e code-server : download bloqué en `VNL-EXT-005` (release
  `v0.0.11-alpha.5` antérieure à `checksum: sha256`) → `.sha256` attachés à la main à la
  release, download OK ; checklist chat complète encore à dérouler par le développeur.
  F4 : onglet éditeur `vanyline.config` (panel unique) montant `ConfigShell` + les 6
  écrans, `rpcConfigRepo` pass-through pont→RPC, 1 bundle webview routé par
  `<meta name="vanyline-view">`. 2 ajouts CLI/RPC : `config/skills/get` (seule lecture du
  `body`) + champ additif `source` → badge de couche. `config/changed` diffusé à toutes
  les webviews après tout write → sélecteur d'agent du chat refetch sans reload.
  `RELAY_WHITELIST` 4→31 entrées. Livrée par Cadence sans escalade, 0 bug bloquant —
  2ᵉ propre consécutive ; review : 1 fix code (`App.vue` `agentsUnavailable`), reste noté.
  F5 : `TreeView` native `vanyline.resources` (Owners › Projects › Sandboxes, 100 % host,
  parle au `RpcConnection` en direct — pas de webview) + 6 commandes
  `vanyline.{project,sandbox}.{create,delete,stop,start}` + refresh. Risque design
  `sandboxes/stop|start` levé sans code (le patch `spec.suspended` existait déjà côté
  RPC/`lib`). Review Phase 3 : **1 bug bloquant** — `treeView.refresh()` (API inexistante)
  hallucinée dans le fichier de tâche `task-01` et suivie fidèlement par Cadence → arbre
  jamais rafraîchi ; corrigé en `EventEmitter`/`onDidChangeTreeData`. + 1 mineur. Détail :
  `.claude/memory/F5-vscode-ext-sandboxes.md`.
  Séquence et procédure de reprise : `.claude/memory/vscode-ext-sequence.md`,
  détail par feature : `.claude/memory/F{1,2,3,4,5}-vscode-ext-*.md`.
  Comme le reste de la famille : pas testé sur cluster réel (pas de backend dans l'env
  de dev).
- **Web IDE réellement branché** (2026-08-12) : famille de 7 features
  (`.claude/memory/arrimage-fonctionnel-2026-08.md`) — Explorer/Editor/Terminal
  connectés à une vraie sandbox K8s, CRD Application + Ingress par sandbox côté
  controller, config réelle (`SettingsView`).
- **Navigation et Settings restructurés** (2026-08-14,
  `.claude/memory/frontend-dashboards-nav.md`) : dashboards Projets/Sandboxes (`/`,
  `/p/:project`) sortis des Settings, Settings restant réorganisé et converti en
  modales, champs relationnels (dropdowns) remplaçant le texte libre partout où un
  champ référençait une autre entité. Toutes les features de l'index ci-dessus sont
  terminées et closes ; leurs design docs (`docs/features/*.md`) sont supprimés. Pas
  de design doc formel écrit pour la nouvelle direction (réorientation) pour l'instant.
- **Détection de langages + toolchains automatiques** (2026-08-15,
  `.claude/memory/ws10-language-support.md`) : `vanyline-maint detect` (Rust/JS-TS,
  présence seulement) → `Project.status.languages` → Sandbox monte automatiquement
  les toolchains correspondantes si `spec.toolchains` est vide. Validation sur
  cluster réel pas encore faite (code review + tests unitaires/intégration
  seulement à ce stade).
- **Menus contextuels & affordances d'édition** (2026-08-17,
  `.claude/memory/editing-context-menus.md`) : arbre/éditeur/terminal/onglets
  cliquables droit (clipboard, copie de chemin, CRUD arbre), menu Édition
  Rechercher/Remplacer, icônes de fichier par extension. Branche
  `feat/editing-context-menus` mergée localement dans `main`, pas encore poussée.
  Web IDE toujours pas testé sur cluster réel (idem détection de langages
  ci-dessus).
- **Chat de l'app rendu fonctionnel** (2026-08-18,
  `.claude/memory/chat-app-fonctionnel.md`) : le webchat sort du statut "mock" —
  contexte de conversation (sandbox), tools sandbox réellement câblés, options
  avancées de modèle éditables, composant Nuxt UI Chat (Tailwind CSS désormais une
  dépendance globale du frontend, décision actée). Branche `feat/chat-app-fonctionnel`
  pas encore mergée. Comme les deux features précédentes : pas testé sur cluster réel
  (pas de backend Postgres/K8s dans l'environnement de dev de cette session).
- **Intégration LSP** (2026-08-20, `.claude/memory/lsp-integration.md`) : LSP par
  toolchain dans la sandbox, process unique partagé entre l'éditeur web et le LLM
  (tools MCP `lsp_*`), rename cross-file côté UI, menu contextuel étendu
  (goto-definition/renommer). Branche `feat/lsp-integration` mergée dans `main` et
  poussée. **Suivi same-day** (`fix/lsp-toolchain-images`) : les premiers défauts
  `LSP_IMAGE_RUST`/`LSP_IMAGE_NODE` (= images toolchain génériques, sans LSP dedans)
  se sont révélés non fonctionnels — `rustup component add` en pod échoue
  structurellement (`volumes[].image` toujours read-only côté K8s). Corrigé par deux
  nouvelles images publiées avec le monorepo, LSP baké au build
  (`toolchains/rust/`, `toolchains/node/Dockerfile`, même tag que
  app/sandbox/controller) — `TOOLCHAIN_IMAGE_*` et `LSP_IMAGE_*` pointent désormais
  sur la même image par langage. Toujours pas testé sur cluster réel.
  **Suivi (2026-09-06, `fix/sandbox-rustup-stable-alias` mergé dans `main`)** : même
  classe de piège (read-only du volume toolchain) — un projet avec
  `rust-toolchain.toml` `channel = "stable"` cassait cargo + rust-analyzer en
  sandbox (rustup ne peut pas installer `stable-<host>` absent du volume). Fix :
  symlink relatif `stable-<host>` → toolchain versionnée dans
  `toolchains/rust/Dockerfile` + `test-toolchain.sh` (rejoue read-only non-root du
  pod). Rouge démontré sur cluster 2026-09-04. Ne couvre que `stable` (pas
  `beta`/`nightly`/pin de version). Image rust à rebuild+republier au prochain tag.
- **Git intégration** (2026-08-24, `.claude/memory/git-integration.md`) : statut/diff/
  staging/commit/branches/merge/push depuis l'IDE, provisioning de clé SSH à la
  demande dans le PVC Owner. Branche `feat/git-integration` mergée dans `main` et
  poussée. `fix/cadence-validation-gaps` mergé avant elle — corrige les deux
  trous de configuration trouvés pendant sa review (fmt, mandat d'escalade sécurité
  de Cadence). Toujours pas testé sur cluster réel.
- **Bascule sur miryad-core** (2026-08-27, `.claude/memory/miryad-core-integration.md`) :
  `app` ne réimplémente plus sa propre couche auth/BDD/CRUD — consomme `miryad-core`
  (SeaORM, RBAC générique, `resource_router`). Branche `feat/miryad-core-integration`
  mergée dans `main` et poussée avec `git-integration` (conflits réels résolus sur
  `Cargo.toml`/`sandboxes.rs`/`error.rs`). Deux bugs critiques + un bug de migration
  plus profond trouvés et corrigés en revue Phase 3 malgré des tests tous verts avant
  cette revue — cf. le fichier mémoire pour le détail, ça vaut le détour pour la
  méthode. Toujours pas testé sur cluster réel.
- **Push temps réel des phases de sandbox** (2026-08-29,
  `.claude/memory/sandbox-state-ws.md`) : `GET /api/ws/sandbox-state` (watch
  kube-runtime unique dans `app`, scopé par owner) → hub front singleton →
  `ProjectDashboard` refetch en direct. Branche `feat/sandbox-state-ws` mergée dans
  `main` et poussée. Implémenté par Claude ; review Phase 3 (Claude sur son propre
  code) a trouvé un RBAC `watch` manquant (bloquant en prod), une course sur le
  spawn du watch, un `allow(unwrap_used)` global et zéro test — corrigés avant
  clôture. Même session : `temperature` de `cadence` remis au point de
  fonctionnement de DeepSeek-V4-Flash (0.2 → 1.0), nouvel agent opencode `release`.
  Toujours pas testé sur cluster réel.
- **Interface `lsp_*` orientée boucle agent** (2026-09-05,
  `.claude/memory/lsp-agent-interface.md`) : refonte des tools `lsp_*` (8 tools,
  retrait `lsp_hover`, ajout `lsp_document_symbols`/`lsp_workspace_symbols`/
  `inspect_symbol`/`edit_and_check`), modèle de position par nom de symbole,
  autosave éditeur + frames de push `/ws/fs`. Branche `feat/lsp-agent-interface`
  mergée dans `main` et poussée. Livré par Cadence (3 escalades en session,
  `fmt` lancé). Review Phase 3 : 1 bloquant (`did_change` non conforme →
  `edit_and_check` cas A cassé contre un vrai serveur, CI verte — motif
  `miryad-core`) + 1 mineur, corrigés par Claude avant merge. Codes d'erreur du
  design faux (007/008 déjà pris) → réels `VNL-SBX-LSP-010`/`-011`. Vérifs
  runtime (probe R2, round-trip cas B navigateur, cas A contre vrai
  rust-analyzer/tsserver) encore dues — pas de cluster en dev.

- **Coloration syntaxique éditeur** (2026-09-06,
  `.claude/memory/editor-syntax-highlighting.md`) : `.vue` (`@codemirror/lang-vue`),
  Dockerfile/Containerfile (par nom de base, helper `dockerfileName` partagé
  éditeur+icônes), `.rhai` et `.hbs`/`.handlebars` (modes `StreamLanguage` maison,
  coloration seule). 100 % `frontend/`, aucun LSP/backend/image/détection. Branche
  `feat/editor-syntax-highlighting` mergée dans `main` et poussée. Livré par Cadence
  (`qwen3.8-flash-next`, 3ᵉ feature de ce binôme), review Phase 3 : 0 bug bloquant.

- **LSP Vue — multiplexeur composite** (2026-09-07, `.claude/memory/vue-lsp.md`) :
  LSP `.vue` réel via `LspSession` transformée en multiplexeur (API publique,
  bridge navigateur, client MCP tous inchangés) — Volar v3 hybride, primaire
  `vue-language-server` + aux `tsserver-forward`. `aux` vide ⟹ mono-process
  strictement inchangé. Preset-only côté controller (`node` dérivé d'un projet
  `vue`), marqueur détection `vue`, image node gagne Volar 3.3.11. Branche
  `feat/vue-lsp` mergée dans `main` et poussée. Livré par Cadence (DeepSeek-V4-Flash),
  `fmt` lancé, 4 écarts de cadence tous confirmés OK en review. Review Phase 3 :
  **1 bloquant** — `location` du `@vue/typescript-plugin` sans `usr/local/`
  (chemin faux dans le **fichier de tâche** écrit par Claude → plugin ne charge
  pas → intelligence `<script>` morte, CI verte ; même classe que F5) corrigé par
  Claude. `tsdk` du primaire, capabilities de l'`initialize`, round-trip `.vue`
  réel contre l'image construite : passe cluster (pas de backend en dev, image
  node à rebuild au prochain tag).

- **LSP Dockerfile + hadolint — composite `diagnostics-merge`** (2026-09-07,
  `.claude/memory/docker-lsp.md`) : 2ᵉ consommateur de l'ossature multiplexeur de
  vue-lsp, rôle le plus simple (l'aux ne répond à aucune requête). Toolchain
  `docker` auto-dérivée (marqueur `dockerfile` réel, helper `is_dockerfile_path`
  miroir de `dockerfileName.ts`) : primaire `docker-langserver`, aux
  `vnl-hadolint-lsp` (3ᵉ binaire du crate sandbox) — `hadolint -` sur stdin,
  `didOpen`+`didSave` immédiats / `didChange` 500 ms, cwd hérité pour
  `.hadolint.yaml`, `publishDiagnostics` fusionnées avant cache (`source`
  conservée, pas de dédup v1). Nouvelle porte `aux_answers_requests` : composite
  100 % `diagnostics-merge` ⟹ toutes requêtes (resolve compris) par le chemin
  primaire historique. Image `toolchains/docker/` (hadolint v2.15.1, checksum
  vérifié contre l'upstream). Branche `feat/docker-lsp` mergée dans `main`
  (`--no-ff`) et poussée. Livré par Cadence (DeepSeek-V4-Flash), `fmt` lancé,
  0 escalade, 7 interprétations validées avant Phase 3 (3 = trous du design).
  **Review Phase 3 : 0 bug bloquant — 1ʳᵉ feature composite sans blocker.**
  2 mineurs notés (drift didChange incrémental du wrapper si le primaire
  négocie le sync incrémental ; CRLF cosmétique). Pas testé cluster, image
  docker à rebuild au prochain tag.

- **Support Python — bas en haut** (2026-09-08, `.claude/memory/python-support.md`) :
  toolchain `python` auto-dérivée (`python:3.13-slim-trixie`, marqueur
  `*.py`/`*.pyi`/`pyproject.toml`/`setup.cfg` — pas de helper miroir frontend),
  LSP **composite pyright + ruff** (3ᵉ consommateur de l'ossature multiplexeur,
  rôle `diagnostics-merge` comme docker-lsp), mapping `.py`/`.pyi`, coloration
  (`@codemirror/lang-python` était déjà là). **Activation `.venv/`** pour le
  shell : `venv_overlay(sandbox_root)` (marqueur `pyvenv.cfg` fichier, recalculé
  à chaque spawn, racine seule) → `VIRTUAL_ENV` + `PATH` préfixé, appliqué au
  PTY **et** `execute_command` (nouveau champ `ExecuteCommandOptions.envs`
  **`#[serde(skip)]`** — non injectable par le LLM), pas au LSP (pyright
  auto-découvre). `vnl-ruff-lsp` = 4ᵉ binaire du crate sandbox (clone de
  `vnl-hadolint-lsp`), `ruff check --output-format json -` sur stdin, IDs
  `VNL-SBX-LSP-012`/`-013`. Preset `PYTHONUSERBASE`/`PIP_USER`, cache `pip`
  ajouté aux défauts. Image : `pyright-langserver` en **symlink relatif**
  (`MODULE_NOT_FOUND` sinon — classe `ln -sr` rust), `libatomic1` pour le `node`
  copié, `ruff` 0.16.6 checksum vérifié. Branche `feat/python-support` mergée
  dans `main` (`b7c18bc`, `--no-ff`) et poussée. Livré par **Cadence, 0
  escalade** — découvertes runtime attrapées **pendant l'implémentation via
  smoke tests**, pas en review (contraste vue-lsp/F5). **Review Phase 3 : 0 bug
  bloquant** (2ᵉ feature composite sans blocker). 1 correctif développeur :
  **relayer la severity ruff** (`error`→1…`hint`→4, défaut Warning) — le design
  disait « tout Warning » à tort (ruff 0.16.6 émet `error` sur F401/I001).
  Mineurs notés : overlay PATH du PTY fragile si un rc réassigne `PATH` sans
  `$PATH` (bashrc du pod OK) ; découverte `.venv` par pyright limitée au
  `rootUri` du client. Pas testé cluster, image `toolchains/python` à rebuild au
  prochain tag. Suivi hors feature : `chore/dependabot-coverage`.

**Reste ouvert / pas démarré** (pas "hors scope" par nécessité, juste pas encore
attaqué) :
- Auth kydah-code → sandbox (NetworkPolicy en place, aucun mécanisme applicatif) et
  orchestration MCP par `app` (le relais de ticket WS existe, pas d'appel MCP par `app`
  à la sandbox).
- `vanyline sandbox stop|start` (sous-commande CLI) — champ `suspended` posé côté CRD
  depuis `ws13-sandbox-runtime`, jamais câblé en **sous-commande CLI**. Le chemin **RPC**
  (`sandboxes/stop|start` → `set_sandbox_suspended` → patch `spec.suspended`), lui,
  fonctionne et est consommé par la `TreeView` de l'extension depuis F5 (2026-09-04).
- Tool `validate` (test/lint/format par toolchain détectée, scope original plus
  large de `ws10-language-support`) — jamais démarré, pas de design doc actif.
  `hadolint` (toolchain `docker`) et `ruff` (toolchain `python`, via
  `python-support` — `ruff format`/`ruff check` disponibles) sont désormais sur
  le `PATH` de leur toolchain et prêts pour ce tool le jour où il arrive.
- Workflow/DAG (capacité "ajoutée" par la réorientation du 2026-08-09) — le panneau
  Workflow du shell IDE reste mock. Le panneau Chat, lui, est sorti du statut mock
  (2026-08-18, cf. `.claude/memory/chat-app-fonctionnel.md`) — le webchat n'est plus
  "priorité très basse" en pratique, la feature a été traitée.
- Multi-utilisateur complet, quotas
- Permissions/approbation des tools ; compaction automatique du contexte
- Ouverture aux autres contributeurs

**Déclencheur de convergence** : quand les axes sont assez matures pour s'assembler via le controller.

---

## Équipe et ouverture

- Solo pour l'instant (un seul développeur)
- Un second développeur rejoindra quand les deux axes se rencontreront (stade poc→mvp)
- Pas de définition formelle de MVP — construction incrémentale long terme

---

## Points ouverts (TBD)

- ~~Framework frontend~~ — décidé, révisé le 2026-08-12 : Vite + Vue 3 + `vue-router`
  (abandon de svelte-spa-router — tout `frontend/` réécrit en Vue par `frontend-ui-shell`,
  cf. `docs/architecture.md` section "Frontend — shell IDE Vue")
- ~~Web framework Rust pour app~~ — décidé : axum
- ~~Auth app→sandbox~~ — **corrigé le 2026-08-12** : l'entrée précédente ("SA TokenReview,
  même mécanisme que kydah-code") était fausse — jamais implémenté. Le mécanisme
  réellement construit (`sandbox-ingress-wiring`) : `app` relaie un ticket WS en
  présentant le `id_token` OIDC de l'utilisateur authentifié, pas un compte de service.
  kydah-code ne consomme toujours pas la sandbox (pas démarré, mécanisme d'auth pour ce
  client encore à concevoir).
- ~~Providers LLM~~ — décidé : Ollama/llama.cpp/vllm auto-hébergés dans le cluster ou via un proxy avec API Ollama-compatible. Aucun provider cloud. Endpoint configurable.
- Format des identifiants d'erreur
- Logger projet (app et sandbox)

---

## Méthode de travail (2026-10-21)

- **Branches / `main`** : vanyline est un POC sans déploiement productif ; on travaille et on pousse
  directement sur `main` (pas de branche de feature, pas de PR). Le passage à une gestion saine est
  marqué par la sortie des **deux packages vynil pour Kydah** ; à ce moment-là le droit de push sur
  `main` est retiré et les branches/PR deviennent mécaniques.
- **Refonte UI phase 1** (shell commun, accueil, projet, vue de sandbox mobile, réglages) livrée en
  `v0.0.11-alpha.11` (4 lots implémentés par Haiku, validés et commités un à un). **Phase 2** : IDE à
  trois zones fixes sans dockview, spec à réécrire avant code (`frontend/src/components/ide.sdd`).
  Dette tracée dans les Tasks de `shell.sdd` et `SettingsView.sdd` (vérification navigateur non faite,
  `AccountScreen.vue` aux couleurs en dur).
- **CI `Tests` rouge de longue date** : `runner::tests::timeout_tue_le_groupe` (crate `health`) échoue
  en CI comme en local, ce qui fait tomber « Rust tests », « Coverage » et « ts-rs ». Défaut préexistant
  du crate, indépendant de la release (le workflow `Release` ne dépend pas de `Tests`).

---

## Chantier lymaille (2026-11-12) — où reprendre

Montée miryad-core 0.5 (2026-12-11, `docs/chantier-miryad-0.5.md`) : lot 1 codé sur la branche `feat/miryad-0.5`. Décision du développeur : ouvrir les issues miryad-core, lymaille et vynil-core au fil de l'eau (autorisation permanente), et livrer avec une version de miryad-core qui les corrige toutes (dont la faille #118, bloquante, et #119).

Chantier lymaille au 2026-11-17 (soir) : blocs A à C (app), G4b, H1, H2, E1 à E11 (CLI sur lymaille : hôte, TUI, chat, run, sessions, apply/edit, secret, config check, toolset, sync) et F (lib réduite à `error`/`k8s`/`sandbox_fs`, crates `cfgstore` et `llm-config` retirés) sont faits et commités. EN ATTENTE du développeur : `script` (A : API de constantes dans lymaille, ou B : fonction Rhai `param()` — `cli/src/script.sdd`), joignabilité des sandboxes depuis un poste (`*.svc`, TLS du client fichier — `cli/src/sync/command.sdd`), compaction du contexte (refus explicite aujourd'hui — `cli/src/session_open.sdd`), `AGENTS.md` (mentions `cfgstore` et serveur RPC), `RestartPending` jamais posé par le controller. Specs web RÉDIGÉES (relecture en attente, aucun code) : chat (D1b), configuration (K1, Nuxt UI), tableaux de bord (G3b) + `app/src/api/probes.sdd` ; code à faire : D2/D3, G6/G7 et probes. Reste ensuite : prose historique de `cfgstore` dans quelques specs. Rouge TDD non observé séparément sur `tui/state|view|mod`, `chat`, `sessions_cmd` (lot 2a).

Stack posée : miryad-core **0.4.0** (bump fait le 2026-11-16 : features `lymaille` + `matrix`, `vynil-core` ≥ 0.9.1, lymaille 0.3 ; tickets #70-#83 tous livrés ; contournements retirés le 2026-11-17 : lot 1 catalogue/profil/identifiants H_ (#73-#76), lot 2 `script_grants` des `H_…` par types `G_project`/`G_sandbox` + specs widgets ouvertes aux 3 écrans et à l'annulation (#70/#71), lot 3 OpenAPI par `resource_openapi` (#79), 404/409 (#77), client d'admin Restate (#80), export TS de miryad (#72), filtres/tri de liste (#78) ; reste #81 HA (on reste mono-réplique), #82 `forward_token` (non implémenté, défaut `None`). Défauts amont notés : les dix `Model` lymaille partagent le nom de schéma OpenAPI `Model` ; `Provider.ts`/`provider.ts` et `Toolset.ts`/`toolset.ts` ne diffèrent que par la casse dans l'export TS). Historique : 0.3.1 / lymaille 0.2.1. 0.3.0 ne compile
pas avec `vynil-core` 0.9.1 : viser 0.3.1. Le bump n'exige aucune migration `vanyline_*` (migrations `miryad_lymaille_*` dans le
`Migrator` de miryad-core, table de suivi propre).

Décisions prises avec le développeur : ~~on construit avec ce que livre la stack, sans autre aller-retour vers miryad-core~~
(**abrogée le 2026-11-13** : le développeur corrige miryad-core d'abord, cadrage miryad-core#83 — voir
`.claude/memory/session-2026-11-13-specs-widgets-config-miryad.md`) ; migration **destructive voulue**, aucune production, table propre (migrations d'origine retirées, bases
de test à recréer) ; `app` mono-réplique pour les sessions ; contextes `H_` (Project/Sandbox) : `app` choisit l'agent par
écran (`app/sessions#DEC-6`).

- DSD écrits : `dsd/app/sessions.md`, `dsd/app/dashboards.md`, `dsd/app/widgets.md`, `dsd/app/configuration.md` (ce dernier **non
  commité, à relire**) — domaine `dsd/app.md`. Restent à écrire : `ui-actions`, `artifacts`, `workflows`, `review`, `planning`.
- **Tâches déléguées à Qwen : `docs/chantier-lymaille.md`** (40 tâches, vagues A à G). Qwen ne décide rien : ses questions
  sont des `[?]` dans les `Tasks` des specs concernées. **Première chose à faire à la reprise : relire ces `[?]`** (elles
  guident la suite), puis trancher.
- **Avancement (2026-11-13)** : 22/40 closes — A1-A5, B1-B9, C1-C4, G1/G2/G4/G5 (tableaux de bord côté app : `app/src/dashboards/`, entité + migration `m20261113_000001` — 7ᵉ de chaîne, route `GET /api/dashboards/resolve` — 18ᵉ de `api_router`, 12 ressources router/MCP/openapi, `dashboard-domain.ts` exporté vers @vanyline/protocol). Specs 156, lint 0/0 ;
  app 345 tests verts, workspace ~2244. Migrations app ramassées à 6 (000010, 20261005_00000{1,2,4},
  20261023_00000{1,2}) ; entités restantes 6 ; `AppError` 25 variantes ; l'app ne dépend plus de
  cfgstore ni tools. OpenAPI des ressources lymaille = fragments manuels (ToSchema absent de
  miryad-core 0.3.1 — arbitré ; ticket amont dans `main.sdd` Tasks).
- **Les `[?]` du cœur sont soldés** (2026-11-13) : réponses écrites dans les `.sdd` concernés (lots 1 à 3 de la session, commits
  `9fad06d`, `60a68e2`, `29739c4`). Restent ouverts : 2 `[?]` de `sessions/catalog.sdd` (profil par défaut), `VNL-SBX-002`
  (`error.sdd`), besoins du widget `chat` (`dashboards/registry.sdd`) — détail et suite dans la note de session ci-dessus.
- Limites connues portées par le DSD : événements `Host` non rejoués, horodatage d'historique approximatif, tableaux non
  partagés entre utilisateurs (`dashboards#DEC-4`).
