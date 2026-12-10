# Solution Design: Planification SpecDD + DSD dans l'application

**Statut : brouillon du 2026-12-10, non relu. C'est le sujet le moins défini des cinq : ce document sert surtout à poser les
questions.**

## Résumé

La méthode SpecDD + DSD devient une pratique de première classe dans les contextes de projet et de sandbox (`app#FR-10`,
`app#BO-3`) : l'agent la connaît, a l'outillage pour la vérifier, et l'utilisateur voit ce que la planification a produit.

## Ce qui existe déjà

- La méthode, pratiquée sur ce dépôt (`.specdd/`, `dsd/`), avec une CLI (`specdd lint`) distribuée par npm.
- Une exigence côté sandbox : l'outillage SpecDD dans la boîte à outils JS, à version épinglée (`sandbox#FR-6`) ; quelle image,
  quelle version et comment le présenter à l'agent restent ouverts (`sandbox#OI-4`).
- Les toolsets de lymaille portent des **skills** : le moyen naturel de donner la méthode à un agent.

## Périmètre proposé (v1)

Couvert : l'outillage dans la sandbox, la méthode donnée à l'agent, la vérification visible.

Hors périmètre : un éditeur de specs dédié (l'IDE suffit) ; une base de données des exigences ; imposer la méthode à un projet
qui n'en veut pas.

## Exigences proposées

- **FR-1 - MUST:** Une sandbox munie de la toolchain JS dispose de `specdd` à une version épinglée.
    - **Source:** `sandbox#FR-6`
- **FR-2 - MUST:** L'agent d'un projet ou d'une sandbox reçoit la méthode sous forme de skills, sans que le dépôt ait à la
  recopier ; les fichiers du dépôt (`.specdd/bootstrap.project.md`) gardent la priorité pour les règles du projet.
- **FR-3 - MUST:** La méthode n'accorde aucun droit : les skills guident, les toolsets du contexte bornent (`app#BR-3`).
- **FR-4 - SHOULD:** Le résultat de `specdd lint` apparaît dans la santé du code quand le dépôt contient des specs.

## Conception proposée

- **P-1 - `specdd` dans l'image toolchain `node`**, version épinglée.
- **P-2 - Un toolset de catalogue `G_vanyline_specdd`** sans fonction, seulement des skills (méthode SpecDD, méthode DSD),
  ajouté aux contextes de projet et de sandbox.
- **P-3 - Un preset `specdd` dans `vanyline-health`**, actif si le dépôt contient des fichiers `.sdd`.
- **P-4 - Les artefacts** (`app/artifacts`) portent les maquettes et plans de la phase de conception.

## Acceptation

- **AC-1:** Dans un contexte de sandbox, l'agent lance `specdd lint` et lit son résultat (`app#AC-7`).
- **AC-2:** Un dépôt avec une spec invalide voit la santé du code le signaler.

## Questions

- **Q-1 - Qu'attends-tu de cette Solution ?** (a) l'outillage et les skills (`P-1` à `P-3`), **recommandé** : petit, utile
  tout de suite ; (b) en plus, des écrans : arbre des specs, tâches ouvertes, couverture des `FR` par les `Scenario` ; (c) un
  parcours guidé « idée → domaine → Solution → specs » avec ses étapes dans l'interface.
- **Q-2 - D'où viennent les skills ?** (a) copiés dans vanyline et publiés au catalogue, **recommandé**, avec une version ;
  (b) lus dans le dépôt du projet : à jour par projet, mais un dépôt non fiable écrirait les instructions de l'agent.
- **Q-3 - Qui épingle la version de `specdd` ?** L'image toolchain (recommandé) ou le `package.json` du projet quand il en
  déclare une ?
