# Solution Design: Artefacts de planification

**Statut : brouillon du 2026-12-10, non relu. Rien ici n'est décidé ; les propositions (`P-n`) attendent les réponses aux
questions (`Q-n`).**

## Résumé

Un projet porte des **groupes d'artefacts** : des pages HTML de planification (maquettes, plans, schémas) produites en
conversation, que l'utilisateur parcourt, ouvre et zoome (`app#BO-3`, `app#FR-8`). Un artefact est un contenu écrit par un LLM :
il s'affiche **isolé** de l'application (`app#BR-5`, `app#AC-4`).

## Ce qui existe déjà

Rien : ni modèle, ni route, ni écran.

## Périmètre

Couvert : le modèle (groupe, artefact, versions), l'écriture par l'agent et par l'utilisateur, la liste, l'affichage isolé et le
zoom.

Hors périmètre : l'édition visuelle à deux (`app#FR-9`, voir `Q-4`) ; le partage hors de l'application ; les fichiers binaires.

## Exigences proposées

- **FR-1 - MUST:** Un projet a des groupes d'artefacts nommés ; un groupe contient des artefacts (titre, contenu HTML autonome,
  date).
    - **Source:** `app#FR-8`
- **FR-2 - MUST:** L'utilisateur parcourt les groupes d'un projet, ouvre un artefact, le zoome et le met en plein écran, sans
  agent (`app#BR-7`).
- **FR-3 - MUST:** L'agent d'un contexte de projet ou de sandbox crée et met à jour les artefacts de ce projet.
- **FR-4 - MUST:** Un artefact s'affiche sans pouvoir lire le cookie, appeler l'API, naviguer la page de l'application ni
  charger de ressource réseau.
    - **Source:** `app#BR-5`, `app#AC-4`
- **FR-5 - MUST:** La taille d'un artefact et le nombre d'artefacts par projet sont bornés (valeurs : `TBD`, proposition
  1 Mio et 200).
- **FR-6 - SHOULD:** Les versions précédentes d'un artefact restent consultables (proposition : les dix dernières).

## Conception proposée

- **P-1 - Stockés dans la base de l'application**, comme les tableaux (`app#DEC-8`) : deux ressources propriétaires
  (`artifact-groups`, `artifacts`), exposées en REST et MCP par miryad-core.
- **P-2 - Affichage dans un `iframe sandbox="allow-scripts"` alimenté par `srcdoc`**, sans `allow-same-origin` : le document a
  une origine opaque. Une CSP injectée en tête (`default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline';
  img-src data:`) interdit tout accès réseau.
- **P-3 - L'agent écrit par un toolset** (`G_vanyline_artifacts`) sur le module `resources`, une fois les deux ressources
  enregistrées pour les scripts.
- **P-4 - Un widget `artifacts`** liste les groupes dans le tableau de projet ; une route `/p/:projet/a/:id` affiche un artefact.

## Sécurité

`P-2` est le point à relire avec attention : `allow-scripts` **et** `allow-same-origin` ensemble annuleraient l'isolation. Un
test doit prouver que le script d'un artefact ne lit ni `document.cookie` ni `parent`, et qu'une requête réseau échoue.

## Acceptation

- **AC-1:** Un artefact contenant du script s'affiche ; le script ne lit pas le cookie et n'atteint pas l'API (`app#AC-4`).
- **AC-2:** L'utilisateur parcourt les groupes d'un projet et zoome sur un artefact.
- **AC-3:** L'agent d'un projet crée un artefact que l'utilisateur retrouve après rechargement.

## Questions

- **Q-1 - En base ou dans le dépôt du projet ?** (a) en base, **recommandé** : visible sans sandbox démarrée, cohérent avec les
  tableaux ; (b) dans le dépôt (`docs/artifacts/`) : versionné et relu en MR, mais illisible sans sandbox et pollue l'historique.
- **Q-2 - Du JavaScript dans les artefacts ?** (a) oui, isolé (`P-2`), **recommandé** : une maquette cliquable a de la valeur ;
  (b) HTML et CSS seuls : surface bien plus petite, maquettes inertes.
- **Q-3 - Origine séparée ?** `srcdoc` opaque suffit à mon avis. Une origine dédiée (sous-domaine) ajoute une barrière mais un
  Ingress et un certificat de plus.
- **Q-4 - Le schéma manipulé à deux (`app#FR-9`, `app#OI-3`) :** je propose de ne pas le traiter en v1, un artefact Mermaid
  régénéré à la demande couvrant l'échange. D'accord ?
