//! LSP WebSocket endpoint: `GET /ws/lsp/:toolchain`.
//!
//! Authentication is performed by a middleware layer (`ws_auth_middleware`)
//! in [`crate::ws::ticket`], which runs before the `WebSocketUpgrade`
//! extractor (même pattern que `/ws/fs` et `/ws/terminal`).
//!
//! Transport : un message JSON-RPC par frame texte. Le framing `Content-Length`
//! ne concerne que le stdio du process LSP, côté [`crate::lsp`].

use crate::AppState;
use crate::lsp::encode_message;
use axum::extract::ws::{CloseFrame, Message, WebSocket};
use axum::extract::{Path, State, WebSocketUpgrade};
use axum::response::IntoResponse;
use serde_json;

/// Close code WS quand la toolchain n'a pas de LSP configuré (mode dégradé).
pub const CLOSE_NO_LSP: u16 = 4004;
/// Close code WS quand le spawn du process LSP échoue.
pub const CLOSE_SPAWN_FAILED: u16 = 4005;

/// Direction de réécriture des URIs du bridge WS navigateur.
/// - `ToAbsolute` : `file:///<relatif>` → `file://{root}/<relatif>` (navigateur → process).
/// - `ToRelative` : `file://{root}/<relatif>` → `file:///<relatif>` (process → navigateur).
#[derive(Clone, Copy, Debug)]
pub(super) enum UriDirection {
    ToAbsolute,
    ToRelative,
}

/// Réécrit une URI individuelle selon la direction. `root` est le chemin absolu du
/// workspace (`config.sandbox_root`, attendu ASCII). Une URI déjà dans la forme cible
/// (ou non-`file://`) reste inchangée. Utilise `strip_prefix` (aucun slicing par octets
/// qui pourrait paniquer sur un chemin non-ASCII).
pub(super) fn rewrite_uri_string(uri: &str, root: &str, direction: UriDirection) -> String {
    match direction {
        UriDirection::ToAbsolute => {
            // Ne réécrit que `file:///…` (URI relative LSP, celle du navigateur).
            // Une URI `file://{host}/…` (absolue, déjà normalisée) est ignorée.
            if !uri.starts_with("file:///") {
                return uri.to_string();
            }
            // `Display::fmt()` sur Path ajoute un slash de terminaison sous Unix.
            // On le retire pour les concaténations.
            let root = root.strip_suffix('/').unwrap_or(root);
            // Déjà dans le workspace ? — inchangée.
            let abs = format!("file://{root}");
            if uri == abs || uri.starts_with(&format!("file://{root}/")) {
                return uri.to_string();
            }
            // file:///… → file://{root}/…
            // 7 car. = "file://" ; le 8e est le slash leading du path relatif LSP.
            format!("file://{root}/{}", uri[7..].trim_start_matches('/'))
        }
        UriDirection::ToRelative => {
            // `Display::fmt()` sur Path ajoute un slash de terminaison sous Unix.
            let root = root.strip_suffix('/').unwrap_or(root);
            let prefix = format!("file://{root}/");
            if uri.starts_with(&prefix) {
                let stripped = &uri[prefix.len()..];
                format!("file:///{stripped}")
            } else {
                uri.to_string()
            }
        }
    }
}

/// Une clé porte une URI si elle vaut `"uri"` ou se termine par `"Uri"` (couvre
/// `rootUri`, `targetUri`, et tout `*Uri` futur).
fn is_uri_key(key: &str) -> bool {
    key == "uri" || key.ends_with("Uri")
}

/// Walker JSON récursif : réécrit toute valeur string `file://…` portée par une clé
/// `uri`/`rootUri`/`targetUri`/`*Uri`, dans les objets et tableaux. Réécrit aussi les
/// CLÉS d'objet de `WorkspaceEdit.changes` (map `uri → TextEdit[]`) — les clés sont
/// des URIs.
pub(super) fn rewrite_uris(value: &mut serde_json::Value, root: &str, direction: UriDirection) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, val) in map.iter_mut() {
                // Cas spécial `WorkspaceEdit.changes` : l'URI est une CLÉ d'objet (map uri →
                // TextEdit[]), pas une valeur de champ `*Uri`. Réécrire les clés selon la
                // direction (le design le prévoit pour lsp-rename).
                if key == "changes" {
                    if let serde_json::Value::Object(inner) = val {
                        let mut new_inner = serde_json::Map::new();
                        for (k, v) in inner.iter() {
                            let new_k = rewrite_uri_string(k, root, direction);
                            new_inner.insert(new_k, v.clone());
                        }
                        *val = serde_json::Value::Object(new_inner);
                    }
                    continue;
                }
                if is_uri_key(key) {
                    if let Some(s) = val.as_str() {
                        *val = serde_json::Value::String(rewrite_uri_string(s, root, direction));
                    }
                } else {
                    // Récursion (pas seulement les sous-objets / tableaux —
                    // les string/number/bool peuvent aussi porter des URIs).
                    rewrite_uris(val, root, direction);
                }
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr.iter_mut() {
                rewrite_uris(item, root, direction);
            }
        }
        _ => {}
    }
}

/// Lit une frame LSP `Content-Length: N\r\n\r\n{N octets JSON}` et rend
/// (méthode, uri si présente dans textDocument). Best effort : toute frame
/// non conforme → None (le forwarding ne dépend JAMAIS de l'observation).
///
/// Appelé par la boucle entrante du bridge sur la trame `encode_message(payload)`
/// qu'elle s'apprête à passer à `session.send` (la trame telle que le process la
/// recevrait) — JAMAIS sur la frame WS brute du navigateur (celle-ci est en JSON
/// par frame texte, sans framing Content-Length : la distinguer serait confondre
/// les deux plans de transport, cf. entête du fichier).
fn peek_lsp_method(bytes: &[u8]) -> Option<(String, Option<String>)> {
    let sep = bytes.windows(4).position(|w| w == b"\r\n\r\n")?;
    let header = String::from_utf8_lossy(&bytes[..sep]);

    // Chercher Content-Length dans l'en-tête (insensible à la casse, même
    // sémantique que `FrameReader::next_frame`).
    let length = header.lines().find_map(|line| {
        let lower = line.trim().to_ascii_lowercase();
        lower
            .strip_prefix("content-length:")
            .and_then(|v| v.trim().parse::<usize>().ok())
    })?;

    // La trame doit porter le corps complet annoncé ; sinon → None (tronquée,
    // jamais "mieux que rien"). checked_add : un en-tête annoncé `usize::MAX`
    // ne doit pas déborder en debug (le parse a réussi, l'addition suivrait).
    // tooling.sdd D3c — sep < bytes.len() (position trouvée dans la trame) :
    // sep + 4 ne peut pas déborder sur une trame réellement en mémoire.
    #[allow(clippy::arithmetic_side_effects)]
    let body_start = sep + 4;
    let body_end = body_start.checked_add(length)?;
    let body = bytes.get(body_start..body_end)?;
    let msg: serde_json::Value = serde_json::from_slice(body).ok()?;
    let method = msg.get("method").and_then(|m| m.as_str())?.to_string();
    // uri optionnelle SANS court-circuiter la méthode : un `initialize` (pas de
    // `textDocument`) rend Some((méthode, None)), pas None.
    let uri = msg
        .pointer("/params/textDocument/uri")
        .and_then(|u| u.as_str())
        .map(String::from);
    Some((method, uri))
}

/// Handler de `GET /ws/lsp/:toolchain`. Le middleware
/// [`crate::ws::ticket::ws_auth_middleware`] a déjà validé et consommé le ticket.
pub async fn handle_ws_lsp(
    State(state): State<AppState>,
    Path(toolchain): Path<String>,
    upgrade: WebSocketUpgrade,
) -> impl IntoResponse {
    upgrade.on_upgrade(move |ws| lsp_session(state, toolchain, ws))
}

/// Session WS LSP : lookup du process via `state.lsp.get_or_spawn` ; si
/// `Ok(None)` → close frame `CLOSE_NO_LSP` ; si `Err` → close frame
/// `CLOSE_SPAWN_FAILED` (log `tracing::error`) ; sinon abonne un client et boucle :
/// - réponses/notifications serveur (canal du client) → frame texte ;
/// - frame texte entrante → `session.send(client_id, bytes)` ; en cas d'erreur,
///   envoyer une frame texte JSON-RPC d'erreur
///   `{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"invalid JSON-RPC request"}}`
///   et continuer la boucle ;
/// - frame binaire → ignorée ; Ping/Pong → ignorés (axum répond aux Ping) ;
/// - Close/erreur/None → fin ; `unsubscribe(client_id)` avant de rendre.
// tooling.sdd D3c — ws/lsp.sdd §Returns : @lsp_session est le bridge bidirectionnel
// contracté (spawn, URIs, rejeu initialize, observation 08a, frames d'erreur -32600) ;
// la taille suit le contrat, la scinder diluerait le motif unique.
#[allow(clippy::too_many_lines)]
async fn lsp_session(state: AppState, toolchain: String, mut ws: WebSocket) {
    // Lookup / spawn le process LSP
    let session = match state.lsp.get_or_spawn(&toolchain).await {
        Ok(Some(s)) => s,
        Ok(None) => {
            let _ = ws
                .send(Message::Close(Some(CloseFrame {
                    code: CLOSE_NO_LSP,
                    reason: "no lsp for toolchain".into(),
                })))
                .await;
            return;
        }
        Err(e) => {
            tracing::error!(toolchain, error = %e, "LSP spawn error");
            let _ = ws
                .send(Message::Close(Some(CloseFrame {
                    code: CLOSE_SPAWN_FAILED,
                    reason: "lsp spawn failed".into(),
                })))
                .await;
            return;
        }
    };

    // Abonne le client
    let (client_id, mut rx) = session.subscribe();

    // Root du workspace (pour la normalisation bidirectionnelle des URIs LSP)
    let root = state.config.sandbox_root.display().to_string();

    // Id (côté client, avant réécriture session) de la requête `initialize` que CE
    // client a effectivement envoyée au process — posé seulement si ce client a
    // gagné `try_mark_initialized`. Sert à repérer sa réponse dans le flux
    // `server_payload` pour mettre en cache son issue (`set_initialize_outcome`).
    let mut pending_initialize_id: Option<i64> = None;

    // Boucle bidirectionnelle : WS ⇄ process LSP
    loop {
        tokio::select! {
            // Réponses / notifications serveur → WS
            server_payload = rx.recv() => {
                match server_payload {
                    Some(payload) => {
                        let text = match serde_json::from_slice::<serde_json::Value>(&payload) {
                            Ok(mut msg) => {
                                rewrite_uris(&mut msg, &root, UriDirection::ToRelative);
                                if pending_initialize_id.is_some()
                                    && msg.get("id").and_then(serde_json::Value::as_i64) == pending_initialize_id
                                {
                                    // Succès ou échec, l'un des deux doit être présent sur une
                                    // vraie réponse JSON-RPC — les deux sont mis en cache (cf.
                                    // doc `set_initialize_outcome` : un échec en cache évite un
                                    // timeout de 30s pour rien aux clients suivants).
                                    if let Some(result) = msg.get("result") {
                                        session.set_initialize_outcome(Ok(result.clone()));
                                        pending_initialize_id = None;
                                    } else if let Some(error) = msg.get("error") {
                                        session.set_initialize_outcome(Err(error.clone()));
                                        pending_initialize_id = None;
                                    }
                                }
                                serde_json::to_string(&msg).unwrap_or_default()
                            }
                            Err(_) => {
                                if let Ok(t) = String::from_utf8(payload) {
                                    t
                                } else {
                                    tracing::error!("LSP: non-UTF8 server payload, breaking");
                                    break;
                                }
                            }
                        };
                        if ws.send(Message::Text(text.into())).await.is_err() {
                            break;
                        }
                    }
                    None => break, // Canal fermé → process mort ou session détruite
                }
            }

            // Frame entrante du client
            ws_frame = ws.recv() => {
                match ws_frame {
                    Some(Ok(Message::Text(text))) => {
                        let bytes = text.as_bytes().to_vec();
                        match serde_json::from_slice::<serde_json::Value>(&bytes) {
                            Ok(mut msg) => {
                                rewrite_uris(&mut msg, &root, UriDirection::ToAbsolute);

                                // `initialize` : un LSP réel rejette un second appel une
                                // fois initialisé (protocole) — observé en usage réel,
                                // rust-analyzer répond -32601 "unknown request" à un
                                // nouvel onglet/rechargement de page sur une session déjà
                                // initialisée par un premier client. Le client qui gagne
                                // `try_mark_initialized` envoie réellement la requête (et
                                // mémorise son id pour mettre sa réponse en cache
                                // ci-dessus) ; les suivants reçoivent une réponse
                                // synthétique construite depuis le cache, sans jamais
                                // recontacter le process.
                                if msg.get("method").and_then(|m| m.as_str()) == Some("initialize")
                                    && let Some(client_msg_id) = msg.get("id").and_then(serde_json::Value::as_i64)
                                {
                                    if session.try_mark_initialized() {
                                        pending_initialize_id = Some(client_msg_id);
                                    } else {
                                        // L'issue rejouée peut être un succès OU l'échec réel du
                                        // premier `initialize` (ex. typescript-language-server
                                        // sans node_modules local) — dans les deux cas c'est
                                        // l'information exacte que ce client aurait reçue s'il
                                        // avait été le premier, pas une erreur générique.
                                        let response = match session.wait_for_initialize_outcome().await {
                                            Some(Ok(result)) => serde_json::json!({
                                                "jsonrpc": "2.0",
                                                "id": client_msg_id,
                                                "result": result
                                            }),
                                            Some(Err(error)) => serde_json::json!({
                                                "jsonrpc": "2.0",
                                                "id": client_msg_id,
                                                "error": error
                                            }),
                                            None => serde_json::json!({
                                                "jsonrpc": "2.0",
                                                "id": client_msg_id,
                                                "error": {
                                                    "code": -32603,
                                                    "message": "LSP initialize timed out (shared session)"
                                                }
                                            }),
                                        };
                                        let _ = ws
                                            .send(Message::Text(response.to_string().into()))
                                            .await;
                                        continue;
                                    }
                                }

                                let payload = serde_json::to_string(&msg)
                                    .unwrap_or_default()
                                    .into_bytes();

                                // Observation best-effort (piste R1 sq1, tâche 08a) :
                                // suivre les URI que des éditeurs navigateur tiennent,
                                // pour la détection cas A/B de `edit_and_check` (design
                                // R1). La trame observée est `encode_message(payload)`,
                                // c'est-à-dire exactement les octets que le process LSP
                                // recevrait (c'est ce que la tâche écrivaine de
                                // `LspSession::send` applique au payload) — l'URI est
                                // donc celle réécrite en absolu ci-dessus, la même que
                                // voient les tools. Jamais bloquante, jamais décideuse :
                                // corps non-JSON ou sans `method` → `None`, observation
                                // aveugle ; le forwarding ci-dessous est strictement
                                // inchangé (mêmes octets, mêmes chemins d'erreur).
                                if let Some((method, Some(uri))) =
                                    peek_lsp_method(&encode_message(&payload))
                                {
                                    match method.as_str() {
                                        // didChange du navigateur : rien à marquer,
                                        // l'URI est déjà tenue (didOpen observé avant).
                                        "textDocument/didOpen" => {
                                            session.mark_editor_uri_open(&uri, client_id);
                                        }
                                        "textDocument/didClose" => {
                                            session.mark_editor_uri_close(&uri, client_id);
                                        }
                                        _ => {}
                                    }
                                }

                                if session.send(client_id, payload).await.is_err() {
                                    let _ = ws
                                        .send(Message::Text(
                                            serde_json::json!({
                                                "jsonrpc": "2.0",
                                                "id": null,
                                                "error": { "code": -32600, "message": "invalid JSON-RPC request" }
                                            })
                                            .to_string()
                                            .into(),
                                        ))
                                        .await;
                                }
                            }
                            Err(_) => {
                                // JSON invalide : laisser tel quel — `session.send` rendra
                                // VNL-SBX-LSP-001 et lsp_session enverra la frame d'erreur
                                // (comportement actuel inchangé).
                                if session.send(client_id, bytes).await.is_err() {
                                    let _ = ws
                                        .send(Message::Text(
                                            serde_json::json!({
                                                "jsonrpc": "2.0",
                                                "id": null,
                                                "error": { "code": -32600, "message": "invalid JSON-RPC request" }
                                            })
                                            .to_string()
                                            .into(),
                                        ))
                                        .await;
                                }
                            }
                        }
                    }
                    // Binaire, Ping, Pong → ignorés
                    Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                    Some(Ok(Message::Binary(_) | Message::Ping(_) | Message::Pong(_))) => {}
                }
            }

            else => break,
        }
    }

    session.unsubscribe(client_id);
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    use crate::auth::test_support;
    use crate::{AppState, LspManager, build_app, ws::ticket::TicketStore};
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode, header};
    use std::sync::Arc;
    use tower::ServiceExt;

    /// Helper : construit un `AppState` pour l'Owner de test de `test_support`
    /// (le jeton d'Owner à présenter est renvoyé par la config du test).
    fn make_state(test_name: &str) -> AppState {
        let tmpdir = std::env::temp_dir().join(format!("vanyline-sandbox-lsp-test/{test_name}"));
        let sandbox_root = tmpdir.join("sandbox");

        std::fs::create_dir_all(&sandbox_root).unwrap();

        let config = Arc::new(test_support::test_config(&sandbox_root));
        let auth = test_support::auth_state(config.clone());

        // TicketStore externe partagé (pattern de ticket.rs)
        let external_store = TicketStore::new();
        let (fs_events, fs_flush) = crate::fs_push_channels();
        AppState {
            vscode: std::sync::Arc::new(crate::vscode::VsCode::new(&config)),
            health: crate::health::CodeHealth::new(config.clone()),
            jobs: Arc::new(crate::jobs::Jobs::new(Arc::clone(&config))),
            config,
            auth: Arc::new(auth),
            tickets: external_store.clone(),
            lsp: Arc::new(LspManager::default()),
            fs_events,
            fs_flush,
        }
    }

    /// Test 1: `lsp_ticket_required` — missing → 401, unknown → 401
    #[tokio::test]
    async fn lsp_ticket_required() {
        let state = make_state("ticket_lsp");
        let app = build_app(state);

        // No ticket → 401
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/ws/lsp/rust")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "missing ticket → 401"
        );

        // Unknown ticket → 401
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/ws/lsp/rust?ticket=unknown")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "unknown ticket → 401"
        );
    }

    /// Test 2: `lsp_ticket_required_with_valid_ticket` — le route est câblée et le
    /// middleware ticket est traversé avec un ticket valide. La route
    /// `/ws/lsp/rust` est atteinte (ticket consommé, statut ≠ 401). Le
    /// comportement de repli (close 4004 : toolchain sans LSP configuré) est
    /// couvert par `manager_unknown_toolchain_returns_none` dans lsp.rs tests
    /// unitaires.
    #[tokio::test]
    async fn lsp_ticket_required_with_valid_ticket() {
        let state = make_state("ticket_lsp_upgrade");
        let app = build_app(state.clone());

        // Émettre un ticket
        let ticket_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/ws/ticket")
                    .header(
                        header::AUTHORIZATION,
                        format!(
                            "Bearer {}",
                            test_support::mint_owner_token(
                                test_support::TEST_OWNER,
                                test_support::TEST_AUDIENCE,
                                test_support::TEST_ISSUER,
                                600,
                            )
                        ),
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ticket_resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(ticket_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let ticket = json["ticket"].as_str().expect("ticket in response");

        // GET /ws/lsp/rust avec un ticket valide et une vraie poignée de main WS
        // (headers d'upgrade). En test `oneshot`, l'extension
        // `hyper::upgrade::OnUpgrade` est absente : l'extractor `WebSocketUpgrade`
        // rejette à 426 (`ConnectionNotUpgradable`), donc le statut 101 n'est pas
        // observable ici. On vérifie ce qui l'est :
        // - le middleware ticket a laissé passer (statut ≠ 401) ;
        // - la route est atteinte et le ticket a été consommé.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(format!("/ws/lsp/rust?ticket={ticket}"))
                    .header(header::CONNECTION, "upgrade")
                    .header(header::UPGRADE, "websocket")
                    .header(header::SEC_WEBSOCKET_VERSION, "13")
                    .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZQ==")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        // Le ticket valide est consommé (sinon on aurait 401)
        assert_ne!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "valid ticket should pass auth (got 401)"
        );

        // Vérifier que le ticket a été consommé par le middleware
        let claims = crate::ws::ticket::redeem_from_query(&state.tickets, Some(ticket.to_string()));
        assert!(claims.is_err(), "ticket should be consumed after request");
    }

    // ── UriDirection — tests unitaires du walker ──────────────────────────────────

    const TEST_ROOT: &str = "/home/coder/workspace";

    #[test]
    fn rewrite_inbound_makes_uri_absolute() {
        let mut value = serde_json::json!({
            "textDocument": { "uri": "file:///src/main.rs" }
        });
        rewrite_uris(&mut value, TEST_ROOT, UriDirection::ToAbsolute);
        assert_eq!(
            value["textDocument"]["uri"],
            "file:///home/coder/workspace/src/main.rs"
        );
    }

    #[test]
    fn rewrite_inbound_keeps_already_absolute() {
        let mut value = serde_json::json!({
            "uri": "file:///home/coder/workspace/src/main.rs"
        });
        rewrite_uris(&mut value, TEST_ROOT, UriDirection::ToAbsolute);
        assert_eq!(value["uri"], "file:///home/coder/workspace/src/main.rs");
    }

    #[test]
    fn rewrite_outbound_makes_uri_relative() {
        let mut value = serde_json::json!({
            "result": [{ "uri": "file:///home/coder/workspace/src/main.rs" }]
        });
        rewrite_uris(&mut value, TEST_ROOT, UriDirection::ToRelative);
        assert_eq!(value["result"][0]["uri"], "file:///src/main.rs");
    }

    #[test]
    fn rewrite_outbound_keeps_foreign_uri() {
        let mut value = serde_json::json!({
            "uri": "file:///other/path"
        });
        rewrite_uris(&mut value, TEST_ROOT, UriDirection::ToRelative);
        assert_eq!(value["uri"], "file:///other/path");
    }

    #[test]
    fn rewrite_walker_covers_nested_keys() {
        let mut value = serde_json::json!({
            "params": { "textDocument": { "uri": "file:///src/main.rs" } },
            "result": [
                { "uri": "file:///src/a.rs" },
                { "targetUri": "file:///src/b.rs" }
            ],
            "workspaceFolders": [
                { "uri": "file:///home/coder/workspace" }
            ],
            "message": "file:///x"
        });
        rewrite_uris(&mut value, TEST_ROOT, UriDirection::ToAbsolute);
        assert_eq!(
            value["params"]["textDocument"]["uri"],
            "file:///home/coder/workspace/src/main.rs"
        );
        assert_eq!(
            value["result"][0]["uri"],
            "file:///home/coder/workspace/src/a.rs"
        );
        assert_eq!(
            value["result"][1]["targetUri"],
            "file:///home/coder/workspace/src/b.rs"
        );
        assert_eq!(
            value["workspaceFolders"][0]["uri"],
            "file:///home/coder/workspace"
        );
        // valeur string portée par une clé non-uri → non réécrite
        assert_eq!(value["message"], "file:///x");
    }

    #[test]
    fn rewrite_does_not_touch_non_file_uris() {
        let mut value = serde_json::json!({ "uri": "http://example.com" });
        rewrite_uris(&mut value, TEST_ROOT, UriDirection::ToAbsolute);
        assert_eq!(value["uri"], "http://example.com");

        let mut value = serde_json::json!({ "uri": "http://example.com" });
        rewrite_uris(&mut value, TEST_ROOT, UriDirection::ToRelative);
        assert_eq!(value["uri"], "http://example.com");
    }

    #[test]
    fn rewrite_changes_object_keys_inbound() {
        let mut value = serde_json::json!({
            "changes": { "file:///src/main.rs": [] }
        });
        rewrite_uris(&mut value, TEST_ROOT, UriDirection::ToAbsolute);
        // la CLÉ est réécrite en absolu
        assert!(
            value["changes"]
                .get("file:///home/coder/workspace/src/main.rs")
                .is_some()
        );
        assert!(value["changes"].get("file:///src/main.rs").is_none());
        // la valeur [] est conservée
        assert!(value["changes"]["file:///home/coder/workspace/src/main.rs"].is_array());
    }

    #[test]
    fn rewrite_changes_object_keys_outbound() {
        let mut value = serde_json::json!({
            "changes": { "file:///home/coder/workspace/src/main.rs": [] }
        });
        rewrite_uris(&mut value, TEST_ROOT, UriDirection::ToRelative);
        // la CLÉ est réécrite en relatif
        assert!(value["changes"].get("file:///src/main.rs").is_some());
        assert!(
            value["changes"]
                .get("file:///home/coder/workspace/src/main.rs")
                .is_none()
        );
    }

    #[test]
    fn rewrite_changes_keeps_non_uri_keys() {
        let mut value = serde_json::json!({
            "changes": { "other": [] }
        });
        rewrite_uris(&mut value, TEST_ROOT, UriDirection::ToAbsolute);
        // la clé non-URI reste inchangée
        assert!(value["changes"].get("other").is_some());
    }

    #[test]
    fn rewrite_changes_does_not_touch_text_document_uri() {
        let mut value = serde_json::json!({
            "documentChanges": [{
                "textDocument": { "uri": "file:///src/main.rs" },
                "edits": []
            }],
            "changes": { "file:///src/main.rs": [] }
        });
        rewrite_uris(&mut value, TEST_ROOT, UriDirection::ToAbsolute);
        // textDocument.uri réécrit par le walker générique
        assert_eq!(
            value["documentChanges"][0]["textDocument"]["uri"],
            "file:///home/coder/workspace/src/main.rs"
        );
        // les clés de changes réécrites par le cas spécial
        assert!(
            value["changes"]
                .get("file:///home/coder/workspace/src/main.rs")
                .is_some()
        );
    }

    #[test]
    fn rewrite_roundtrip_inbound_then_outbound() {
        let mut value = serde_json::json!({ "uri": "file:///src/main.rs" });
        rewrite_uris(&mut value, TEST_ROOT, UriDirection::ToAbsolute);
        assert_eq!(value["uri"], "file:///home/coder/workspace/src/main.rs");

        rewrite_uris(&mut value, TEST_ROOT, UriDirection::ToRelative);
        assert_eq!(value["uri"], "file:///src/main.rs");
    }

    // ── peek_lsp_method — observation des trames entrantes (tâche 08a) ──────────

    #[test]
    fn peek_lsp_method_valid_malformed_and_uri() {
        // (a) didOpen complet cadré Content-Length → méthode + uri textDocument.
        let body = r#"{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{"textDocument":{"uri":"file:///a.rs","languageId":"rust","version":1,"text":"x"}}}"#;
        let frame = format!("Content-Length: {}\r\n\r\n{}", body.len(), body);
        assert_eq!(
            peek_lsp_method(frame.as_bytes()),
            Some((
                "textDocument/didOpen".to_string(),
                Some("file:///a.rs".to_string())
            ))
        );

        // (b) body sans textDocument (initialize) → méthode rendue, uri None.
        let body =
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"rootUri":"file:///ws"}}"#;
        let frame = format!("Content-Length: {}\r\n\r\n{}", body.len(), body);
        assert_eq!(
            peek_lsp_method(frame.as_bytes()),
            Some(("initialize".to_string(), None))
        );

        // (c) toute frame non conforme → None : l'observation est AVEUGLE, le
        // forwarding reste du ressort de l'appelant — l'observation ne peut pas
        // casser un send.
        // Header sans Content-Length.
        assert_eq!(
            peek_lsp_method(b"Content-Type: application/json\r\n\r\n{\"method\":\"x\"}"),
            None
        );
        // JSON corrompu (longueur d'en-tête cohérente, parse JSON échoue).
        let corrupted = [
            b"Content-Length: 7\r\n\r\n".as_slice(),
            b"{\"oops\"".as_slice(),
        ]
        .concat();
        assert_eq!(peek_lsp_method(&corrupted), None);
        // Trame tronquée : body annoncé plus long que les octets disponibles.
        assert_eq!(
            peek_lsp_method(b"Content-Length: 999\r\n\r\n{\"method\":\"x\"}"),
            None
        );
        // Aucun terminateur \r\n\r\n du tout (pas une trame).
        assert_eq!(peek_lsp_method(b"plain text, no frame"), None);
    }
}
