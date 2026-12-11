// Toolset `G_vanyline_resources` (`./toolsets.sdd`) : une fonction par fonction du
// module `resources` de miryad-core, mêmes noms et mêmes arités, arguments transmis
// sans transformation. `search` n'est pas exposée (feature `embedding` non activée).

import "resources" as r;

/// Décrit les ressources de l'application que les agents peuvent lire.
fn describe() {
    r::describe()
}

/// Liste les `ressource` dont le nom correspond au `filtre` (chaîne vide : toutes).
fn list(ressource, filtre) {
    r::list(ressource, filtre)
}

/// Liste paginée des `ressource` : `page` et `par_page` entiers, `filtre` chaîne vide
/// pour toutes.
fn list(ressource, filtre, page, par_page) {
    r::list(ressource, filtre, page, par_page)
}

/// Relit la `ressource` d'identifiant `id`.
fn get(ressource, id) {
    r::get(ressource, id)
}

/// Crée une `ressource` depuis le corps `body` (map).
fn create(ressource, body) {
    r::create(ressource, body)
}

/// Met à jour la `ressource` d'identifiant `id` depuis le corps `body` (map).
fn update(ressource, id, body) {
    r::update(ressource, id, body)
}

/// Supprime la `ressource` d'identifiant `id`.
fn delete(ressource, id) {
    r::delete(ressource, id)
}