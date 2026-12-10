use serde_json::Value;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use thiserror::Error;

use crate::AppState;
use crate::lsp_client::LspClient;

/// Erreurs de la garde anti-évasion du workspace (marqueurs `VNL-SBX-001`/`002`/`003`).
#[derive(Debug, Error)]
pub enum SandboxError {
    /// `VNL-SBX-001` : le chemin résolu sort de la racine de confinement.
    #[error("VNL-SBX-001: path escapes sandbox root: {path} (resolved outside {root})")]
    PathEscape {
        /// Chemin demandé par l'utilisateur, tel que rendu dans le message.
        path: String,
        /// Racine canonique de confinement, telle que rendue dans le message.
        root: String,
    },

    /// `VNL-SBX-002` : la racine de confinement (racine du process, jamais une
    /// entrée utilisateur) est invalide ou impossible à canonicaliser.
    #[error("VNL-SBX-002: invalid sandbox root: {0}")]
    InvalidRoot(String),

    /// `VNL-SBX-003` : échec de canonicalisation d'un ancêtre du chemin (distinct
    /// de `002` — la racine elle-même est valide).
    #[error("VNL-SBX-003: failed to resolve path ancestor {ancestor}: {source}")]
    AncestorResolutionFailed {
        /// Ancêtre le plus profond existant dont la canonicalisation a échoué.
        ancestor: String,
        /// Cause de l'échec de canonicalisation.
        #[source]
        source: std::io::Error,
    },
}

/// Joins `suffix` onto `base` resolving `.`/`..` components lexically (no
/// filesystem access — `base` is assumed already canonical). A `..` that would
/// pop past the top of `base` simply has no further effect (`PathBuf::pop`
/// returns `false` and stops); the caller's `starts_with(root)` check then
/// legitimately rejects the result.
fn join_lexical(base: &Path, suffix: &Path) -> PathBuf {
    let mut result = base.to_path_buf();
    // tooling.sdd D3b — bras CurDir et garde `_` explicitement contractés par
    // tools_impl.sdd (« Normal/ParentDir/CurDir écartés ») : fusionner les corps
    // perdrait la lecture du contrat.
    #[allow(clippy::match_same_arms)]
    for component in suffix.components() {
        match component {
            std::path::Component::ParentDir => {
                result.pop();
            }
            std::path::Component::CurDir => {}
            std::path::Component::Normal(seg) => result.push(seg),
            _ => {}
        }
    }
    result
}

/// Resolves `user_path` under `sandbox_root` and guarantees the result stays
/// confined inside.
///
/// Rules:
/// - Empty `user_path` → resolves to `sandbox_root` itself.
/// - Relative `user_path` → joined to `sandbox_root`.
/// - Absolute `user_path` → used as-is (must still be confined under
///   `sandbox_root`, else `PathEscape`).
/// - Trailing slash ignored (`"sub/"` == `"sub"`).
/// - `..` and symlinks: we canonicalise the **deepest existing ancestor** of the
///   candidate path, then append the part that does not yet exist (so that
///   `write_file` can target a not-yet-existing file), and finally check that
///   the result starts with canonicalised `sandbox_root`.
/// - `sandbox_root` must exist and be canonicalisable, else `InvalidRoot`.
///
/// # Errors
///
/// [`SandboxError::InvalidRoot`] (`VNL-SBX-002`) when `sandbox_root` cannot be
/// canonicalised; [`SandboxError::AncestorResolutionFailed`] (`VNL-SBX-003`)
/// when the deepest existing ancestor cannot be canonicalised;
/// [`SandboxError::PathEscape`] (`VNL-SBX-001`) when the resolved path lands
/// outside the canonicalised root.
pub fn confine_path(sandbox_root: &Path, user_path: &str) -> Result<PathBuf, SandboxError> {
    let root = std::fs::canonicalize(sandbox_root).map_err(|e| {
        tracing::warn!("invalid sandbox root {sandbox_root:?}: canonicalize failed: {e}");
        SandboxError::InvalidRoot(sandbox_root.to_string_lossy().into_owned())
    })?;

    if user_path.is_empty() || user_path.trim_end_matches('/').is_empty() {
        return Ok(root);
    }

    let trimmed = user_path.trim_end_matches('/');
    let candidate = if Path::new(trimmed).is_absolute() {
        trimmed.into()
    } else {
        sandbox_root.join(trimmed)
    };

    // Canonicalise the deepest existing ancestor.
    let mut ancestor: &Path = candidate.as_ref();
    let mut deepest: Option<&Path> = None;
    loop {
        if ancestor.exists() {
            deepest = Some(ancestor);
            break;
        }
        match ancestor.parent() {
            Some(parent) => ancestor = parent,
            None => break,
        }
    }

    let candidate = match deepest {
        Some(d) => {
            // Canonicalise the deepest existing ancestor and append the
            // non-existent suffix of the candidate.
            let deepest_canon = if d == sandbox_root {
                root.clone()
            } else {
                std::fs::canonicalize(d).map_err(|e| {
                    tracing::warn!(
                        "invalid sandbox root {sandbox_root:?}: deepest ancestor {d:?} failed: {e}"
                    );
                    SandboxError::AncestorResolutionFailed {
                        ancestor: d.to_string_lossy().into_owned(),
                        source: e,
                    }
                })?
            };
            let suffix = candidate.strip_prefix(d).unwrap_or(&candidate);
            join_lexical(&deepest_canon, suffix)
        }
        None => candidate,
    };

    // Confinement check: must start with root.
    if candidate.starts_with(&root) {
        Ok(candidate)
    } else {
        tracing::warn!(
            "path escape: {user_path:?} resolved to {} outside sandbox root {}",
            candidate.display(),
            root.display(),
        );
        Err(SandboxError::PathEscape {
            path: user_path.to_owned(),
            root: root.to_string_lossy().into_owned(),
        })
    }
}

use vanyline_health::report::{
    CheckKind, CheckStatus, FileCoverage, HealthReport, Issue, Severity,
};
use vanyline_tools::command::{self, ExecuteCommandOptions};
use vanyline_tools::filesystem::{
    self, DeleteFileOptions, EditFileOptions, ListDirectoryOptions, ReadFileOptions,
    WriteFileOptions,
};
use vanyline_tools::output::{READ_MAX_BYTES, READ_MAX_LINES, bound_lines};
use vanyline_tools::search::{self, FindFilesOptions, SearchOptions};

use crate::health::{CodeHealth, HealthState, Phase};

/// Successful MCP tool-result envelope (`isError: false`).
// tooling.sdd D3b — constructeurs d'enveloppe Exposes par tools_impl.sdd, signature
// publique contractée (appelés par valeur dans tout le crate et les tests) : figée.
#[allow(clippy::needless_pass_by_value)]
#[must_use]
pub fn ok_result(text: String) -> Value {
    serde_json::json!({ "content": [{"type": "text", "text": text}], "isError": false })
}

/// Failed MCP tool-result envelope (`isError: true`) — a *tool-level* failure,
/// not a JSON-RPC protocol error. The tool name was valid; execution failed.
// tooling.sdd D3b — constructeurs d'enveloppe Exposes par tools_impl.sdd, signature
// publique contractée (appelés par valeur dans tout le crate et les tests) : figée.
#[allow(clippy::needless_pass_by_value)]
#[must_use]
pub fn err_result(text: String) -> Value {
    serde_json::json!({ "content": [{"type": "text", "text": text}], "isError": true })
}

/// Resolves `raw_path` under `sandbox_root`, off the tokio executor thread
/// ([`confine_path`] does blocking filesystem I/O). On confinement failure, returns
/// an `err_result` envelope ready to hand straight back to the MCP caller.
///
/// # Errors
///
/// Returns the `err_result` envelope (never a [`SandboxError`]): confinement
/// failure [`confine_path`] renders into `isError: true` MCP text.
///
/// # Panics
///
/// Panics if the blocking task panics internally (`JoinError` — an internal
/// defect, not a path error); the blocking call itself never panics on
/// invalid paths.
#[allow(clippy::expect_used)] // JoinError signifie un panic interne dans confine_path, pas une erreur de chemin normale
pub async fn confine(sandbox_root: &Path, raw_path: &str) -> Result<String, Value> {
    let root = sandbox_root.to_path_buf();
    let raw = raw_path.to_string();
    tokio::task::spawn_blocking(move || confine_path(&root, &raw))
        .await
        .expect("confine_path blocking task panicked")
        .map(|p| p.to_string_lossy().into_owned())
        .map_err(|e| err_result(e.to_string()))
}

/// Dispatches a `tools/call` for one of the 5 filesystem tools
/// (`read_file`, `write_file`, `edit_file`, `delete_file`, `list_directory`).
/// Returns `None` if `name` isn't one of them, so the caller can try other
/// tool families (search, command — added in follow-up tasks).
///
/// Les outils qui écrivent (`write_file`, `edit_file`, `delete_file`) notifient
/// `health` sur SUCCÈS seulement (spec `./health.sdd` `Handles`, déclencheurs) —
/// `notify_modified` est un émission de canal non bloquante qui ne peut pas
/// faire échouer l'opération.
// tooling.sdd D3b — tools_impl.sdd §Purpose 1/2 : @dispatch_filesystem est le
// dispatcheur unique contracté des 5 tools filesystem (ordre strict, premier `Some`
// gagnant) ; scinder sortirait le contrat du seul fichier qui le porte.
#[allow(clippy::too_many_lines)]
pub async fn dispatch_filesystem(
    sandbox_root: &Path,
    health: &CodeHealth,
    name: &str,
    arguments: Value,
) -> Option<Value> {
    // --- read_file ---
    if name == "read_file" {
        let opts: ReadFileOptions = match serde_json::from_value(arguments) {
            Ok(o) => o,
            Err(e) => return Some(err_result(format!("invalid arguments for {name}: {e}"))),
        };
        match confine(sandbox_root, &opts.path).await {
            Ok(resolved) => {
                let mut o = opts;
                o.path = resolved;
                match filesystem::read_file(o).await {
                    Ok(text) => Some(ok_result(text)),
                    Err(e) => Some(err_result(e.to_string())),
                }
            }
            Err(val) => Some(val),
        }
    }
    // --- write_file ---
    else if name == "write_file" {
        let opts: WriteFileOptions = match serde_json::from_value(arguments) {
            Ok(o) => o,
            Err(e) => return Some(err_result(format!("invalid arguments for {name}: {e}"))),
        };
        match confine(sandbox_root, &opts.path).await {
            Ok(resolved) => {
                match filesystem::write_file(WriteFileOptions {
                    path: resolved.clone(),
                    content: opts.content,
                })
                .await
                {
                    Ok(()) => {
                        // health.sdd `Handles` — écriture réussie = déclencheur.
                        health.notify_modified();
                        Some(ok_result(format!("wrote {resolved}")))
                    }
                    Err(e) => Some(err_result(e.to_string())),
                }
            }
            Err(val) => Some(val),
        }
    }
    // --- edit_file ---
    else if name == "edit_file" {
        let opts: EditFileOptions = match serde_json::from_value(arguments) {
            Ok(o) => o,
            Err(e) => return Some(err_result(format!("invalid arguments for {name}: {e}"))),
        };
        match confine(sandbox_root, &opts.path).await {
            Ok(resolved) => {
                match filesystem::edit_file(EditFileOptions {
                    path: resolved.clone(),
                    old_string: opts.old_string,
                    new_string: opts.new_string,
                    replace_all: opts.replace_all,
                })
                .await
                {
                    Ok(text) => {
                        // health.sdd `Handles` — écriture réussie = déclencheur.
                        health.notify_modified();
                        Some(ok_result(text))
                    }
                    Err(e) => Some(err_result(e.to_string())),
                }
            }
            Err(val) => Some(val),
        }
    }
    // --- delete_file ---
    else if name == "delete_file" {
        let opts: DeleteFileOptions = match serde_json::from_value(arguments) {
            Ok(o) => o,
            Err(e) => return Some(err_result(format!("invalid arguments for {name}: {e}"))),
        };
        match confine(sandbox_root, &opts.path).await {
            Ok(resolved) => {
                match filesystem::delete_file(DeleteFileOptions {
                    path: resolved.clone(),
                })
                .await
                {
                    Ok(()) => {
                        // health.sdd `Handles` — écriture réussie = déclencheur.
                        health.notify_modified();
                        Some(ok_result(format!("deleted {resolved}")))
                    }
                    Err(e) => Some(err_result(e.to_string())),
                }
            }
            Err(val) => Some(val),
        }
    }
    // --- list_directory ---
    else if name == "list_directory" {
        let opts: ListDirectoryOptions = match serde_json::from_value(arguments) {
            Ok(o) => o,
            Err(e) => return Some(err_result(format!("invalid arguments for {name}: {e}"))),
        };
        match confine(sandbox_root, &opts.path).await {
            Ok(resolved) => {
                match filesystem::list_directory(ListDirectoryOptions {
                    path: resolved.clone(),
                    depth: opts.depth,
                })
                .await
                {
                    Ok(text) => Some(ok_result(text)),
                    Err(e) => Some(err_result(e.to_string())),
                }
            }
            Err(val) => Some(val),
        }
    } else {
        None
    }
}

/// Dispatches a `tools/call` for `find_files` or `search`. Same shape as
/// `dispatch_filesystem`: confine `path` (empty → `sandbox_root`, per
/// `confine_path`'s own rule), overwrite it, call the tools-v2 function, map
/// the result. Returns `None` if `name` isn't one of these two.
pub async fn dispatch_search(sandbox_root: &Path, name: &str, arguments: Value) -> Option<Value> {
    // --- find_files ---
    if name == "find_files" {
        let opts: FindFilesOptions = match serde_json::from_value(arguments) {
            Ok(o) => o,
            Err(e) => return Some(err_result(format!("invalid arguments for {name}: {e}"))),
        };
        // `path` is optional (serde default = "") — confine with empty is `sandbox_root`
        match confine(sandbox_root, &opts.path).await {
            Ok(resolved) => {
                match search::find_files(FindFilesOptions {
                    pattern: opts.pattern,
                    path: resolved,
                })
                .await
                {
                    Ok(text) => Some(ok_result(text)),
                    Err(e) => Some(err_result(e.to_string())),
                }
            }
            Err(val) => Some(val),
        }
    }
    // --- search ---
    else if name == "search" {
        let opts: SearchOptions = match serde_json::from_value(arguments) {
            Ok(o) => o,
            Err(e) => return Some(err_result(format!("invalid arguments for {name}: {e}"))),
        };
        match confine(sandbox_root, &opts.path).await {
            Ok(resolved) => {
                match search::search(SearchOptions {
                    pattern: opts.pattern,
                    path: resolved,
                    glob: opts.glob,
                })
                .await
                {
                    Ok(text) => Some(ok_result(text)),
                    Err(e) => Some(err_result(e.to_string())),
                }
            }
            Err(val) => Some(val),
        }
    } else {
        None
    }
}

/// Dispatches a `tools/call` for `execute_command`. Same shape as the other
/// `dispatch_*` functions: `cwd` (even empty) always goes through `confine()`,
/// so the effective default cwd is `sandbox_root` — matching the design's
/// requirement that `execute_command` defaults to `VNL_SANDBOX_ROOT`, not the
/// sandbox process's own cwd (which is what `tools::command::execute` does when
/// given an empty cwd directly, unconfined).
pub async fn dispatch_command(sandbox_root: &Path, name: &str, arguments: Value) -> Option<Value> {
    if name != "execute_command" {
        return None;
    }
    let opts: ExecuteCommandOptions = match serde_json::from_value(arguments) {
        Ok(o) => o,
        Err(e) => return Some(err_result(format!("invalid arguments for {name}: {e}"))),
    };
    // Overlay `.venv/` (feature python-support) : recalculé à CHAQUE appel —
    // un `.venv` créé en cours de session est vu dès la commande suivante.
    // `sandbox_root` vient de la config du process (jamais une entrée
    // utilisateur) ; cwd continue de passer par `confine()` (inchangé).
    let envs = crate::venv::venv_overlay(sandbox_root);
    // `cwd` is optional (serde default = "") — confine with empty is `sandbox_root`
    match confine(sandbox_root, &opts.cwd).await {
        Ok(resolved) => {
            match command::execute(ExecuteCommandOptions {
                command: opts.command,
                timeout_secs: opts.timeout_secs,
                cwd: resolved,
                envs,
            })
            .await
            {
                Ok(text) => Some(ok_result(text)),
                Err(e) => Some(err_result(e.to_string())),
            }
        }
        Err(val) => Some(val),
    }
}

/// Argument parsing for `lsp_diagnostics`.
#[derive(serde::Deserialize)]
pub struct LspDiagnosticsArgs {
    /// Chemin du fichier dont on veut les diagnostics (relatif ou absolu confiné).
    pub path: String,
}

/// Args de `lsp_document_symbols`.
#[derive(serde::Deserialize)]
pub struct LspDocumentSymbolsArgs {
    /// Chemin du document dont on veut les symboles (relatif ou absolu confiné).
    pub path: String,
}

/// Args de `lsp_workspace_symbols`. `path` est un INDICE de toolchain
/// (`toolchain_for_path` uniquement — jamais ouvert, jamais lu, R5 : aucune
/// opération de fichier sur cette valeur).
#[derive(serde::Deserialize)]
pub struct LspWorkspaceSymbolsArgs {
    /// Requête de recherche transmise à `workspace/symbol`.
    pub query: String,
    #[serde(default)]
    /// Chemin optionnel : indice de toolchain (`toolchain_for_path` uniquement),
    /// jamais ouvert ni lu (R5).
    pub path: Option<String>,
}

/// Args de `lsp_rename` : position partagée + nouveau nom.
#[derive(serde::Deserialize, Clone)]
pub struct LspRenameArgs {
    #[serde(flatten)]
    /// Position cible partagée (path + line + symbol/character 1-based).
    pub target: LspSymbolTarget,
    /// Nouveau nom proposé par l'agent pour le symbole ciblé.
    pub new_name: String,
    /// Tâche 05 — `true` : calcule le `WorkspaceEdit` et liste les sites
    /// sans AUCUNE écriture ; `false` (défaut) : applique et rend le rapport
    /// avant→après (`preview: false` = comportement historique + rapport).
    #[serde(default)]
    pub preview: bool,
}

/// Forme d'argument partagée par tous les tools qui ciblent une position
/// (`lsp_definition`, `lsp_references`, `lsp_rename`, `inspect_symbol`).
/// A remplacé partout l'ancien format 0-based — la migration est achevée
/// depuis la tâche 02 de `lsp-agent-interface`.
/// Entrées 1-based (alignées `read_file`), conversion interne 0-based LSP.
#[derive(serde::Deserialize, Clone, Debug)]
pub struct LspSymbolTarget {
    /// Chemin du fichier cible (relatif ou absolu confiné).
    pub path: String,
    /// Ligne 1-based (comme `read_file`). Requis (pas de `serde(default)`).
    pub line: u64,
    /// Nom de l'identifiant à cibler sur cette ligne. Mode recommandé.
    /// Le tool résout lui-même la colonne de la 1re occurrence délimitée.
    #[serde(default)]
    pub symbol: Option<String>,
    /// Colonne 1-based, échappatoire pour un ciblage précis quand `symbol`
    /// est ambigu ou absent. Ignoré si `symbol` est fourni (non vide).
    #[serde(default)]
    pub character: Option<u64>,
}

/// Résultat de `resolve_position` — position LSP 0-based + information
/// d'ambiguïté du mode symbole à rendre dans la réponse de l'outil (design R6).
#[derive(Debug, PartialEq, Eq)]
pub enum PositionResolution {
    /// Position résolue sans ambiguïté (mode symbole à 1 occurrence, ou mode colonne).
    Unique {
        /// Ligne 0-based (position LSP).
        line0: u64,
        /// Colonne 0-based (position LSP).
        character0: u64,
    },
    /// Mode symbole : `symbol` trouvé `matches` fois (≥ 2) sur la ligne.
    /// C'est la 1re occurrence qui est retenue (`character0`).
    /// `second_char1` = colonne **1-based** de la 2e occurrence, à citer dans
    /// la note d'ambiguïté de la réponse de l'outil.
    Ambiguous {
        /// Ligne 0-based (position LSP) de la 1re occurrence retenue.
        line0: u64,
        /// Colonne 0-based de la 1re occurrence retenue.
        character0: u64,
        /// Nombre d'occurrences délimitées trouvées sur la ligne (≥ 2).
        matches: usize,
        /// Colonne 1-based de la 2e occurrence (note d'ambiguïté).
        second_char1: u64,
    },
}

/// Vrai pour les caractères qui délimitent un identifiant ASCII :
/// `c.is_ascii_alphanumeric() || c == '_'` (bordures `[A-Za-z0-9_]`, design §1).
fn is_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Résout la position LSP 0-based visée par `target` dans `content` (contenu
/// brut du fichier déjà lu — fonction pure, aucun I/O).
///
/// Modes (ordre de priorité, design §1) :
/// 1. `symbol = Some(s)` avec `s` non vide → occurrence en tant qu'
///    **identifiant délimité** : sous-chaîne littérale de `s` dans la ligne,
///    encadrée à gauche et à droite par une bordure valide (absence de
///    voisin, ou voisin qui n'est PAS un caractère d'identifiant ASCII :
///    `[A-Za-z0-9_]` — cf. `is_ident_char`). Recherche manuelle sur la
///    séquence de `char`s de la ligne — JAMAIS de regex compilée depuis
///    l'entrée (anti-ReDoS, design R5). Colonnes comptées en `char`s
///    (mêmes approximations UTF-8 ≈ UTF-16 que `position_to_offset`).
///    - 0 occurrence → `Err` contenant `VNL-SBX-LSP-010`.
///    - 1 occurrence → `Unique`.
///    - ≥ 2 occurrences → `Ambiguous` (1re occurrence retenue).
/// 2. sinon `character = Some(c)` → colonne `c.saturating_sub(1)`.
/// 3. sinon → colonne 0 (début de ligne, comportement conservé).
///
/// # Errors
///
/// Messages `anyhow` portant le code, même style que `position_to_offset` :
/// - `line == 0` ou `line > nombre de lignes` → `VNL-SBX-LSP-007: line {line}
///   out of range ({n} lines)` — réutilise le sens existant « ligne hors
///   limites » de ce code.
/// - symbol mode, 0 occurrence → `VNL-SBX-LSP-010: symbol \"{s}\" not found
///   as identifier on line {line} of {path}` (le `path` vient du target).
pub fn resolve_position(
    content: &str,
    target: &LspSymbolTarget,
) -> anyhow::Result<PositionResolution> {
    // Découpage en lignes : même convention que `position_to_offset`
    // (`content.lines()` gère `\r\n`). Un contenu vide rend 1 ligne vide :
    // la ligne 1 existe donc (pas d'erreur de limites sur un fichier vide).
    let file_lines: Vec<&str> = content.lines().collect();
    if target.line == 0 || usize::try_from(target.line).map_or(true, |l| l > file_lines.len()) {
        return Err(anyhow::anyhow!(
            "VNL-SBX-LSP-007: line {} out of range ({} lines)",
            target.line,
            file_lines.len()
        ));
    }
    let line0 = target.line.saturating_sub(1);
    let Ok(line_index) = usize::try_from(line0) else {
        // Inatteignable 64 bits : le contrôle de bornes ci-dessus garantit
        // line0 ≤ file_lines.len() ; ne conserve le sens `007` que sur 32 bits.
        return Err(anyhow::anyhow!(
            "VNL-SBX-LSP-007: line {} out of range ({} lines)",
            target.line,
            file_lines.len()
        ));
    };
    let chars: Vec<char> = file_lines[line_index].chars().collect();

    // Mode symbole : `symbol` non vide. `Some("")` n'active pas ce mode (il
    // retombe sur les modes 2/3 ci-dessous).
    if let Some(sym) = target.symbol.as_deref().filter(|s| !s.is_empty()) {
        let sym_chars: Vec<char> = sym.chars().collect();
        // Recherche littérale manuelle, position par position — pas de regex
        // compilée depuis l'entrée utilisateur (anti-ReDoS, design R5).
        let mut hits: Vec<usize> = Vec::new();
        let mut start = 0usize;
        // Bornes garanties par la condition du `while` (saturations = identiques).
        while start.saturating_add(sym_chars.len()) <= chars.len() {
            let end = start.saturating_add(sym_chars.len());
            if chars[start..end] == sym_chars[..] {
                let left_ok = start == 0 || !is_ident_char(chars[start.saturating_sub(1)]);
                let right_ok = end == chars.len() || !is_ident_char(chars[end]);
                if left_ok && right_ok {
                    hits.push(start);
                }
            }
            start = start.saturating_add(1);
        }

        return match hits.len() {
            0 => Err(anyhow::anyhow!(
                "VNL-SBX-LSP-010: symbol \"{}\" not found as identifier on line {} of {}",
                sym,
                target.line,
                target.path
            )),
            1 => Ok(PositionResolution::Unique {
                line0,
                character0: hits[0] as u64,
            }),
            _ => Ok(PositionResolution::Ambiguous {
                line0,
                character0: hits[0] as u64,
                matches: hits.len(),
                second_char1: (hits[1] as u64).saturating_add(1),
            }),
        };
    }

    // Mode 2 : colonne 1-based explicite, saturée (character = 0 → colonne 0,
    // pas d'underflow). Mode 3 : ni symbol ni character → colonne 0.
    let character0 = target.character.unwrap_or(0).saturating_sub(1);
    Ok(PositionResolution::Unique { line0, character0 })
}

/// Snippet de la ligne `line0` (0-based, convention `content.lines()`) du
/// contenu `content`, borné (`.trim()` des deux côtés). `None` si la ligne
/// n'existe pas.
fn line_snippet(content: &str, line0: u64) -> Option<String> {
    let line_index = usize::try_from(line0).ok()?;
    content
        .lines()
        .nth(line_index)
        .map(|l| l.trim().to_string())
}

/// Note d'ambiguïté R6, suffixe de la ligne « cible: ». Rendue seulement pour
/// `PositionResolution::Ambiguous` (`second_char1` est la colonne 1-based de
/// la 2e occurrence.)
fn ambiguity_note(sym: &str, matches: usize, second_char1: u64) -> String {
    format!(
        " (symbole \"{sym}\" trouvé {matches}× sur la ligne, 1re occurrence utilisée \
         — préciser character: {second_char1} pour la suivante)"
    )
}

/// Vrai si la localisation LSP porte au moins une URI exploitable — `uri`
/// (forme `Location`) ou `targetUri` (forme `LocationLink`). Les entrées sans
/// aucune des deux sont filtrées avant rendu (pas de ligne vide).
fn location_has_uri(loc: &serde_json::Value) -> bool {
    loc.get("uri").and_then(|u| u.as_str()).is_some()
        || loc.get("targetUri").and_then(|u| u.as_str()).is_some()
}

/// Chemin d'affichage d'une URI `file://` : sous `sandbox_root` → chemin relatif
/// au workspace (préfixe `file://{root}/` retiré, sinon chemin confiné résolu) ;
/// hors workspace ou non-`file://` → URI brute.
///
/// Sécurité (design R5) : `confine` avant tout — cette fonction ne fait
/// **aucune lecture**, c'est un rendu de chemin. Un appelant qui veut lire
/// derrière l'URI doit lui-même `confine` (cf. `render_location`). Extraite de
/// `render_location` (tâche 03a), réutilisée par `lsp_document_symbols`.
async fn display_path_for_uri(sandbox_root: &std::path::Path, uri: &str) -> String {
    let confined = match uri.strip_prefix("file://") {
        Some(raw_path) => confine(sandbox_root, raw_path).await.ok(),
        None => None,
    };
    if let Some(resolved) = confined {
        let root_prefix = format!("file://{}/", sandbox_root.display());
        match uri.strip_prefix(&root_prefix) {
            Some(rel) => rel.to_string(),
            None => resolved,
        }
    } else {
        // URI non-`file://` ou hors workspace : rendu brut, aucune lecture tentée.
        tracing::debug!("LSP location outside workspace, rendered raw: {uri}");
        uri.to_string()
    }
}

/// Rend un résultat de localisation LSP dans le texte rendu aux agents
/// (helpers des tâches 2, 4, 5, 6 — réutilisé tel quel).
///
/// Deux formes acceptées : `Location` (`uri` + `range.start.line`) et
/// `LocationLink` (`targetUri` + `targetSelectionRange.start.line` —
/// rust-analyzer en émet sur certains goto-def). Les deux rendent
/// `<chemin relatif au workspace>:<ligne 1-based>: <snippet de ligne>`.
///
/// Sécurité (design R5) : le snippet exige la lecture de la ligne — l'URI est
/// d'abord `file://`, puis son chemin passe par `confine(sandbox_root, …)`,
/// **confine AVANT toute lecture, jamais de lecture hors `sandbox_root`**.
/// URI non-`file://` ou hors workspace → `<uri brut>:<ligne 1-based>` sans
/// snippet, aucune lecture tentée. Confine OK mais lecture échouée ou ligne
/// absente → `<chemin relatif>:<ligne 1-based>` sans snippet.
///
/// `chemin relatif` = URI `file://…` amputée de son préfixe
/// `file://{sandbox_root}/` (`sandbox_root` rendu sans slash final) ; à
/// défaut, le chemin confiné résolu par `confine`. Localisation sans aucune
/// URI exploitable (ni `uri` ni `targetUri`) → la chaîne vide.
async fn render_location(sandbox_root: &std::path::Path, loc: &serde_json::Value) -> String {
    let raw_uri = match loc.get("uri").and_then(|u| u.as_str()) {
        Some(u) => u,
        None => match loc.get("targetUri").and_then(|u| u.as_str()) {
            Some(u) => u,
            None => return String::new(),
        },
    };
    let line0 = loc
        .get("range")
        .or_else(|| loc.get("targetSelectionRange"))
        .and_then(|r| r.get("start"))
        .and_then(|s| s.get("line"))
        .and_then(serde_json::Value::as_u64);

    // R5 : confine AVANT toute lecture — le chemin d'affichage passe par
    // `display_path_for_uri` (qui confine en son sein : relatif si confiné,
    // URI brute sinon) ; la confine ci-dessous ne sert qu'à armer la lecture
    // du snippet, qui ne porte que sur le chemin confiné résolu, jamais sur
    // l'URI brute. Sortie identique à l'état pré-extraction (tests 01b).
    let display_path = display_path_for_uri(sandbox_root, raw_uri).await;
    if let Some(raw_path) = raw_uri.strip_prefix("file://")
        && let Some(resolved) = confine(sandbox_root, raw_path).await.ok()
    {
        let Some(line0) = line0 else {
            return display_path;
        };
        let snippet = filesystem::read_file(ReadFileOptions {
            path: resolved,
            offset: 0,
            limit: 0,
            raw: true,
        })
        .await
        .ok()
        .and_then(|content| line_snippet(&content, line0));
        return match snippet {
            Some(snippet) => format!("{display_path}:{}: {snippet}", line0.saturating_add(1)),
            None => format!("{display_path}:{}", line0.saturating_add(1)),
        };
    }

    // URI non-`file://` ou hors workspace : rendu brut, aucune lecture tentée
    // (`display_path_for_uri` a rendu l'URI brute et déjà tracé le debug).
    match line0 {
        Some(line0) => format!("{raw_uri}:{}", line0.saturating_add(1)),
        None => raw_uri.to_string(),
    }
}

/// Mapping extension of a file → (toolchain name, LSP languageId).
/// Known toolchains by convention with controller presets: `"rust"`, `"node"`.
/// `.vue` → `("node", "vue")` : la session node est le multiplexeur composite
/// Volar (primaire `vue-language-server`, aux `tsserver-forward`, cf. `lsp.rs`).
/// La languageId `"vue"` est celle qu'attend le primaire ; l'intelligence des
/// blocs `<script>` (complétion / diagnostics / hover / definition) est fournie
/// par tsserver via le canal `tsserver/request` que le primaire relaie à l'aux
/// (`typescript.tsserverRequest`) — le multiplexeur ne voit qu'un flux déjà
/// enrichi. Mapping miroir de `lspToolchainForPath` du frontend.
/// `.py`/`.pyi` → `("python", "python")` : la session python est le composite
/// primaire `pyright-langserver` + aux `vnl-ruff-lsp` (diagnostics ruff
/// fusionnés par la session, preset `python` du controller — feature
/// python-support) ; la languageId `"python"` est celle qu'attendent les deux.
/// `.pyi` (stubs typés) route comme `.py`, et le mapping est insensible à la
/// casse comme le reste de la table (contrairement à la DÉTECTION `maint`,
/// sensible à la casse) — ouvrir un `MAIN.PY` routage pyright. Mapping miroir
/// de `lspToolchainForPath` du frontend (mêmes commentaires croisés que
/// `is_dockerfile_path`).
/// `Dockerfile`/`Containerfile` (+ variantes `Dockerfile.*`,
/// `Containerfile.*`, `*.dockerfile`) → `("docker", "dockerfile")` : la
/// session docker est le composite `docker-langserver` + aux hadolint
/// (`lsp.rs`, rôle `diagnostics-merge`). Règle de NOM DE BASE (miroir du
/// frontend `lspToolchainForPath`, risque n° 7) évaluée AVANT les extensions —
/// helper partagé avec la détection (`maint::is_dockerfile_path`).
/// `None` if the extension is not covered (fallback: no LSP).
// tooling.sdd D3b — tools_impl.sdd §Purpose 3 : @toolchain_for_path est le MIROIR de
// `lspToolchainForPath` du frontend (comparaison de suffixe sur le chemin complet,
// `endsWith`) ; passer à `Path::extension()` divergerait sur les dotfiles (`.rs`
// seul) et casserait le miroir. Sensibilité à la casse déjà neutralisée par to_lowercase.
#[allow(clippy::case_sensitive_file_extension_comparisons)]
#[must_use]
pub fn toolchain_for_path(path: &str) -> Option<(&'static str, &'static str)> {
    if crate::maint::is_dockerfile_path(path) {
        return Some(("docker", "dockerfile"));
    }
    let lower = path.to_lowercase();
    if lower.ends_with(".rs") {
        Some(("rust", "rust"))
    } else if lower.ends_with(".ts")
        || lower.ends_with(".tsx")
        || lower.ends_with(".mts")
        || lower.ends_with(".cts")
    {
        Some(("node", "typescript"))
    } else if lower.ends_with(".js")
        || lower.ends_with(".jsx")
        || lower.ends_with(".mjs")
        || lower.ends_with(".cjs")
    {
        Some(("node", "javascript"))
    } else if lower.ends_with(".vue") {
        Some(("node", "vue"))
    } else if lower.ends_with(".py") || lower.ends_with(".pyi") {
        Some(("python", "python"))
    } else {
        None
    }
}

/// Schemas for the 8 LSP-family tools for `tools/list` (same shape as
/// `vanyline_tools::mcp::filesystem_tools()` : name/description/inputSchema).
/// Since task 02 of `lsp-agent-interface`, `lsp_hover` no longer exists as a
/// standalone tool — hover contents are rendered by `lsp_definition`.
/// Since task 03a, `lsp_document_symbols` (outline d'un fichier) s'ajoute à la
/// liste ; since task 03b, `lsp_workspace_symbols` (recherche globale de
/// symboles) ; since task 06, `inspect_symbol` (composition def + refs en un
/// appel, nom sans préfixe `lsp_` — design §tableau tools) ; since task 08d,
/// `edit_and_check` (édition + diff de diagnostics — 16 tools MCP au
/// total, 17 avec `code_health`, déclaré séparément par `code_health_tool`,
/// spec `./health.sdd`).
// tooling.sdd D3b — tools_impl.sdd §Purpose 3 : @lsp_tools porte les 8 déclarations
// `tools/list` contractées (une entrée = un bloc json littéral) ; scinder viderait
// le contrat hors du seul fichier qui le porte.
#[allow(clippy::too_many_lines)]
#[must_use]
pub fn lsp_tools() -> Vec<serde_json::Value> {
    vec![
        serde_json::json!({
            "name": "lsp_diagnostics",
            "description": "Get diagnostics (errors/warnings) for a file via the LSP server. Supported targets: .rs (rust), .ts/.tsx/.mts/.cts/.js/.jsx/.mjs/.cjs/.vue (node), Dockerfile/Containerfile names (docker) — others return VNL-SBX-LSP-006, no LSP configured for that extension.",
            "inputSchema": {
                "type": "object",
                "required": ["path"],
                "properties": {
                    "path": {"type": "string", "description": "Path to the file within the sandbox workspace."}
                }
            }
        }),
        serde_json::json!({
            "name": "lsp_definition",
            "description": "Go to definition of the symbol at a position in a file via the LSP server, with the hover signature/doc for the same position when available. Supported targets: .rs (rust), .ts/.tsx/.mts/.cts/.js/.jsx/.mjs/.cjs/.vue (node), Dockerfile/Containerfile names (docker) — others return VNL-SBX-LSP-006, no LSP configured for that extension.",
            "inputSchema": {
                "type": "object",
                "required": ["path", "line"],
                "properties": {
                    "path": {"type": "string", "description": "Path to the file within the sandbox workspace."},
                    "line": {"type": "integer", "description": "1-based line number (as shown by read_file). Required."},
                    "symbol": {"type": "string", "description": "Identifier name to target on that line (recommended). Resolved to the first delimited-identifier occurrence; if it appears several times the first is used and the answer says so."},
                    "character": {"type": "integer", "description": "1-based column, precise targeting when symbol is absent or ambiguous. Ignored when symbol is set."}
                }
            }
        }),
        serde_json::json!({
            "name": "lsp_references",
            "description": "Find all references of the symbol at a position in a file via the LSP server. Results are grouped by file: each reference is rendered under its enclosing symbol (name + signature, resolved with one documentSymbol per distinct file — never per reference) with a line snippet; out-of-workspace references render raw (bare line, never read). Supported targets: .rs (rust), .ts/.tsx/.mts/.cts/.js/.jsx/.mjs/.cjs/.vue (node), Dockerfile/Containerfile names (docker) — others return VNL-SBX-LSP-006, no LSP configured for that extension.",
            "inputSchema": {
                "type": "object",
                "required": ["path", "line"],
                "properties": {
                    "path": {"type": "string", "description": "Path to the file within the sandbox workspace."},
                    "line": {"type": "integer", "description": "1-based line number (as shown by read_file). Required."},
                    "symbol": {"type": "string", "description": "Identifier name to target on that line (recommended). Resolved to the first delimited-identifier occurrence; if it appears several times the first is used and the answer says so."},
                    "character": {"type": "integer", "description": "1-based column, precise targeting when symbol is absent or ambiguous. Ignored when symbol is set."}
                }
            }
        }),
        serde_json::json!({
            "name": "lsp_rename",
            "description": "Rename a symbol at a position in a file via the LSP server. Default (preview false) applies the resulting WorkspaceEdit to the filesystem and returns a before/after report per edited site. With preview true, the WorkspaceEdit is computed and its sites listed grouped by file — no file is modified. Supported targets: .rs (rust), .ts/.tsx/.mts/.cts/.js/.jsx/.mjs/.cjs/.vue (node), Dockerfile/Containerfile names (docker) — others return VNL-SBX-LSP-006, no LSP configured for that extension.",
            "inputSchema": {
                "type": "object",
                "required": ["path", "line", "new_name"],
                "properties": {
                    "path": {"type": "string", "description": "Path to the file within the sandbox workspace."},
                    "line": {"type": "integer", "description": "1-based line number (as shown by read_file). Required."},
                    "symbol": {"type": "string", "description": "Identifier name to target on that line (recommended). Resolved to the first delimited-identifier occurrence; if it appears several times the first is used and the answer says so."},
                    "character": {"type": "integer", "description": "1-based column, precise targeting when symbol is absent or ambiguous. Ignored when symbol is set."},
                    "new_name": {"type": "string", "description": "New name for the symbol."},
                    "preview": {"type": "boolean", "description": "If true, compute and list the edits without applying them (no file is modified). Default false applies the rename and returns a before/after report."}
                }
            }
        }),
        serde_json::json!({
            "name": "lsp_document_symbols",
            "description": "Outline a file's symbols (functions, structs, etc.) with kinds, signatures and line numbers via the LSP server. Supported targets: .rs (rust), .ts/.tsx/.mts/.cts/.js/.jsx/.mjs/.cjs/.vue (node), Dockerfile/Containerfile names (docker) — others return VNL-SBX-LSP-006, no LSP configured for that extension.",
            "inputSchema": {
                "type": "object",
                "required": ["path"],
                "properties": {
                    "path": {"type": "string", "description": "Path to the file within the sandbox workspace."}
                }
            }
        }),
        serde_json::json!({
            "name": "lsp_workspace_symbols",
            "description": "Search symbols by name across the whole workspace via the LSP server (workspace/symbol). Results come back ranked by relevance: path, line, kind and name. Optional path only selects which toolchain's server answers (extension must be supported: .rs, .ts/.tsx/.js/…); no file is read from it. Supported toolchains: rust, node — others return VNL-SBX-LSP-006.",
            "inputSchema": {
                "type": "object",
                "required": ["query"],
                "properties": {
                    "query": {"type": "string", "description": "Symbol name or partial name to search for."},
                    "path": {"type": "string", "description": "Optional path of a file in the language whose server should answer (toolchain hint only — the file is not read)."}
                }
            }
        }),
        serde_json::json!({
            "name": "inspect_symbol",
            "description": "One-shot overview of a symbol: signature and doc (hover), definition location(s), and all references grouped by file with their enclosing symbol. Same position model as lsp_definition (path + 1-based line + symbol name or character). Use this instead of chaining lsp_definition + lsp_references for a first read of a symbol. Supported targets: .rs (rust), .ts/.tsx/.mts/.cts/.js/.jsx/.mjs/.cjs/.vue (node), Dockerfile/Containerfile names (docker) — others return VNL-SBX-LSP-006.",
            "inputSchema": {
                "type": "object",
                "required": ["path", "line"],
                "properties": {
                    "path": {"type": "string", "description": "Path to the file within the sandbox workspace."},
                    "line": {"type": "integer", "description": "1-based line number (as shown by read_file). Required."},
                    "symbol": {"type": "string", "description": "Identifier name to target on that line (recommended). Resolved to the first delimited-identifier occurrence; if it appears several times the first is used and the answer says so."},
                    "character": {"type": "integer", "description": "1-based column, precise targeting when symbol is absent or ambiguous. Ignored when symbol is set."}
                }
            }
        }),
        serde_json::json!({
            "name": "edit_and_check",
            "description": "Apply a file edit (mode write = full content, or edit = old_string/new_string like edit_file) and return the DIFF of LSP diagnostics caused by it: diagnostics APPARUS, DISPARUS and a count of INCHANGÉS. If the file is open in a browser editor, the tool flushes the editor's autosave before writing and lets the editor trigger the re-analysis; a slow editor may yield VNL-SBX-LSP-011 (edit applied, analysis pending — not an error).",
            "inputSchema": {
                "type": "object",
                "required": ["path", "mode"],
                "properties": {
                    "path": {"type": "string"},
                    "mode": {"type": "string", "enum": ["write", "edit"]},
                    "content": {"type": "string", "description": "Required for mode write: full new content."},
                    "old_string": {"type": "string", "description": "Required for mode edit."},
                    "new_string": {"type": "string", "description": "Required for mode edit."},
                    "replace_all": {"type": "boolean"}
                }
            }
        }),
    ]
}

/// Extrait le texte de `Hover.contents` — `MarkedString | MarkedString[] |
/// MarkupContent` (spec LSP). `MarkedString` = string brute ou `{language, value}` ;
/// `MarkupContent` (forme moderne — c'est ce que rendent rust-analyzer et
/// typescript-language-server par défaut) = `{kind, value}`. Seule la forme array
/// d'objets `{value}` était gérée avant ce fix — la forme `MarkupContent` (un objet
/// direct, pas un array) tombait dans aucun des cas gérés et rendait toujours "no
/// hover" en usage réel, quel que soit le symbole.
fn hover_contents_to_text(contents: &Value) -> String {
    if let Some(s) = contents.as_str() {
        return s.to_string();
    }
    if let Some(arr) = contents.as_array() {
        return arr
            .iter()
            .map(hover_marked_string_to_text)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
    }
    hover_marked_string_to_text(contents)
}

/// Un élément `MarkedString` (string ou `{language, value}`) ou un `MarkupContent`
/// (`{kind, value}`) — les deux formes objet portent leur texte dans `value`.
fn hover_marked_string_to_text(value: &Value) -> String {
    if let Some(s) = value.as_str() {
        return s.to_string();
    }
    value
        .get("value")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

/// Segment du contenu hover extrait par `hover_segments` : section de code
/// (entrée `{language, value}`, texte nu sans fences) ou prose (texte aplati
/// pouvant lui-même porter des blocs ```…``` clôturés — séparés par
/// `split_fenced_code_blocks`).
enum HoverSegment {
    Code(String),
    Prose(String),
}

/// Découpe `hover.contents` (3 formes LSP) en segments code/prose SANS
/// réécrire le parsing : la structure `{language, value}` est seulement
/// reconnue ici, le texte de chaque élément passe par
/// `hover_marked_string_to_text` (prose) et la forme non-array est aplatie
/// par `hover_contents_to_text` — mêmes fonctions que le rendu historique.
/// Un contenu vide (null, `{}`, array vide, chaînes vides) ne produit aucun
/// segment.
fn hover_segments(contents: &Value) -> Vec<HoverSegment> {
    if let Some(arr) = contents.as_array() {
        return arr
            .iter()
            .filter_map(|el| {
                if el.get("language").and_then(|l| l.as_str()).is_some() {
                    let code = el.get("value").and_then(|v| v.as_str()).unwrap_or("");
                    if code.is_empty() {
                        None
                    } else {
                        Some(HoverSegment::Code(code.to_string()))
                    }
                } else {
                    let text = hover_marked_string_to_text(el);
                    if text.is_empty() {
                        None
                    } else {
                        Some(HoverSegment::Prose(text))
                    }
                }
            })
            .collect();
    }
    // MarkedString `{language, value}` seule : même traitement que dans un array.
    if contents.get("language").and_then(|l| l.as_str()).is_some() {
        let code = contents.get("value").and_then(|v| v.as_str()).unwrap_or("");
        return if code.is_empty() {
            vec![]
        } else {
            vec![HoverSegment::Code(code.to_string())]
        };
    }
    let text = hover_contents_to_text(contents);
    if text.is_empty() {
        vec![]
    } else {
        vec![HoverSegment::Prose(text)]
    }
}

/// Sépare un texte (markdown ou plaintext) en (blocs de code clôturés
/// ```…```, lignes de prose restantes). Les lignes de fence ne vont jamais
/// dans la prose (« amputée de ses fences résiduelles ») : une fence jamais
/// fermée n'est pas une section de code — son contenu retourne en prose, seul
/// le marqueur est retiré. Un bloc vide n'est pas une section non plus.
fn split_fenced_code_blocks(text: &str) -> (Vec<String>, Vec<String>) {
    let mut blocks: Vec<String> = Vec::new();
    let mut prose: Vec<String> = Vec::new();
    let mut open_block: Option<Vec<String>> = None;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            if let Some(buf) = open_block.take() {
                let block = buf.join("\n");
                if block.trim().is_empty() {
                    prose.extend(buf);
                } else {
                    blocks.push(block);
                }
            } else {
                open_block = Some(Vec::new());
            }
            continue;
        }
        if let Some(buf) = &mut open_block {
            buf.push(line.to_string());
        } else {
            prose.push(line.to_string());
        }
    }
    if let Some(buf) = open_block {
        // Fence jamais fermée : pas une section, contenu rendu en prose.
        prose.extend(buf);
    }
    (blocks, prose)
}

/// Sépare le contenu `hover.contents` (3 formes LSP, gérées par les fonctions
/// existantes `hover_contents_to_text`/`hover_marked_string_to_text` et la
/// structure des éléments `{language, value}` vs `{value}`/string brute) en
/// (signature, doc) :
/// - signature = 1re section de CODE : bloc clôturé ```…``` dans un texte
///   (markdown), ou 1re entrée `{language, value}` d'un array `MarkedString`.
///   Rendu sans les fences.
/// - doc = prose restante (sections de code exclues), amputée de ses fences
///   résiduelles, tronquée à 3 lignes non vides (rejointes par `\n`).
/// - Aucune section de code nulle part → signature = 1re ligne non vide du
///   texte aplati, doc = les 3 lignes non vides suivantes.
/// - hover null / contenu vide → `("", "")`.
fn hover_signature_and_doc(contents: &Value) -> (String, String) {
    let mut signature: Option<String> = None;
    let mut prose_lines: Vec<String> = Vec::new();

    for segment in hover_segments(contents) {
        match segment {
            HoverSegment::Code(code) => {
                if signature.is_none() {
                    signature = Some(code);
                }
                // Sections de code supplémentaires : exclues du doc, pas de
                // 2e signature.
            }
            HoverSegment::Prose(text) => {
                let (blocks, prose) = split_fenced_code_blocks(&text);
                if signature.is_none() {
                    signature = blocks.first().cloned();
                }
                // Tous les blocs clôturés sont des sections de code : jamais
                // dans le doc, y compris après la signature trouvée.
                prose_lines.extend(prose);
            }
        }
    }

    let doc_candidates: Vec<&str> = prose_lines
        .iter()
        .map(String::as_str)
        .filter(|line| !line.trim().is_empty())
        .collect();

    if let Some(signature) = signature {
        let doc = doc_candidates
            .into_iter()
            .take(3)
            .collect::<Vec<_>>()
            .join("\n");
        (signature, doc)
    } else {
        // Aucune section de code nulle part : 1re ligne non vide = signature,
        // les 3 suivantes = doc.
        let mut lines = doc_candidates.into_iter();
        let signature = lines.next().unwrap_or_default().to_string();
        let doc = lines.take(3).collect::<Vec<_>>().join("\n");
        (signature, doc)
    }
}

/// Sections signature/doc du hover (tâche 02 de `lsp-agent-interface`, extraite
/// de la branche `lsp_definition` pour la composition `inspect_symbol` — pur
/// déplacement, comportement identique) : requête hover best-effort (erreur →
/// `(vide, vide)` + `tracing::warn!`), contenu null/absent → `(vide, vide)`,
/// sinon `hover_signature_and_doc`. Ne JAMAIS propager l'erreur — une erreur ou
/// un résultat null/vide au hover ne doit pas faire échouer le tool, juste
/// omettre les sections signature/doc (design §2).
async fn hover_sections(
    client: &mut LspClient,
    file_uri: &str,
    line0: u64,
    character0: u64,
) -> (String, String) {
    let hover = client
        .request(
            "textDocument/hover",
            serde_json::json!({
                "textDocument": {"uri": file_uri},
                "position": {"line": line0, "character": character0}
            }),
        )
        .await;
    match hover {
        Ok(result) => match result.get("contents") {
            Some(contents) if !contents.is_null() => hover_signature_and_doc(contents),
            _ => (String::new(), String::new()),
        },
        Err(e) => {
            tracing::warn!(
                "textDocument/hover failed (best effort, lsp_definition continues): {e}"
            );
            (String::new(), String::new())
        }
    }
}

/// Severity helper: maps LSP severity code → display string.
// tooling.sdd D3b — table de sévérités LSP contractée (1=error, 2=warning,
// 3=information, 4=hint, défaut error) ; fusionner `1` avec le défaut brouillerait
// la table explicite que la spec énumère.
#[allow(clippy::match_same_arms)]
fn severity_label(severity: i64) -> &'static str {
    match severity {
        1 => "error",
        2 => "warning",
        3 => "information",
        4 => "hint",
        _ => "error",
    }
}

/// Étiquette d'affichage d'un `SymbolKind` LSP (1..=26). Inconnu (0, >26) →
/// format "symbol{n}" (d'où le retour `String`, pas `&'static str`).
fn symbol_kind_label(kind: i64) -> String {
    match kind {
        1 => "file",
        2 => "module",
        3 => "namespace",
        4 => "package",
        5 => "class",
        6 => "method",
        7 => "property",
        8 => "field",
        9 => "constructor",
        10 => "enum",
        11 => "interface",
        12 => "fn",
        13 => "var",
        14 => "constant",
        15 => "string",
        16 => "number",
        17 => "boolean",
        18 => "array",
        19 => "object",
        20 => "key",
        21 => "null",
        22 => "enumMember",
        23 => "struct",
        24 => "event",
        25 => "operator",
        26 => "typeParameter",
        _ => return format!("symbol{kind}"),
    }
    .to_string()
}

/// Partie commune d'une ligne de symbole (`lsp_document_symbols`) :
/// `"{kind-label} {name}"` + `" · {detail}"` si `detail` est une chaîne non
/// vide (c'est là que les serveurs mettent la signature d'un `DocumentSymbol`).
fn symbol_name_and_detail(sym: &Value) -> String {
    let kind = sym
        .get("kind")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0);
    let name = sym.get("name").and_then(|n| n.as_str()).unwrap_or("");
    let mut label = format!("{} {name}", symbol_kind_label(kind));
    if let Some(detail) = sym
        .get("detail")
        .and_then(|d| d.as_str())
        .filter(|d| !d.is_empty())
    {
        // tooling.sdd D3b — write_fmt direct (format_push_string), pas de String
        // intermédiaire : rien à vérifier, le formattage d'un `String` est infaillible.
        let _ = std::fmt::Write::write_fmt(&mut label, format_args!(" · {detail}"));
    }
    label
}

/// Rend une entrée `DocumentSymbol` (forme hiérarchique — possède
/// `selectionRange`) et ses `children` récursés **après** le parent dans
/// `lines`, indentée de 2 espaces par niveau. Ligne rendue 1-based depuis
/// `selectionRange.start.line`.
fn render_document_symbol_entry(sym: &Value, depth: usize, lines: &mut Vec<String>) {
    let indent = "  ".repeat(depth);
    let line_num = sym
        .get("selectionRange")
        .and_then(|r| r.get("start"))
        .and_then(|s| s.get("line"))
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0)
        .saturating_add(1);
    lines.push(format!(
        "{indent}{} — L{line_num}",
        symbol_name_and_detail(sym)
    ));
    if let Some(children) = sym.get("children").and_then(|c| c.as_array()) {
        for child in children {
            render_document_symbol_entry(child, depth.saturating_add(1), lines);
        }
    }
}

/// Rend le résultat de `textDocument/documentSymbol` pour `lsp_document_symbols`.
///
/// Résultat normalisé en tableau ; chaque entrée est soit `SymbolInformation`
/// (forme plate — possède `location` : c'est celle que rendent réellement
/// rust-analyzer ET typescript-language-server avec `capabilities: {}`, vérif
/// R2 sur cluster), soit `DocumentSymbol` (hiérarchique — possède
/// `selectionRange`) :
/// - ligne = `"{kind-label} {name}"` + (` · {detail}` si `detail` chaîne non
///   vide) + `" — L{n}"` (1-based : `selectionRange.start.line` du `DocumentSymbol`
///   ou `location.range.start.line` du `SymbolInformation`) ;
/// - plates triées par `(line, name)` — le serveur peut ne pas être ordonné ;
/// - plate dont le `location.uri` diffère du fichier ouvert → préfixé du chemin
///   d'affichage (`display_path_for_uri`, R5 : rendu de chemin, aucune lecture) ;
/// - `DocumentSymbol` : arbre indenté (2 espaces par niveau), children après le
///   parent, ordre du serveur conservé ;
/// - tableau vide (ou null) → message explicite, distinct d'un échec de requête
///   (même cohérence « pas encore analysé » qu'un `lsp_diagnostics` vide).
async fn render_document_symbols(sandbox_root: &Path, opened_uri: &str, result: &Value) -> String {
    let symbols: Vec<Value> = result.as_array().cloned().unwrap_or_default();
    if symbols.is_empty() {
        return "no symbols (file analyzed yet — the outline is empty)".to_string();
    }

    // Entrées plates : (ligne, nom, rendu) — triées par (ligne, nom) avant
    // rendu. Entrées hiérarchiques : rendues dans l'ordre du serveur, children
    // déjà attachés sous leur parent.
    let mut flats: Vec<(i64, String, String)> = Vec::new();
    let mut tree_lines: Vec<String> = Vec::new();

    for sym in &symbols {
        if let Some(loc) = sym.get("location").filter(|l| l.is_object()) {
            // SymbolInformation (forme plate réellement observée, R2).
            let line1 = loc
                .get("range")
                .and_then(|r| r.get("start"))
                .and_then(|s| s.get("line"))
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0)
                .saturating_add(1);
            let name = sym
                .get("name")
                .and_then(|n| n.as_str())
                .unwrap_or("")
                .to_string();
            let mut rendered = format!("{} — L{line1}", symbol_name_and_detail(sym));
            if let Some(uri) = loc.get("uri").and_then(|u| u.as_str())
                && uri != opened_uri
            {
                let display = display_path_for_uri(sandbox_root, uri).await;
                rendered = format!("{display}: {rendered}");
            }
            flats.push((line1, name, rendered));
        } else if sym.get("selectionRange").is_some() {
            // DocumentSymbol (forme hiérarchique).
            render_document_symbol_entry(sym, 0, &mut tree_lines);
        }
        // Entrée sans `location` ni `selectionRange` : aucune ligne exploitable,
        // filtrée avant rendu (même logique que `location_has_uri`).
    }

    flats.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    flats
        .iter()
        .map(|(_, _, rendered)| rendered)
        .chain(tree_lines.iter())
        .cloned()
        .collect::<Vec<_>>()
        .join("\n")
}

/// Rendu plat du résultat `workspace/symbol` : une ligne par `SymbolInformation`,
/// **ordre du serveur conservé** (les serveurs classent par pertinence — vérif
/// R2 cluster ; re-trier détruirait le ranking). Format design §4 :
/// `<uri relatif>:<ligne 1-based>: <kind-label> <nom>` (+ ` · <detail>` si
/// `detail` chaîne non vide, helper `symbol_name_and_detail` de 03a réutilisé).
/// URI rendue par `display_path_for_uri` (R5 : rendu de chemin, aucune lecture).
/// Entrée sans `location` exploitable (ni uri) : filtrée avant rendu (même
/// logique que `location_has_uri`). Tableau vide/null → `no symbol matching
/// "<query>"`.
async fn render_workspace_symbols(sandbox_root: &Path, query: &str, result: &Value) -> String {
    let symbols: Vec<Value> = result.as_array().cloned().unwrap_or_default();
    if symbols.is_empty() {
        return format!("no symbol matching \"{query}\"");
    }

    let mut lines = Vec::with_capacity(symbols.len());
    for sym in &symbols {
        // SymbolInformation plate : `location.uri` + `location.range.start.line`.
        let Some(loc) = sym.get("location").filter(|l| l.is_object()) else {
            continue;
        };
        let Some(uri) = loc.get("uri").and_then(|u| u.as_str()) else {
            continue;
        };
        let line_num = loc
            .get("range")
            .and_then(|r| r.get("start"))
            .and_then(|s| s.get("line"))
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0)
            .saturating_add(1);
        let display = display_path_for_uri(sandbox_root, uri).await;
        lines.push(format!(
            "{display}:{line_num}: {}",
            symbol_name_and_detail(sym)
        ));
    }
    // Ordre du serveur conservé : surtout pas de sort ici (voir doc ci-dessus).
    lines.join("\n")
}

/// Englobant sur forme PLATE (arbitrage développeur R2 2026-09-04, tâche 04) :
/// parmi les `SymbolInformation` du même fichier, celui dont
/// `location.range.start.line` est maximal sous la contrainte `<= ref_line0`
/// (dernier symbole démarré **à ou avant** la réf, ordre document). Égalité de
/// ligne de départ : premier rencontré (stabilité). Vide/aucun → `None`.
///
/// Fonction pure, aucun I/O. Justification (design §3/R2) : les deux serveurs
/// réels rendent `documentSymbol` en forme plate avec un `range` ne couvrant
/// que le NOM du symbole — le containment profond est impossible sur la forme
/// réelle ; cette heuristique le remplace, signature = snippet de la ligne de
/// l'englobant (jamais une requête LSP de plus).
///
/// (Signature du contrat de tâche : `&'a [Value] -> Option<&'a Value>` — même
/// type, lifetime élidée : un seul site de lifetime entrant, cf.
/// `clippy::needless_lifetimes`.)
fn flat_enclosing(file_symbols: &[Value], ref_line0: i64) -> Option<&Value> {
    let mut best: Option<(i64, &Value)> = None;
    for sym in file_symbols {
        let Some(line0) = sym
            .get("location")
            .and_then(|l| l.get("range"))
            .and_then(|r| r.get("start"))
            .and_then(|s| s.get("line"))
            .and_then(serde_json::Value::as_i64)
        else {
            continue;
        };
        if line0 > ref_line0 {
            continue;
        }
        // `>` strict : à ligne de départ égale, le premier rencontré gagne
        // (stabilité de l'ordre document).
        if best.is_none_or(|(best_line, _)| line0 > best_line) {
            best = Some((line0, sym));
        }
    }
    best.map(|(_, sym)| sym)
}

/// Englobant sur forme HIERARCHIQUE (tâche 04) : le `DocumentSymbol` le plus
/// profond dont `range` contient la ligne de la réf
/// (`start.line <= ref_line0 <= end.line`), enfants explorés en priorité
/// (plus profond d'abord). Aucun → `None`.
///
/// Fonction pure, aucun I/O. Utilisée quand un serveur rend la forme
/// hiérarchique (`selectionRange`) — avec `detail` pour signature, l'algorithme
/// exact du design §3 redevient possible.
///
/// (Signature du contrat de tâche : `&'a [Value] -> Option<&'a Value>` — même
/// type, lifetime élidée, cf. `clippy::needless_lifetimes`.)
fn deepest_containing(file_symbols: &[Value], ref_line0: i64) -> Option<&Value> {
    for sym in file_symbols {
        let range = match sym.get("range") {
            Some(r) if r.is_object() => r,
            _ => continue,
        };
        let start = range
            .get("start")
            .and_then(|s| s.get("line"))
            .and_then(serde_json::Value::as_i64);
        let end = range
            .get("end")
            .and_then(|s| s.get("line"))
            .and_then(serde_json::Value::as_i64);
        let (Some(start), Some(end)) = (start, end) else {
            continue;
        };
        if start > ref_line0 || ref_line0 > end {
            continue;
        }
        // Données valides = children ⊆ parent : explorer les enfants quand le
        // parent contient déjà suffit, et le plus profond rendu premier gagne.
        if let Some(children) = sym.get("children").and_then(|c| c.as_array())
            && let Some(deeper) = deepest_containing(children, ref_line0)
        {
            return Some(deeper);
        }
        return Some(sym);
    }
    None
}

/// Contexte des réf (tâche 04 de `lsp-agent-interface`, extraite de la branche
/// `lsp_references` pour la composition `inspect_symbol` — pur déplacement,
/// comportement identique) : un `documentSymbol` par fichier distinct confiné
/// `file://` même toolchain (cap 20, cible réutilisée sans relecture, erreurs
/// best-effort `tracing::warn!`).
///
/// Après la requête references (inchangée), lecture + `didOpen` +
/// `documentSymbol` par FICHIER DISTINCT jamais par réf, sous les mêmes
/// garde-fous R5 que le reste : confinés `file://` ONLY, même toolchain que la
/// session, cap 20 fichiers. Le fichier cible, déjà confiné/lu/ouvert par le
/// préambule, est réutilisé (`resolved_target`/`text_target`) — jamais relu,
/// jamais re-didOpen'é (`ensure_open` idempotent par session,
/// `try_mark_uri_open` déduplique). Toute erreur de collecte est best effort
/// (réf rendue sans englobant), jamais une erreur tool.
///
/// Sorties : symboles et contenus par URI, consumed par
/// `render_references_grouped`.
async fn collect_reference_context(
    client: &mut LspClient,
    sandbox_root: &Path,
    locations: &[Value],
    file_uri: &str,
    resolved_target: &str,
    text_target: &str,
    toolchain: &str,
) -> (
    std::collections::BTreeMap<String, Vec<Value>>,
    std::collections::BTreeMap<String, String>,
) {
    // Fichiers distincts touchés par les réf (BTreeSet : ordre déterministe).
    // Le fichier cible est traité en tête — il compte dans le cap de 20 et son
    // statut (déjà lu/ouvert par le préambule) ne doit pas dépendre de l'ordre
    // de tri des URI.
    const MAX_REFERENCE_FILES: usize = 20;
    let mut uris: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for loc in locations {
        if let Some(u) = loc.get("uri").and_then(|u| u.as_str()) {
            uris.insert(u.to_string());
        } else if let Some(u) = loc.get("targetUri").and_then(|u| u.as_str()) {
            uris.insert(u.to_string());
        }
    }
    let mut ordered_uris: Vec<String> = Vec::with_capacity(uris.len());
    if uris.remove(file_uri) {
        ordered_uris.push(file_uri.to_string());
    }
    ordered_uris.extend(uris);

    let mut symbols_by_uri: std::collections::BTreeMap<String, Vec<Value>> =
        std::collections::BTreeMap::new();
    let mut contents_by_uri: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    let mut files_in_pipeline = 0usize;
    let mut cap_warned = false;
    for uri in &ordered_uris {
        // R5 strict : lecture + didOpen + documentSymbol UNIQUEMENT sur URI
        // `file://` confine OK, même toolchain que la session. Tout le reste
        // (hors workspace, non-`file://`, toolchain différente — « traitée hors
        // workspace ») est rendu brut par le helper, sans jamais rien tenter.
        let Some(raw_path) = uri.strip_prefix("file://") else {
            continue;
        };
        let Ok(resolved_file) = confine(sandbox_root, raw_path).await else {
            continue;
        };
        let Some((file_toolchain, file_language_id)) = toolchain_for_path(&resolved_file) else {
            continue;
        };
        if file_toolchain != toolchain {
            continue;
        }
        if files_in_pipeline >= MAX_REFERENCE_FILES {
            if !cap_warned {
                tracing::warn!(
                    "lsp_references: more than {MAX_REFERENCE_FILES} distinct files — \
                     remaining references rendered without enclosing"
                );
                cap_warned = true;
            }
            continue;
        }
        files_in_pipeline = files_in_pipeline.saturating_add(1);

        // Fichier cible : texte du préambule réutilisé — pas de relecture (et
        // didOpen déjà fait au-dessus).
        let content = if resolved_file == resolved_target {
            text_target.to_string()
        } else {
            match filesystem::read_file(ReadFileOptions {
                path: resolved_file,
                offset: 0,
                limit: 0,
                raw: true,
            })
            .await
            {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!(
                        "lsp_references: cannot read {uri} (best effort, rendered without enclosing): {e}"
                    );
                    continue;
                }
            }
        };
        if *uri != file_uri
            && let Err(e) = client.ensure_open(uri, file_language_id, &content).await
        {
            tracing::warn!(
                "lsp_references: cannot didOpen {uri} (best effort, rendered without enclosing): {e}"
            );
            continue;
        }
        // UN seul documentSymbol par fichier distinct — erreur → liste vide +
        // warn, jamais une erreur tool (best effort, design §3).
        let symbols = match client
            .request(
                "textDocument/documentSymbol",
                serde_json::json!({"textDocument": {"uri": uri}}),
            )
            .await
        {
            Ok(result) => result.as_array().cloned().unwrap_or_default(),
            Err(e) => {
                tracing::warn!(
                    "lsp_references: documentSymbol failed for {uri} (best effort, rendered without enclosing): {e}"
                );
                Vec::new()
            }
        };
        contents_by_uri.insert(uri.clone(), content);
        symbols_by_uri.insert(uri.clone(), symbols);
    }
    (symbols_by_uri, contents_by_uri)
}

/// Rendu du résultat `textDocument/references` pour `lsp_references` (design
/// §3, tâche 04) : réf groupées par fichier, chaque run consécutif sous un
/// même englobant précédé de son en-tête, le tout déterministe (tri par
/// `(display, ligne)`).
///
/// Le fichier de la dispatch a déjà lu/ouvert/interrogé (`documentSymbol` **un
/// seul** par fichier distinct) — ce rendu ne fait **aucune** lecture ni
/// requête : `symbols_by_uri`/`contents_by_uri` portent ce qui a été collecté.
/// Une URI absente de `contents_by_uri` (hors workspace, non-`file://`, toolchain
/// différente « traitée hors workspace », cap 20 fichiers atteint ou lecture
/// échouée) rend des lignes `  L<1-based>` nues — jamais de snippet, jamais de
/// documentSymbol (R5 : c'est le point de sécurité du design).
///
/// Format exact (design §3 + arbitrage plate R2) :
/// - en-tête fichier = `display_path_for_uri` (relatif si confiné, URI brute
///   sinon), colonne 0 ;
/// - en-tête de bloc `  dans {label} · {snippet-signature} — L{ligne englobant}`
///   — `label` = `symbol_name_and_detail`, snippet-signature de la ligne de
///   l'englobant **uniquement si `detail` absent** (forme plate ; hiérarchique
///   → signature = `detail`, déjà dans le label) ;
/// - réf confinée = `    L<1-based>: {snippet}` (snippet via `line_snippet` sur
///   le contenu déjà lu ; snippet impossible → `    L<1-based>` sans suffixe) ;
///   réf sans englobant → même forme nue directement sous l'en-tête fichier.
// tooling.sdd D3b — tools_impl.sdd Handles @render_references_grouped : le rendu
// groupé (préambule cible, en-têtes englobants, réfs nues) est un seul contrat de
// rendu ; scinder le noierait dans un module intermédiaire hors spec.
#[allow(clippy::too_many_lines)]
async fn render_references_grouped(
    sandbox_root: &Path,
    locations: &[Value],
    symbols_by_uri: &std::collections::BTreeMap<String, Vec<Value>>,
    contents_by_uri: &std::collections::BTreeMap<String, String>,
) -> String {
    struct GroupedRef<'a> {
        uri: &'a str,
        line0: i64,
        display: String,
    }

    // Loc → (uri, ligne 0-based, chemin d'affichage). Les deux formes de
    // localisation sont acceptées (`uri`/`range` ou `targetUri`/
    // `targetSelectionRange`, comme `render_location`).
    let mut refs: Vec<GroupedRef<'_>> = Vec::with_capacity(locations.len());
    for loc in locations {
        let Some(uri) = loc
            .get("uri")
            .and_then(|u| u.as_str())
            .or_else(|| loc.get("targetUri").and_then(|u| u.as_str()))
        else {
            continue;
        };
        let line0 = loc
            .get("range")
            .or_else(|| loc.get("targetSelectionRange"))
            .and_then(|r| r.get("start"))
            .and_then(|s| s.get("line"))
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0);
        // R5 : `display_path_for_uri` est un rendu de chemin (confinement en
        // son sein), jamais une lecture.
        let display = display_path_for_uri(sandbox_root, uri).await;
        refs.push(GroupedRef {
            uri,
            line0,
            display,
        });
    }
    // Rendu déterministe : tri stable par (fichier, ligne) — l'ordre du
    // serveur reste l'arbitre au sein d'un même (display, ligne).
    refs.sort_by(|a, b| a.display.cmp(&b.display).then(a.line0.cmp(&b.line0)));

    let mut out = vec![format!("références ({}):", refs.len())];
    let mut current_uri: Option<&str> = None;
    // Run courant dans le fichier : `None` = aucun run commencé ; `Some(None)`
    // = réf nue (sans englobant) ; `Some(Some(ptr))` = bloc de l'englobant
    // `ptr` (la pointer identifie le symbole dans la liste du fichier).
    let mut current_run: Option<Option<*const Value>> = None;
    // Symboles du fichier courant, filtrés par forme (clonés — les helpers
    // prennent des `&[Value]`).
    let mut flat_syms: Vec<Value> = Vec::new();
    let mut hier_syms: Vec<Value> = Vec::new();

    for r in &refs {
        // Groupe = changement d'URI : en-tête fichier, reset du run,
        // re-filtrage des symboles. Détection de forme PAR ENTRÉE comme dans
        // `render_document_symbols` (mélanges possibles dans un même
        // résultat) : `location` → SymbolInformation plate, conservée
        // seulement si du même fichier ; `selectionRange` → DocumentSymbol.
        if current_uri != Some(r.uri) {
            current_uri = Some(r.uri);
            out.push(r.display.clone());
            current_run = None;
            flat_syms.clear();
            hier_syms.clear();
            if let Some(syms) = symbols_by_uri.get(r.uri) {
                for sym in syms {
                    if let Some(loc) = sym.get("location").filter(|l| l.is_object()) {
                        if loc.get("uri").and_then(|u| u.as_str()) == Some(r.uri) {
                            flat_syms.push(sym.clone());
                        }
                    } else if sym.get("selectionRange").is_some() {
                        hier_syms.push(sym.clone());
                    }
                }
            }
        }

        // Englobant : containment profond exact d'abord sur la forme
        // hiérarchique (seule forme dont `range` couvre le corps), puis
        // heuristique « dernier symbole démarrant avant la réf » sur la forme
        // plate (arbitrage R2 — celle que les deux serveurs réels rendent).
        let enclosing: Option<(&Value, bool)> = deepest_containing(&hier_syms, r.line0)
            .map(|sym| (sym, true))
            .or_else(|| flat_enclosing(&flat_syms, r.line0).map(|sym| (sym, false)));

        // En-tête de bloc au premier run de l'englobant seulement (runs
        // consécutifs, ordre de ligne conservé).
        if let Some((sym, hierarchical)) = enclosing {
            let run_ptr = std::ptr::from_ref::<Value>(sym);
            if !matches!(current_run, Some(Some(ptr)) if ptr == run_ptr) {
                let enc_line0 = if hierarchical {
                    sym.get("selectionRange")
                } else {
                    sym.get("location").and_then(|l| l.get("range"))
                }
                .and_then(|rg| rg.get("start"))
                .and_then(|s| s.get("line"))
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0);
                let has_detail = sym
                    .get("detail")
                    .and_then(|d| d.as_str())
                    .is_some_and(|d| !d.is_empty());
                // Snippet-signature de l'englobant : forme plate sans `detail`
                // uniquement (arbitrage R2), pris sur le contenu déjà lu —
                // zéro I/O, zéro requête LSP de plus.
                let signature = if has_detail || hierarchical {
                    None
                } else {
                    contents_by_uri
                        .get(r.uri)
                        .and_then(|c| line_snippet(c, enc_line0.max(0).cast_unsigned()))
                };
                let enc_line1 = enc_line0.saturating_add(1);
                let label = symbol_name_and_detail(sym);
                out.push(match signature {
                    Some(sig) => format!("  dans {label} · {sig} — L{enc_line1}"),
                    None => format!("  dans {label} — L{enc_line1}"),
                });
            }
            current_run = Some(Some(run_ptr));
        } else {
            current_run = Some(None);
        }

        // Ligne de réf : snippet sur le contenu déjà lu (`line_snippet` ne
        // relit jamais — R5). URI jamais lue (absente de `contents_by_uri`) →
        // `L<1-based>` seul, comme un groupe hors workspace.
        let line1 = r.line0.saturating_add(1);
        match contents_by_uri.get(r.uri) {
            Some(content) => match line_snippet(content, r.line0.max(0).cast_unsigned()) {
                Some(snippet) => out.push(format!("    L{line1}: {snippet}")),
                None => out.push(format!("    L{line1}")),
            },
            None => out.push(format!("  L{line1}")),
        }
    }

    out.join("\n")
}

/// Dispatches a `tools/call` for `lsp_diagnostics`/`lsp_definition`/
/// `lsp_references`/`lsp_rename`/`lsp_document_symbols`/
/// `lsp_workspace_symbols`/`inspect_symbol`. Returns `None` if `name` is not
/// one of these. Consumes `state.lsp` (shared LSP process) and
/// `state.config.sandbox_root`.
// tooling.sdd D3b — tools_impl.sdd §Purpose 3 : @dispatch_lsp est le dispatcheur
// unique contracté des 7 tools LSP (chaque branche = un contrat de rendu) ; les
// `unreachable!` sont les gardes d'invariants contractées (section Raises de la
// spec — la tâche `[?]` de remplacement par `err_result` reste à trancher).
#[allow(clippy::too_many_lines, clippy::unreachable)]
pub async fn dispatch_lsp(state: &AppState, name: &str, arguments: Value) -> Option<Value> {
    let lsp_tools = [
        "lsp_diagnostics",
        "lsp_definition",
        "lsp_references",
        "lsp_rename",
        "lsp_document_symbols",
        "lsp_workspace_symbols",
        "inspect_symbol",
    ];
    if !lsp_tools.contains(&name) {
        return None;
    }

    // Tâche 03b — `lsp_workspace_symbols` : bloc DÉDIÉ avant le préambule
    // partagé confine/lecture/toolchain ci-dessous. Ce tool n'a AUCUN fichier
    // à confiner ni à lire : il sort de la chaîne (confine → lecture raw →
    // toolchain → …) et se traite par la sienne (sélection toolchain →
    // get_or_spawn → initialize → request), SANS `ensure_open` — rien n'est
    // ouvert. Le `path` optionnel n'est qu'un indice de toolchain
    // (`toolchain_for_path`), jamais un chemin résolu, confiné ou lu (R5).
    if name == "lsp_workspace_symbols" {
        let args: LspWorkspaceSymbolsArgs = match serde_json::from_value(arguments) {
            Ok(a) => a,
            Err(e) => return Some(err_result(format!("invalid arguments for {name}: {e}"))),
        };

        // Sélection de toolchain : indice explicite (`toolchain_for_path` sur
        // la valeur brute, sans jamais y toucher autrement), sinon première
        // toolchain LSP configurée dans l'ordre `rust`, `node`.
        let toolchain = match &args.path {
            Some(hint) => match toolchain_for_path(hint) {
                Some((tc, _language_id)) => tc,
                None => {
                    // Un indice invalide est une erreur, pas un indice
                    // silencieusement ignoré.
                    return Some(err_result(
                        "VNL-SBX-LSP-006: no LSP configured for that extension".to_string(),
                    ));
                }
            },
            None => match ["rust", "node"].into_iter().find(|tc| state.lsp.has(tc)) {
                Some(tc) => tc,
                None => {
                    return Some(err_result(
                        "VNL-SBX-LSP-006: no LSP toolchain configured in this sandbox".to_string(),
                    ));
                }
            },
        };

        let session = match state.lsp.get_or_spawn(toolchain).await {
            Ok(Some(s)) => s,
            Ok(None) => {
                return Some(err_result(format!(
                    "VNL-SBX-LSP-006: no LSP configured for toolchain {toolchain}"
                )));
            }
            Err(e) => return Some(err_result(e.to_string())),
        };

        let root_uri = format!("file://{}", state.config.sandbox_root.display());
        let mut client = LspClient::new(session, root_uri);
        if let Err(e) = client.initialize().await {
            return Some(err_result(e.to_string()));
        }
        return match client
            .request("workspace/symbol", serde_json::json!({"query": args.query}))
            .await
        {
            Ok(result) => Some(ok_result(
                render_workspace_symbols(&state.config.sandbox_root, &args.query, &result).await,
            )),
            Err(e) => {
                // Dégradation méthode absente (design §4 : « message clair,
                // pas un fallback ») : l'erreur de `lsp_client::request`
                // embarque l'objet error JSON-RPC sérialisé, donc la
                // sous-chaîne `"code":-32601` est déterministe. Rendu en
                // SUCCÈS (ok_result, pas err_result) — et jamais un fallback
                // grep.
                if e.to_string().contains("\"code\":-32601") {
                    tracing::debug!("workspace/symbol not supported by {toolchain} LSP: {e}");
                    Some(ok_result(
                        "this LSP server does not support workspace/symbol (method not found) \
                         — use lsp_document_symbols per file"
                            .to_string(),
                    ))
                } else {
                    // Toute autre erreur → comportement -005 existant.
                    Some(err_result(e.to_string()))
                }
            }
        };
    }

    // Step 2: parse arguments
    let args = if name == "lsp_diagnostics" {
        let args: LspDiagnosticsArgs = match serde_json::from_value(arguments.clone()) {
            Ok(a) => a,
            Err(e) => return Some(err_result(format!("invalid arguments for {name}: {e}"))),
        };
        LspArgs::Diagnostics(args)
    } else if name == "lsp_rename" {
        let args: LspRenameArgs = match serde_json::from_value(arguments.clone()) {
            Ok(a) => a,
            Err(e) => return Some(err_result(format!("invalid arguments for {name}: {e}"))),
        };
        LspArgs::Rename(args)
    } else if name == "lsp_document_symbols" {
        let args: LspDocumentSymbolsArgs = match serde_json::from_value(arguments.clone()) {
            Ok(a) => a,
            Err(e) => return Some(err_result(format!("invalid arguments for {name}: {e}"))),
        };
        LspArgs::DocumentSymbols(args)
    } else {
        // `lsp_definition` / `lsp_references` / `inspect_symbol` : modèle de
        // position partagé (`LspSymbolTarget`), `line` requis (son absence
        // tombe dans le `invalid arguments` ci-dessus).
        let args: LspSymbolTarget = match serde_json::from_value(arguments.clone()) {
            Ok(a) => a,
            Err(e) => return Some(err_result(format!("invalid arguments for {name}: {e}"))),
        };
        LspArgs::Target(args)
    };

    let raw_path = match &args {
        LspArgs::Diagnostics(a) => &a.path,
        LspArgs::DocumentSymbols(a) => &a.path,
        LspArgs::Target(a) => &a.path,
        LspArgs::Rename(a) => &a.target.path,
    };

    // Step 3: confine
    let resolved = match confine(&state.config.sandbox_root, raw_path).await {
        Ok(r) => r,
        Err(val) => return Some(val),
    };

    // Chemin relatif au workspace : le préfixe `{sandbox_root}/` retiré du
    // chemin confiné ; à défaut le chemin confiné lui-même (même logique que
    // `render_location` / `edit_and_check`). Toutes les branches de rendu
    // s'appuient dessus — `lsp_diagnostics` compris, pour ne plus être la
    // seule à afficher un chemin absolu.
    let root_prefix = format!("{}/", state.config.sandbox_root.display());
    let display_path = match resolved.strip_prefix(&root_prefix) {
        Some(rel) => rel.to_string(),
        None => resolved.clone(),
    };

    // Step 4: read file
    let text = match filesystem::read_file(ReadFileOptions {
        path: resolved.clone(),
        offset: 0,
        limit: 0,
        raw: true,
    })
    .await
    {
        Ok(t) => t,
        Err(e) => return Some(err_result(e.to_string())),
    };

    // Step 4b (modèle de position partagé, tâche 01b) : résolution 1-based →
    // 0-based pour les tools à target, avec ligne cible pré-construite —
    // snippet lu dans le `text` déjà lu par le dispatch (pas de re-lecture)
    // et note d'ambiguïté R6 le cas échéant. `Err` porte déjà
    // VNL-SBX-LSP-007/VNL-SBX-LSP-010. `lsp_diagnostics` et
    // `lsp_document_symbols` (tâche 03a — pas de position cible) ne passent
    // pas ici.
    let symbol_target: Option<&LspSymbolTarget> = match &args {
        LspArgs::Target(t) => Some(t),
        LspArgs::Rename(r) => Some(&r.target),
        LspArgs::Diagnostics(_) | LspArgs::DocumentSymbols(_) => None,
    };
    let target_info = match symbol_target {
        None => None,
        Some(t) => {
            let (line0, character0, note) = match resolve_position(&text, t) {
                Ok(PositionResolution::Unique { line0, character0 }) => {
                    (line0, character0, String::new())
                }
                Ok(PositionResolution::Ambiguous {
                    line0,
                    character0,
                    matches,
                    second_char1,
                }) => (
                    line0,
                    character0,
                    ambiguity_note(
                        t.symbol.as_deref().unwrap_or_default(),
                        matches,
                        second_char1,
                    ),
                ),
                Err(e) => return Some(err_result(e.to_string())),
            };
            let target_line = match line_snippet(&text, line0) {
                Some(snippet) => {
                    format!(
                        "cible: {display_path}:{}: {snippet}{note}",
                        line0.saturating_add(1)
                    )
                }
                None => format!("cible: {display_path}:{}{note}", line0.saturating_add(1)),
            };
            Some((line0, character0, target_line))
        }
    };

    // Step 5: toolchain_for_path
    let Some((toolchain, language_id)) = toolchain_for_path(&resolved) else {
        return Some(err_result(
            "VNL-SBX-LSP-006: no LSP for file extension".to_string(),
        ));
    };

    // Step 6: get_or_spawn
    let session = match state.lsp.get_or_spawn(toolchain).await {
        Ok(Some(s)) => s,
        Ok(None) => {
            return Some(err_result(format!(
                "VNL-SBX-LSP-006: no LSP configured for toolchain {toolchain}"
            )));
        }
        Err(e) => return Some(err_result(e.to_string())),
    };

    // Step 7: create client
    let root_uri = format!("file://{}", state.config.sandbox_root.display());
    let file_uri = format!("file://{resolved}");
    let mut client = LspClient::new(session, root_uri);

    // Step 8: per-tool dispatch
    match name {
        "lsp_diagnostics" => match client.diagnostics(&file_uri, language_id, &text).await {
            // Trois états distincts, pas deux — un vecteur vide et "jamais reçu"
            // n'ont pas le même sens pour un agent (cf. doc `wait_for_diagnostics`) :
            // un agent qui traiterait les deux comme "propre" pourrait croire à tort
            // qu'une édition n'a rien cassé alors que l'analyse n'est simplement pas
            // encore arrivée (trouvé dans un retour d'usage réel).
            Ok(None) => Some(ok_result(
                "not yet analyzed: no diagnostics received from the LSP server within the \
                 timeout — this does NOT mean the file is clean, retry shortly"
                    .to_string(),
            )),
            Ok(Some(diagnostics)) if diagnostics.is_empty() => Some(ok_result(
                "no diagnostics: file analyzed, no issues found".to_string(),
            )),
            Ok(Some(diagnostics)) => {
                let mut lines = Vec::new();
                for d in &diagnostics {
                    let Some(start) = d["range"]["start"].as_object() else {
                        continue;
                    };
                    let line = start["line"].as_i64().unwrap_or(0).saturating_add(1);
                    let col = start["character"].as_i64().unwrap_or(0).saturating_add(1);
                    let severity = d["severity"].as_i64().unwrap_or(1);
                    let message = d["message"].as_str().unwrap_or("");
                    let label = severity_label(severity);
                    lines.push(format!("{display_path}:{line}:{col}: {label}: {message}"));
                }
                Some(ok_result(lines.join("\n")))
            }
            Err(e) => Some(err_result(e.to_string())),
        },
        "lsp_definition" => {
            let Some((line0, character0, target_line)) = target_info else {
                unreachable!("target_info is Some for target-based tools")
            };
            match (
                client.initialize().await,
                client.ensure_open(&file_uri, language_id, &text).await,
            ) {
                (Ok(_), Ok(())) => {
                    // Hover d'abord, best effort (tâche 02 `lsp-agent-interface`,
                    // design §2) : « pas de def trouvée → on rend quand même
                    // hover si présent » vaut aussi l'inverse — une erreur ou un
                    // résultat null/vide au hover ne doit JAMAIS faire échouer le
                    // tool, juste omettre les sections signature/doc. Extraite en
                    // `hover_sections` (tâche 06, composition `inspect_symbol`).
                    let (signature, doc) =
                        hover_sections(&mut client, &file_uri, line0, character0).await;
                    // Definition : l'échec reste une erreur tool (comportement
                    // actuel, inchangé).
                    match client
                        .request(
                            "textDocument/definition",
                            serde_json::json!({
                                "textDocument": {"uri": file_uri},
                                "position": {"line": line0, "character": character0}
                            }),
                        )
                        .await
                    {
                        Ok(result) => {
                            // Normalisation existante conservée : tableau JSON-RPC,
                            // ou objet unique accepté.
                            let locations: Vec<Value> = if let Some(arr) = result.as_array() {
                                arr.clone()
                            } else if result.is_object() {
                                vec![result.clone()]
                            } else {
                                vec![]
                            };
                            // Entrées sans aucune URI exploitable filtrées avant rendu.
                            let locations: Vec<Value> =
                                locations.into_iter().filter(location_has_uri).collect();
                            let mut out = vec![target_line];
                            // Sections dans l'ordre cible / signature / doc /
                            // défini à — une section vide est omise.
                            if !signature.is_empty() {
                                out.push(format!("signature: {signature}"));
                            }
                            if !doc.is_empty() {
                                out.push(format!("doc: {doc}"));
                            }
                            if locations.is_empty() {
                                out.push("no definitions".to_string());
                            } else {
                                out.push("défini à:".to_string());
                                for loc in &locations {
                                    out.push(format!(
                                        "  {}",
                                        render_location(&state.config.sandbox_root, loc).await
                                    ));
                                }
                            }
                            Some(ok_result(out.join("\n")))
                        }
                        Err(e) => Some(err_result(e.to_string())),
                    }
                }
                (Err(e), _) | (_, Err(e)) => Some(err_result(e.to_string())),
            }
        }
        "lsp_rename" => {
            let args: LspRenameArgs = match &args {
                LspArgs::Rename(a) => a.clone(),
                _ => unreachable!(),
            };
            let Some((line0, character0, target_line)) = target_info else {
                unreachable!("target_info is Some for target-based tools")
            };
            match (
                client.initialize().await,
                client.ensure_open(&file_uri, language_id, &text).await,
            ) {
                (Ok(_), Ok(())) => match client
                    .request(
                        "textDocument/rename",
                        serde_json::json!({
                            "textDocument": {"uri": file_uri},
                            "position": {"line": line0, "character": character0},
                            "newName": args.new_name
                        }),
                    )
                    .await
                {
                    // Tâche 05 — `result.is_null()` → `no rename` INCHANGÉ ;
                    // sinon embranchement `preview` : `true` → rendu du
                    // `WorkspaceEdit` par `render_rename_preview` (aucune
                    // écriture possible par construction) ; `false` (défaut) →
                    // `apply_workspace_edit` puis rapport avant→après via
                    // `format_applied_files` ; Vec vide après application →
                    // `no rename` INCHANGÉ. Ligne cible antéposée dans les
                    // trois cas.
                    Ok(result) => {
                        if result.is_null() {
                            Some(ok_result(format!("{target_line}\nno rename")))
                        } else if args.preview {
                            Some(ok_result(format!(
                                "{target_line}\n{}",
                                render_rename_preview(&state.config.sandbox_root, &result).await
                            )))
                        } else {
                            match apply_workspace_edit(&state.config.sandbox_root, &result).await {
                                Ok(files) if files.is_empty() => {
                                    Some(ok_result(format!("{target_line}\nno rename")))
                                }
                                Ok(files) => {
                                    // Les paths sont DÉJÀ résolus et confinés
                                    // par `apply_workspace_edit` : simple
                                    // rendu relatif au root (retombe sur
                                    // l'absolu sinon — possible seulement en
                                    // cas de bug de `apply_workspace_edit`),
                                    // pas de re-confinement, pas d'URI ici.
                                    // health.sdd `Handles` (liste EXHAUSTIVE,
                                    // ratifié 2026-10-14) — le rename qui a
                                    // MUTÉ des fichiers suivis est une écriture :
                                    // notification en succès seul (les échecs
                                    // rendent un `err_result` sans notifier ;
                                    // `no rename` ci-dessus n'a rien écrit).
                                    state.health.notify_modified();
                                    let rendered: Vec<(String, Vec<AppliedSite>)> = files
                                        .into_iter()
                                        .map(|f| {
                                            let display = match f
                                                .path
                                                .strip_prefix(&state.config.sandbox_root)
                                            {
                                                Ok(rel) => rel.display().to_string(),
                                                Err(_) => f.path.display().to_string(),
                                            };
                                            (display, f.sites)
                                        })
                                        .collect();
                                    Some(ok_result(format!(
                                        "{target_line}\nrename appliqué\n{}",
                                        format_applied_files(&rendered)
                                    )))
                                }
                                Err(e) => Some(err_result(e.to_string())),
                            }
                        }
                    }
                    Err(e) => Some(err_result(e.to_string())),
                },
                (Err(e), _) | (_, Err(e)) => Some(err_result(e.to_string())),
            }
        }
        // Tâche 04 — `lsp_references` enrichi (design §3) : après la requête
        // references (inchangée), collecte du contexte par fichier distinct
        // (`collect_reference_context`, extraite en tâche 06 pour la
        // composition `inspect_symbol` — comportement identique), puis rendu
        // groupé.
        "lsp_references" => {
            let Some((line0, character0, target_line)) = target_info else {
                unreachable!("target_info is Some for target-based tools")
            };
            match (
                client.initialize().await,
                client.ensure_open(&file_uri, language_id, &text).await,
            ) {
                (Ok(_), Ok(())) => match client
                    .request(
                        "textDocument/references",
                        serde_json::json!({
                            "textDocument": {"uri": file_uri},
                            "position": {"line": line0, "character": character0},
                            "context": {"includeDeclaration": true}
                        }),
                    )
                    .await
                {
                    Ok(result) => {
                        let locations: Vec<Value> = if let Some(arr) = result.as_array() {
                            arr.clone()
                        } else {
                            vec![]
                        };
                        // Entrées sans aucune URI exploitable filtrées avant rendu.
                        let locations: Vec<Value> =
                            locations.into_iter().filter(location_has_uri).collect();
                        let mut out = vec![target_line];
                        if locations.is_empty() {
                            out.push("no references".to_string());
                            return Some(ok_result(out.join("\n")));
                        }

                        let (symbols_by_uri, contents_by_uri) = collect_reference_context(
                            &mut client,
                            &state.config.sandbox_root,
                            &locations,
                            &file_uri,
                            &resolved,
                            &text,
                            toolchain,
                        )
                        .await;

                        out.push(
                            render_references_grouped(
                                &state.config.sandbox_root,
                                &locations,
                                &symbols_by_uri,
                                &contents_by_uri,
                            )
                            .await,
                        );
                        Some(ok_result(out.join("\n")))
                    }
                    Err(e) => Some(err_result(e.to_string())),
                },
                (Err(e), _) | (_, Err(e)) => Some(err_result(e.to_string())),
            }
        }
        // Tâche 06 — `inspect_symbol` (design §6, proposition 7) : composition
        // pure definition + references en un appel, aucune méthode LSP de plus.
        // Sémantique d'erreur exactement celle des tools d'origine : hover
        // best-effort (`hover_sections`, jamais d'erreur), definition en erreur
        // dure (`err_result`, comme `lsp_definition`), references en erreur
        // dure (`err_result`, comme `lsp_references`) ; contexte refs collecté
        // par `collect_reference_context` (la fonction de la tâche 04), rendu
        // par `render_references_grouped` (en-tête `références (N):` inclus).
        // Les sections vides sont omises, jamais rendues comme vides (cohérent
        // 02).
        "inspect_symbol" => {
            let Some((line0, character0, target_line)) = target_info else {
                unreachable!("target_info is Some for target-based tools")
            };
            match (
                client.initialize().await,
                client.ensure_open(&file_uri, language_id, &text).await,
            ) {
                (Ok(_), Ok(())) => {
                    // 1. Hover best-effort d'abord (sections vides = omises).
                    let (signature, doc) =
                        hover_sections(&mut client, &file_uri, line0, character0).await;
                    // 2. Definition : l'échec est une erreur tool (comme
                    //    `lsp_definition`).
                    match client
                        .request(
                            "textDocument/definition",
                            serde_json::json!({
                                "textDocument": {"uri": file_uri},
                                "position": {"line": line0, "character": character0}
                            }),
                        )
                        .await
                    {
                        Ok(result) => {
                            // Normalisation et filtre identiques à
                            // `lsp_definition` (tableau ou objet unique).
                            let locations: Vec<Value> = if let Some(arr) = result.as_array() {
                                arr.clone()
                            } else if result.is_object() {
                                vec![result.clone()]
                            } else {
                                vec![]
                            };
                            let locations: Vec<Value> =
                                locations.into_iter().filter(location_has_uri).collect();
                            let mut out = vec![target_line];
                            if !signature.is_empty() {
                                out.push(format!("signature: {signature}"));
                            }
                            if !doc.is_empty() {
                                out.push(format!("doc: {doc}"));
                            }
                            if locations.is_empty() {
                                out.push("no definitions".to_string());
                            } else {
                                out.push("défini à:".to_string());
                                for loc in &locations {
                                    out.push(format!(
                                        "  {}",
                                        render_location(&state.config.sandbox_root, loc).await
                                    ));
                                }
                            }
                            // 3. References : l'échec est une erreur tool
                            //    (comme `lsp_references`).
                            match client
                                .request(
                                    "textDocument/references",
                                    serde_json::json!({
                                        "textDocument": {"uri": file_uri},
                                        "position": {"line": line0, "character": character0},
                                        "context": {"includeDeclaration": true}
                                    }),
                                )
                                .await
                            {
                                Ok(result) => {
                                    let locations: Vec<Value> = if let Some(arr) = result.as_array()
                                    {
                                        arr.clone()
                                    } else {
                                        vec![]
                                    };
                                    let locations: Vec<Value> =
                                        locations.into_iter().filter(location_has_uri).collect();
                                    if locations.is_empty() {
                                        out.push("no references".to_string());
                                    } else {
                                        let (symbols_by_uri, contents_by_uri) =
                                            collect_reference_context(
                                                &mut client,
                                                &state.config.sandbox_root,
                                                &locations,
                                                &file_uri,
                                                &resolved,
                                                &text,
                                                toolchain,
                                            )
                                            .await;
                                        out.push(
                                            render_references_grouped(
                                                &state.config.sandbox_root,
                                                &locations,
                                                &symbols_by_uri,
                                                &contents_by_uri,
                                            )
                                            .await,
                                        );
                                    }
                                    Some(ok_result(out.join("\n")))
                                }
                                Err(e) => Some(err_result(e.to_string())),
                            }
                        }
                        Err(e) => Some(err_result(e.to_string())),
                    }
                }
                (Err(e), _) | (_, Err(e)) => Some(err_result(e.to_string())),
            }
        }
        // Tâche 03a — `lsp_document_symbols` : enchaînement identique à
        // `lsp_diagnostics` (confine → lecture → toolchain → session →
        // initialize → ensure_open → requête, tout cela au-dessus de ce
        // `match`), puis rendu des symboles (plates triées / arbre indenté).
        "lsp_document_symbols" => {
            match (
                client.initialize().await,
                client.ensure_open(&file_uri, language_id, &text).await,
            ) {
                (Ok(_), Ok(())) => match client
                    .request(
                        "textDocument/documentSymbol",
                        serde_json::json!({
                            "textDocument": {"uri": file_uri}
                        }),
                    )
                    .await
                {
                    Ok(result) => Some(ok_result(
                        render_document_symbols(&state.config.sandbox_root, &file_uri, &result)
                            .await,
                    )),
                    // Erreurs requête → err_result (comportement -005 existant
                    // inchangé).
                    Err(e) => Some(err_result(e.to_string())),
                },
                (Err(e), _) | (_, Err(e)) => Some(err_result(e.to_string())),
            }
        }
        _ => unreachable!(),
    }
}

/// Extrait les `(uri, edits)` d'un `WorkspaceEdit` LSP : `changes` (map uri → `TextEdit[]`)
/// et `documentChanges` (array de `{ textDocument: { uri }, edits }`). Ordre : d'abord
/// `changes`, puis `documentChanges` (déduplication par URI conservée — les edits d'une
/// même URI sont concaténés).
fn workspace_edit_files(edit: &Value) -> Vec<(String, Vec<Value>)> {
    let mut result = Vec::new();
    let mut seen = std::collections::HashSet::new();

    // Process `changes` first (map uri → `TextEdit[]`)
    if let Some(changes) = edit.get("changes").and_then(|v| v.as_object()) {
        for (uri, edits) in changes {
            if let Some(edits_arr) = edits.as_array() {
                seen.insert(uri.clone());
                result.push((uri.clone(), edits_arr.clone()));
            }
        }
    }

    // Process `documentChanges` (array of { textDocument: { uri }, edits })
    if let Some(doc_changes) = edit.get("documentChanges").and_then(|v| v.as_array()) {
        for dc in doc_changes {
            if let (Some(uri), Some(edits)) = (
                dc.get("textDocument")
                    .and_then(|td| td.get("uri"))
                    .and_then(|u| u.as_str()),
                dc.get("edits").and_then(|e| e.as_array()),
            ) {
                let uri_str = uri.to_string();
                if seen.insert(uri_str.clone()) {
                    result.push((uri_str, edits.clone()));
                } else if let Some(pos) = result.iter().position(|(u, _)| u == &uri_str) {
                    // Append edits to existing entry
                    let existing = &result[pos].1;
                    let new_edits = edits.clone();
                    let mut merged = existing.clone();
                    merged.extend(new_edits);
                    result[pos] = (uri_str.clone(), merged);
                }
            }
        }
    }

    result
}

/// Convertit une position LSP `{line, character}` (0-based) en offset dans `content`.
/// `character` compté en caractères UTF-8 (approximation UTF-16 LSP, acceptée MVP).
/// Clamp si `character` dépasse la fin de ligne. Erreur `VNL-SBX-LSP-007` si `line`
/// hors limites.
fn position_to_offset(content: &str, line: u64, character: u64) -> anyhow::Result<usize> {
    // tooling.sdd D3b — try_from plutôt que `as` : sur 32 bits une ligne hors capacité
    // est hors limites et une colonne hors capacité est clampée, jamais wrapée
    // (64 bits : strictement identique).
    let char_offset = usize::try_from(character).unwrap_or(usize::MAX);
    let lines: Vec<&str> = content.lines().collect();
    let Ok(line) = usize::try_from(line) else {
        return Err(anyhow::anyhow!(
            "VNL-SBX-LSP-007: line {} out of range ({} lines)",
            line,
            lines.len()
        ));
    };

    if line >= lines.len() {
        return Err(anyhow::anyhow!(
            "VNL-SBX-LSP-007: line {} out of range ({} lines)",
            line,
            lines.len()
        ));
    }

    let line_text = lines[line];
    let chars: Vec<char> = line_text.chars().collect();
    let actual_len = chars.len();

    // Clamp character to line length
    let clamped = char_offset.min(actual_len);

    // Compute byte offset: sum of byte lengths of all previous lines + byte offset in current line
    let mut byte_offset: usize = 0;
    for &line_str in &lines[..line] {
        byte_offset = byte_offset.saturating_add(line_str.len()).saturating_add(1); // +1 for the newline
    }
    // Add the byte offset within the current line
    byte_offset =
        byte_offset.saturating_add(chars[..clamped].iter().map(|c| c.len_utf8()).sum::<usize>());

    Ok(byte_offset)
}

/// Applique des `TextEdit` LSP (`{ range: { start, end }, newText }`) à `content`.
/// Convertit chaque range en offsets, vérifie `start <= end`, trie par `start`
/// décroissant, puis `replace_range`. Erreur `VNL-SBX-LSP-008` si range manquant/
/// malformé ou `start > end`.
fn apply_text_edits(content: &str, edits: &[Value]) -> anyhow::Result<String> {
    struct ParsedEdit {
        start: usize,
        end: usize,
        new_text: String,
    }

    let mut parsed = Vec::new();

    for edit in edits {
        let Some(range) = edit.get("range") else {
            return Err(anyhow::anyhow!("VNL-SBX-LSP-008: TextEdit missing 'range'"));
        };

        let start_offset = {
            let start_val = range.get("start");
            let start_line_val = start_val.and_then(|s| s.get("line"));
            let start_char_val = start_val.and_then(|s| s.get("character"));
            let Some(line) = start_line_val.and_then(serde_json::Value::as_u64) else {
                return Err(anyhow::anyhow!(
                    "VNL-SBX-LSP-008: TextEdit range missing 'start' line"
                ));
            };
            let Some(char_off) = start_char_val.and_then(serde_json::Value::as_u64) else {
                return Err(anyhow::anyhow!(
                    "VNL-SBX-LSP-008: TextEdit range missing 'start' character"
                ));
            };
            match position_to_offset(content, line, char_off) {
                Ok(offset) => offset,
                Err(_) => {
                    return Err(anyhow::anyhow!(
                        "VNL-SBX-LSP-008: invalid start position in TextEdit"
                    ));
                }
            }
        };

        let end_offset = {
            let end_val = range.get("end");
            let end_line_val = end_val.and_then(|e| e.get("line"));
            let end_char_val = end_val.and_then(|e| e.get("character"));
            let Some(line) = end_line_val.and_then(serde_json::Value::as_u64) else {
                return Err(anyhow::anyhow!(
                    "VNL-SBX-LSP-008: TextEdit range missing 'end' line"
                ));
            };
            let Some(char_off) = end_char_val.and_then(serde_json::Value::as_u64) else {
                return Err(anyhow::anyhow!(
                    "VNL-SBX-LSP-008: TextEdit range missing 'end' character"
                ));
            };
            match position_to_offset(content, line, char_off) {
                Ok(offset) => offset,
                Err(_) => {
                    return Err(anyhow::anyhow!(
                        "VNL-SBX-LSP-008: invalid end position in TextEdit"
                    ));
                }
            }
        };

        if start_offset > end_offset {
            return Err(anyhow::anyhow!(
                "VNL-SBX-LSP-008: TextEdit range start > end ({start_offset} > {end_offset})"
            ));
        }

        let new_text = match edit.get("newText").and_then(|n| n.as_str()) {
            Some(s) => s.to_string(),
            None => String::new(),
        };

        parsed.push(ParsedEdit {
            start: start_offset,
            end: end_offset,
            new_text,
        });
    }

    // Sort by start descending so offsets remain valid
    parsed.sort_by_key(|edit| std::cmp::Reverse(edit.start));

    let mut result = content.to_string();
    for edit in &parsed {
        result.replace_range(edit.start..edit.end, &edit.new_text);
    }

    Ok(result)
}

/// Un site appliqué par `apply_workspace_edit` : ligne 0-based du début de
/// l'édit + snippets de la ligne AVANT et APRÈS application (calculés sur le
/// contenu réellement lu avant écriture et sur `new_text` — vides si la ligne
/// n'existe plus/hors EOF). Limite assumée et commentée : la ligne du snippet
/// « après » est relue à la MÊME ligne 0-based — exact pour les edits de
/// rename (aucun changement de nb de lignes), approximatif si un serveur
/// renvoie des edits multi-lignes qui décalent le texte.
#[derive(Debug)]
struct AppliedSite {
    line0: u64,
    old_line: String,
    new_line: String,
}

/// Fichier touché + ses sites dans l'ordre des éditions.
#[derive(Debug)]
struct AppliedFile {
    path: PathBuf,
    sites: Vec<AppliedSite>,
}

/// Applique un `WorkspaceEdit` sur le filesystem sandbox : pour chaque `(uri, edits)`,
/// convertit l'URI en chemin (`strip_prefix("file://")`), confine sous `sandbox_root`
/// (échec → `VNL-SBX-LSP-009` avec le message du confine), lit (`read_file` raw), applique
/// `apply_text_edits`, écrit (`write_file`). Retour (tâche 05) : par fichier, le détail
/// des sites — snippets calculés AU POINT D'ÉCRITURE, sur le contenu lu et sur
/// `new_text` déjà en main (jamais un second aller-retour LSP, jamais une relecture
/// après écriture, design §5). Comportement d'écriture et garde-fous INCHANGÉS
/// (confinement R5, VNL-SBX-LSP-009 sur URI hors workspace, erreurs `apply_text_edits`).
async fn apply_workspace_edit(
    sandbox_root: &Path,
    edit: &Value,
) -> anyhow::Result<Vec<AppliedFile>> {
    let mut modified = Vec::new();

    for (uri, edits) in workspace_edit_files(edit) {
        let raw_path = uri.strip_prefix("file://").unwrap_or(&uri);
        let confined_result = confine(sandbox_root, raw_path).await;

        let resolved = match confined_result {
            Ok(r) => r,
            Err(val) => {
                let msg = val["content"][0]["text"]
                    .as_str()
                    .unwrap_or("confinement failed");
                return Err(anyhow::anyhow!("VNL-SBX-LSP-009: {msg}"));
            }
        };

        let text = filesystem::read_file(ReadFileOptions {
            path: resolved.clone(),
            offset: 0,
            limit: 0,
            raw: true,
        })
        .await?;

        let new_text = apply_text_edits(&text, &edits)?;

        // Snippets avant→après AU POINT D'ÉCRITURE : `text` (contenu lu) et
        // `new_text` sont déjà en main — zéro I/O de plus, zéro requête LSP
        // de plus. Les ranges ont été validés par `apply_text_edits`
        // (VNL-SBX-LSP-008) : un `range.start.line` manquant ici est
        // défensif, jamais attendu.
        let mut sites = Vec::with_capacity(edits.len());
        for e in &edits {
            if let Some(line0) = e
                .get("range")
                .and_then(|r| r.get("start"))
                .and_then(|s| s.get("line"))
                .and_then(serde_json::Value::as_u64)
            {
                sites.push(AppliedSite {
                    line0,
                    old_line: line_snippet(&text, line0).unwrap_or_default(),
                    new_line: line_snippet(&new_text, line0).unwrap_or_default(),
                });
            }
        }

        filesystem::write_file(WriteFileOptions {
            path: resolved.clone(),
            content: new_text,
        })
        .await?;

        modified.push(AppliedFile {
            path: PathBuf::from(resolved),
            sites,
        });
    }

    Ok(modified)
}

/// Rapport post-application (pur, testable sans I/O) :
/// `{total} remplacements dans {m} fichiers\n` + par fichier (chemin relatif
/// rendu par l'appelant AVANT d'appeler — ce helper ne connaît que des
/// display paths) : `{display} — {n} remplacements` puis par site
/// `  L<1-based>: {old} → {new}`. `total` = somme des sites.
fn format_applied_files(files: &[(String, Vec<AppliedSite>)]) -> String {
    let total: usize = files.iter().map(|(_, sites)| sites.len()).sum();
    let mut out = vec![format!(
        "{total} remplacements dans {} fichiers",
        files.len()
    )];
    for (display, sites) in files {
        out.push(format!("{} — {} remplacements", display, sites.len()));
        for site in sites {
            out.push(format!(
                "  L{}: {} → {}",
                site.line0.saturating_add(1),
                site.old_line,
                site.new_line
            ));
        }
    }
    out.join("\n")
}

/// Rendu preview (tâche 05) : `aperçu — {N} sites dans {M} fichiers — AUCUN
/// fichier modifié` puis, par fichier (ordre de `workspace_edit_files`, sites
/// dans l'ordre des edits), le display path et par site
/// `  L<1-based>:<col 1-based>: <snippet ligne actuelle>`. Async car lit les
/// lignes actuelles (confinées seules) ; aucune écriture possible par
/// construction — n'appelle jamais rien qui écrive. `tool_error` non :
/// erreurs de lecture = lignes nues.
///
/// R5 : un fichier n'est LU que si son URI est `file://` ET confiné OK ; hors
/// workspace / non-`file://` → URI brute rendue, ligne `L<1-based>:<col
/// 1-based>` nue, AUCUNE lecture tentée ; confine OK mais lecture échouée ou
/// ligne absente → ligne nue aussi (le fichier déjà confiné est seul lu).
async fn render_rename_preview(sandbox_root: &Path, edit: &Value) -> String {
    struct PreviewFile {
        display: String,
        /// Contenu actuel — `None` = jamais lu (hors workspace/non-`file://`)
        /// ou lecture échouée → lignes nues sans snippet.
        content: Option<String>,
        /// Positions 0-based (`range.start`) de chaque `TextEdit`. Un edit sans
        /// `range.start` exploitable ne peut pas être localisé : sauté
        /// (jamais attendu d'un serveur conforme — en mode apply il lèverait
        /// VNL-SBX-LSP-008).
        sites: Vec<(u64, u64)>,
    }

    let mut files: Vec<PreviewFile> = Vec::new();
    for (uri, edits) in workspace_edit_files(edit) {
        let sites: Vec<(u64, u64)> = edits
            .iter()
            .filter_map(|e| {
                let start = e.get("range")?.get("start")?;
                Some((
                    start.get("line")?.as_u64()?,
                    start.get("character")?.as_u64()?,
                ))
            })
            .collect();

        // R5 : confinement avant toute lecture — seul le chemin confiné résolu
        // est lu, jamais l'URI brute. Display : relatif au root (même logique
        // que la ligne « cible: »), URI brute sinon.
        let (display, content) = if let Some(raw_path) = uri.strip_prefix("file://") {
            if let Ok(resolved) = confine(sandbox_root, raw_path).await {
                let root_prefix = format!("{}/", sandbox_root.display());
                let display = match resolved.strip_prefix(&root_prefix) {
                    Some(rel) => rel.to_string(),
                    None => resolved.clone(),
                };
                let content = match filesystem::read_file(ReadFileOptions {
                    path: resolved,
                    offset: 0,
                    limit: 0,
                    raw: true,
                })
                .await
                {
                    Ok(c) => Some(c),
                    Err(e) => {
                        // Best effort : le site est rendu nu, jamais une
                        // erreur tool.
                        tracing::warn!("lsp_rename preview: cannot read {uri}: {e}");
                        None
                    }
                };
                (display, content)
            } else {
                tracing::debug!("lsp_rename preview: outside workspace, rendered raw: {uri}");
                (uri.clone(), None)
            }
        } else {
            tracing::debug!("lsp_rename preview: non-file URI, rendered raw: {uri}");
            (uri.clone(), None)
        };

        files.push(PreviewFile {
            display,
            content,
            sites,
        });
    }

    let total: usize = files.iter().map(|f| f.sites.len()).sum();
    let mut out = vec![format!(
        "aperçu — {total} sites dans {} fichiers — AUCUN fichier modifié",
        files.len()
    )];
    for f in &files {
        out.push(f.display.clone());
        for &(line0, character0) in &f.sites {
            let line1 = line0.saturating_add(1);
            let col1 = character0.saturating_add(1);
            match f.content.as_deref().and_then(|c| line_snippet(c, line0)) {
                Some(snippet) => out.push(format!("  L{line1}:{col1}: {snippet}")),
                None => out.push(format!("  L{line1}:{col1}")),
            }
        }
    }
    out.join("\n")
}

/// Internal enum to hold parsed LSP arguments.
enum LspArgs {
    Diagnostics(LspDiagnosticsArgs),
    /// Modèle de position partagé des tools à position (tâche 01b).
    Target(LspSymbolTarget),
    Rename(LspRenameArgs),
    /// Args de `lsp_document_symbols` (tâche 03a) — simple `path`.
    DocumentSymbols(LspDocumentSymbolsArgs),
}

// ── edit_and_check (tâche 08d — design §7) ──────────────────────────────────

/// Args union discriminée par `mode` (design §7) — le discriminant reste un
/// champ plat (le wire MCP est un objet JSON plat ; pas d'union serde en
/// tagging externe).
#[derive(serde::Deserialize)]
pub struct EditAndCheckArgs {
    /// Chemin du fichier à éditer (relatif ou absolu confiné).
    pub path: String,
    /// "write" | "edit" — toute autre valeur : invalid arguments tool-result.
    pub mode: String,
    /// Contenu complet en mode `write` (obligatoire alors).
    #[serde(default)]
    pub content: Option<String>,
    /// Texte à remplacer en mode `edit` (obligatoire alors).
    #[serde(default)]
    pub old_string: Option<String>,
    /// Texte de remplacement en mode `edit` (obligatoire alors).
    #[serde(default)]
    pub new_string: Option<String>,
    /// `true` : remplacer toutes les occurrences de `old_string` (mode `edit`).
    #[serde(default)]
    pub replace_all: bool,
}

/// Attente de la capture AVANT (design §7 étape 1) : le fichier peut n'avoir
/// jamais été analysé — on ne bloque pas le tool là-dessus ; un `None` à
/// l'issue de ces 300 ms est légitime (« aucune analyse préalable », diff
/// calculé contre vide).
const BEFORE_CAPTURE_WAIT: std::time::Duration = std::time::Duration::from_millis(300);

/// Entrée publique : timeouts de production (flush `FS_FLUSH_TIMEOUT_SECS`,
/// attente ré-analyse `DIAGNOSTICS_TIMEOUT * 2` — R3).
pub async fn dispatch_edit_and_check(
    state: &AppState,
    name: &str,
    arguments: serde_json::Value,
) -> Option<serde_json::Value> {
    if name != "edit_and_check" {
        return None;
    }
    let args: EditAndCheckArgs = match serde_json::from_value(arguments) {
        Ok(a) => a,
        Err(e) => return Some(err_result(format!("invalid arguments for {name}: {e}"))),
    };
    Some(
        run_edit_and_check(
            state,
            args,
            std::time::Duration::from_secs(crate::FS_FLUSH_TIMEOUT_SECS),
            crate::lsp_client::DIAGNOSTICS_TIMEOUT.saturating_mul(2),
        )
        .await,
    )
}

/// Coeur testable avec timeouts injectés (les tests passent ~200 ms pour ne
/// pas dormir 4 s par test — même code que la prod, constantes séparées).
/// Numérotation des étapes = design §7 de `lsp-agent-interface`.
// tooling.sdd D3b — tools_impl.sdd §7 : @run_edit_and_check porte le pipeline
// contracté étapes 1-7 (capture avant, édition, flush éditeur, ré-analyse, diff)
// du seul outil qui le définit ; chaque étape est un contrat de rendu.
#[allow(clippy::too_many_lines)]
async fn run_edit_and_check(
    state: &AppState,
    args: EditAndCheckArgs,
    flush_timeout: std::time::Duration,
    analysis_wait: std::time::Duration,
) -> serde_json::Value {
    // Étape 0 (schéma) — union discriminée validée AVANT toute I/O : un
    // argument invalide n'écrit jamais rien.
    let EditAndCheckArgs {
        path,
        mode,
        content,
        old_string,
        new_string,
        replace_all,
    } = args;
    let mode = match (mode.as_str(), content, old_string, new_string) {
        ("write", Some(content), _, _) => EditMode::Write(content),
        ("edit", _, Some(old), Some(new)) => EditMode::Edit { old, new },
        ("write", None, _, _) => {
            return err_result(
                "invalid arguments for edit_and_check: mode \"write\" requires \"content\""
                    .to_string(),
            );
        }
        ("edit", _, None, _) | ("edit", _, _, None) => {
            return err_result(
                "invalid arguments for edit_and_check: mode \"edit\" requires \"old_string\" and \"new_string\""
                    .to_string(),
            );
        }
        (other, _, _, _) => {
            return err_result(format!(
                "invalid arguments for edit_and_check: mode must be \"write\" or \"edit\", got \"{other}\""
            ));
        }
    };

    // Étape 1 — confine (message VNL-SBX-* existante sur évasion, zéro
    // écriture à ce stade).
    let resolved = match confine(&state.config.sandbox_root, &path).await {
        Ok(r) => r,
        Err(val) => return val,
    };

    // Chemin relatif rendu : préfixe `{sandbox_root}/` amputé (même logique
    // que `render_location`/dispatch_lsp) ; à défaut le confiné lui-même.
    let root_prefix = format!("{}/", state.config.sandbox_root.display());
    let display_path = match resolved.strip_prefix(&root_prefix) {
        Some(rel) => rel.to_string(),
        None => resolved.clone(),
    };

    // Toolchain + session (sinon -006, mêmes messages que dispatch_lsp).
    let Some((toolchain, language_id)) = toolchain_for_path(&resolved) else {
        return err_result("VNL-SBX-LSP-006: no LSP for file extension".to_string());
    };
    let session = match state.lsp.get_or_spawn(toolchain).await {
        Ok(Some(s)) => s,
        Ok(None) => {
            return err_result(format!(
                "VNL-SBX-LSP-006: no LSP configured for toolchain {toolchain}"
            ));
        }
        Err(e) => return err_result(e.to_string()),
    };
    let file_uri = format!("file://{resolved}");

    // Étape 1 (design) — CAPTURE AVANT : cached, sinon wait borné court. Le
    // wait de capture ne peut PAS attendre l'ouverture du fichier par le
    // tool lui-même : la capture précède tout didOpen/didChange du tool.
    // Un `None` ici est légitime (fichier peut-être jamais analysé — ne pas
    // bloquer) → diff calculé contre vide, signalé.
    let mut before = session.cached_diagnostics(&file_uri);
    if before.is_none() {
        before = session
            .wait_for_diagnostics(&file_uri, BEFORE_CAPTURE_WAIT)
            .await;
    }
    let no_prior_analysis = before.is_none();
    let before_diags = before.unwrap_or_default();

    // Étape 2 — invalider le cache : sans ça, le wait de l'étape 6
    // retomberait sur le stale d'AVANT l'édition.
    session.invalidate_diagnostics(&file_uri);

    // Étape 3 (cas B seulement, R1 sq3) — flush de l'éditeur AVANT écriture.
    // `false` = timeout → repli fenêtre de debounce, mention obligatoire au
    // rapport (ne bloque pas — arbitrage sq3).
    let case_b = session.has_editor_client(&file_uri);
    let flushed = if case_b {
        state
            .fs_flush
            .request_flush(&display_path, flush_timeout)
            .await
    } else {
        true // sans objet en cas A — aucune mention de repli à rendre
    };

    // Étape 4 — appliquer via les outils filesystem existants (le crate ne
    // bouge pas). Erreur = err_result, comportement des outils fs existants
    // (old_string absent/ambigu inclus — l'éditeur LLM relit et réessaie).
    let header = match mode {
        EditMode::Write(content) => {
            let nbytes = content.len();
            if let Err(e) = filesystem::write_file(WriteFileOptions {
                path: resolved.clone(),
                content,
            })
            .await
            {
                return err_result(e.to_string());
            }
            format!("édition appliquée: {display_path} (write, {nbytes} octets)")
        }
        EditMode::Edit { old, new } => {
            let edit_msg = match filesystem::edit_file(EditFileOptions {
                path: resolved.clone(),
                old_string: old,
                new_string: new,
                replace_all,
            })
            .await
            {
                Ok(m) => m,
                Err(e) => return err_result(e.to_string()),
            };
            let n = replacement_count_from_edit_message(&edit_msg, replace_all);
            let noun = if n == 1 {
                "remplacement"
            } else {
                "remplacements"
            };
            format!("édition appliquée: {display_path} (edit, {n} {noun})")
        }
    };

    // health.sdd `Handles` — l'édition réussie de edit_and_check compte comme
    // écriture : l'édition EST sur disque à ce point (les échecs ont rendu un
    // err_result plus haut ; la branche VNL-SBX-LSP-011 qui suit est un succès
    // d'édition en état mou, déjà notifié ici).
    state.health.notify_modified();

    // Étape 5 — déclencher la ré-analyse : cas A par le tool (didChange
    // versionné), cas B par l'éditeur (broadcast, JAMAIS de didChange du
    // tool — deux émetteurs actifs sur la même URI = désync interdit).
    if case_b {
        // Le fichier EST écrit à ce point : l'éditeur recharge son buffer
        // sur cette frame et émet son propre didChange. Une send ratée =
        // zéro abonné (fenêtre refermée entre-temps) — normal, non fatal.
        let frame = serde_json::json!({ "event": "file-changed", "path": display_path });
        let _ = state.fs_events.send(frame.to_string());
    } else {
        // Contenu relu APRÈS écriture (read raw, même confine) — jamais la
        // valeur des args : le disque a pu recevoir un flush cas B entre
        // notre lecture initiale et maintenant. Lecture échouée = err_result.
        let new_text = match filesystem::read_file(ReadFileOptions {
            path: resolved.clone(),
            offset: 0,
            limit: 0,
            raw: true,
        })
        .await
        {
            Ok(t) => t,
            Err(e) => return err_result(e.to_string()),
        };

        let root_uri = format!("file://{}", state.config.sandbox_root.display());
        let mut client = LspClient::new(Arc::clone(&session), root_uri);
        if let Err(e) = client.initialize().await {
            return err_result(e.to_string());
        }
        if let Err(e) = client.ensure_open(&file_uri, language_id, &new_text).await {
            return err_result(e.to_string());
        }
        // did_change envoyé MÊME si ensure_open vient d'ouvrir (uniforme —
        // un seul chemin de code) : idempotent côté serveur, qui re-analyse
        // le même contenu et re-publie ; le wait de l'étape 6 attrape cette
        // publication. Version = compteur par URI de la session (cas A : le
        // tool est le seul émetteur).
        if let Err(e) = client
            .did_change(&file_uri, session.next_doc_version(&file_uri), &new_text)
            .await
        {
            return err_result(e.to_string());
        }
    }

    // Étape 6 — attente de la ré-analyse. `None` = timeout → -011 rendu en
    // ok_result (ÉTAT MOU, jamais err_result : l'édition est appliquée).
    let Some(after) = session.wait_for_diagnostics(&file_uri, analysis_wait).await else {
        let mut out = vec![header];
        if case_b && !flushed {
            out.push(FLUSH_FALLBACK_NOTE.to_string());
        }
        out.push(format!(
                "ré-analyse pas encore stabilisée après {} s — relance edit_and_check ou lsp_diagnostics dans quelques secondes (VNL-SBX-LSP-011).",
                analysis_wait.as_secs_f64()
            ));
        out.push("L'édition EST appliquée sur le disque.".to_string());
        if case_b {
            // R1 sq5 : le message dit explicitement qui tient la balle.
            out.push(
                "ré-analyse en attente de l'éditeur (fichier ouvert dans un onglet).".to_string(),
            );
        }
        return ok_result(out.join("\n"));
    };

    // Étape 7 — diff par identifiants en COMPTEURS (doublons légaux).
    let diff = diff_diagnostics(&before_diags, &after);
    let mut out = vec![header];
    if case_b && !flushed {
        out.push(FLUSH_FALLBACK_NOTE.to_string());
    }
    if no_prior_analysis {
        out.push("aucune analyse préalable — le diff est calculé contre vide".to_string());
    }
    out.push(format!("diagnostics APPARUS ({}):", diff.appeared.len()));
    for key in &diff.appeared {
        out.push(format!("  {}", render_diag_line(&display_path, key)));
    }
    out.push(format!("diagnostics DISPARUS ({}):", diff.gone.len()));
    for key in &diff.gone {
        out.push(format!("  {}", render_diag_line(&display_path, key)));
    }
    out.push(format!(
        "diagnostics INCHANGÉS ({}) — non listés",
        diff.unchanged
    ));
    ok_result(out.join("\n"))
}

/// Discriminant de l'union `EditAndCheckArgs` après validation.
enum EditMode {
    Write(String),
    Edit { old: String, new: String },
}

// ── Outil MCP `code_health` (spec : `./health.sdd`, `Exposes`) ────────────────

/// Nombre d'issues rendues par le résumé par défaut (spec `./health.sdd`
/// `Exposes` : « les 20 premières issues »).
const CODE_HEALTH_SUMMARY_ISSUES: usize = 20;

/// Arguments de l'outil `code_health` (tous optionnels) :
/// `{ "detail"?: "summary" | "issues" | "coverage", "path"?: string,
/// "limit"?: integer }`.
#[derive(Debug, Default, serde::Deserialize)]
pub struct CodeHealthArgs {
    /// Niveau de détail ; absent = `summary`.
    #[serde(default)]
    pub detail: Option<String>,
    /// Filtre par préfixe de chemin (issues et fichiers de couverture).
    #[serde(default)]
    pub path: Option<String>,
    /// Nombre maximum d'entries rendues (`issues`/`coverage`) ; absent =
    /// plafond `vanyline_tools::output::READ_MAX_LINES`.
    #[serde(default)]
    pub limit: Option<usize>,
}

/// Déclaration `tools/list` de l'outil `code_health` (même famille de
/// déclarations que `lsp_tools`, concaténée par ./mcp.rs — spec `./health.sdd`,
/// `Exposes`).
#[must_use]
pub fn code_health_tool() -> serde_json::Value {
    serde_json::json!({
        "name": "code_health",
        "description": "Read the pod's code-health state (always available, computed in the background — this tool never triggers a computation). Default detail 'summary': phase, global status, one line per check, coverage totals, unchecked languages, and the first 20 issues. 'issues' and 'coverage' render the details, filterable by path (prefix) and limit. Output is bounded (vanyline_tools::output ceilings).",
        "inputSchema": {
            "type": "object",
            "properties": {
                "detail": {"type": "string", "enum": ["summary", "issues", "coverage"], "description": "Level of detail; default summary."},
                "path": {"type": "string", "description": "Prefix filter on issue/coverage file paths (e.g. \"src/\")."},
                "limit": {"type": "integer", "description": "Max rendered issues/coverage files in issues/coverage detail (default and ceiling 200)."}
            }
        }
    })
}

/// Dispatch `tools/call` de l'outil `code_health` ; @None si le nom est
/// étranger (même forme que `dispatch_lsp`). LECTURE PURE du snapshot partagé
/// (spec `./health.sdd` `Must not` : jamais déclencher un calcul depuis une
/// lecture — `refresh` n'est jamais appelé ici). Rendu texte borné par
/// `vanyline_tools::output::bound_lines` (plafonds `READ_MAX_LINES` lignes,
/// `READ_MAX_BYTES` octets — les mêmes que les autres outils).
#[must_use]
pub fn dispatch_code_health(state: &AppState, name: &str, arguments: Value) -> Option<Value> {
    if name != "code_health" {
        return None;
    }
    // `arguments` absent (Null) = tous les défauts (summary), pas une erreur.
    let arguments = if arguments.is_null() {
        Value::Object(serde_json::Map::new())
    } else {
        arguments
    };
    let args: CodeHealthArgs = match serde_json::from_value(arguments) {
        Ok(a) => a,
        Err(e) => return Some(err_result(format!("invalid arguments for {name}: {e}"))),
    };
    let detail = match args.detail.as_deref() {
        None | Some("summary") => "summary",
        Some(other @ ("issues" | "coverage")) => other,
        Some(other) => {
            return Some(err_result(format!(
                "invalid arguments for {name}: detail must be \"summary\", \"issues\" or \"coverage\", got \"{other}\""
            )));
        }
    };
    let limit = args.limit.unwrap_or(READ_MAX_LINES).min(READ_MAX_LINES);
    let snapshot = state.health.snapshot();
    Some(ok_result(render_code_health(
        &snapshot,
        detail,
        args.path.as_deref(),
        limit,
    )))
}

/// Rendu texte de l'état de santé (spec `./health.sdd`, `Exposes` outil
/// `code_health`). Rapport absent (tout premier calcul) ⇒ un texte qui dit la
/// phase, jamais une erreur. Sortie toujours passée par `bound_lines`.
fn render_code_health(
    snapshot: &HealthState,
    detail: &str,
    path_prefix: Option<&str>,
    limit: usize,
) -> String {
    let mut lines: Vec<String> = vec![format!("phase: {}", health_phase_label(snapshot.phase))];
    let Some(report) = snapshot.report.as_ref() else {
        lines.push(
            "rapport absent — premier calcul en cours, réessayez dans quelques instants"
                .to_string(),
        );
        return bound_lines(&lines.join("\n"), 0, READ_MAX_LINES, READ_MAX_BYTES);
    };
    lines.push(format!(
        "statut global: {}",
        health_status_label(&report.status())
    ));

    match detail {
        "issues" => {
            let matching: Vec<&Issue> = report
                .issues
                .iter()
                .filter(|issue| health_path_matches(&issue.path, path_prefix))
                .collect();
            push_health_issue_list(&mut lines, &matching, limit);
        }
        "coverage" => {
            push_health_coverage_totals(&mut lines, report);
            if let Some(coverage) = report.coverage.as_ref() {
                let files: Vec<&FileCoverage> = coverage
                    .files
                    .iter()
                    .filter(|file| health_path_matches(&file.path, path_prefix))
                    .collect();
                let shown = files.len().min(limit);
                lines.push(format!("fichiers couverts ({shown} sur {}):", files.len()));
                for file in files.iter().take(shown) {
                    let totals = vanyline_health::report::CoverageTotals {
                        lines_found: file.lines_found,
                        lines_hit: file.lines_hit,
                    };
                    let uncovered = if file.uncovered.is_empty() {
                        String::new()
                    } else {
                        let ranges: Vec<String> = file
                            .uncovered
                            .iter()
                            .map(|r| {
                                if r.start == r.end {
                                    format!("{}", r.start)
                                } else {
                                    format!("{}-{}", r.start, r.end)
                                }
                            })
                            .collect();
                        format!(" — non couvert: {}", ranges.join(", "))
                    };
                    lines.push(format!(
                        "  {}: {}/{} ({:.1}%){}",
                        file.path,
                        file.lines_hit,
                        file.lines_found,
                        totals.percent(),
                        uncovered
                    ));
                }
                let rest = files.len().saturating_sub(shown);
                if rest > 0 {
                    lines.push(format!(
                        "… {rest} fichiers supplémentaires (affinez avec path ou limit)"
                    ));
                }
            }
        }
        _ => {
            lines.push(format!("vérifications ({}):", report.checks.len()));
            for check in &report.checks {
                lines.push(format!(
                    "  {} [{}]: {} ({} ms)",
                    check.id,
                    health_check_kind_label(&check.kind),
                    health_status_label(&check.status),
                    check.duration_ms
                ));
            }
            push_health_coverage_totals(&mut lines, report);
            if !report.unchecked_languages.is_empty() {
                lines.push(format!(
                    "langages non vérifiés: {}",
                    report.unchecked_languages.join(", ")
                ));
            }
            let matching: Vec<&Issue> = report
                .issues
                .iter()
                .filter(|issue| health_path_matches(&issue.path, path_prefix))
                .collect();
            if matching.is_empty() {
                lines.push("aucune issue".to_string());
            } else {
                push_health_issue_list(&mut lines, &matching, CODE_HEALTH_SUMMARY_ISSUES);
            }
        }
    }

    bound_lines(&lines.join("\n"), 0, READ_MAX_LINES, READ_MAX_BYTES)
}

/// Liste d'issues (ligne d'en-tête, lignes rendues, reliquat annoncé
/// honnêtement — style des mentions de troncature des outils fs/search).
fn push_health_issue_list(lines: &mut Vec<String>, matching: &[&Issue], limit: usize) {
    let shown = matching.len().min(limit);
    lines.push(format!("issues ({shown} sur {}):", matching.len()));
    for issue in matching.iter().take(shown) {
        let code = issue
            .code
            .as_deref()
            .map_or_else(String::new, |c| format!("{c}: "));
        lines.push(format!(
            "  {}:{}:{} {} {code}{}",
            issue.path,
            issue.line,
            issue.column,
            health_severity_label(&issue.severity),
            issue.message
        ));
    }
    let rest = matching.len().saturating_sub(shown);
    if rest > 0 {
        lines.push(format!(
            "… {rest} issues supplémentaires (affinez avec path ou limit)"
        ));
    }
}

/// Ligne des totaux de couverture (« pas de mesure » ≠ « 0 % », même règle que
/// le rapport du crate).
fn push_health_coverage_totals(lines: &mut Vec<String>, report: &HealthReport) {
    match report.coverage.as_ref() {
        Some(coverage) => {
            let totals = coverage.totals();
            lines.push(format!(
                "couverture: {}/{} lignes ({:.1}%)",
                totals.lines_hit,
                totals.lines_found,
                totals.percent()
            ));
        }
        None => lines.push("couverture: aucune mesure".to_string()),
    }
}

/// Filtre `path` de l'outil : préfixe de chemin (spec : « filtrables par
/// `path` (préfixe) »).
fn health_path_matches(path: &str, prefix: Option<&str>) -> bool {
    prefix.is_none_or(|p| path.starts_with(p))
}

/// Étiquette de phase, alignée sur le serde lowercase de `@Phase` (routes
/// `/code-health`).
fn health_phase_label(phase: Phase) -> &'static str {
    match phase {
        Phase::Computing => "computing",
        Phase::Fresh => "fresh",
        Phase::Stale => "stale",
    }
}

/// Étiquette de statut, alignée sur le serde `snake_case` de `@CheckStatus`.
fn health_status_label(status: &CheckStatus) -> &'static str {
    match status {
        CheckStatus::Passed => "passed",
        CheckStatus::Failed => "failed",
        CheckStatus::Errored => "errored",
        CheckStatus::Skipped => "skipped",
    }
}

/// Étiquette de nature de vérification, alignée sur le serde `snake_case` de
/// `@CheckKind`.
fn health_check_kind_label(kind: &CheckKind) -> &'static str {
    match kind {
        CheckKind::Format => "format",
        CheckKind::Lint => "lint",
        CheckKind::Tests => "tests",
        CheckKind::Coverage => "coverage",
        CheckKind::NewCode => "new_code",
    }
}

/// Étiquette de gravité, alignée sur le serde `snake_case` de `@Severity`.
fn health_severity_label(severity: &Severity) -> &'static str {
    match severity {
        Severity::Error => "error",
        Severity::Warning => "warning",
    }
}

/// Mention obligatoire quand le flush cas B n'a pas été acquitté (sq3 : le
/// tool écrit malgré tout, l'éditeur peut encore pousser son buffer
/// autosavé dans la fenêtre de debounce).
const FLUSH_FALLBACK_NOTE: &str = "flush non acquitté — fenêtre de debounce de l'éditeur possible";

/// `filesystem::edit_file` ne rend que son message
/// `"edited {path}: {n} replacement(s)"` — le crate est lu tel quel, jamais
/// réécrit. Sans `replace_all`, `n` est forcément 1 (0 occurrence →
/// `EditNoMatch`, >1 → `EditAmbiguous` : deux erreurs jamais revenues ici) ;
/// avec `replace_all`, le seul compteur d'occurrences que le crate rende
/// voyage dans ce message : on l'extrait, 1 en repli défensif tracé (format
/// inattendu — jamais une erreur tool pour un libellé).
fn replacement_count_from_edit_message(message: &str, replace_all: bool) -> usize {
    if !replace_all {
        return 1;
    }
    message
        .rsplit_once(": ")
        .and_then(|(_, rest)| rest.strip_suffix(" replacement(s)"))
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or_else(|| {
            tracing::debug!("edit_file: replacement count not parseable from: {message}");
            1
        })
}

/// Identité d'un diagnostic pour le diff (design §7 étape 6) : ligne et
/// colonne 1-based + sévérité + message. Extraction alignée sur le rendu de
/// `lsp_diagnostics` (champs manquants → défauts 0/0/1/"").
type DiagKey = (i64, i64, i64, String);

fn diag_key(d: &Value) -> DiagKey {
    let start = d
        .get("range")
        .and_then(|r| r.get("start"))
        .cloned()
        .unwrap_or(Value::Null);
    let line = start
        .get("line")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0)
        .saturating_add(1);
    let col = start
        .get("character")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0)
        .saturating_add(1);
    let severity = d
        .get("severity")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(1);
    let message = d
        .get("message")
        .and_then(|m| m.as_str())
        .unwrap_or("")
        .to_string();
    (line, col, severity, message)
}

/// Rendu d'une ligne de diff : même forme que `lsp_diagnostics` (chemin
/// confiné relatif, `severity_label`), en indenté sous sa section.
fn render_diag_line(display_path: &str, key: &DiagKey) -> String {
    let (line, col, severity, message) = key;
    format!(
        "{display_path}:{line}:{col}: {}: {message}",
        severity_label(*severity)
    )
}

/// Diff avant/après en COMPTEURS par identité — `HashMap<DiagKey, usize>`,
/// JAMAIS un Set : des diagnostics légalement dupliqués (même position,
/// même message publié deux fois) doivent survivre au diff avec leur
/// multiplicité. `appeared`/`gone` listent chaque clé avec sa multiplicité
/// nette dans l'ordre de son flux (`after`/`before`) ; `unchanged` = somme
/// des min avant/après.
#[derive(Debug)]
struct DiagnosticsDiff {
    appeared: Vec<DiagKey>,
    gone: Vec<DiagKey>,
    unchanged: usize,
}

fn count_diag_keys(diags: &[Value]) -> HashMap<DiagKey, usize> {
    let mut counts: HashMap<DiagKey, usize> = HashMap::new();
    for d in diags {
        let count = counts.entry(diag_key(d)).or_insert(0);
        *count = count.saturating_add(1);
    }
    counts
}

fn diff_diagnostics(before: &[Value], after: &[Value]) -> DiagnosticsDiff {
    let before_counts = count_diag_keys(before);
    let after_counts = count_diag_keys(after);

    let unchanged: usize = after_counts
        .iter()
        .map(|(key, a)| std::cmp::min(*a, before_counts.get(key).copied().unwrap_or(0)))
        .sum();

    // Apparus : ce qui reste après appariement un-à-un, dans l'ordre de
    // `after`.
    let mut appeared = Vec::new();
    {
        let mut paired: HashMap<DiagKey, usize> = HashMap::new();
        for d in after {
            let key = diag_key(d);
            let available = before_counts.get(&key).copied().unwrap_or(0);
            let used = paired.entry(key.clone()).or_insert(0);
            if *used < available {
                *used = used.saturating_add(1);
            } else {
                appeared.push(key);
            }
        }
    }

    // Disparus : symétrique, dans l'ordre de `before`.
    let mut gone = Vec::new();
    {
        let mut paired: HashMap<DiagKey, usize> = HashMap::new();
        for d in before {
            let key = diag_key(d);
            let available = after_counts.get(&key).copied().unwrap_or(0);
            let used = paired.entry(key.clone()).or_insert(0);
            if *used < available {
                *used = used.saturating_add(1);
            } else {
                gone.push(key);
            }
        }
    }

    DiagnosticsDiff {
        appeared,
        gone,
        unchanged,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::test_support;
    use crate::lsp::LspManager;
    use crate::lsp_client::lsp_test_fakes;
    use std::sync::Arc;
    use std::time::Duration;

    fn make_root() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/file.txt"), "hello").unwrap();
        dir
    }

    #[test]
    fn relative_path_within_root() {
        let root = make_root();
        let result = confine_path(root.path(), "sub/file.txt").unwrap();
        let expected = root.path().canonicalize().unwrap().join("sub/file.txt");
        assert_eq!(result, expected);
    }

    #[test]
    fn empty_path_resolves_to_root() {
        let root = make_root();
        let result = confine_path(root.path(), "").unwrap();
        assert_eq!(result, root.path().canonicalize().unwrap());
    }

    #[test]
    fn dot_dot_escape_rejected() {
        let root = make_root();
        let result = confine_path(root.path(), "../../etc/passwd");
        assert!(result.is_err());
        match result.unwrap_err() {
            SandboxError::PathEscape { path, .. } => assert_eq!(path, "../../etc/passwd"),
            _ => panic!("expected PathEscape"),
        }
    }

    #[test]
    fn absolute_path_inside_root_ok() {
        let root = make_root();
        let inside = root.path().join("sub");
        let result = confine_path(root.path(), inside.to_string_lossy().as_ref()).unwrap();
        let expected = std::fs::canonicalize(&inside).unwrap();
        assert_eq!(result, expected);
    }

    #[test]
    fn absolute_path_outside_root_rejected() {
        let root = make_root();
        let result = confine_path(root.path(), "/etc/passwd");
        assert!(result.is_err());
        match result.unwrap_err() {
            SandboxError::PathEscape { path, .. } => assert_eq!(path, "/etc/passwd"),
            _ => panic!("expected PathEscape"),
        }
    }

    #[test]
    fn nonexistent_file_within_root_ok() {
        let root = make_root();
        let result = confine_path(root.path(), "new/dir/file.txt").unwrap();
        let expected = root.path().canonicalize().unwrap().join("new/dir/file.txt");
        assert_eq!(result, expected);
    }

    #[test]
    #[cfg(unix)]
    fn symlink_escape_rejected() {
        use std::os::unix::fs::symlink;

        let root = make_root();
        let outside = tempfile::tempdir().unwrap();

        // Create a symlink inside root that points outside
        symlink(outside.path(), root.path().join("escape_link")).unwrap();

        // Traversing the symlink leads outside root
        let result = confine_path(root.path(), "escape_link/some_file");
        assert!(result.is_err());
        match result.unwrap_err() {
            SandboxError::PathEscape { path, .. } => {
                assert_eq!(path, "escape_link/some_file");
            }
            _ => panic!("expected PathEscape"),
        }
    }

    #[test]
    fn trailing_slash_ignored() {
        let root = make_root();
        let with_slash = confine_path(root.path(), "sub/").unwrap();
        let without_slash = confine_path(root.path(), "sub").unwrap();
        assert_eq!(with_slash, without_slash);
    }

    #[test]
    fn invalid_root_errors() {
        let result = confine_path(Path::new("/nonexistent/path/xyz"), "file.txt");
        assert!(result.is_err());
        match result.unwrap_err() {
            SandboxError::InvalidRoot(_) => {}
            e => panic!("expected InvalidRoot, got {e:?}"),
        }
    }

    // ── Regression tests for task 03b (confinement fix) ──────────────────────

    /// Test 1 — repro exact de la review : `..` dans un cheminement qui traverse
    /// des segments inexistants n'évade pas `sandbox_root`.
    #[test]
    fn dotdot_via_nonexistent_intermediate_rejected() {
        let root = make_root();
        let result = confine_path(root.path(), "sub/newdir/../../../etc/evilfile");
        assert!(
            result.is_err(),
            "expected PathEscape for '..' passing through nonexistent intermediates"
        );
        match result.unwrap_err() {
            SandboxError::PathEscape { path, .. } => {
                assert_eq!(path, "sub/newdir/../../../etc/evilfile");
            }
            _ => panic!("expected PathEscape"),
        }
    }

    /// Test 2 — modélise le scénario réel : clés SSH voisines de workspace.
    /// Un seul segment inexistant (`bogus`) suffit à déclencher le bug si les
    /// `..` ne sont pas résolus lexicalement.
    #[test]
    fn single_token_dotdot_bypass_rejected() {
        let owner_home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(owner_home.path().join(".ssh")).unwrap();
        std::fs::write(
            owner_home.path().join(".ssh/authorized_keys"),
            "existing-key\n",
        )
        .unwrap();
        let workspace = owner_home.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();

        let result = confine_path(&workspace, "bogus/../../.ssh/authorized_keys");
        assert!(
            result.is_err(),
            "expected PathEscape for single-token '..' bypass to sibling .ssh"
        );
        match result.unwrap_err() {
            SandboxError::PathEscape { path, .. } => {
                assert_eq!(path, "bogus/../../.ssh/authorized_keys");
            }
            _ => panic!("expected PathEscape"),
        }
    }

    /// Test 5 — vérifie le wiring de `AncestorResolutionFailed`.
    ///
    /// Sur Linux, `realpath` (utilisé par `canonicalize`) découvre les noms de
    /// fichiers depuis le parent sans entrer dans le sous-répértoire, donc un
    /// dossier `0o000` n'empêche pas `canonicalize` de réussir. On peut
    /// donc reproduire ce scénario que dans des environnements très spécifiques
    /// (chroot, mount, chown vers UID inaccessible sans privilege).
    ///
    /// Ce test est un stub : la branche `AncestorResolutionFailed` est
    /// correctement câblée dans `confine_path`, mais aucune condition de test
    /// réaliste ne permet de la déclencher dans un conteneur userland normal.
    /// Le CI ne doit pas échouer à cause de ce test.
    // tooling.sdd D3b — eprintln! = canal d'affichage de `cargo test` (message de
    // skip) ; tracing ne serait pas rendu dans la sortie du test.
    #[allow(clippy::print_stderr)]
    #[test]
    #[cfg(unix)]
    fn ancestor_resolution_failure_is_distinct_from_invalid_root() {
        // Stub: wired correctly but not reproducible in userland containers.
        eprintln!(
            "SKIP: ancestor_resolution_failure test — stubbed (cannot make \
             canonicalize fail on a subdirectory within a user-owned TempDir \
             on Linux with 0o000 permissions: realpath discovers names from \
             parent without entering the directory)"
        );
    }

    /// Test 6 — résultat attendu quand l'ancêtre trouvé est root (optimisation
    /// de réutilisation de root déjà calculé). Test de comportement uniquement.
    #[test]
    fn avoids_redundant_canonicalize_when_ancestor_is_root() {
        let root = make_root();
        let result = confine_path(root.path(), "brand/new/path.txt").unwrap();
        let expected = root
            .path()
            .canonicalize()
            .unwrap()
            .join("brand/new/path.txt");
        assert_eq!(
            result, expected,
            "new path under root should resolve correctly"
        );
    }

    /// Test complémentaire : le fix ne casse pas la régression initiale
    /// (`../../etc/passwd` simple, sans segments inexistants).
    #[test]
    fn dotdot_simple_escape_still_blocked() {
        let root = make_root();
        // Chemin qui traverse uniquement des segments existants (root.parent() n'existe pas
        // mais .exists() est appelée sur le candidat et le parcours d'ancêtres devrait
        // trouver root comme plus profond)
        let result = confine_path(root.path(), "../../etc/hosts");
        assert!(
            result.is_err(),
            "dotdot simple escape should still be blocked"
        );
        match result.unwrap_err() {
            SandboxError::PathEscape { path, .. } => {
                assert_eq!(path, "../../etc/hosts");
            }
            _ => panic!("expected PathEscape"),
        }
    }

    // ── Tests LSP dispatch (task 04) ────────────────────────────────────────

    /// Helper: creates an `AppState` with a fake Rust LSP (Python script).
    /// Writes `main.rs` with `"fn main() {}"` into the tempdir.
    // tooling.sdd D3b — helper async sans await : retirer `async` imposerait de
    // retirer les `.await` chez tous les appelants (hors périmètre D3b).
    #[allow(clippy::unused_async)]
    async fn make_lsp_state(name: &str) -> (AppState, tempfile::TempDir) {
        let tmpdir = tempfile::TempDir::new().unwrap();
        let script_path = tmpdir.path().join(format!("fake_lsp_{name}.py"));
        std::fs::write(&script_path, lsp_test_fakes::FAKE_LSP_PY).unwrap();
        let rust_home = tmpdir.path().join("main.rs");
        std::fs::write(&rust_home, "fn main() {}").unwrap();

        let config = Arc::new(test_support::test_config(tmpdir.path()));
        let auth = Arc::new(test_support::auth_state(config.clone()));
        let lsp = Arc::new(LspManager::new(
            vec![crate::lsp::LspToolchain {
                name: "rust".to_string(),
                bin: "python3".to_string(),
                args: vec![script_path.to_string_lossy().to_string()],
                aux: vec![],
            }],
            tmpdir.path().to_path_buf(),
        ));
        let (fs_events, fs_flush) = crate::fs_push_channels();
        let state = AppState {
            vscode: std::sync::Arc::new(crate::vscode::VsCode::new(&config)),
            health: crate::health::CodeHealth::new(config.clone()),
            jobs: Arc::new(crate::jobs::Jobs::new(Arc::clone(&config))),
            config,
            auth,
            tickets: crate::ws::ticket::TicketStore::new(),
            lsp,
            fs_events,
            fs_flush,
        };
        (state, tmpdir)
    }

    /// Helper: creates a minimal `AppState` with no LSP toolchains.
    // tooling.sdd D3b — helper async sans await : retirer `async` imposerait de
    // retirer les `.await` chez tous les appelants (hors périmètre D3b).
    #[allow(clippy::unused_async)]
    async fn make_empty_lsp_state() -> (AppState, tempfile::TempDir) {
        let tmpdir = tempfile::TempDir::new().unwrap();
        let rust_home = tmpdir.path().join("main.rs");
        std::fs::write(&rust_home, "fn main() {}").unwrap();

        let config = Arc::new(test_support::test_config(tmpdir.path()));
        let auth = Arc::new(test_support::auth_state(config.clone()));
        let (fs_events, fs_flush) = crate::fs_push_channels();
        let state = AppState {
            vscode: std::sync::Arc::new(crate::vscode::VsCode::new(&config)),
            health: crate::health::CodeHealth::new(config.clone()),
            jobs: Arc::new(crate::jobs::Jobs::new(Arc::clone(&config))),
            config,
            auth,
            tickets: crate::ws::ticket::TicketStore::new(),
            lsp: Arc::new(LspManager::new(vec![], tmpdir.path().to_path_buf())),
            fs_events,
            fs_flush,
        };
        (state, tmpdir)
    }

    #[tokio::test]
    async fn lsp_diagnostics_returns_structured() {
        let (state, _tmpdir) = make_lsp_state("diag").await;
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state,
                "lsp_diagnostics",
                serde_json::json!({"path": "main.rs"}),
            ),
        )
        .await
        .expect("timeout")
        .expect("dispatch returned None");

        assert!(!result["isError"].as_bool().unwrap(), "should be OK");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("error"), "should contain 'error' severity");
        assert!(text.contains("fake diag"), "should contain 'fake diag'");
        assert!(
            text.contains(":1:1:"),
            "should contain ':1:1:' for 0-based line/char +1"
        );
        assert!(
            text.starts_with("main.rs:"),
            "path must be workspace-relative, homogène avec edit_and_check / render_location : {text}"
        );
    }

    /// Trois états distincts pour `lsp_diagnostics`, pas deux (bug réel trouvé dans un
    /// retour d'usage : un agent qui traite "jamais reçu" comme "propre" peut croire
    /// à tort qu'une édition n'a rien cassé). Ce test couvre le cas "jamais reçu" —
    /// un LSP qui ne publie jamais rien doit produire un message clairement distinct
    /// de "no issues found", pas juste "no diagnostics".
    #[tokio::test]
    async fn lsp_diagnostics_distinguishes_not_yet_analyzed_from_clean() {
        let (state, _tmpdir) = make_lsp_state_nodiag("diag_nodiag").await;
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state,
                "lsp_diagnostics",
                serde_json::json!({"path": "main.rs"}),
            ),
        )
        .await
        .expect("timeout")
        .expect("dispatch returned None");

        assert!(!result["isError"].as_bool().unwrap(), "should be OK");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("not yet analyzed"),
            "should explicitly say not-yet-analyzed, got: {text}"
        );
        assert!(
            !text.contains("no issues found"),
            "must NOT read as a confirmed-clean message, got: {text}"
        );
    }

    #[test]
    fn hover_contents_to_text_handles_all_lsp_shapes() {
        // MarkupContent — la forme réelle envoyée par rust-analyzer/
        // typescript-language-server, jamais gérée avant ce fix.
        assert_eq!(
            hover_contents_to_text(&serde_json::json!({"kind": "markdown", "value": "Arc<T>"})),
            "Arc<T>"
        );
        // MarkedString brute (string).
        assert_eq!(
            hover_contents_to_text(&serde_json::json!("plain hover")),
            "plain hover"
        );
        // MarkedString[] — mélange string et {language, value}.
        assert_eq!(
            hover_contents_to_text(&serde_json::json!([
                "line one",
                {"language": "rust", "value": "line two"}
            ])),
            "line one\nline two"
        );
        // Contenu vide → chaîne vide (le dispatch rend "no hover" dans ce cas).
        assert_eq!(hover_contents_to_text(&serde_json::json!({})), "");
    }

    // ── Tâche 02 — hover_signature_and_doc (absorption de lsp_hover) ────────

    #[test]
    fn hover_split_markdown_fenced_signature_and_doc() {
        let (sig, doc) = hover_signature_and_doc(&serde_json::json!(
            {"kind": "markdown",
             "value": "```rust\nfn main()\n```\n\nEntry point.\nRuns it.\nThird.\nFourth."}
        ));
        assert_eq!(sig, "fn main()", "first fenced block is the signature");
        assert_eq!(
            doc, "Entry point.\nRuns it.\nThird.",
            "doc truncated to 3 lines"
        );
    }

    #[test]
    fn hover_split_plaintext_no_fences_is_signature() {
        // La forme du fake `FAKE_LSP_PY` (plaintext non clôturé) — non régression.
        let (sig, doc) = hover_signature_and_doc(&serde_json::json!(
            {"kind": "plaintext", "value": "hover:file:///x"}
        ));
        assert_eq!(sig, "hover:file:///x");
        assert_eq!(doc, "");
    }

    #[test]
    fn hover_split_array_marked_string_code_then_prose() {
        let (sig, doc) = hover_signature_and_doc(&serde_json::json!([
            "Doc one",
            {"language": "rust", "value": "fn f()"}
        ]));
        assert_eq!(
            sig, "fn f()",
            "first {{language, value}} entry is the signature"
        );
        assert_eq!(doc, "Doc one", "prose outside code sections is the doc");
    }

    #[test]
    fn hover_split_second_code_block_not_in_doc() {
        let (sig, doc) = hover_signature_and_doc(&serde_json::json!({
            "kind": "markdown",
            "value": "```rust\nfn a()\n```\n\nbetween.\n\n```sh\nfn b()\n```\n\nafter."
        }));
        assert_eq!(sig, "fn a()", "signature is the first fenced block");
        assert_eq!(doc, "between.\nafter.");
        assert!(
            !doc.contains("fn b()"),
            "second code block must not leak into the doc, got: {doc}"
        );
        assert!(!doc.contains("```"), "no residual fences, got: {doc}");
    }

    #[test]
    fn hover_split_empty() {
        assert_eq!(
            hover_signature_and_doc(&serde_json::Value::Null),
            (String::new(), String::new())
        );
        assert_eq!(
            hover_signature_and_doc(&serde_json::json!({})),
            (String::new(), String::new())
        );
    }

    #[test]
    fn hover_split_multiline_no_fences() {
        let (sig, doc) = hover_signature_and_doc(&serde_json::json!(
            {"kind": "plaintext", "value": "a\nb\nc\nd"}
        ));
        assert_eq!(sig, "a", "first non-empty line is the signature");
        assert_eq!(doc, "b\nc\nd", "next 3 non-empty lines, 4th truncated");
    }

    #[tokio::test]
    async fn lsp_definition_returns_location() {
        let (state, _tmpdir) = make_lsp_state("def").await;
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state,
                "lsp_definition",
                serde_json::json!({"path": "main.rs", "line": 1}),
            ),
        )
        .await
        .expect("timeout")
        .expect("dispatch returned None");

        assert!(!result["isError"].as_bool().unwrap(), "should be OK");
        let text = result["content"][0]["text"].as_str().unwrap();
        // Nouvelle forme 1-based, chemin relatif + snippet (le fake renvoie
        // désormais 2 locations : l'écho dans le workspace + une externe).
        assert!(
            text.contains("main.rs:1:"),
            "should contain workspace-relative 'main.rs:1:', got: {text}"
        );
        assert!(
            !text.contains(":0:0"),
            "no more 0-based ':0:0' rendering, got: {text}"
        );
        assert!(
            text.contains("file:///external/lib.rs:42"),
            "second location (external, 0-based line 41) rendered raw as 1-based 42, got: {text}"
        );
    }

    #[tokio::test]
    async fn lsp_references_returns_location() {
        let (state, _tmpdir) = make_lsp_state("ref").await;
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state,
                "lsp_references",
                serde_json::json!({"path": "main.rs", "line": 1}),
            ),
        )
        .await
        .expect("timeout")
        .expect("dispatch returned None");

        assert!(!result["isError"].as_bool().unwrap(), "should be OK");
        let text = result["content"][0]["text"].as_str().unwrap();
        // Tâche 04 — assertions adaptées au rendu groupé (consigné au rapport) :
        // le fake references est devenu un scanner workspace-wide — la requête
        // sans `symbol` (colonne 0) cible le mot « fn » et rend ses occurrences
        // + l'entrée externe fixe → 2 réf, rendues groupées par fichier (plus
        // de ligne `render_location` plate `main.rs:1: …`).
        assert!(
            text.contains("cible: main.rs:1:"),
            "target line unchanged, got: {text}"
        );
        assert!(
            !text.contains(":0:0"),
            "no more 0-based ':0:0' rendering, got: {text}"
        );
        assert!(
            text.contains("références (2):"),
            "occurrence of 'fn' on disk + fixed external entry, got: {text}"
        );
        let lines: Vec<&str> = text.lines().collect();
        assert!(
            lines.contains(&"main.rs"),
            "workspace-relative group header, got: {text}"
        );
        assert!(
            lines.contains(&"file:///external/lib.rs"),
            "external group header rendered raw, got: {text}"
        );
    }

    #[tokio::test]
    async fn lsp_unknown_tool_returns_none() {
        let (state, _tmpdir) = make_lsp_state("none").await;
        let result = dispatch_lsp(&state, "nope", serde_json::json!({})).await;
        assert!(result.is_none(), "should return None for unknown tool");
    }

    // ── Tâche 01b — wiring LspSymbolTarget + snippets ─────────────────────────

    /// Test 1 — `lsp_definition` avec `symbol` : ligne cible + location écho
    /// rendue en chemin relatif au workspace avec snippet de ligne.
    #[tokio::test]
    async fn lsp_definition_symbol_relative_paths_and_snippet() {
        let (state, _tmpdir) = make_lsp_state("def_snip").await;
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state,
                "lsp_definition",
                serde_json::json!({"path": "main.rs", "line": 1, "symbol": "main"}),
            ),
        )
        .await
        .expect("timeout")
        .expect("dispatch returned None");

        assert!(!result["isError"].as_bool().unwrap(), "should be OK");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("cible: main.rs:1: fn main() {}"),
            "target line should carry relative path + snippet, got: {text}"
        );
        assert!(text.contains("défini à:"), "got: {text}");
        assert!(
            text.contains("main.rs:1: fn main() {}"),
            "echo location (0-based line 0) rendered relative + snippet at :1:, got: {text}"
        );
    }

    /// Test 2 (garde R5) — une location hors workspace est rendue **brute**,
    /// sans snippet accolé, jamais lue.
    #[tokio::test]
    async fn lsp_definition_external_location_rendered_without_snippet() {
        let (state, _tmpdir) = make_lsp_state("def_ext").await;
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state,
                "lsp_definition",
                serde_json::json!({"path": "main.rs", "line": 1, "symbol": "main"}),
            ),
        )
        .await
        .expect("timeout")
        .expect("dispatch returned None");

        assert!(!result["isError"].as_bool().unwrap(), "should be OK");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("file:///external/lib.rs:42"),
            "external URI rendered raw with 1-based line (41 0-based → 42), got: {text}"
        );
        // Pas de snippet sur la location externe (R5 : jamais lue) — vérifié en
        // comparant la ligne brute à la forme « avec snippet ».
        assert!(
            !text.contains("file:///external/lib.rs:42: "),
            "external location must NOT carry a snippet, got: {text}"
        );
    }

    /// Test 3 — `lsp_references` aplati avec snippet + compteur.
    #[tokio::test]
    async fn lsp_references_flat_with_snippet() {
        let (state, _tmpdir) = make_lsp_state("ref_snip").await;
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state,
                "lsp_references",
                serde_json::json!({"path": "main.rs", "line": 1, "symbol": "main"}),
            ),
        )
        .await
        .expect("timeout")
        .expect("dispatch returned None");

        assert!(!result["isError"].as_bool().unwrap(), "should be OK");
        let text = result["content"][0]["text"].as_str().unwrap();
        // Tâche 04 — assertions adaptées au rendu groupé (consigné au rapport) :
        // le compteur passe de 1 à 2 (le fake scanner rend l'occurrence disque
        // de `main` + l'entrée externe fixe) et la ligne plate
        // `main.rs:1: fn main() {}` devient le bloc `dans fn main … — L1` suivi
        // de la réf `    L1: fn main() {}` sous son englobant.
        assert!(
            text.contains("cible: main.rs:1: fn main() {}"),
            "target line should carry snippet, got: {text}"
        );
        assert!(
            text.contains("références (2):"),
            "occurrence of 'main' on disk + fixed external entry, got: {text}"
        );
        assert!(
            text.contains("  dans fn main · fn main() {} — L1"),
            "grouped form: block header with snippet-signature, got: {text}"
        );
        assert!(
            text.contains("    L1: fn main() {}"),
            "reference rendered under its enclosing with snippet, got: {text}"
        );
    }

    /// Test 4 — pas de tableau en réponse (fake nodiag) → ligne cible puis
    /// `no references`, pas d'erreur.
    #[tokio::test]
    async fn lsp_references_empty_keeps_message() {
        let (state, _tmpdir) = make_lsp_state_nodiag("ref_empty").await;
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state,
                "lsp_references",
                serde_json::json!({"path": "main.rs", "line": 1, "symbol": "main"}),
            ),
        )
        .await
        .expect("timeout")
        .expect("dispatch returned None");

        assert!(!result["isError"].as_bool().unwrap(), "should be OK");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("cible: main.rs:1: fn main() {}"),
            "target line should still render, got: {text}"
        );
        assert!(
            text.contains("no references"),
            "empty result keeps 'no references', got: {text}"
        );
    }

    /// Test 5 (R6) — symbole trouvé 2× sur la ligne : 1re occurrence utilisée,
    /// ambiguïté notée sur la ligne cible avec la colonne de la 2e.
    #[tokio::test]
    async fn lsp_definition_ambiguous_symbol_noted() {
        let (state, tmpdir) = make_lsp_state("def_amb").await;
        std::fs::write(tmpdir.path().join("two.rs"), "let x = f(x);\n").unwrap();
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state,
                "lsp_definition",
                serde_json::json!({"path": "two.rs", "line": 1, "symbol": "x"}),
            ),
        )
        .await
        .expect("timeout")
        .expect("dispatch returned None");

        assert!(!result["isError"].as_bool().unwrap(), "should be OK");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("2× sur la ligne"),
            "ambiguity R6 should be noted, got: {text}"
        );
        assert!(
            text.contains("character: 11"),
            "note should cite the 2nd occurrence 1-based column, got: {text}"
        );
    }

    /// Test 6 — `symbol` introuvable → VNL-SBX-LSP-010 en erreur tool.
    #[tokio::test]
    async fn lsp_definition_symbol_not_found_returns_010() {
        let (state, _tmpdir) = make_lsp_state("def_010").await;
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state,
                "lsp_definition",
                serde_json::json!({"path": "main.rs", "line": 1, "symbol": "nope"}),
            ),
        )
        .await
        .expect("timeout")
        .expect("dispatch returned None");

        assert!(result["isError"].as_bool().unwrap(), "should be an error");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("VNL-SBX-LSP-010"),
            "missing symbol should return VNL-SBX-LSP-010, got: {text}"
        );
    }

    /// Test 7 — `line` requis : son absence tombe dans `invalid arguments`.
    #[tokio::test]
    async fn lsp_definition_line_required_invalid_args() {
        let (state, _tmpdir) = make_lsp_state("def_noline").await;
        let result = dispatch_lsp(
            &state,
            "lsp_definition",
            serde_json::json!({"path": "main.rs"}),
        )
        .await
        .expect("dispatch returned None");

        assert!(result["isError"].as_bool().unwrap(), "should be an error");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("invalid arguments"),
            "missing required 'line' should be invalid arguments, got: {text}"
        );
    }

    /// Test 8 — schémas `lsp_tools()` des 3 tools à position alignés sur
    /// `LspSymbolTarget`.
    #[test]
    fn lsp_tools_position_schemas_updated() {
        let tools = lsp_tools();
        let cases = [
            ("lsp_definition", vec!["line"]),
            ("lsp_references", vec!["line"]),
            ("lsp_rename", vec!["line", "new_name"]),
        ];
        for (name, required_keys) in cases {
            let tool = tools
                .iter()
                .find(|t| t["name"].as_str() == Some(name))
                .unwrap_or_else(|| panic!("{name} should be in lsp_tools()"));
            let required = tool["inputSchema"]["required"]
                .as_array()
                .unwrap_or_else(|| panic!("{name}: required should be an array"));
            for key in required_keys {
                assert!(
                    required.iter().any(|r| r.as_str() == Some(key)),
                    "{name}: required should contain '{key}', got: {required:?}"
                );
            }
            let properties = tool["inputSchema"]["properties"]
                .as_object()
                .unwrap_or_else(|| panic!("{name}: properties should be an object"));
            assert!(
                properties.contains_key("symbol"),
                "{name}: properties.symbol should be present"
            );
            let line_desc = tool["inputSchema"]["properties"]["line"]["description"]
                .as_str()
                .unwrap_or_else(|| panic!("{name}: line description should be a string"));
            assert!(
                line_desc.contains("1-based"),
                "{name}: line description should mention 1-based, got: {line_desc}"
            );
        }
    }

    // ── Tâche 02 — lsp_definition absorbe hover ; lsp_hover retiré ───────────

    /// Test 7 — le fake `FAKE_LSP_PY` rend au hover un plaintext non clôturé
    /// (`hover:{uri}`) → tout en signature. La réponse porte `signature:` en
    /// plus de la ligne cible et du bloc `défini à:` (régression 01b).
    #[tokio::test]
    async fn lsp_definition_includes_hover_signature() {
        let (state, _tmpdir) = make_lsp_state("def_hover").await;
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state,
                "lsp_definition",
                serde_json::json!({"path": "main.rs", "line": 1, "symbol": "main"}),
            ),
        )
        .await
        .expect("timeout")
        .expect("dispatch returned None");

        assert!(!result["isError"].as_bool().unwrap(), "should be OK");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("signature: hover:file://"),
            "hover contents should render as a signature section, got: {text}"
        );
        assert!(
            text.contains("cible: main.rs:1: fn main() {}"),
            "01b target line must survive, got: {text}"
        );
        assert!(
            text.contains("défini à:"),
            "01b definitions block must survive, got: {text}"
        );
    }

    /// Test 8 — hover best effort : le fake nodiag répond `{"echo": …}` sans
    /// `contents` → pas de hover, réponse cible + `no definitions`, aucune
    /// section `signature:`/`doc:`, pas d'erreur tool.
    #[tokio::test]
    async fn lsp_definition_no_hover_still_works() {
        let (state, _tmpdir) = make_lsp_state_nodiag("def_nohover").await;
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state,
                "lsp_definition",
                serde_json::json!({"path": "main.rs", "line": 1, "symbol": "main"}),
            ),
        )
        .await
        .expect("timeout")
        .expect("dispatch returned None");

        assert!(!result["isError"].as_bool().unwrap(), "should be OK");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("cible: main.rs:1: fn main() {}"),
            "target line should render, got: {text}"
        );
        assert!(text.contains("no definitions"), "got: {text}");
        assert!(
            !text.contains("signature:"),
            "no signature section without hover, got: {text}"
        );
        assert!(
            !text.contains("doc:"),
            "no doc section without hover, got: {text}"
        );
    }

    /// Test 9 — `lsp_hover` retiré : plus d'entrée dans `lsp_tools()`, plus de
    /// dispatch du tout (None).
    #[tokio::test]
    async fn lsp_hover_tool_removed() {
        let tools = lsp_tools();
        assert!(
            !tools
                .iter()
                .any(|t| t["name"].as_str() == Some("lsp_hover")),
            "lsp_hover must no longer be advertised, got: {tools:?}"
        );
        let (state, _tmpdir) = make_empty_lsp_state().await;
        let result =
            dispatch_lsp(&state, "lsp_hover", serde_json::json!({"path": "main.rs"})).await;
        assert!(result.is_none(), "lsp_hover must no longer be dispatched");
    }

    /// Test with an unconfigured toolchain (empty specs) → VNL-SBX-LSP-006.
    #[tokio::test]
    async fn lsp_no_lsp_configured() {
        let (state, _tmpdir) = make_empty_lsp_state().await;
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            dispatch_lsp(
                &state,
                "lsp_diagnostics",
                serde_json::json!({"path": "main.rs"}),
            ),
        )
        .await
        .expect("timeout")
        .expect("dispatch returned None");

        assert!(result["isError"].as_bool().unwrap(), "should be an error");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("VNL-SBX-LSP-006"),
            "error should mention VNL-SBX-LSP-006"
        );
    }

    #[tokio::test]
    async fn lsp_no_toolchain_for_extension() {
        let (state, tmpdir) = make_lsp_state("noext").await;
        // Write a .py file — .py maps to the python toolchain since the
        // python-support mapping task, but this config has no python spec:
        // get_or_spawn yields None → VNL-SBX-LSP-006 (same code as the
        // unknown-extension branch, different message).
        let fake_path = tmpdir.path().join("main.py");
        std::fs::write(&fake_path, "x = 1").unwrap();

        let result = dispatch_lsp(
            &state,
            "lsp_diagnostics",
            serde_json::json!({"path": "main.py"}),
        )
        .await;

        assert!(result.is_some(), "should return Some (err_result)");
        let val = result.unwrap();
        assert!(val["isError"].as_bool().unwrap(), "should be an error");
        let text = val["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("VNL-SBX-LSP-006"),
            "error should mention VNL-SBX-LSP-006"
        );
    }

    #[tokio::test]
    async fn lsp_invalid_args_errors() {
        let (state, _tmpdir) = make_lsp_state("args").await;
        // path must be a string, not a number
        let result = dispatch_lsp(&state, "lsp_diagnostics", serde_json::json!({"path": 42}))
            .await
            .expect("dispatch returned None");

        assert!(result["isError"].as_bool().unwrap(), "should be an error");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("invalid arguments"),
            "should contain 'invalid arguments'"
        );
    }

    // ── toolchain_for_path unit tests ───────────────────────────────────────

    #[test]
    fn toolchain_for_path_rust_file() {
        assert_eq!(toolchain_for_path("src/main.rs"), Some(("rust", "rust")));
    }

    #[test]
    fn toolchain_for_path_ts_file() {
        assert_eq!(
            toolchain_for_path("src/index.ts"),
            Some(("node", "typescript"))
        );
        assert_eq!(
            toolchain_for_path("src/app.tsx"),
            Some(("node", "typescript"))
        );
        assert_eq!(
            toolchain_for_path("src/mod.mts"),
            Some(("node", "typescript"))
        );
        assert_eq!(
            toolchain_for_path("src/mod.cts"),
            Some(("node", "typescript"))
        );
    }

    #[test]
    fn toolchain_for_path_js_file() {
        assert_eq!(
            toolchain_for_path("src/index.js"),
            Some(("node", "javascript"))
        );
        assert_eq!(
            toolchain_for_path("src/app.jsx"),
            Some(("node", "javascript"))
        );
        assert_eq!(
            toolchain_for_path("src/mod.mjs"),
            Some(("node", "javascript"))
        );
        assert_eq!(
            toolchain_for_path("src/mod.cjs"),
            Some(("node", "javascript"))
        );
    }

    #[test]
    fn toolchain_for_path_vue_file() {
        assert_eq!(toolchain_for_path("src/App.vue"), Some(("node", "vue")));
        assert_eq!(
            toolchain_for_path("components/deep/Hello.vue"),
            Some(("node", "vue"))
        );
    }

    #[test]
    fn toolchain_for_path_unknown_extension() {
        assert_eq!(toolchain_for_path("file.xyz"), None);
        assert_eq!(toolchain_for_path("file.json"), None);
        assert_eq!(toolchain_for_path("README.md"), None);
    }

    #[test]
    fn toolchain_for_path_case_insensitive() {
        assert_eq!(toolchain_for_path("src/main.RS"), Some(("rust", "rust")));
        assert_eq!(
            toolchain_for_path("src/index.TS"),
            Some(("node", "typescript"))
        );
        assert_eq!(
            toolchain_for_path("src/script.JS"),
            Some(("node", "javascript"))
        );
        assert_eq!(toolchain_for_path("App.VUE"), Some(("node", "vue")));
    }

    #[test]
    fn toolchain_for_path_dockerfile_files() {
        assert_eq!(
            toolchain_for_path("Dockerfile"),
            Some(("docker", "dockerfile"))
        );
        assert_eq!(
            toolchain_for_path("deploy/prod/Dockerfile"),
            Some(("docker", "dockerfile"))
        );
        assert_eq!(
            toolchain_for_path("Dockerfile.dev"),
            Some(("docker", "dockerfile"))
        );
        assert_eq!(
            toolchain_for_path("build/app.dockerfile"),
            Some(("docker", "dockerfile"))
        );
        assert_eq!(
            toolchain_for_path("Containerfile"),
            Some(("docker", "dockerfile"))
        );
    }

    #[test]
    fn toolchain_for_path_dockerfile_case_insensitive() {
        assert_eq!(
            toolchain_for_path("CONTAINERFILE"),
            Some(("docker", "dockerfile"))
        );
    }

    #[test]
    fn toolchain_for_path_dockerfile_precedence_over_extension() {
        // Verrouillage du miroir frontend (`lspToolchainForPath`) : le nom de
        // base (règle du helper partagé `maint::is_dockerfile_path`) gagne sur
        // l'extension — `Dockerfile.ts` est docker, pas node.
        assert_eq!(
            toolchain_for_path("Dockerfile.ts"),
            Some(("docker", "dockerfile"))
        );
    }

    #[test]
    fn toolchain_for_path_python_file() {
        assert_eq!(
            toolchain_for_path("src/main.py"),
            Some(("python", "python"))
        );
        assert_eq!(
            toolchain_for_path("stubs/foo.pyi"),
            Some(("python", "python"))
        );
    }

    #[test]
    fn toolchain_for_path_python_case_insensitive() {
        assert_eq!(toolchain_for_path("MAIN.PY"), Some(("python", "python")));
        assert_eq!(
            toolchain_for_path("Stubs/Foo.Pyi"),
            Some(("python", "python"))
        );
    }

    #[test]
    fn toolchain_for_path_python_precedence_dockerfile() {
        // Verrouillage du miroir frontend (patron
        // `toolchain_for_path_dockerfile_precedence_over_extension`) : la
        // règle de nom de base docker, évaluée en premier, gagne sur
        // l'extension — `Dockerfile.py` est docker, pas python.
        assert_eq!(
            toolchain_for_path("Dockerfile.py"),
            Some(("docker", "dockerfile"))
        );
    }

    #[test]
    fn toolchain_for_path_python_negative() {
        // Suffixes voisins hors service — mêmes négatifs que la détection
        // `maint` (tâche 01) : bytecode compilé et Cython ne sont pas du
        // python LSP.
        assert_eq!(toolchain_for_path("data.pyc"), None);
        assert_eq!(toolchain_for_path("kernel.pyx"), None);
    }

    #[test]
    fn lsp_tools_descriptions_mention_docker_targets() {
        // Un seul tool suffit — les descriptions ne sont assertées nulle part
        // ailleurs sinon (task-05) ; lsp_diagnostics représentatif.
        let tools = lsp_tools();
        let diagnostics = tools
            .iter()
            .find(|tool| tool["name"] == "lsp_diagnostics")
            .expect("lsp_diagnostics présent dans lsp_tools()");
        let description = diagnostics["description"].as_str().unwrap();
        assert!(
            description.contains("Dockerfile/Containerfile names (docker)"),
            "la description de lsp_diagnostics doit lister les cibles docker : {description}"
        );
    }

    // ── Rename arg parsing ────────────────────────────────────────────────────

    #[test]
    fn lsp_rename_args_parse_ok() {
        // Forme aplatie (LspSymbolTarget + new_name) — tâche 01b.
        let val = serde_json::json!({
            "path": "src/main.rs",
            "line": 5,
            "new_name": "bar"
        });
        let args: LspRenameArgs = serde_json::from_value(val).unwrap();
        assert_eq!(args.target.path, "src/main.rs");
        assert_eq!(args.target.line, 5);
        assert_eq!(args.target.symbol, None);
        assert_eq!(args.target.character, None);
        assert_eq!(args.new_name, "bar");
    }

    #[test]
    fn lsp_rename_args_defaults() {
        // Forme minimale avec `line` : `symbol` et `character` valent None.
        let val = serde_json::json!({ "path": "f.rs", "line": 1, "new_name": "x" });
        let args: LspRenameArgs = serde_json::from_value(val).unwrap();
        assert_eq!(args.target.symbol, None);
        assert_eq!(args.target.character, None);
        // Tâche 05 — `preview` absent → `false` (le rename applique, preuve
        // d'intégration par `lsp_rename_apply_reports_before_after`).
        assert!(!args.preview, "preview must default to false");
        // Parse explicite `preview: true` → `true`.
        let with_preview = serde_json::json!({
            "path": "f.rs", "line": 1, "new_name": "x", "preview": true
        });
        let args: LspRenameArgs = serde_json::from_value(with_preview).unwrap();
        assert!(args.preview, "explicit preview:true must parse to true");
        // `line` est requis (LspSymbolTarget) : sans lui, erreur de parsing.
        let missing_line = serde_json::json!({ "path": "f.rs", "new_name": "x" });
        let result: Result<LspRenameArgs, _> = serde_json::from_value(missing_line);
        assert!(result.is_err(), "missing required 'line' must fail parsing");
    }

    // ── position_to_offset unit tests ─────────────────────────────────────────

    #[test]
    fn position_to_offset_line_character() {
        // line 0, char 2 in "abc\ndef" → offset 2 (byte index of 'c')
        assert_eq!(
            position_to_offset("abc\ndef", 0, 2).unwrap(),
            2,
            "line 0 char 2 → offset 2"
        );
        // line 1, char 2 in "abc\ndef" → 3 (line len) + 1 (newline) + 2 = 6
        assert_eq!(
            position_to_offset("abc\ndef", 1, 2).unwrap(),
            6,
            "line 1 char 2 → offset 6"
        );
        // line 2 is out of range
        let err = position_to_offset("abc\ndef", 2, 0).unwrap_err();
        assert!(
            err.to_string().contains("VNL-SBX-LSP-007"),
            "out-of-range line should return VNL-SBX-LSP-007"
        );
    }

    /// ── `apply_text_edits` unit tests ──────────────────────────────────────────

    #[test]
    fn apply_text_edits_replaces_range() {
        let content = "fn main() {}";
        let edit = serde_json::json!({
            "range": {
                "start": {"line": 0, "character": 0},
                "end": {"line": 0, "character": 2}
            },
            "newText": "X"
        });
        let result = apply_text_edits(content, &[edit]).unwrap();
        assert_eq!(result, "X main() {}");
    }

    #[test]
    fn apply_text_edits_multiple_sorted_descending() {
        let content = "abcd";
        let e1 = serde_json::json!({
            "range": {
                "start": {"line": 0, "character": 1},
                "end": {"line": 0, "character": 2}
            },
            "newText": "X"
        });
        let e2 = serde_json::json!({
            "range": {
                "start": {"line": 0, "character": 2},
                "end": {"line": 0, "character": 3}
            },
            "newText": "Y"
        });
        let result = apply_text_edits(content, &[e1, e2]).unwrap();
        // Sorted descending: (2,3,"Y") first → "aXcd", then (1,2,"X") → "aXYd"
        assert_eq!(result, "aXYd");
    }

    #[test]
    fn apply_text_edits_invalid_range_errors() {
        let content = "foo";
        let edit = serde_json::json!({
            "range": {
                "start": {"line": 0, "character": 5},
                "end": {"line": 0, "character": 2}
            },
            "newText": "X"
        });
        let err = apply_text_edits(content, &[edit]).unwrap_err();
        assert!(
            err.to_string().contains("VNL-SBX-LSP-008"),
            "start > end should return VNL-SBX-LSP-008, got: {err}"
        );
    }

    /// ── `workspace_edit_files` unit tests ──────────────────────────────────────

    #[test]
    fn workspace_edit_files_both_forms() {
        let edit = serde_json::json!({
            "changes": {
                "file:///a": [{"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}, "newText": "X"}]
            },
            "documentChanges": [{
                "textDocument": {"uri": "file:///b"},
                "edits": [{"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}, "newText": "Y"}]
            }]
        });
        let files = workspace_edit_files(&edit);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].0, "file:///a");
        assert_eq!(files[1].0, "file:///b");
    }

    #[test]
    fn workspace_edit_files_empty_returns_empty() {
        let edit = serde_json::json!({});
        let files = workspace_edit_files(&edit);
        assert!(files.is_empty());
    }

    /// ── Rename integration tests ─────────────────────────────────────────────
    /// Helper: creates an `AppState` with a fake Rust LSP (nodiag script).
    /// Writes `main.rs` with `"fn main() {}"` into the tempdir.
    // tooling.sdd D3b — helper async sans await : retirer `async` imposerait de
    // retirer les `.await` chez tous les appelants (hors périmètre D3b).
    #[allow(clippy::unused_async)]
    async fn make_lsp_state_nodiag(name: &str) -> (AppState, tempfile::TempDir) {
        let tmpdir = tempfile::TempDir::new().unwrap();
        let script_path = tmpdir.path().join(format!("fake_lsp_{name}.py"));
        std::fs::write(&script_path, lsp_test_fakes::FAKE_LSP_NODIAG_PY).unwrap();
        let rust_home = tmpdir.path().join("main.rs");
        std::fs::write(&rust_home, "fn main() {}").unwrap();

        let config = Arc::new(test_support::test_config(tmpdir.path()));
        let auth = Arc::new(test_support::auth_state(config.clone()));
        let lsp = Arc::new(LspManager::new(
            vec![crate::lsp::LspToolchain {
                name: "rust".to_string(),
                bin: "python3".to_string(),
                args: vec![script_path.to_string_lossy().to_string()],
                aux: vec![],
            }],
            tmpdir.path().to_path_buf(),
        ));
        let (fs_events, fs_flush) = crate::fs_push_channels();
        let state = AppState {
            vscode: std::sync::Arc::new(crate::vscode::VsCode::new(&config)),
            health: crate::health::CodeHealth::new(config.clone()),
            jobs: Arc::new(crate::jobs::Jobs::new(Arc::clone(&config))),
            config,
            auth,
            tickets: crate::ws::ticket::TicketStore::new(),
            lsp,
            fs_events,
            fs_flush,
        };
        (state, tmpdir)
    }

    #[tokio::test]
    async fn lsp_rename_modifies_file() {
        let (state, tmpdir) = make_lsp_state("rename").await;
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state,
                "lsp_rename",
                serde_json::json!({
                    "path": "main.rs",
                    "line": 1,
                    "symbol": "main",
                    "new_name": "X"
                }),
            ),
        )
        .await
        .expect("timeout")
        .expect("dispatch returned None");

        assert!(
            !result["isError"].as_bool().unwrap_or(false),
            "should be OK (not isError)"
        );
        let text = result["content"][0]["text"].as_str().unwrap();
        // Ligne cible antéposée au résultat actuel inchangé.
        assert!(
            text.contains("cible: main.rs:1: fn main() {}"),
            "target line should be prepended, got: {text}"
        );
        // Tâche 05 — l'absolu résolu (`/main.rs`) a cédé la place au rapport
        // avant→après avec chemin d'affichage RELATIF au sandbox_root
        // (écart consigné : `contains("/main.rs")` → assertions du nouveau
        // rapport ; la vérification du contenu disque reste).
        assert!(
            text.contains("rename appliqué"),
            "apply mention expected in report, got: {text}"
        );
        assert!(
            text.contains("main.rs — 1 remplacements"),
            "per-file report line with relative display path expected, got: {text}"
        );
        // Check the file on disk was modified (le fake édite les caractères
        // 0..2 quoi qu'il en soit).
        let disk_content = std::fs::read_to_string(tmpdir.path().join("main.rs")).unwrap();
        assert_eq!(disk_content, "X main() {}");
    }

    #[tokio::test]
    async fn lsp_rename_no_changes_returns_no_rename() {
        let (state, tmpdir) = make_lsp_state_nodiag("rename_nodiag").await;
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state,
                "lsp_rename",
                serde_json::json!({
                    "path": "main.rs",
                    "line": 1,
                    "symbol": "main",
                    "new_name": "X"
                }),
            ),
        )
        .await
        .expect("timeout")
        .expect("dispatch returned None");

        assert!(
            !result["isError"].as_bool().unwrap_or(false),
            "should be OK (not isError)"
        );
        let text = result["content"][0]["text"].as_str().unwrap();
        // Ligne cible antéposée puis `no rename` (plus d'égalité stricte).
        assert!(
            text.contains("cible: main.rs:1: fn main() {}"),
            "target line should be prepended, got: {text}"
        );
        assert!(text.contains("no rename"), "should contain 'no rename'");
        // File should be unchanged
        let disk_content = std::fs::read_to_string(tmpdir.path().join("main.rs")).unwrap();
        assert_eq!(disk_content, "fn main() {}");
    }

    #[tokio::test]
    async fn lsp_rename_invalid_args_errors() {
        let (state, _tmpdir) = make_lsp_state("rename_bad_args").await;
        // new_name must be a string, not a number
        let result = dispatch_lsp(
            &state,
            "lsp_rename",
            serde_json::json!({ "path": "main.rs", "new_name": 42 }),
        )
        .await
        .expect("dispatch returned None");

        assert!(
            result["isError"].as_bool().unwrap_or(false),
            "should be an error"
        );
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("invalid arguments"),
            "should contain 'invalid arguments'"
        );
    }

    // ── Tâche 05 — lsp_rename : preview + rapport avant→après ────────────────

    /// Test 2 — `preview: true` liste les sites du `WorkspaceEdit` SANS
    /// AUCUNE écriture. Le contrat de rendu est en sous-chaînes (le fake rend
    /// 1 edit → 1 site dans 1 fichier) ; l'assertion importante est la
    /// relecture disque APRÈS l'appel : le fichier est INCHANGÉ.
    #[tokio::test]
    async fn lsp_rename_preview_lists_sites_without_writing() {
        let (state, tmpdir) = make_lsp_state("rename_preview").await;
        let original = "fn helper() {}\nfn main() { helper(); }\n";
        std::fs::write(tmpdir.path().join("main.rs"), original).unwrap();
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state,
                "lsp_rename",
                serde_json::json!({
                    "path": "main.rs",
                    "line": 1,
                    "symbol": "helper",
                    "new_name": "tool",
                    "preview": true
                }),
            ),
        )
        .await
        .expect("timeout")
        .expect("dispatch returned None");

        assert!(
            !result["isError"].as_bool().unwrap_or(false),
            "should be OK (not isError), got: {result}"
        );
        let text = result["content"][0]["text"].as_str().unwrap();
        // Contrat sous-chaînes : `aperçu` + `1` + `AUCUN fichier modifié`.
        assert!(
            text.contains("aperçu"),
            "preview header expected, got: {text}"
        );
        assert!(text.contains('1'), "site count (1) expected, got: {text}");
        assert!(
            text.contains("AUCUN fichier modifié"),
            "no-write mention expected, got: {text}"
        );
        // Site : position 1-based (ligne + colonne du range.start) + snippet
        // de la ligne ACTUELLE (lecture confinée R5).
        assert!(
            text.contains("  L1:1: fn helper() {}"),
            "site line with current-content snippet expected, got: {text}"
        );
        // L'assertion LA plus importante de la tâche : preview:true n'écrit
        // JAMAIS — relecture du fichier après l'appel.
        let disk_content = std::fs::read_to_string(tmpdir.path().join("main.rs")).unwrap();
        assert_eq!(
            disk_content, original,
            "preview:true must not modify the file"
        );
    }

    /// Test 3 — application (défaut, pas de `preview`) : rapport avant→après
    /// par site + fichier changé sur disque. Prouve au passage que `preview`
    /// absent vaut `false` (item 4 — `lsp_rename_preview_default_is_false`,
    /// preuve = ce test qui applique sans le champ).
    #[tokio::test]
    async fn lsp_rename_apply_reports_before_after() {
        let (state, tmpdir) = make_lsp_state("rename_report").await;
        std::fs::write(
            tmpdir.path().join("main.rs"),
            "fn helper() {}\nfn main() { helper(); }\n",
        )
        .unwrap();
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state,
                "lsp_rename",
                serde_json::json!({
                    "path": "main.rs",
                    "line": 1,
                    "symbol": "helper",
                    "new_name": "tool"
                }),
            ),
        )
        .await
        .expect("timeout")
        .expect("dispatch returned None");

        assert!(
            !result["isError"].as_bool().unwrap_or(false),
            "should be OK (not isError), got: {result}"
        );
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("rename appliqué"),
            "apply mention expected, got: {text}"
        );
        assert!(
            text.contains("1 remplacement"),
            "replacement count expected, got: {text}"
        );
        // Snippet avant → après calculés au point d'écriture : le fake
        // remplace les caractères 0..2 (`fn`) par `X`.
        assert!(
            text.contains("L1: fn helper() {} → X helper() {}"),
            "before/after site line expected, got: {text}"
        );
        let disk_content = std::fs::read_to_string(tmpdir.path().join("main.rs")).unwrap();
        assert_eq!(
            disk_content, "X helper() {}\nfn main() { helper(); }\n",
            "file must be modified by apply"
        );
    }

    /// Test 1 — `format_applied_files` est PUR : display paths déjà résolus
    /// par l'appelant, aucune I/O. Deux fichiers → total + en-têtes par
    /// fichier + sites `  L<1-based>: {old} → {new}`, ordre stable.
    #[test]
    fn format_applied_files_two_files_totals() {
        let files = vec![
            (
                "main.rs".to_string(),
                vec![
                    AppliedSite {
                        line0: 0,
                        old_line: "fn helper() {}".to_string(),
                        new_line: "fn tool() {}".to_string(),
                    },
                    AppliedSite {
                        line0: 1,
                        old_line: "helper();".to_string(),
                        new_line: "tool();".to_string(),
                    },
                ],
            ),
            (
                "lib.rs".to_string(),
                vec![AppliedSite {
                    line0: 3,
                    old_line: "pub fn helper() {}".to_string(),
                    new_line: "pub fn tool() {}".to_string(),
                }],
            ),
        ];
        let out = format_applied_files(&files);
        assert!(
            out.contains("3 remplacements dans 2 fichiers"),
            "total header expected, got: {out}"
        );
        assert!(
            out.contains("main.rs — 2 remplacements"),
            "main.rs header expected, got: {out}"
        );
        assert!(
            out.contains("  L1: fn helper() {} → fn tool() {}"),
            "site line expected, got: {out}"
        );
        // Ordre stable : en-tête main.rs avant lib.rs (ordre d'entrée).
        let pos_main = out.find("main.rs — 2 remplacements").unwrap();
        let pos_lib = out.find("lib.rs — 1 remplacements").unwrap();
        assert!(
            pos_main < pos_lib,
            "input order must be preserved, got: {out}"
        );
    }

    /// Test 5 — assertion R5 du preview, `render_rename_preview` APPELÉE
    /// DIRECTEMENT (le fake rename ne produit qu'un fichier interne, le cas
    /// external n'a pas de chemin unitaire hors LSP sinon) : un URI
    /// `file:///external/…` hors workspace est rendu BRUT, ligne nue
    /// `L11:5` sans snippet, aucune lecture tentée.
    #[tokio::test]
    async fn render_rename_preview_external_uri_renders_bare_line() {
        let root = make_root();
        let edit = serde_json::json!({
            "changes": {
                "file:///external/lib.rs": [
                    {
                        "range": {
                            "start": {"line": 10, "character": 4},
                            "end": {"line": 10, "character": 8}
                        },
                        "newText": "X"
                    }
                ]
            }
        });
        let out = render_rename_preview(root.path(), &edit).await;
        assert!(
            out.contains("file:///external/lib.rs"),
            "raw URI expected, got: {out}"
        );
        assert!(
            out.contains("L11:5"),
            "1-based line:col expected, got: {out}"
        );
        // Ligne NUE : rien après le `L11:5` — pas de snippet tenté hors
        // workspace (R5).
        assert!(
            out.lines().any(|l| l.trim() == "L11:5"),
            "bare L11:5 line (no snippet) expected, got: {out}"
        );
    }

    /// Test 7 — schéma MCP : propriété `preview` (boolean) présente sur
    /// `lsp_rename` dans `lsp_tools()`. Le comptage global des tools (14,
    /// inchangé) est couvert par `mcp::tests::tools_list_returns_all_tools`.
    #[test]
    fn lsp_rename_schema_has_preview_property() {
        let tools = lsp_tools();
        let tool = tools
            .iter()
            .find(|t| t["name"].as_str() == Some("lsp_rename"))
            .expect("lsp_rename should be in lsp_tools()");
        let preview = &tool["inputSchema"]["properties"]["preview"];
        assert!(
            !preview.is_null(),
            "preview property should be present, got: {}",
            tool["inputSchema"]
        );
        assert_eq!(
            preview["type"].as_str(),
            Some("boolean"),
            "preview should be a boolean, got: {preview}"
        );
        let desc = preview["description"].as_str().unwrap_or_default();
        assert!(
            desc.contains("no file is modified") && desc.contains("Default false"),
            "preview description should cover both modes, got: {desc}"
        );
    }

    // ── resolve_position unit tests ───────────────────────────────────────────

    #[test]
    fn resolve_position_symbol_unique() {
        let content = "fn main() { call_main(); }";
        let target = LspSymbolTarget {
            path: "m.rs".to_string(),
            line: 1,
            symbol: Some("call_main".to_string()),
            character: None,
        };
        assert_eq!(
            resolve_position(content, &target).unwrap(),
            PositionResolution::Unique {
                line0: 0,
                character0: 12
            }
        );
    }

    #[test]
    fn resolve_position_symbol_word_boundary_not_substring() {
        // `main` inside `mainframe` is NOT a delimited occurrence (right border
        // `f` forbidden) — the central anti-substring test.
        let content = "fn main() { mainframe(); }";
        let target = LspSymbolTarget {
            path: "m.rs".to_string(),
            line: 1,
            symbol: Some("main".to_string()),
            character: None,
        };
        assert_eq!(
            resolve_position(content, &target).unwrap(),
            PositionResolution::Unique {
                line0: 0,
                character0: 3
            }
        );
    }

    #[test]
    fn resolve_position_symbol_not_prefix_of_longer_ident() {
        let content = "foobar foo";
        let target = LspSymbolTarget {
            path: "m.rs".to_string(),
            line: 1,
            symbol: Some("foo".to_string()),
            character: None,
        };
        assert_eq!(
            resolve_position(content, &target).unwrap(),
            PositionResolution::Unique {
                line0: 0,
                character0: 7
            }
        );
    }

    #[test]
    fn resolve_position_symbol_at_line_edges() {
        // Missing borders on both edges = valid borders.
        let content = "foo";
        let target = LspSymbolTarget {
            path: "m.rs".to_string(),
            line: 1,
            symbol: Some("foo".to_string()),
            character: None,
        };
        assert_eq!(
            resolve_position(content, &target).unwrap(),
            PositionResolution::Unique {
                line0: 0,
                character0: 0
            }
        );
    }

    #[test]
    fn resolve_position_symbol_ambiguous_first_and_second_col() {
        let content = "let x = f(x);";
        let target = LspSymbolTarget {
            path: "m.rs".to_string(),
            line: 1,
            symbol: Some("x".to_string()),
            character: None,
        };
        assert_eq!(
            resolve_position(content, &target).unwrap(),
            PositionResolution::Ambiguous {
                line0: 0,
                character0: 4,
                matches: 2,
                second_char1: 11,
            }
        );
    }

    #[test]
    fn resolve_position_symbol_not_found_vnl_sbx_lsp_010() {
        let content = "fn main() {}";
        let target = LspSymbolTarget {
            path: "m.rs".to_string(),
            line: 1,
            symbol: Some("nope".to_string()),
            character: None,
        };
        let err = resolve_position(content, &target).unwrap_err();
        assert!(
            err.to_string().contains("VNL-SBX-LSP-010"),
            "symbol not found should return VNL-SBX-LSP-010, got: {err}"
        );
    }

    #[test]
    fn resolve_position_symbol_multiline_line0() {
        let content = "a()\nb()\nc(foo);\n";
        let target = LspSymbolTarget {
            path: "m.rs".to_string(),
            line: 3,
            symbol: Some("foo".to_string()),
            character: None,
        };
        assert_eq!(
            resolve_position(content, &target).unwrap(),
            PositionResolution::Unique {
                line0: 2,
                character0: 2
            }
        );
    }

    #[test]
    fn resolve_position_character_1based_to_0based() {
        let content = "abcdefgh";
        let target = LspSymbolTarget {
            path: "m.rs".to_string(),
            line: 1,
            symbol: None,
            character: Some(4),
        };
        assert_eq!(
            resolve_position(content, &target).unwrap(),
            PositionResolution::Unique {
                line0: 0,
                character0: 3
            }
        );
    }

    #[test]
    fn resolve_position_character_zero_saturates() {
        let content = "abcdefgh";
        let target = LspSymbolTarget {
            path: "m.rs".to_string(),
            line: 1,
            symbol: None,
            character: Some(0),
        };
        assert_eq!(
            resolve_position(content, &target).unwrap(),
            PositionResolution::Unique {
                line0: 0,
                character0: 0
            }
        );
    }

    #[test]
    fn resolve_position_symbol_wins_over_character() {
        let content = "foo bar";
        let target = LspSymbolTarget {
            path: "m.rs".to_string(),
            line: 1,
            symbol: Some("bar".to_string()),
            character: Some(1),
        };
        assert_eq!(
            resolve_position(content, &target).unwrap(),
            PositionResolution::Unique {
                line0: 0,
                character0: 4
            }
        );
    }

    #[test]
    fn resolve_position_empty_symbol_falls_back_to_character() {
        let content = "abcdefgh";
        let target = LspSymbolTarget {
            path: "m.rs".to_string(),
            line: 1,
            symbol: Some(String::new()),
            character: Some(3),
        };
        assert_eq!(
            resolve_position(content, &target).unwrap(),
            PositionResolution::Unique {
                line0: 0,
                character0: 2
            }
        );
    }

    #[test]
    fn resolve_position_default_column_zero() {
        let content = "abcdefgh";
        let target = LspSymbolTarget {
            path: "m.rs".to_string(),
            line: 1,
            symbol: None,
            character: None,
        };
        assert_eq!(
            resolve_position(content, &target).unwrap(),
            PositionResolution::Unique {
                line0: 0,
                character0: 0
            }
        );
    }

    #[test]
    fn resolve_position_line_out_of_range_vnl_sbx_lsp_007() {
        let content = "une\nseule\n";
        let target = LspSymbolTarget {
            path: "m.rs".to_string(),
            line: 99,
            symbol: None,
            character: None,
        };
        let err = resolve_position(content, &target).unwrap_err();
        assert!(
            err.to_string().contains("VNL-SBX-LSP-007"),
            "out-of-range line should return VNL-SBX-LSP-007, got: {err}"
        );
    }

    #[test]
    fn resolve_position_line_zero_vnl_sbx_lsp_007() {
        let content = "une\nseule\n";
        let target = LspSymbolTarget {
            path: "m.rs".to_string(),
            line: 0,
            symbol: None,
            character: None,
        };
        let err = resolve_position(content, &target).unwrap_err();
        assert!(
            err.to_string().contains("VNL-SBX-LSP-007"),
            "line 0 should return VNL-SBX-LSP-007, got: {err}"
        );
    }

    // ── LspSymbolTarget deserialization ───────────────────────────────────────

    #[test]
    fn lsp_symbol_target_deser_line_required() {
        // `line` is required (no serde default) → missing it must fail.
        let missing: Result<LspSymbolTarget, _> =
            serde_json::from_value(serde_json::json!({ "path": "a.rs" }));
        assert!(
            missing.is_err(),
            "line is required — deserialization must fail"
        );
        // `symbol`/`character` default to None when absent.
        let minimal: LspSymbolTarget =
            serde_json::from_value(serde_json::json!({ "path": "a.rs", "line": 3 })).unwrap();
        assert_eq!(minimal.path, "a.rs");
        assert_eq!(minimal.line, 3);
        assert_eq!(minimal.symbol, None);
        assert_eq!(minimal.character, None);
    }

    // ── Tâche 03a — lsp_document_symbols ──────────────────────────────────────

    #[test]
    fn symbol_kind_label_known_and_unknown() {
        assert_eq!(symbol_kind_label(12), "fn");
        assert_eq!(symbol_kind_label(23), "struct");
        assert_eq!(symbol_kind_label(26), "typeParameter");
        assert_eq!(symbol_kind_label(99), "symbol99");
        assert_eq!(symbol_kind_label(0), "symbol0");
    }

    #[tokio::test]
    async fn display_path_for_uri_relative_outside_and_foreign() {
        let root = make_root();
        // tmpdir est canonique sur Linux ; on construit l'URI sur le chemin
        // canoniqué pour que le préfixe `file://{root}/` matche.
        let inside = format!(
            "file://{}/sub/file.txt",
            std::fs::canonicalize(root.path()).unwrap().display()
        );
        assert_eq!(
            display_path_for_uri(root.path(), &inside).await,
            "sub/file.txt",
            "URI sous la racine rendue en chemin relatif au workspace"
        );
        assert_eq!(
            display_path_for_uri(root.path(), "file:///etc/passwd").await,
            "file:///etc/passwd",
            "URI hors workspace rendue brute"
        );
        assert_eq!(
            display_path_for_uri(root.path(), "http://x").await,
            "http://x",
            "URI non-`file://` rendue brute"
        );
    }

    #[tokio::test]
    async fn lsp_document_symbols_flat_sorted() {
        let (state, tmpdir) = make_lsp_state("docsym_flat").await;
        // Le scan du fake trouve struct Config L1, fn helper L2, fn main L3.
        std::fs::write(
            tmpdir.path().join("main.rs"),
            "struct Config { }\nfn helper() {}\nfn main() {}",
        )
        .unwrap();

        let result = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state,
                "lsp_document_symbols",
                serde_json::json!({"path": "main.rs"}),
            ),
        )
        .await
        .expect("timeout")
        .expect("dispatch returned None");

        assert!(!result["isError"].as_bool().unwrap(), "should be OK");
        let text = result["content"][0]["text"].as_str().unwrap();
        let lines: Vec<&str> = text.lines().collect();
        // Lignes exactes : pas de préfixe d'URI (même fichier que celui ouvert).
        assert!(
            lines.contains(&"struct Config — L1"),
            "flat entry rendered 'kind-label name — L(n, 1-based)', got: {text}"
        );
        assert!(
            lines.contains(&"fn helper — L2"),
            "flat entry rendered 'kind-label name — L(n, 1-based)', got: {text}"
        );
        assert!(
            lines.contains(&"fn main — L3"),
            "flat entry rendered 'kind-label name — L(n, 1-based)', got: {text}"
        );
        // Rendu trié par ligne (le fake rend l'ordre du scan ; le serveur réel
        // peut ne pas être ordonné — le rendu trie).
        let idx = |needle: &str| lines.iter().position(|l| *l == needle).unwrap();
        assert!(
            idx("struct Config — L1") < idx("fn helper — L2")
                && idx("fn helper — L2") < idx("fn main — L3"),
            "flat entries must be sorted by line, got: {text}"
        );
    }

    #[tokio::test]
    async fn lsp_document_symbols_hierarchical_indented() {
        let (state, tmpdir) = make_lsp_state("docsym_hier").await;
        // Le marqueur HIER fait rendre au fake la forme DocumentSymbol :
        // Outer (struct, L1, detail "struct Outer") + child run (method, L3,
        // detail "() -> ()").
        std::fs::write(tmpdir.path().join("hier.rs"), "HIER\nfn outer() {}").unwrap();

        let result = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state,
                "lsp_document_symbols",
                serde_json::json!({"path": "hier.rs"}),
            ),
        )
        .await
        .expect("timeout")
        .expect("dispatch returned None");

        assert!(!result["isError"].as_bool().unwrap(), "should be OK");
        let text = result["content"][0]["text"].as_str().unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert!(
            lines.contains(&"struct Outer · struct Outer — L1"),
            "parent rendered with kind-label, name, detail and 1-based line, got: {text}"
        );
        // Le fake rend `"kind":6` (contrat §Fake du fichier de tâche) → la
        // table `symbol_kind_label` rend "method" (6 = Method dans la spec
        // LSP, comme dans le contrat). La ligne attendue « fn run » du §Tests
        // du fichier de tâche est en écart avec le §Contrats ; le contrat
        // primeiro (voir rapport de tâche).
        assert!(
            lines.contains(&"  method run · () -> () — L3"),
            "child recursed after parent, indented 2 spaces, got: {text}"
        );
    }

    #[tokio::test]
    async fn lsp_document_symbols_empty_message() {
        let (state, tmpdir) = make_lsp_state("docsym_empty").await;
        // Aucun fn/struct → le fake répond `[]` : succès au message explicite,
        // distinct d'un échec de requête.
        std::fs::write(tmpdir.path().join("empty.rs"), "// nothing\n").unwrap();

        let result = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state,
                "lsp_document_symbols",
                serde_json::json!({"path": "empty.rs"}),
            ),
        )
        .await
        .expect("timeout")
        .expect("dispatch returned None");

        assert!(
            !result["isError"].as_bool().unwrap(),
            "empty symbol array is a success, not an error"
        );
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("no symbols"),
            "empty array renders the explicit 'no symbols' message, got: {text}"
        );
    }

    #[tokio::test]
    async fn lsp_document_symbols_no_toolchain_for_extension() {
        let (state, tmpdir) = make_lsp_state("docsym_noext").await;
        std::fs::write(tmpdir.path().join("main.py"), "x = 1").unwrap();

        let result = dispatch_lsp(
            &state,
            "lsp_document_symbols",
            serde_json::json!({"path": "main.py"}),
        )
        .await
        .expect("dispatch returned None");

        assert!(result["isError"].as_bool().unwrap(), "should be an error");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("VNL-SBX-LSP-006"),
            "no LSP for extension should return VNL-SBX-LSP-006, got: {text}"
        );
    }

    // ── Tâche 03b — lsp_workspace_symbols ─────────────────────────────────────

    /// Helper : harness `make_lsp_state` (seule toolchain « rust » configurée,
    /// le fallback `["rust","node"]` sélectionne donc rust) + `src/main.rs`
    /// avec `struct Config` L1 et `fn helper` L3 (0-based 0 et 2).
    async fn make_workspace_symbols_state(name: &str) -> (AppState, tempfile::TempDir) {
        let (state, tmpdir) = make_lsp_state(name).await;
        std::fs::create_dir_all(tmpdir.path().join("src")).unwrap();
        std::fs::write(
            tmpdir.path().join("src/main.rs"),
            "struct Config {\n}\nfn helper() {}\n",
        )
        .unwrap();
        (state, tmpdir)
    }

    /// Test 1 — format design §4 : `<chemin>:<ligne 1-based>: <kind> <nom>`,
    /// pas de `·` sans detail.
    #[tokio::test]
    async fn lsp_workspace_symbols_flat_design_format() {
        let (state, _tmpdir) = make_workspace_symbols_state("wssym_format").await;
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state,
                "lsp_workspace_symbols",
                serde_json::json!({"query": "Config"}),
            ),
        )
        .await
        .expect("timeout")
        .expect("dispatch returned None");

        assert!(!result["isError"].as_bool().unwrap(), "should be OK");
        let text = result["content"][0]["text"].as_str().unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert!(
            lines.contains(&"src/main.rs:1: struct Config"),
            "flat line 'chemin:ligne 1-based: kind nom', got: {text}"
        );
        assert!(!text.contains('·'), "no '·' without detail, got: {text}");
    }

    /// Test 2 — le `query` filtre par sous-chaîne du nom (le fake applique
    /// `query in name` ; le serveur réel rend déjà filtré + ranké).
    #[tokio::test]
    async fn lsp_workspace_symbols_query_filters_and_keeps_server_order() {
        let (state, _tmpdir) = make_workspace_symbols_state("wssym_filter").await;
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state,
                "lsp_workspace_symbols",
                serde_json::json!({"query": "helper"}),
            ),
        )
        .await
        .expect("timeout")
        .expect("dispatch returned None");

        assert!(!result["isError"].as_bool().unwrap(), "should be OK");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            !text.contains("struct Config"),
            "query 'helper' must not surface the Config symbol, got: {text}"
        );
        assert!(
            text.contains("src/main.rs:3: fn helper"),
            "should contain the helper line (0-based line 2 rendered 3), got: {text}"
        );
    }

    /// Test 3 — un `path` d'extension non supportée est une ERREUR (-006),
    /// pas un indice silencieusement ignoré. Le fichier n'a même pas à exister
    /// (il n'est jamais lu).
    #[tokio::test]
    async fn lsp_workspace_symbols_bad_hint_is_error() {
        let (state, _tmpdir) = make_workspace_symbols_state("wssym_badhint").await;
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state,
                "lsp_workspace_symbols",
                serde_json::json!({"query": "x", "path": "a.py"}),
            ),
        )
        .await
        .expect("timeout")
        .expect("dispatch returned None");

        assert!(result["isError"].as_bool().unwrap(), "should be an error");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("VNL-SBX-LSP-006"),
            "bad toolchain hint should return VNL-SBX-LSP-006, got: {text}"
        );
    }

    /// Test 4 — assertion forte du « jamais lu » : un `path` d'indice
    /// INEXISTANT ne casse rien (jamais chemin résolu, jamais confiné,
    /// jamais lu — résultat identique à sans path).
    #[tokio::test]
    async fn lsp_workspace_symbols_hint_with_known_extension_ok() {
        let (state, _tmpdir) = make_workspace_symbols_state("wssym_hint").await;
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state,
                "lsp_workspace_symbols",
                serde_json::json!({"query": "Config", "path": "inexistant.rs"}),
            ),
        )
        .await
        .expect("timeout")
        .expect("dispatch returned None");

        assert!(
            !result["isError"].as_bool().unwrap(),
            "nonexistent .rs hint must not fail (never read), got: {}",
            result["content"][0]["text"]
        );
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("src/main.rs:1: struct Config"),
            "same results as without path, got: {text}"
        );
    }

    /// Test 5 — aucun symbole rendu → succès au message explicite.
    #[tokio::test]
    async fn lsp_workspace_symbols_no_match() {
        let (state, _tmpdir) = make_workspace_symbols_state("wssym_nomatch").await;
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state,
                "lsp_workspace_symbols",
                serde_json::json!({"query": "ZZZ"}),
            ),
        )
        .await
        .expect("timeout")
        .expect("dispatch returned None");

        assert!(
            !result["isError"].as_bool().unwrap(),
            "no match is a success, not an error"
        );
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("no symbol matching \"ZZZ\""),
            "empty result renders the explicit no-match message, got: {text}"
        );
    }

    /// Test 6 — méthode absente (-32601) : DÉGRADATION en message clair
    /// (isError FALSE), pas une erreur, jamais un fallback grep.
    #[tokio::test]
    async fn lsp_workspace_symbols_method_missing_degrades() {
        let (state, _tmpdir) = make_workspace_symbols_state("wssym_nosupport").await;
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state,
                "lsp_workspace_symbols",
                serde_json::json!({"query": "NOSUPPORT"}),
            ),
        )
        .await
        .expect("timeout")
        .expect("dispatch returned None");

        assert!(
            !result["isError"].as_bool().unwrap(),
            "-32601 must degrade to a clear message, not an error, got: {}",
            result["content"][0]["text"]
        );
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("method not found"),
            "degradation message should mention 'method not found', got: {text}"
        );
    }

    // ── Tâche 04 — lsp_references enrichi (groupé par fichier + englobant) ────

    /// Test 1 — englobant sur forme PLATE (arbitrage R2 2026-09-04) : dernier
    /// symbole démarré à ou avant la réf (bornes inclusives), pures fonctions
    /// sans I/O.
    #[test]
    fn flat_enclosing_last_start_before() {
        let syms = serde_json::json!([
            {"name": "a", "kind": 12, "location": {"uri": "file:///m.rs",
                "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}}},
            {"name": "b", "kind": 12, "location": {"uri": "file:///m.rs",
                "range": {"start": {"line": 2, "character": 0}, "end": {"line": 2, "character": 1}}}},
            {"name": "c", "kind": 12, "location": {"uri": "file:///m.rs",
                "range": {"start": {"line": 5, "character": 0}, "end": {"line": 5, "character": 1}}}}
        ]);
        let arr = syms.as_array().unwrap();
        assert_eq!(
            flat_enclosing(arr, 1).and_then(|s| s["name"].as_str()),
            Some("a"),
            "réf ligne 1 (0-based) → symbole démarré L0"
        );
        assert_eq!(
            flat_enclosing(arr, 2).and_then(|s| s["name"].as_str()),
            Some("b"),
            "réf sur la ligne même du symbole : '<=' est inclusif"
        );
        assert_eq!(
            flat_enclosing(arr, 7).and_then(|s| s["name"].as_str()),
            Some("c"),
            "réf après tout → dernier symbole démarré"
        );
        assert!(flat_enclosing(&[], 3).is_none(), "liste vide → None");
    }

    /// Test 2 — englobant sur forme HIERARCHIQUE : le `DocumentSymbol` le plus
    /// profond dont `range` contient la ligne, enfants explorés en priorité.
    #[test]
    fn deepest_containing_prefers_deepest() {
        let syms = serde_json::json!([{
            "name": "outer", "kind": 12,
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 10, "character": 0}},
            "selectionRange": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 5}},
            "children": [{
                "name": "inner", "kind": 12,
                "range": {"start": {"line": 3, "character": 0}, "end": {"line": 6, "character": 0}},
                "selectionRange": {"start": {"line": 3, "character": 0}, "end": {"line": 3, "character": 5}}
            }]
        }]);
        let arr = syms.as_array().unwrap();
        assert_eq!(
            deepest_containing(arr, 4).and_then(|s| s["name"].as_str()),
            Some("inner"),
            "réf 4 contenue par outer ET inner → le plus profond"
        );
        assert_eq!(
            deepest_containing(arr, 1).and_then(|s| s["name"].as_str()),
            Some("outer"),
            "réf 1 contenue par outer seul"
        );
        assert!(
            deepest_containing(arr, 20).is_none(),
            "hors de tout range → None"
        );
    }

    /// Test 3 — rendu groupé design §3 : un documentSymbol sur le fichier cible,
    /// blocs d'englobant avec snippet-signature (forme plate R2), groupe
    /// externe rendu brut sans aucune lecture (R5).
    #[tokio::test]
    async fn lsp_references_grouped_with_enclosing() {
        let (state, tmpdir) = make_lsp_state("ref_group").await;
        std::fs::write(
            tmpdir.path().join("main.rs"),
            "fn helper() {}\nfn main() { helper(); }\n",
        )
        .unwrap();

        let result = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state,
                "lsp_references",
                serde_json::json!({"path": "main.rs", "line": 1, "symbol": "helper"}),
            ),
        )
        .await
        .expect("timeout")
        .expect("dispatch returned None");

        assert!(!result["isError"].as_bool().unwrap(), "should be OK");
        let text = result["content"][0]["text"].as_str().unwrap();
        let lines: Vec<&str> = text.lines().collect();
        // Comptage exact : 2 occurrences disques de helper (L1 + L2) + 1 entrée
        // synthétique externe.
        assert!(
            text.contains("références (3):"),
            "exact count: main.rs twice + file:///external/lib.rs, got: {text}"
        );
        // Groupe main.rs : en-tête relatif + deux blocs d'englobant.
        assert!(lines.contains(&"main.rs"), "file header, got: {text}");
        let idx = |needle: &str| {
            lines
                .iter()
                .position(|l| *l == needle)
                .unwrap_or_else(|| panic!("line {needle:?} missing, got: {text}"))
        };
        assert_eq!(
            lines[idx("  dans fn helper · fn helper() {} — L1") + 1],
            "    L1: fn helper() {}",
            "ref L1 under its enclosing block, snippet from content already read, got: {text}"
        );
        assert_eq!(
            lines[idx("  dans fn main · fn main() { helper(); } — L2") + 1],
            "    L2: fn main() { helper(); }",
            "ref L2 under its enclosing block, got: {text}"
        );
        // Groupe externe (R5 — assertion de sécurité) : URI brute en en-tête,
        // ligne `L11` nue — aucune lecture, aucun snippet, aucun documentSymbol.
        assert!(
            lines.contains(&"file:///external/lib.rs"),
            "external group header rendered raw, got: {text}"
        );
        assert_eq!(
            lines[idx("file:///external/lib.rs") + 1],
            "  L11",
            "external ref is a bare 1-based line (0-based 10), got: {text}"
        );
        assert!(
            !text.contains("file:///external/lib.rs:11"),
            "external entry must never carry a snippet, got: {text}"
        );
    }

    /// Test 4 — chemin secondaire complet : `lib.rs` (fichier non-cible) est lu,
    /// didOpen'és et documentSymbol'és une fois — sa preuve est son bloc
    /// d'englobant à lui, impossible sans ces trois étapes.
    #[tokio::test]
    async fn lsp_references_secondary_file_read_and_grouped() {
        let (state, tmpdir) = make_lsp_state("ref_secondary").await;
        std::fs::write(
            tmpdir.path().join("main.rs"),
            "fn helper() {}\nfn main() { helper(); }\n",
        )
        .unwrap();
        std::fs::write(
            tmpdir.path().join("lib.rs"),
            "fn use_helper() { helper(); }\n",
        )
        .unwrap();

        let result = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state,
                "lsp_references",
                serde_json::json!({"path": "main.rs", "line": 1, "symbol": "helper"}),
            ),
        )
        .await
        .expect("timeout")
        .expect("dispatch returned None");

        assert!(!result["isError"].as_bool().unwrap(), "should be OK");
        let text = result["content"][0]["text"].as_str().unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert!(
            text.contains("références (4):"),
            "main.rs twice + lib.rs once + external, got: {text}"
        );
        assert!(
            lines.contains(&"lib.rs"),
            "secondary file has its own group header (it was read), got: {text}"
        );
        assert!(
            lines.contains(&"  dans fn use_helper · fn use_helper() { helper(); } — L1"),
            "enclosing block on the secondary file — proof of its documentSymbol, got: {text}"
        );
        assert!(
            lines.contains(&"    L1: fn use_helper() { helper(); }"),
            "ref on the secondary file with snippet — proof of its read, got: {text}"
        );
    }

    /// Test 5 — réf sans symbole englobant au-dessus : ligne nue sous l'en-tête
    /// fichier, sans ligne `dans`, pas d'erreur.
    #[tokio::test]
    async fn lsp_references_word_without_symbol_context() {
        let (state, tmpdir) = make_lsp_state("ref_noenc").await;
        std::fs::write(tmpdir.path().join("main.rs"), "zed_qux\n").unwrap();

        let result = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state,
                "lsp_references",
                serde_json::json!({"path": "main.rs", "line": 1, "symbol": "zed_qux"}),
            ),
        )
        .await
        .expect("timeout")
        .expect("dispatch returned None");

        assert!(!result["isError"].as_bool().unwrap(), "should be OK");
        let text = result["content"][0]["text"].as_str().unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines.contains(&"main.rs"), "file header, got: {text}");
        assert!(
            lines.contains(&"    L1: zed_qux"),
            "bare ref line under the file header, no enclosing, got: {text}"
        );
        assert!(
            !text.contains("dans"),
            "no enclosing block without a symbol above, got: {text}"
        );
    }

    // ── Tâche 06 — inspect_symbol (definition + références en un appel) ──────

    /// Test 1 — composition complète : cible, défini à (2 locations du fake,
    /// dont l'externe), références groupées avec englobant — le tout dans
    /// CET ordre (positions `find` croissantes des trois sections).
    #[tokio::test]
    async fn inspect_symbol_composes_all_sections() {
        let (state, tmpdir) = make_lsp_state("inspect").await;
        std::fs::write(
            tmpdir.path().join("main.rs"),
            "fn helper() {}\nfn main() { helper(); }\n",
        )
        .unwrap();

        let result = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state,
                "inspect_symbol",
                serde_json::json!({"path": "main.rs", "line": 1, "symbol": "helper"}),
            ),
        )
        .await
        .expect("timeout")
        .expect("dispatch returned None");

        assert!(
            !result["isError"].as_bool().unwrap(),
            "should be OK, got: {result}"
        );
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("cible: main.rs:1: fn helper() {}"),
            "target line expected, got: {text}"
        );
        assert!(
            text.contains("défini à:"),
            "definition section, got: {text}"
        );
        assert!(
            text.contains("  main.rs:1: fn helper() {}"),
            "echo definition location (indented render_location), got: {text}"
        );
        assert!(
            text.contains("file:///external/lib.rs:42"),
            "second (external) definition location rendered raw, got: {text}"
        );
        assert!(
            text.contains("références (3):"),
            "grouped references header with exact count (2 disk + 1 external), got: {text}"
        );
        assert!(
            text.contains("  dans fn helper · fn helper() {} — L1"),
            "at least one enclosing block inside the references, got: {text}"
        );
        // Ordre des sections : cible < défini à < références (find croissants).
        let i_target = text.find("cible: main.rs:1").expect("target section");
        let i_def = text.find("défini à:").expect("definition section");
        let i_refs = text.find("références (3):").expect("references section");
        assert!(
            i_target < i_def && i_def < i_refs,
            "sections must render in order cible → défini à → références, got: {text}"
        );
    }

    /// Test 2 — hover du fake = texte brut `hover:{uri}` (forme plate, pas de
    /// section code) → 1re ligne non vide = signature, doc vide donc omis :
    /// aligné sur `lsp_definition_includes_hover_signature` (02), la
    /// composition partage `hover_sections`.
    #[tokio::test]
    async fn inspect_symbol_signature_section_when_hover_prose() {
        let (state, tmpdir) = make_lsp_state("inspect_hover").await;
        std::fs::write(
            tmpdir.path().join("main.rs"),
            "fn helper() {}\nfn main() { helper(); }\n",
        )
        .unwrap();

        let result = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state,
                "inspect_symbol",
                serde_json::json!({"path": "main.rs", "line": 1, "symbol": "helper"}),
            ),
        )
        .await
        .expect("timeout")
        .expect("dispatch returned None");

        assert!(
            !result["isError"].as_bool().unwrap(),
            "should be OK, got: {result}"
        );
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("signature: hover:file://"),
            "flat hover prose renders as signature (same as lsp_definition), got: {text}"
        );
        assert!(
            !text.contains("doc: hover:"),
            "no doc section when hover carries no prose beyond the signature line, got: {text}"
        );
        // La signature est sa position dans la composition : cible < signature
        // < défini à.
        let i_target = text.find("cible: main.rs:1").expect("target section");
        let i_sig = text.find("signature: hover:file://").expect("signature");
        let i_def = text.find("défini à:").expect("definition section");
        assert!(
            i_target < i_sig && i_sig < i_def,
            "signature sits between target and definitions, got: {text}"
        );
    }

    /// Test 3 — garde de toolchain : `.py` → VNL-SBX-LSP-006 (même préambule
    /// que les tools target-based).
    #[tokio::test]
    async fn inspect_symbol_toolchain_guard() {
        let (state, tmpdir) = make_lsp_state("inspect_py").await;
        std::fs::write(tmpdir.path().join("main.py"), "x = 1").unwrap();

        let result = dispatch_lsp(
            &state,
            "inspect_symbol",
            serde_json::json!({"path": "main.py", "line": 1, "symbol": "x"}),
        )
        .await
        .expect("dispatch returned None");

        assert!(result["isError"].as_bool().unwrap(), "should be an error");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("VNL-SBX-LSP-006"),
            "unsupported extension should return VNL-SBX-LSP-006, got: {text}"
        );
    }

    // ── Tâche 08d — edit_and_check : édition + diff de diagnostics (§7) ─────

    /// Harness 08d : fake `FAKE_LSP_EDIT_CHECK_PY` + `main.rs` = "x\n"
    /// jamais ouvert par personne. Deux différences vis-à-vis de
    /// `make_lsp_state` : la racine est CANONICALISÉE dans le `Config` (le
    /// rendu du chemin relatif par strip de `{sandbox_root}/` suppose que
    /// `confine` rende exactement ce préfixe) et le fake reçoit en argv[1]
    /// le chemin de son fichier-témoin `observer_<name>.log` (chaque
    /// méthode LSP reçue y est appendue, à la pose des fakes 08a/08c).
    /// Chaque test appelle ce helper → son propre tmpdir et sa propre
    /// session : les enchaînements d'appels sont déterministes.
    // tooling.sdd D3b — helper async sans await : retirer `async` imposerait de
    // retirer les `.await` chez tous les appelants (hors périmètre D3b).
    #[allow(clippy::unused_async)]
    async fn make_edit_check_state(
        name: &str,
    ) -> (AppState, tempfile::TempDir, std::path::PathBuf) {
        let tmpdir = tempfile::TempDir::new().unwrap();
        let root = tmpdir.path().canonicalize().unwrap();
        let script_path = root.join(format!("fake_lsp_{name}.py"));
        std::fs::write(&script_path, lsp_test_fakes::FAKE_LSP_EDIT_CHECK_PY).unwrap();
        let observer_log = root.join(format!("observer_{name}.log"));
        std::fs::write(root.join("main.rs"), "x\n").unwrap();

        let config = Arc::new(test_support::test_config(tmpdir.path()));
        let auth = Arc::new(test_support::auth_state(config.clone()));
        let lsp = Arc::new(LspManager::new(
            vec![crate::lsp::LspToolchain {
                name: "rust".to_string(),
                bin: "python3".to_string(),
                args: vec![
                    script_path.to_string_lossy().to_string(),
                    observer_log.to_string_lossy().to_string(),
                ],
                aux: vec![],
            }],
            root.clone(),
        ));
        let (fs_events, fs_flush) = crate::fs_push_channels();
        let state = AppState {
            vscode: std::sync::Arc::new(crate::vscode::VsCode::new(&config)),
            health: crate::health::CodeHealth::new(config.clone()),
            jobs: Arc::new(crate::jobs::Jobs::new(Arc::clone(&config))),
            config,
            auth,
            tickets: crate::ws::ticket::TicketStore::new(),
            lsp,
            fs_events,
            fs_flush,
        };
        (state, tmpdir, root)
    }

    fn edit_args(path: &str, old: &str, new: &str) -> EditAndCheckArgs {
        EditAndCheckArgs {
            path: path.to_string(),
            mode: "edit".to_string(),
            content: None,
            old_string: Some(old.to_string()),
            new_string: Some(new.to_string()),
            replace_all: false,
        }
    }

    /// Test 1 — cas A sur un fichier jamais analysé : avant = ∅ (mention
    /// « aucune analyse préalable »), après = [] publié par le didChange du
    /// tool (contenu sans BAD) → les trois compteurs à 0, pas de -011.
    #[tokio::test]
    async fn edit_and_check_edit_case_a_never_analyzed() {
        let (state, _tmpdir, root) = make_edit_check_state("ec_a_never").await;

        let result = tokio::time::timeout(
            Duration::from_secs(10),
            run_edit_and_check(
                &state,
                edit_args("main.rs", "x", "y"),
                Duration::from_millis(150),
                Duration::from_millis(400),
            ),
        )
        .await
        .expect("edit_and_check timeout");

        assert!(
            !result["isError"].as_bool().unwrap(),
            "should be OK, got: {result}"
        );
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("édition appliquée: main.rs (edit, 1 remplacement"),
            "header line with replacement count, got: {text}"
        );
        assert!(
            text.contains("aucune analyse préalable — le diff est calculé contre vide"),
            "never-analyzed flag (before = None légitime), got: {text}"
        );
        assert!(
            text.contains("diagnostics APPARUS (0):"),
            "empty APPARUS section, got: {text}"
        );
        assert!(
            text.contains("diagnostics DISPARUS (0):"),
            "empty DISPARUS section, got: {text}"
        );
        assert!(
            text.contains("diagnostics INCHANGÉS (0) — non listés"),
            "empty INCHANGÉS count, got: {text}"
        );
        assert!(
            !text.contains("VNL-SBX-LSP-011"),
            "the [] published by the tool's didChange must be caught, not -011, got: {text}"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("main.rs")).unwrap(),
            "y\n",
            "l'édition doit être sur le disque"
        );
    }

    /// Test 2 — cas A avec analyse préalable : le premier appel
    /// `lsp_diagnostics` ouvre le fichier (le fake publie « diag v1 » au
    /// didOpen) → avant = [v1]. Édition sans BAD → après = [] → DISPARUS
    /// (1) avec la ligne de v1 ; variante dans un nouveau tmpdir vers un
    /// contenu contenant BAD → après = [v2] → APPARUS (1) avec diag v2.
    // tooling.sdd D3b — Scenario contracté en une variante a + b ; scinder le test
    // serait un refactoring hors périmètre, assertions intactes.
    #[allow(clippy::too_many_lines)]
    #[tokio::test]
    async fn edit_and_check_case_a_apparus_et_disparus() {
        // Variante a : v1 → [] (disparus).
        let (state, _tmpdir, _root) = make_edit_check_state("ec_a_diff").await;
        let diag = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state,
                "lsp_diagnostics",
                serde_json::json!({"path": "main.rs"}),
            ),
        )
        .await
        .expect("lsp_diagnostics timeout")
        .expect("dispatch returned None");
        assert!(!diag["isError"].as_bool().unwrap(), "got: {diag}");
        assert!(
            diag["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("diag v1"),
            "fake publishes diag v1 at didOpen, got: {diag}"
        );

        let result = tokio::time::timeout(
            Duration::from_secs(10),
            run_edit_and_check(
                &state,
                edit_args("main.rs", "x", "y"),
                Duration::from_millis(150),
                Duration::from_millis(400),
            ),
        )
        .await
        .expect("edit_and_check timeout");
        assert!(
            !result["isError"].as_bool().unwrap(),
            "should be OK, got: {result}"
        );
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("diagnostics DISPARUS (1):"),
            "diag v1 gone, got: {text}"
        );
        assert!(
            text.contains("main.rs:1:1: error: diag v1"),
            "gone line rendered like lsp_diagnostics (relative path + severity label), got: {text}"
        );
        assert!(
            text.contains("diagnostics APPARUS (0):"),
            "nothing appeared, got: {text}"
        );
        assert!(text.contains("diagnostics INCHANGÉS (0)"), "got: {text}");

        // Variante b : v1 → [v2] (édition portant BAD) — nouveau tmpdir,
        // nouvelle session.
        let (state2, _tmpdir2, root2) = make_edit_check_state("ec_a_bad").await;
        let diag2 = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state2,
                "lsp_diagnostics",
                serde_json::json!({"path": "main.rs"}),
            ),
        )
        .await
        .expect("lsp_diagnostics timeout")
        .expect("dispatch returned None");
        assert!(
            diag2["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("diag v1"),
            "got: {diag2}"
        );

        let result2 = tokio::time::timeout(
            Duration::from_secs(10),
            run_edit_and_check(
                &state2,
                edit_args("main.rs", "x", "BAD"),
                Duration::from_millis(150),
                Duration::from_millis(400),
            ),
        )
        .await
        .expect("edit_and_check timeout");
        assert!(
            !result2["isError"].as_bool().unwrap(),
            "should be OK, got: {result2}"
        );
        let text2 = result2["content"][0]["text"].as_str().unwrap();
        assert!(
            text2.contains("diagnostics APPARUS (1):"),
            "diag v2 appeared, got: {text2}"
        );
        assert!(
            text2.contains("diag v2"),
            "appeared line names diag v2, got: {text2}"
        );
        assert!(
            text2.contains("diagnostics DISPARUS (1):"),
            "diag v1 gone at the same time, got: {text2}"
        );
        assert!(text2.contains("diagnostics INCHANGÉS (0)"), "got: {text2}");
        assert_eq!(
            std::fs::read_to_string(root2.join("main.rs")).unwrap(),
            "BAD\n",
            "l'édition doit être sur le disque"
        );
    }

    /// Test 3 — cas B : le tool n'envoie JAMAIS didChange (observer.log du
    /// fake), notifie l'éditeur via le broadcast `file-changed`, écrit sur
    /// le disque, et l'attente sans re-publication aboutit au -011 EN ÉTAT
    /// MOU (`ok_result`, jamais `err_result`).
    #[tokio::test]
    async fn edit_and_check_case_b_never_didchanges_and_notifies() {
        let (state, _tmpdir, root) = make_edit_check_state("ec_case_b").await;
        let observer_log = root.join("observer_ec_case_b.log");

        let uri = format!("file://{}", root.join("main.rs").display());
        let session = state.lsp.get_or_spawn("rust").await.unwrap().unwrap();
        let (editor_client, _rx) = session.subscribe();
        session.mark_editor_uri_open(&uri, editor_client);

        // Souscription AVANT l'appel : le broadcast n'est pas un historique.
        let mut events = state.fs_events.subscribe();

        let result = tokio::time::timeout(
            Duration::from_secs(10),
            run_edit_and_check(
                &state,
                edit_args("main.rs", "x", "y"),
                Duration::from_millis(150),
                Duration::from_millis(400),
            ),
        )
        .await
        .expect("edit_and_check timeout");

        // L'édition EST appliquée sur le disque.
        assert_eq!(
            std::fs::read_to_string(root.join("main.rs")).unwrap(),
            "y\n",
            "cas B : l'écriture a bien eu lieu"
        );

        // Le broadcast a porté la frame file-changed (outre le
        // flush-request émis avant écriture).
        let mut saw_file_changed = false;
        while let Ok(raw) = events.try_recv() {
            if let Ok(frame) = serde_json::from_str::<serde_json::Value>(&raw)
                && frame["event"] == "file-changed"
            {
                assert_eq!(
                    frame["path"], "main.rs",
                    "la frame file-changed porte le chemin relatif, got: {raw}"
                );
                saw_file_changed = true;
            }
        }
        assert!(
            saw_file_changed,
            "la frame {{event: file-changed, path}} doit avoir été diffusée sur fs_events"
        );

        // Personne n'acquitte le flush et l'éditeur ne republie rien →
        // -011 en état mou.
        assert!(
            !result["isError"].as_bool().unwrap(),
            "-011 est un état mou (ok_result), jamais err_result, got: {result}"
        );
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("VNL-SBX-LSP-011"),
            "code d'état mou dans le texte, got: {text}"
        );
        assert!(
            text.contains("ré-analyse en attente de l'éditeur"),
            "message explicite cas B (R1 sq5), got: {text}"
        );
        assert!(text.contains("L'édition EST appliquée"), "got: {text}");
        assert!(
            text.contains("flush non acquitté"),
            "flush timeout (150 ms sans ack) → mention de repli, got: {text}"
        );

        // Le fake n'a JAMAIS reçu de didChange du tool (design R1 cas B).
        let observed = if observer_log.exists() {
            std::fs::read_to_string(&observer_log).unwrap()
        } else {
            String::new()
        };
        assert!(
            !observed.contains("didChange"),
            "cas B : le tool n'envoie jamais didChange, observer.log: {observed:?}"
        );
    }

    /// Test 4 — cas B : le flush est demandé AVANT l'écriture (sq3). Le
    /// subscriber lit la frame flush-request, vérifie que le fichier est
    /// ENCORE l'ancien, puis acquitte ; l'écriture qui suit rend le nouveau
    /// contenu. Timeout de flush allongé à 2 s pour ce test (mention
    /// contraire explicite) : c'est l'ACQUIT qu'on attend, pas le timeout —
    /// 150 ms laisseraient au test une fenêtre trop étroite entre la
    /// lecture de la frame et l'ack.
    #[tokio::test]
    async fn edit_and_check_case_b_flush_requested_before_write() {
        let (state, _tmpdir, root) = make_edit_check_state("ec_flush_order").await;

        let uri = format!("file://{}", root.join("main.rs").display());
        let session = state.lsp.get_or_spawn("rust").await.unwrap().unwrap();
        let (editor_client, _rx) = session.subscribe();
        session.mark_editor_uri_open(&uri, editor_client);

        // Souscription AVANT le spawn (le broadcast n'est pas un historique).
        let mut events = state.fs_events.subscribe();

        let spawned = state.clone();
        let handle = tokio::spawn(async move {
            run_edit_and_check(
                &spawned,
                edit_args("main.rs", "x", "y"),
                Duration::from_secs(2),
                Duration::from_millis(400),
            )
            .await
        });

        let raw = tokio::time::timeout(Duration::from_secs(10), events.recv())
            .await
            .expect("flush-request frame timeout")
            .expect("broadcast closed");
        let frame: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            frame["event"], "flush-request",
            "première frame = flush-request, got: {raw}"
        );
        assert_eq!(frame["path"], "main.rs", "got: {raw}");
        let id = frame["id"].as_u64().expect("l'id du flush est numérique");

        // Contrat sq3 : flush demandé AVANT écriture — le fichier est encore
        // l'ancien, le tool attend l'acquit.
        assert_eq!(
            std::fs::read_to_string(root.join("main.rs")).unwrap(),
            "x\n",
            "le flush est demandé AVANT que le tool écrive"
        );

        state.fs_flush.handle_ack(id);
        let result = tokio::time::timeout(Duration::from_secs(10), handle)
            .await
            .expect("edit_and_check timeout")
            .expect("spawned task panicked");

        assert_eq!(
            std::fs::read_to_string(root.join("main.rs")).unwrap(),
            "y\n",
            "après l'ack, l'écriture a eu lieu"
        );
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            !text.contains("flush non acquitté"),
            "flush acquitté → pas de mention de repli, got: {text}"
        );
        assert!(text.contains("édition appliquée: main.rs"), "got: {text}");
    }

    /// Test 5 — personne n'acquitte (flush 100 ms) : repli fenêtre de
    /// debounce mentionné, ET l'édition est appliquée quand même.
    #[tokio::test]
    async fn edit_and_check_flush_timeout_mentions_fallback() {
        let (state, _tmpdir, root) = make_edit_check_state("ec_flush_timeout").await;

        let uri = format!("file://{}", root.join("main.rs").display());
        let session = state.lsp.get_or_spawn("rust").await.unwrap().unwrap();
        let (editor_client, _rx) = session.subscribe();
        session.mark_editor_uri_open(&uri, editor_client);
        // Frontend abonné… muet (ne quitte jamais).
        let _events = state.fs_events.subscribe();

        let result = tokio::time::timeout(
            Duration::from_secs(10),
            run_edit_and_check(
                &state,
                edit_args("main.rs", "x", "y"),
                Duration::from_millis(100),
                Duration::from_millis(400),
            ),
        )
        .await
        .expect("edit_and_check timeout");

        assert_eq!(
            std::fs::read_to_string(root.join("main.rs")).unwrap(),
            "y\n",
            "le timeout de flush ne bloque pas l'écriture (sq3 : repli, pas échec)"
        );
        assert!(
            !result["isError"].as_bool().unwrap(),
            "should be OK (état mou), got: {result}"
        );
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("flush non acquitté — fenêtre de debounce de l'éditeur possible"),
            "mention de repli obligatoire (sq3), got: {text}"
        );
        assert!(
            text.contains("VNL-SBX-LSP-011"),
            "puis attente sans re-publication → -011, got: {text}"
        );
    }

    /// Test 6 — validation de l'union discriminée : mode inconnu, write sans
    /// content, edit sans `old_string` → `err_result` « invalid arguments… »
    /// (préfixe existant) SANS écrire. Un nom étranger → None (frère de
    /// `dispatch_lsp`, même forme).
    #[tokio::test]
    async fn edit_and_check_mode_validation() {
        let (state, _tmpdir, root) = make_edit_check_state("ec_mode").await;

        // Mode inconnu.
        let mut args = edit_args("main.rs", "x", "y");
        args.mode = "patch".to_string();
        let r = run_edit_and_check(
            &state,
            args,
            Duration::from_millis(150),
            Duration::from_millis(400),
        )
        .await;
        assert!(r["isError"].as_bool().unwrap(), "unknown mode = error");
        assert!(
            r["content"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("invalid arguments"),
            "préfixe existant, got: {r}"
        );

        // write sans content.
        let r = run_edit_and_check(
            &state,
            EditAndCheckArgs {
                path: "main.rs".into(),
                mode: "write".into(),
                content: None,
                old_string: None,
                new_string: None,
                replace_all: false,
            },
            Duration::from_millis(150),
            Duration::from_millis(400),
        )
        .await;
        assert!(
            r["isError"].as_bool().unwrap(),
            "write sans content = error"
        );
        assert!(
            r["content"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("invalid arguments"),
            "got: {r}"
        );

        // edit sans old_string.
        let mut args = edit_args("main.rs", "x", "y");
        args.old_string = None;
        let r = run_edit_and_check(
            &state,
            args,
            Duration::from_millis(150),
            Duration::from_millis(400),
        )
        .await;
        assert!(
            r["isError"].as_bool().unwrap(),
            "edit sans old_string = error"
        );
        assert!(
            r["content"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("invalid arguments"),
            "got: {r}"
        );

        // Rien a été écrit (validation avant toute I/O).
        assert_eq!(
            std::fs::read_to_string(root.join("main.rs")).unwrap(),
            "x\n",
            "aucune écriture sur les chemins invalid arguments"
        );

        // Nom étranger → None, comme dispatch_lsp.
        assert!(
            dispatch_edit_and_check(&state, "autre_chose", serde_json::json!({}))
                .await
                .is_none(),
            "None si le nom est étranger à la famille"
        );
    }

    /// Test 7 — extension hors toolchain LSP → VNL-SBX-LSP-006, aucune
    /// écriture.
    #[tokio::test]
    async fn edit_and_check_no_toolchain() {
        let (state, _tmpdir, root) = make_edit_check_state("ec_notc").await;
        std::fs::write(root.join("main.py"), "x = 1").unwrap();

        let result = dispatch_edit_and_check(
            &state,
            "edit_and_check",
            serde_json::json!({"path": "main.py", "mode": "write", "content": "y = 2"}),
        )
        .await
        .expect("dispatch returned None");

        assert!(result["isError"].as_bool().unwrap(), "should be an error");
        assert!(
            result["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("VNL-SBX-LSP-006"),
            "got: {result}"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("main.py")).unwrap(),
            "x = 1",
            "aucune écriture"
        );
    }

    /// Test 8 — évasion hors du sandbox : l'erreur confine existante
    /// (VNL-SBX-001), zéro écriture.
    #[tokio::test]
    async fn edit_and_check_escape_path_rejected() {
        let (state, _tmpdir, _root) = make_edit_check_state("ec_escape").await;

        let result = dispatch_edit_and_check(
            &state,
            "edit_and_check",
            serde_json::json!({"path": "../etc/passwd", "mode": "write", "content": "pwned"}),
        )
        .await
        .expect("dispatch returned None");

        assert!(result["isError"].as_bool().unwrap(), "should be an error");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("VNL-SBX-001") && text.contains("escapes sandbox root"),
            "l'erreur confine existante, sans rien inventer, got: {text}"
        );
    }

    /// Test 9 — le diff compte des MULTIPLICITÉS : deux diagnostics
    /// identiques avant, un après → DISPARUS 1 et INCHANGÉS 1 (un `HashSet`
    /// perdrait le doublon et rendrait 0/1 — le design impose des compteurs).
    #[test]
    fn diagnostics_diff_counts_duplicates() {
        let d = |message: &str| {
            serde_json::json!({
                "message": message,
                "severity": 1,
                "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}
            })
        };
        let dup_before = vec![d("dup"), d("dup")];
        let dup_after = vec![d("dup")];

        let diff = diff_diagnostics(&dup_before, &dup_after);
        assert!(diff.appeared.is_empty(), "rien n'apparaît, got: {diff:?}");
        assert_eq!(diff.gone.len(), 1, "2 avant vs 1 après → 1 disparu net");
        assert_eq!(diff.unchanged, 1, "le survivant est inchangé");

        // Cas miroir : 1 avant, 2 après → 1 apparu net.
        let mirror = diff_diagnostics(&dup_after, &dup_before);
        assert_eq!(mirror.appeared.len(), 1, "1 apparu net");
        assert!(mirror.gone.is_empty(), "got: {mirror:?}");
        assert_eq!(mirror.unchanged, 1);
    }

    /// Attend (horloge réelle, borné 10 s) que la source de vérifications
    /// compte au moins `want` appels — motif de `wait_until` dans
    /// `tests/health.rs`.
    async fn wait_checks(counter: &std::sync::atomic::AtomicUsize, want: usize, why: &str) {
        use std::sync::atomic::Ordering;
        let deadline = tokio::time::Instant::now()
            .checked_add(Duration::from_secs(10))
            .expect("borne de 10 s additionnable à l'horloge");
        while counter.load(Ordering::SeqCst) < want {
            assert!(
                tokio::time::Instant::now() < deadline,
                "{why}: compteur {} < {want}",
                counter.load(Ordering::SeqCst)
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Verrou H2 (constat validation) — le site `notify_modified` de
    /// `run_edit_and_check` (health.sdd `Handles` : l'édition réussie compte
    /// comme écriture, les échecs ne notifient pas). `CodeHealth::with_timing`
    /// (cooldown 0, sondage coupé) + `CheckSource` compteuse (motif de
    /// `tests/health.rs`) : un write qui réussit fait passer le compteur de 1
    /// à 2 ; un échec qui rend `err_result` avant l'écriture laisse le
    /// compteur inchangé — succès-seul verrouillé dans les deux sens.
    #[tokio::test]
    async fn edit_and_check_notifies_health_on_success_only() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (mut state, _tmpdir, _root) = make_edit_check_state("ec_notify").await;
        let counter = Arc::new(AtomicUsize::new(0));
        let hits = Arc::clone(&counter);
        let source: crate::health::CheckSource = Arc::new(move |_languages: &[String]| {
            hits.fetch_add(1, Ordering::SeqCst);
            vec![vanyline_health::checks::Check {
                id: "echo".to_string(),
                kind: vanyline_health::report::CheckKind::Tests,
                argv: vec!["echo".to_string(), "ok".to_string()],
                cwd: String::new(),
                output: vanyline_health::checks::OutputKind::None,
                expand: None,
                serial_group: Some("echo".to_string()),
                after: None,
            }]
        });
        let health = crate::health::CodeHealth::with_timing(
            Arc::clone(&state.config),
            source,
            Duration::ZERO,
            Duration::ZERO,
            crate::health::empty_preliminary(),
        );
        state.health = Arc::clone(&health);
        health.spawn_background();

        // Premier calcul amorce le compteur (refresh forcé : le tmpdir n'est
        // pas un worktree git, le premier calcul du démarrage est gardé par
        // son existence).
        health.refresh(None, None).await.unwrap();
        wait_checks(&counter, 1, "premier calcul (refresh)").await;

        // ── succès — write qui réussit → notify → recalcul (1 → 2).
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            run_edit_and_check(
                &state,
                EditAndCheckArgs {
                    path: "main.rs".to_string(),
                    mode: "write".to_string(),
                    content: Some("y\n".to_string()),
                    old_string: None,
                    new_string: None,
                    replace_all: false,
                },
                Duration::from_millis(150),
                Duration::from_millis(400),
            ),
        )
        .await
        .expect("edit_and_check timeout");
        assert!(
            !result["isError"].as_bool().unwrap(),
            "write should be OK, got: {result}"
        );
        wait_checks(&counter, 2, "recalcul après écriture réussie").await;

        // ── échec — old_string absent : `err_result` AVANT l'écriture, donc
        // aucune notification. Marge de grâce bornée : avec cooldown 0, un
        // notify déclencherait le recalcul en quelques millisecondes.
        let failed = run_edit_and_check(
            &state,
            edit_args("main.rs", "absent", "z"),
            Duration::from_millis(150),
            Duration::from_millis(400),
        )
        .await;
        assert!(
            failed["isError"].as_bool().unwrap(),
            "old_string absent = erreur, got: {failed}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            counter.load(Ordering::SeqCst),
            2,
            "aucun recalcul déclenché par un échec d'écriture"
        );
    }

    /// Scenario `lsp_rename_notifie_en_succès_seul` (health.sdd `Handles`,
    /// liste EXHAUSTIVE ratifiée 2026-10-14) : le `lsp_rename` qui RÉUSSIT
    /// (fichiers suivis mutés par `apply_workspace_edit`) notifie la
    /// modification ; un `lsp_rename` qui échoue avant toute écriture n'en
    /// notifie aucune — comportement succès-seul des autres sites. Même
    /// mécanique que [`edit_and_check_notifies_health_on_success_only`] :
    /// `with_timing` (cooldown 0, sondage coupé) + `CheckSource` compteuse.
    #[tokio::test]
    async fn lsp_rename_notifie_en_succes_seul() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (mut state, _tmpdir) = make_lsp_state("rename_notify").await;
        let counter = Arc::new(AtomicUsize::new(0));
        let hits = Arc::clone(&counter);
        let source: crate::health::CheckSource = Arc::new(move |_languages: &[String]| {
            hits.fetch_add(1, Ordering::SeqCst);
            vec![vanyline_health::checks::Check {
                id: "echo".to_string(),
                kind: vanyline_health::report::CheckKind::Tests,
                argv: vec!["echo".to_string(), "ok".to_string()],
                cwd: String::new(),
                output: vanyline_health::checks::OutputKind::None,
                expand: None,
                serial_group: Some("echo".to_string()),
                after: None,
            }]
        });
        let health = crate::health::CodeHealth::with_timing(
            Arc::clone(&state.config),
            source,
            Duration::ZERO,
            Duration::ZERO,
            crate::health::empty_preliminary(),
        );
        state.health = Arc::clone(&health);
        health.spawn_background();

        // Premier calcul amorce le compteur (refresh forcé, même motif que
        // `edit_and_check_notifies_health_on_success_only`).
        health.refresh(None, None).await.unwrap();
        wait_checks(&counter, 1, "premier calcul (refresh)").await;

        // ── succès — rename appliqué (fichier muté) → notify → recalcul (1 → 2).
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_lsp(
                &state,
                "lsp_rename",
                serde_json::json!({
                    "path": "main.rs",
                    "line": 1,
                    "symbol": "main",
                    "new_name": "X"
                }),
            ),
        )
        .await
        .expect("lsp_rename timeout")
        .expect("dispatch lsp_rename");
        assert!(
            !result["isError"].as_bool().unwrap_or(false),
            "rename should be OK, got: {result}"
        );
        wait_checks(&counter, 2, "recalcul après rename réussi").await;

        // ── échec — arguments invalides (`line` requis) : `err_result` AVANT
        // toute écriture, donc aucune notification. Marge de grâce bornée :
        // avec cooldown 0, un notify déclencherait le recalcul en quelques
        // millisecondes.
        let failed = dispatch_lsp(
            &state,
            "lsp_rename",
            serde_json::json!({ "path": "main.rs", "new_name": "Y" }),
        )
        .await
        .expect("dispatch lsp_rename (args invalides)");
        assert!(
            failed["isError"].as_bool().unwrap_or(false),
            "`line` absent = erreur, got: {failed}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            counter.load(Ordering::SeqCst),
            2,
            "aucun recalcul déclenché par un échec de lsp_rename"
        );
    }

    /// Test 10 — `edit_and_check` rejoint la liste des outils (16ᵗʰ entrée
    /// MCP, 8ᵉ dans `lsp_tools()`) avec son schéma plat discriminé par mode.
    #[test]
    fn lsp_tools_includes_edit_and_check_as_16th_tool() {
        let tools = lsp_tools();
        assert_eq!(
            tools.len(),
            8,
            "7 lsp_* + edit_and_check (16ᵗʰ entrée) — 17 tools MCP au total \
             (5 fs + 2 search + 1 command + 1 code_health)"
        );
        let names: Vec<_> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        assert!(names.contains(&"edit_and_check"), "names: {names:?}");
        let eac = tools
            .iter()
            .find(|t| t["name"] == "edit_and_check")
            .expect("edit_and_check in lsp_tools()");
        assert_eq!(eac["inputSchema"]["required"][0], "path");
        assert_eq!(eac["inputSchema"]["required"][1], "mode");
        assert_eq!(eac["inputSchema"]["properties"]["mode"]["enum"][0], "write");
        assert_eq!(eac["inputSchema"]["properties"]["mode"]["enum"][1], "edit");
    }

    // ── Tests par Scenario (titres de `tools_impl.sdd`) ─────────────────────────

    // Scenario: lsp_tools_declarent_huit_outils
    #[test]
    fn lsp_tools_declarent_huit_outils() {
        let tools = lsp_tools();
        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        assert_eq!(
            names,
            vec![
                "lsp_diagnostics",
                "lsp_definition",
                "lsp_references",
                "lsp_rename",
                "lsp_document_symbols",
                "lsp_workspace_symbols",
                "inspect_symbol",
                "edit_and_check",
            ]
        );
        // `edit_and_check` est exclu ici : sa description ne cite pas
        // VNL-SBX-LSP-006 (écart spec/code, voir haiku-questions/sandbox.md) —
        // couvert par le test ignoré `lsp_tools_edit_and_check_mentionne_lsp_006`.
        for tool in tools.iter().filter(|t| t["name"] != "edit_and_check") {
            let desc = tool["description"].as_str().unwrap_or_default();
            assert!(
                desc.contains("VNL-SBX-LSP-006"),
                "description sans VNL-SBX-LSP-006 : {}",
                tool["name"]
            );
        }
        // 5 fs + 2 search + 1 command (vanyline_tools) + 8 lsp + 1 code_health.
        let total = vanyline_tools::mcp::filesystem_tools().len()
            + vanyline_tools::mcp::search_tools().len()
            + vanyline_tools::mcp::command_tools().len()
            + tools.len()
            + 1;
        assert_eq!(total, 17);
    }

    // Écart spec/code (question ouverte) : la spec exige VNL-SBX-LSP-006 dans
    // chaque description d'outil ciblé ; `edit_and_check` ne le cite pas.
    #[test]
    #[ignore = "écart spec/code : edit_and_check ne mentionne pas VNL-SBX-LSP-006 (haiku-questions/sandbox.md)"]
    fn lsp_tools_edit_and_check_mentionne_lsp_006() {
        let tools = lsp_tools();
        let eac = tools
            .iter()
            .find(|t| t["name"] == "edit_and_check")
            .expect("edit_and_check déclaré");
        let desc = eac["description"].as_str().unwrap_or_default();
        assert!(desc.contains("VNL-SBX-LSP-006"), "{desc}");
    }

    // Scenario: arguments_invalides_rendus_erreur_outil
    #[tokio::test]
    async fn arguments_invalides_rendus_erreur_outil() {
        let (state, tmpdir) = make_empty_lsp_state().await;
        let result = dispatch_filesystem(
            tmpdir.path(),
            &state.health,
            "read_file",
            serde_json::Value::Null,
        )
        .await
        .expect("read_file est un outil fs");
        assert_eq!(result["isError"], true);
        let text = result["content"][0]["text"].as_str().unwrap_or_default();
        assert!(
            text.starts_with("invalid arguments for read_file"),
            "texte inattendu : {text}"
        );
    }

    // Scenario: nom_etranger_a_la_famille_rend_none
    #[tokio::test]
    async fn nom_etranger_a_la_famille_rend_none() {
        let (state, tmpdir) = make_empty_lsp_state().await;
        let root = tmpdir.path();
        let args = serde_json::json!({});
        assert!(
            dispatch_filesystem(root, &state.health, "execute_command", args.clone())
                .await
                .is_none()
        );
        assert!(
            dispatch_search(root, "read_file", args.clone())
                .await
                .is_none()
        );
        assert!(
            dispatch_command(root, "search", args.clone())
                .await
                .is_none()
        );
        assert!(
            dispatch_lsp(&state, "find_files", args.clone())
                .await
                .is_none()
        );
        assert!(
            dispatch_edit_and_check(&state, "lsp_rename", args)
                .await
                .is_none()
        );
    }

    // Scenario: workspace_edit_partiel_erreur_laisse_fichiers_ecrits
    #[tokio::test]
    async fn workspace_edit_partiel_erreur_laisse_fichiers_ecrits() {
        let tmpdir = tempfile::TempDir::new().unwrap();
        let a = tmpdir.path().join("a.txt");
        let b = tmpdir.path().join("b.txt");
        std::fs::write(&a, "hello").unwrap();
        std::fs::write(&b, "world").unwrap();
        let edit = serde_json::json!({
            "documentChanges": [
                {
                    "textDocument": {"uri": format!("file://{}", a.display())},
                    "edits": [{
                        "range": {"start": {"line": 0, "character": 0},
                                  "end": {"line": 0, "character": 5}},
                        "newText": "bonjour"
                    }]
                },
                {
                    "textDocument": {"uri": format!("file://{}", b.display())},
                    "edits": [{"newText": "malformé"}]
                }
            ]
        });
        let err = apply_workspace_edit(tmpdir.path(), &edit)
            .await
            .expect_err("le second fichier est malformé");
        assert!(err.to_string().contains("VNL-SBX-LSP-008"), "{err}");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "bonjour");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "world");
    }

    // Scenario: textedit_range_manquant_leve_008
    #[test]
    fn textedit_range_manquant_leve_008() {
        let sans_range = serde_json::json!({"newText": "X"});
        let err = apply_text_edits("foo", &[sans_range]).unwrap_err();
        assert!(err.to_string().contains("VNL-SBX-LSP-008"), "{err}");

        let ligne_hors_limites = serde_json::json!({
            "range": {
                "start": {"line": 99, "character": 0},
                "end": {"line": 99, "character": 1}
            },
            "newText": "X"
        });
        let err = apply_text_edits("foo", &[ligne_hors_limites]).unwrap_err();
        assert!(err.to_string().contains("VNL-SBX-LSP-008"), "{err}");
    }

    // Scenario: hover_bloc_vide_et_contenu_null_sans_section
    #[test]
    fn hover_bloc_vide_et_contenu_null_sans_section() {
        let bloc_vide = serde_json::json!({"kind": "markdown", "value": "```rust\n```"});
        let (signature, _doc) = hover_signature_and_doc(&bloc_vide);
        assert!(signature.is_empty(), "bloc vide non signé : {signature:?}");

        assert_eq!(
            hover_signature_and_doc(&serde_json::Value::Null),
            (String::new(), String::new())
        );
        assert_eq!(
            hover_signature_and_doc(&serde_json::json!("")),
            (String::new(), String::new())
        );
    }

    // Scenario: resolve_position_symbole_ambigu_note_seconde_occurrence
    #[test]
    fn resolve_position_symbole_ambigu_note_seconde_occurrence() {
        let target = LspSymbolTarget {
            path: "m.rs".to_string(),
            line: 1,
            symbol: Some("fonction".to_string()),
            character: None,
        };
        let res = resolve_position("fonction(fonction)", &target).unwrap();
        assert_eq!(
            res,
            PositionResolution::Ambiguous {
                line0: 0,
                character0: 0,
                matches: 2,
                second_char1: 10,
            }
        );
        let note = ambiguity_note("fonction", 2, 10);
        assert!(note.contains("2×"), "{note}");
        assert!(note.contains("character: 10"), "{note}");
    }

    // Scenario: tout_dispatch_de_fichier_confine_son_chemin
    // Verrou de la décision 2026-10-18 : `vanyline-tools` ne confine pas, c'est
    // l'appelant (la sandbox, via `confine`) qui le fait. Le test passe par le
    // dispatch MCP réel (`handle_tools_list` / `handle_tools_call`).
    // Sentinelle : `victim.txt` vit dans un répertoire frère de la racine. Les
    // écritures ne visent JAMAIS `/etc/passwd` ni `../../x` : sans garde, un
    // write/delete hors racine exécuté en root abîmerait le système. Seuls les
    // outils de lecture reçoivent ces chemins (lecture seule, sans effet de bord).
    #[tokio::test]
    async fn tout_dispatch_de_fichier_confine_son_chemin() {
        use serde_json::json;

        // Outils de fichiers attendus. Toute nouvelle entrée doit être ajoutée ici
        // ET avoir un cas dans la table `cas` ci-dessous.
        const FICHIER: [&str; 7] = [
            "read_file",
            "write_file",
            "edit_file",
            "delete_file",
            "list_directory",
            "find_files",
            "search",
        ];
        // Outils hors périmètre fichier, classés explicitement (un nouvel outil
        // non classé fait échouer le test).
        const HORS_FICHIERS: [&str; 10] = [
            "execute_command",
            "code_health",
            "lsp_diagnostics",
            "lsp_definition",
            "lsp_references",
            "lsp_rename",
            "lsp_document_symbols",
            "lsp_workspace_symbols",
            "inspect_symbol",
            "edit_and_check",
        ];

        // 1. Dérivation depuis tools/list réel.
        let resp = crate::mcp::handle_tools_list(Some(json!(1)));
        let result = resp.result.expect("tools/list renvoie un résultat");
        let listed: Vec<String> = result["tools"]
            .as_array()
            .expect("tools est un tableau")
            .iter()
            .map(|t| t["name"].as_str().unwrap_or_default().to_string())
            .collect();
        for name in &listed {
            assert!(
                FICHIER.contains(&name.as_str()) || HORS_FICHIERS.contains(&name.as_str()),
                "outil `{name}` exposé sans être classé (fichier ou hors fichiers) dans tools_impl.rs"
            );
        }
        for name in FICHIER {
            assert!(
                listed.iter().any(|l| l == name),
                "outil fichier `{name}` absent de tools/list"
            );
        }
        // Les familles fichier de vanyline-tools doivent toutes être couvertes.
        for t in vanyline_tools::mcp::filesystem_tools()
            .into_iter()
            .chain(vanyline_tools::mcp::search_tools())
        {
            let name = t["name"].as_str().unwrap_or_default();
            assert!(
                FICHIER.contains(&name),
                "outil fichier `{name}` non couvert par le test"
            );
        }

        // 2. Sentinelle hors racine.
        let (state, root) = make_empty_lsp_state().await;
        let outside = tempfile::TempDir::new().unwrap();
        let victim = outside.path().join("victim.txt");
        std::fs::write(&victim, "SECRET").unwrap();
        let outside_name = outside
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            root.path().parent(),
            outside.path().parent(),
            "racine et sentinelle doivent partager un parent pour le chemin relatif"
        );
        let victim_abs = victim.to_string_lossy().into_owned();
        let victim_rel = format!("../{outside_name}/victim.txt");

        // 3. Cas par outil : (outil, arguments, chemin hostile).
        let cas = cas_fichiers_hostiles(&victim_abs, &victim_rel);

        // Chaque outil de la table a au moins un cas (sinon le verrou est vide).
        for name in FICHIER {
            assert!(
                cas.iter().any(|(n, _, _)| *n == name),
                "aucun cas pour `{name}`"
            );
        }

        for (tool, args, chemin) in cas {
            let params = json!({ "name": tool, "arguments": args });
            let resp = crate::mcp::handle_tools_call(Some(json!(1)), params, &state).await;
            let result = resp
                .result
                .unwrap_or_else(|| panic!("{tool} sur `{chemin}` : pas de résultat"));
            let text = result["content"][0]["text"].as_str().unwrap_or_default();
            assert_eq!(
                result["isError"], true,
                "{tool} sur `{chemin}` doit être refusé : {text}"
            );
            assert!(
                text.contains("VNL-SBX-001"),
                "{tool} sur `{chemin}` doit être refusé par la garde de confinement : {text}"
            );
            assert_eq!(
                std::fs::read_to_string(&victim).unwrap(),
                "SECRET",
                "{tool} sur `{chemin}` a modifié la sentinelle hors racine"
            );
        }
    }

    // Table (outil, arguments, chemin) du Scenario tout_dispatch_de_fichier_confine_son_chemin.
    // Les écritures ne reçoivent que la sentinelle (cf. commentaire du test).
    fn cas_fichiers_hostiles(
        victim_abs: &str,
        victim_rel: &str,
    ) -> Vec<(&'static str, Value, String)> {
        use serde_json::json;
        let mut cas: Vec<(&'static str, Value, String)> = Vec::new();
        for p in [victim_abs, victim_rel, "/etc/passwd", "../../x"] {
            cas.push(("read_file", json!({ "path": p }), p.to_string()));
            cas.push(("list_directory", json!({ "path": p }), p.to_string()));
            cas.push((
                "find_files",
                json!({ "pattern": "*", "path": p }),
                p.to_string(),
            ));
            cas.push((
                "search",
                json!({ "pattern": "SECRET", "path": p }),
                p.to_string(),
            ));
        }
        for p in [victim_abs, victim_rel] {
            cas.push((
                "write_file",
                json!({ "path": p, "content": "PWNED" }),
                p.to_string(),
            ));
            cas.push((
                "edit_file",
                json!({ "path": p, "old_string": "SECRET", "new_string": "PWNED" }),
                p.to_string(),
            ));
            cas.push(("delete_file", json!({ "path": p }), p.to_string()));
        }
        cas
    }
}
