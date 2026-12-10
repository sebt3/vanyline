# Journal de la nuit du 2026-12-10 — à relire

Périmètre arrêté : DSD et specs seulement, **aucun code**, pour la montée miryad-core 0.5.0, le backend des tableaux de bord,
le chat et la configuration web, les tableaux de bord web, puis des brouillons des Solutions jamais écrites. Un commit par
bloc sur `main`, rien de poussé.

Chaque entrée ci-dessous est un choix pris sans le développeur : **Choix**, pourquoi, comment revenir dessus.

## À trancher (non pris : droits, sécurité, données)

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
