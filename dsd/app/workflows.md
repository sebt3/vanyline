# Solution Design: Workflows de projet et de sandbox

**Statut : brouillon du 2026-12-10, non relu. La section « existant » est un constat sur les specs ; les propositions (`P-n`)
attendent les réponses aux questions (`Q-n`).**

## Résumé

vanyline enrichit le moteur de workflow de miryad-core (hors périmètre ici) de ce qui est propre au code : des workflows de
**portée projet ou sandbox**, des étapes qui s'exécutent **dans la sandbox** (`shell`, `gate` de santé du code), un éditeur, un
index des runs et des widgets.

## Ce qui existe déjà (constat)

- `app/src/workflow/` : endpoint Restate embarqué, matérialisation du DAG d'un run avec son contexte (`_run`), validation de la
  portée avant tout lancement, statut lu dans Restate et jamais copié en base.
- Kinds `agent`, `rhai`, `shell`, `gate` ; `shell` et `gate` réservés à la portée sandbox. `subworkflow` est refusé dans les
  deux portées (décision du 2026-10-14).
- Web : liste, éditeur, dialogue de lancement, liste et détail des runs
  (`frontend/src/components/workflows/workflows.sdd`) ; widgets `workflows` et `runs` spécifiés (`app/dashboards`).
- La sandbox exécute les scripts durables (`/jobs`, `dsd/sandbox/jobs.md`).

Cette Solution manque surtout pour **fixer par écrit** ce qui est construit, et décider ce qu'on prend des nouveautés amont.

## Périmètre

Couvert : les exigences propres à vanyline ci-dessus et l'adoption éventuelle de fonctions de miryad-core 0.5.0.

Hors périmètre : le moteur (interpréteur, dispatcher, durabilité), domaine `workflow` de miryad-core.

## Exigences (reprises de l'existant)

- **FR-1 - MUST:** Un projet définit des workflows de portée projet ou sandbox ; une étape qui a besoin d'une sandbox n'est
  acceptée que dans la portée sandbox, et le refus a lieu avant tout lancement.
- **FR-2 - MUST:** Un run s'exécute avec l'identité de son déclencheur ; les étapes sandbox passent par le jeton de l'Owner,
  jamais exposé au navigateur ni écrit dans un journal.
- **FR-3 - MUST:** Les runs d'un projet sont listés (déclencheur, état, durée), consultables étape par étape et annulables.
- **FR-4 - MUST:** Une porte de santé fait échouer le run quand la sandbox ne passe pas ses vérifications, avec le rapport.
- **FR-5 - MUST:** Un workflow privilégié qui lit un workspace écrit par un contexte de moindre confiance ne lui donne pas
  plus de droits (`sandbox#OI-3`, règle **à écrire**).

## Nouveautés amont disponibles (non adoptées)

miryad-core 0.5.0 apporte notamment : déclencheurs sur événements et planification périodique, notifications, étapes
`matrix` et `subworkflow`.

## Propositions

- **P-1 - Documenter d'abord, étendre ensuite :** faire relire les `FR` ci-dessus, sans nouveau code.
- **P-2 - Premier ajout : le déclenchement périodique** d'un workflow de projet (rejouer la porte de santé chaque nuit).
- **P-3 - Les runs lancés par un agent** restent marqués comme tels (déjà le cas : `ui`/`agent`/`api`).

## Questions

- **Q-1 - Quelle nouveauté amont d'abord ?** (a) périodique, **recommandé** : utile tout de suite, aucune surface externe ;
  (b) déclencheurs sur événements de la forge (push, MR) : le plus intéressant, mais ouvre une entrée réseau et pose la question
  de l'identité du run ; (c) notifications de fin de run ; (d) rien pour l'instant.
- **Q-2 - Sous quelle identité tourne un run déclenché sans utilisateur présent ?** À trancher avant (a) comme (b) : c'est une
  question de droits. Proposition de départ : celle du propriétaire du workflow, refusée s'il a perdu son lien avec l'Owner.
- **Q-3 - Rouvre-t-on `subworkflow` ?** Recommandation : non, pas de besoin constaté.
