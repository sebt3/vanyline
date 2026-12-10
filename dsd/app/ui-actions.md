# Solution Design: Actions d'interface pilotées par le LLM

**Statut : arbitrée avec le développeur le 2026-12-10 (`## Décisions`). Le texte complet reste à relire ; rien n'est codé.**


## Résumé

L'agent doit pouvoir amener l'utilisateur à une page et lui présenter un tableau de bord composé pour la conversation
(`app#FR-6`, `app#FR-7`), sans jamais exécuter de code dans l'origine de l'application (`app#BR-5`) ni devenir le seul chemin
vers quoi que ce soit (`app#BR-7`).

## Ce qui existe déjà

- Le transport : `app/src/sessions/events.sdd` définit `HostEvent { kind, payload }` (64 Kio au plus), publié sur le flux de la
  session ; le transport web le transmet tel quel à l'écran.
- miryad-core 0.5.0 fournit les **modules d'hôte** : une fonction Rust de l'application, appelable par un script de l'agent,
  qui reçoit l'identité de l'appelant et la session interactive, et peut y émettre un événement.
- Les tableaux éphémères : `miryad_core::dashboards::validate_ephemeral` les valide (widgets scriptés refusés) et
  `DashboardScreen` a une prop `ephemeral`. Il manque seulement le déclencheur.

## Périmètre

Couvert : les deux actions (naviguer, montrer un tableau éphémère), leur validation côté serveur, leur rendu côté web.

Hors périmètre : toute action qui écrit (créer, supprimer, lancer) : l'agent le fait déjà par ses toolsets ; les artefacts
(`app/artifacts`) ; la CLI.

## Exigences proposées

- **FR-1 - MUST:** L'agent d'une session interactive peut demander l'ouverture d'un écran de l'application, désigné par une
  **destination typée** (accueil, projet, sandbox, vue d'ensemble, run, tableau complémentaire), jamais par une URL.
    - **Source:** `app#FR-6`, `app#BR-5`
- **FR-2 - MUST:** L'agent peut présenter un tableau de bord éphémère, validé par le serveur avant d'être publié ; un refus est
  rendu à l'agent avec son code pour qu'il corrige.
    - **Source:** `app#FR-7`
- **FR-3 - MUST:** Une action ne porte que ce que l'utilisateur a déjà le droit de voir : la destination est vérifiée sous son
  identité ; les widgets d'un tableau éphémère chargent leurs données sous sa session, comme ailleurs.
- **FR-4 - MUST:** Hors session interactive (workflow, script de widget, CLI), l'appel est refusé avec un message explicite.
- **FR-5 - SHOULD:** Une action reste visible dans la conversation (une ligne « a proposé d'ouvrir le projet X »).

## Conception proposée

- **P-1 - Un module d'hôte `ui`** enregistré par `app` : `ui.open(#{ to: "project", project: "web" })` et
  `ui.show_dashboard(#{ title, widgets })`. Il publie les événements `navigate` et `dashboard.show`.
- **P-2 - Un toolset de catalogue `G_vanyline_ui`** qui déclare la dépendance `ui` et enrobe les deux fonctions, ajouté aux
  contextes d'écran comme `G_vanyline_resources` (`app/sessions#DEC-12`). Depuis lymaille 0.4, un module n'est jamais présenté à
  un LLM sans toolset.
- **P-3 - La navigation est immédiate** (`DEC-1`) : à la réception de `navigate`, l'écran change, et la conversation garde une
  ligne « a ouvert le projet X ».
- **P-4 - Le tableau éphémère prend la place du tableau de l'écran** (`DEC-2`), le chat reste, un bouton ramène au tableau de
  l'écran.
- **P-5 - Seul un événement reçu en direct agit :** une action relue dans l'historique n'est jamais rejouée, et un écran avec
  une saisie non enregistrée demande confirmation avant de partir.

## Sécurité

La destination est une énumération fermée : aucun lien arbitraire ne peut être fabriqué par un contenu lu par l'agent
(injection de prompt). Le tableau éphémère est déclaratif et validé par la même grammaire que les tableaux stockés ; les widgets
`markdown` et `mermaid` n'interprètent pas de HTML.

## Acceptation

- **AC-1:** Sur demande, l'agent ouvre un projet : l'écran change sans clic. Un projet d'autrui est refusé à l'agent.
- **AC-4:** Recharger une conversation qui contient une navigation ne déplace pas l'utilisateur.
- **AC-2:** L'agent montre un tableau avec un diagramme et du markdown ; au rechargement, il a disparu.
- **AC-3:** Un tableau éphémère portant un widget scripté est refusé avec un code `MRD-DASHBOARDS-009`.

## Décisions

- **DEC-1 - Navigation immédiate** (développeur, 2026-12-10). Écartés : bouton proposé (recommandé), réglage par utilisateur.
  Conséquence : un contenu piégé lu par l'agent peut changer l'écran affiché, mais seulement vers une destination typée que
  l'utilisateur a le droit de voir (`FR-1`, `FR-3`).
- **DEC-2 - Le tableau éphémère remplace le tableau de l'écran** (développeur, 2026-12-10).
- **DEC-3 - Les sessions de configuration ont les deux actions** (développeur, 2026-12-10).
