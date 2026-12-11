// Toolset de la sandbox (contrat : `lib/src/sandbox_toolset.sdd`).
//
// Une fonction `fn` par outil du `tools/list` du serveur MCP de la sandbox :
// chaque fonction prend une seule map, la transmet sans transformation à la
// fonction de même nom de la dépendance `sandbox`, et rend sa valeur telle
// quelle. La sandbox valide les champs ; rien n'est ajouté, rien n'est filtré
// ici. Les commentaires `///` portent ce que le LLM doit savoir : la ligne
// d'usage `Usage: ` en PREMIÈRE position (lymaille ne reconnaît le préfixe
// que sur la première ligne rendue), puis le champ requis et les champs
// optionnels — le schéma d'entrée du serveur MCP ne traverse plus l'enrobage.

import "sandbox" as sandbox;

/// Usage: read_file(#{path: "src/main.rs"})
/// Lit un fichier de la sandbox, rendu en lignes numérotées.
/// Champ requis : `path` (chemin du fichier). Optionnels : `offset`
/// (première ligne, 0_based, défaut 0), `limit` (nombre de lignes, défaut 200).
fn read_file(args) {
    sandbox::read_file(args)
}

/// Usage: write_file(#{path: "src/foo.rs", content: "fn main() {}"})
/// Écrit le contenu dans un fichier de la sandbox, en créant les répertoires
/// parents si besoin. Champs requis : `path`, `content`.
fn write_file(args) {
    sandbox::write_file(args)
}

/// Usage: edit_file(#{path: "src/foo.rs", old_string: "foo", new_string: "bar"})
/// Remplace un texte exact dans un fichier de la sandbox. Champs requis :
/// `path`, `old_string`, `new_string`. Optionnel : `replace_all` (boolean,
/// défaut false — sinon l'échec si `old_string` est absent ou présent
/// plusieurs fois).
fn edit_file(args) {
    sandbox::edit_file(args)
}

/// Usage: delete_file(#{path: "src/old.rs"})
/// Supprime un fichier ou un répertoire vide de la sandbox. Champ requis :
/// `path`.
fn delete_file(args) {
    sandbox::delete_file(args)
}

/// Usage: list_directory(#{path: "src"})
/// Liste un répertoire de la sandbox sous forme d'arborescence compacte.
/// Champ requis : `path`. Optionnel : `depth` (niveaux descendus, défaut 1).
fn list_directory(args) {
    sandbox::list_directory(args)
}

/// Usage: find_files(#{pattern: "**/*.rs"})
/// Cherche des fichiers de la sandbox par motif glob. Champ requis : `pattern`
/// (ex. `**/*.rs`). Optionnel : `path` (répertoire racine, défaut le
/// répertoire courant).
fn find_files(args) {
    sandbox::find_files(args)
}

/// Usage: search(#{pattern: "fn \\w+"})
/// Cherche dans le contenu des fichiers de la sandbox par expression
/// régulière. Champ requis : `pattern`. Optionnels : `path` (répertoire
/// racine), `glob` (restreint aux fichiers y correspondant).
fn search(args) {
    sandbox::search(args)
}

/// Usage: execute_command(#{command: "cargo test"})
/// Exécute une commande shell dans la sandbox et capture sa sortie. Champ
/// requis : `command`. Optionnels : `timeout_secs` (défaut 30, 0 = pas de
/// timeout), `cwd` (répertoire de travail).
fn execute_command(args) {
    sandbox::execute_command(args)
}

/// Usage: lsp_diagnostics(#{path: "src/main.rs"})
/// Diagnostics (erreurs/avertissements) d'un fichier via le serveur LSP de la
/// sandbox. Champ requis : `path`. Cibles : `.rs`, `.ts`/`.tsx`/`.js`/`.vue`
/// (node), Dockerfile/Containerfile (docker) ; autre extension : erreur
/// VNL-SBX-LSP-006.
fn lsp_diagnostics(args) {
    sandbox::lsp_diagnostics(args)
}

/// Usage: lsp_definition(#{path: "src/main.rs", line: 3, symbol: "main"})
/// Va à la définition du symbole à une position, avec la signature/doc du
/// même point quand elle existe. Champs requis : `path`, `line` (1_based,
/// comme `read_file`). Optionnels : `symbol` (nom du symbole sur la ligne,
/// recommandé), `character` (colonne 1_based, ignoré si `symbol` est posé).
/// Cibles LSP : voir `lsp_diagnostics`.
fn lsp_definition(args) {
    sandbox::lsp_definition(args)
}

/// Usage: lsp_references(#{path: "src/main.rs", line: 3, symbol: "main"})
/// Toutes les références du symbole à une position, groupées par fichier sous
/// leur symbole englobant. Champs requis : `path`, `line` (1_based).
/// Optionnels : `symbol` (recommandé), `character` (ignoré si `symbol` est
/// posé). Cibles LSP : voir `lsp_diagnostics`.
fn lsp_references(args) {
    sandbox::lsp_references(args)
}

/// Usage: lsp_rename(#{path: "src/main.rs", line: 3, new_name: "principal"})
/// Renomme un symbole à une position via le serveur LSP. Champs requis :
/// `path`, `line` (1_based), `new_name`. Optionnels : `symbol`
/// (recommandé), `character` (ignoré si `symbol` est posé), `preview`
/// (boolean, défaut false : la liste des sites est calculée sans rien
/// modifier). Cibles LSP : voir `lsp_diagnostics`.
fn lsp_rename(args) {
    sandbox::lsp_rename(args)
}

/// Usage: lsp_document_symbols(#{path: "src/main.rs"})
/// Plan (symboles : fonctions, structs, …) d'un fichier avec kinds, signatures
/// et numéros de ligne. Champ requis : `path`. Cibles LSP : voir
/// `lsp_diagnostics`.
fn lsp_document_symbols(args) {
    sandbox::lsp_document_symbols(args)
}

/// Usage: lsp_workspace_symbols(#{query: "parse"})
/// Recherche des symboles par nom dans tout l'espace de travail, classés par
/// pertinence. Champ requis : `query`. Optionnel : `path` (indice de
/// toolchain uniquement — le fichier n'est pas lu). Toolchains : rust, node.
fn lsp_workspace_symbols(args) {
    sandbox::lsp_workspace_symbols(args)
}

/// Usage: inspect_symbol(#{path: "src/main.rs", line: 3, symbol: "main"})
/// Vue d'ensemble d'un symbole en un appel : signature/doc (hover), définitions
/// et références groupées par fichier. Champs requis : `path`, `line`
/// (1_based). Optionnels : `symbol` (recommandé), `character`. À préférer à
/// `lsp_definition` + `lsp_references` enchaînés. Cibles LSP : voir
/// `lsp_diagnostics`.
fn inspect_symbol(args) {
    sandbox::inspect_symbol(args)
}

/// Usage: edit_and_check(#{path: "src/main.rs", mode: "write", content: "fn main() {}"})
/// Applique une édition d'un fichier et rend la DIFF des diagnostics LSP
/// qu'elle cause (apparus, disparus, inchangés). Champs requis : `path`,
/// `mode` (`"write"` = contenu complet, `"edit"` = remplacement de texte).
/// `content` requis en mode `write` ; `old_string`/`new_string` en mode
/// `edit` ; `replace_all` optionnel. Un éditeur navigateur lent peut rendre
/// VNL-SBX-LSP-011 (édition appliquée, analyse en attente — sans erreur).
fn edit_and_check(args) {
    sandbox::edit_and_check(args)
}

/// Usage: code_health(#{detail: "summary"})
/// Lit l'état de santé du code du pod (toujours disponible, calculé en
/// arrière-plan — cet outil ne déclenche jamais de calcul). Optionnels :
/// `detail` (`"summary"` défaut, `"issues"`, `"coverage"`), `path` (filtre de
/// préfixe sur les chemins), `limit` (max de fichiers rendus en `issues`/
/// `coverage`, défaut et plafond 200).
fn code_health(args) {
    sandbox::code_health(args)
}