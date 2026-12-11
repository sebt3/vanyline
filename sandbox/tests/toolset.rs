//! Scenario « chaque outil de la sandbox est enrobé (`AC-10`) » de
//! `lib/src/sandbox_toolset.sdd` : les noms du `tools/list` du serveur MCP de la
//! sandbox et les fonctions déclarées par `SANDBOX_TOOLSET_SOURCE` forment deux
//! ensembles égaux — aucun outil sans enrobage, aucune fonction composite.
//!
//! L'inventaire vient de la VRAIE fonction `tools/list` du serveur MCP
//! (`sandbox/src/mcp.rs`, `handle_tools_list`) : elle est `pub(crate)` et
//! n'est pas appelable depuis un test d'intégration, donc l'inventaire est
//! obtenu par la route HTTP `/mcp` (jalon JSON-RPC `tools/list`, jeton d'Owner
//! de test) — le même chemin que les autres tests d'intégration (`http.rs`).
//! Le source du toolset est analysé ligne à ligne : une déclaration
//! `fn <nom>(` par outil, un seul argument (la map transmise à la dépendance).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::assert_is_empty
    )
)]

use std::collections::BTreeSet;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use http_body_util::BodyExt;
use tower::ServiceExt;
use vanyline_lib::sandbox_toolset::{SANDBOX_DEPENDENCY, SANDBOX_TOOLSET_SOURCE};
use vanyline_sandbox::auth::test_support;
use vanyline_sandbox::{AppState, build_app};

/// L'état du serveur de test — le même que celui de `http.rs` (racine
/// `/workspace`, jetons signés par la clé de test : feature `test`).
fn test_state() -> AppState {
    let config = Arc::new(test_support::test_config(std::path::Path::new(
        "/workspace",
    )));
    let auth = Arc::new(test_support::auth_state(config.clone()));
    let (fs_events, fs_flush) = vanyline_sandbox::fs_push_channels();
    AppState {
        vscode: Arc::new(vanyline_sandbox::vscode::VsCode::new(&config)),
        health: vanyline_sandbox::health::CodeHealth::new(config.clone()),
        jobs: Arc::new(vanyline_sandbox::jobs::Jobs::new(Arc::clone(&config))),
        config,
        auth,
        tickets: vanyline_sandbox::ws::ticket::TicketStore::new(),
        lsp: Arc::new(vanyline_sandbox::lsp::LspManager::default()),
        fs_events,
        fs_flush,
    }
}

/// L'inventaire `tools/list` : la réponse réelle du serveur MCP, obtenue par un
/// jalon JSON-RPC `tools/list` sur la route HTTP `/mcp` avec un jeton d'Owner de
/// test — pas d'une reconstruction locale des déclarations du crate.
async fn inventaire_tools_list() -> BTreeSet<String> {
    let app = build_app(test_state());
    let jeton = test_support::mint_owner_token(
        test_support::TEST_OWNER,
        test_support::TEST_AUDIENCE,
        test_support::TEST_ISSUER,
        600,
    );
    let requete = Request::builder()
        .method(Method::POST)
        .uri("/mcp")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {jeton}"))
        .body(Body::from(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#,
        ))
        .unwrap();
    let reponse = app.oneshot(requete).await.unwrap();
    assert_eq!(
        reponse.status(),
        StatusCode::OK,
        "la route /mcp répond 200 au jalon tools/list"
    );
    let corps = reponse.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&corps).unwrap();
    let outils = json["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("la réponse porte un tableau `result.tools` : {json}"));
    outils
        .iter()
        .map(|outil| {
            outil["name"]
                .as_str()
                .expect("chaque outil porte un nom")
                .to_owned()
        })
        .collect()
}

/// Les fonctions `fn` déclarées par le source du toolset, nom → nombre
/// d'arguments (une déclaration par ligne, au format que porte le source).
fn fonctions_declarees(source: &str) -> BTreeSet<(String, usize)> {
    source
        .lines()
        .filter_map(|ligne| {
            let declaration = ligne.trim().strip_prefix("fn ")?;
            let (nom, apres_parentese_ouvrant) = declaration.split_once('(')?;
            let params = apres_parentese_ouvrant.split(')').next().unwrap_or("");
            let arity = params
                .split(',')
                .filter(|param| !param.trim().is_empty())
                .count();
            Some((nom.trim().to_owned(), arity))
        })
        .collect()
}

/// Scenario « chaque outil de la sandbox est enrobé (`AC-10`) ».
#[tokio::test]
async fn chaque_outil_de_la_sandbox_est_enrobe() {
    let outils = inventaire_tools_list().await;
    assert_eq!(outils.len(), 17, "l'inventaire MCP compte 17 outils");

    let declarees = fonctions_declarees(SANDBOX_TOOLSET_SOURCE);
    let noms_declares: BTreeSet<String> = declarees.iter().map(|(nom, _)| nom.clone()).collect();
    assert_eq!(
        noms_declares.len(),
        declarees.len(),
        "une seule déclaration par outil — aucune fonction composite : {noms_declares:?}"
    );
    assert_eq!(
        noms_declares, outils,
        "les ensembles sont égaux : chaque outil est enrobé, rien d'autre n'est déclaré"
    );
}

/// Le `Must` « un seul argument, une map » : chaque fonction déclarée prend
/// exactement un argument — la map transmise sans transformation à la dépendance.
#[test]
fn chaque_fonction_prend_une_seule_map() {
    for (nom, arity) in fonctions_declarees(SANDBOX_TOOLSET_SOURCE) {
        assert_eq!(arity, 1, "`{nom}` prend un seul argument (la map)");
    }
}

/// Le `Must` « le source importe la dépendance » : une seule instruction d'import,
/// sur le nom de `SANDBOX_DEPENDENCY`.
#[test]
fn le_source_importe_la_dependance() {
    let importees: Vec<&str> = SANDBOX_TOOLSET_SOURCE
        .lines()
        .filter(|ligne| ligne.trim().starts_with("import "))
        .map(str::trim)
        .collect();
    assert_eq!(
        importees,
        vec![format!(
            "import \"{SANDBOX_DEPENDENCY}\" as {SANDBOX_DEPENDENCY};"
        )],
        "exactement un import, sur la dépendance déclarée"
    );
}
