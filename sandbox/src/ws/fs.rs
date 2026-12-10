//! Filesystem WebSocket endpoint: `GET /ws/fs`.
//!
//! Authentication is performed by a middleware layer (`ws_auth_middleware`)
//! in [`crate::ws::ticket`], which runs before the `WebSocketUpgrade`
//! extractor. This avoids axum's 426 conversion issue when a handler with
//! `WebSocketUpgrade` returns a non-OnUpgrade response (e.g. 401 auth error).

use crate::AppState;
use axum::extract::ws::{Message, WebSocket};
use axum::extract::{State, WebSocketUpgrade};
use axum::response::IntoResponse;

/// Query-string par lequel le navigateur présente son ticket au handshake WS.
#[derive(Debug, serde::Deserialize)]
pub struct TicketQuery {
    /// Ticket présenté par le client (`None` = absent → `MissingTicket`).
    #[serde(default)]
    pub ticket: Option<String>,
}

/// Handler de `GET /ws/fs`. Le middleware [`crate::ws::ticket::ws_auth_middleware`]
/// a déjà validé et consommé le ticket. Ce handler met simplement en place la
/// session requête/réponse filesystem.
pub async fn handle_ws_fs(
    State(state): State<AppState>,
    upgrade: WebSocketUpgrade,
) -> impl IntoResponse {
    upgrade.on_upgrade(|ws| fs_session(state, ws))
}

/// Boucle requête/réponse + push : chaque frame texte JSON entrante reçoit une
/// frame texte JSON en sortie (portant l'id de la requête quand elle en
/// portait — tâche 08b), et le broadcast `fs_events` du state est relayé tel
/// quel vers le client. Les frames binaires non JSON sont rejetées avec
/// `{"ok":false,"error":"unexpected binary frame"}`.
async fn fs_session(state: AppState, mut ws: WebSocket) {
    // Souscription APRÈS l'upgrade WS (jamais avant) : un client ne reçoit
    // que les événements postérieurs à sa connexion — le broadcast n'est pas
    // un historique d'état, il n'y a pas de rattrapage du passé.
    let mut events = state.fs_events.subscribe();
    loop {
        // Pas de `biased;` : la priorité recv()/send() doit rester fluide
        // dans les deux sens (un flux d'événements ne doit pas affamer la
        // lecture des requêtes, ni l'inverse). La réception d'un événement
        // ne consomme jamais de frame entrante en attente.
        tokio::select! {
            received = ws.recv() => match received {
                Some(Ok(Message::Text(raw))) => {
                    let resp = dispatch_fs_message(&state, &raw).await;
                    let resp = attach_req_id(resp, &raw);
                    if ws
                        .send(Message::Text(resp.to_string().into()))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                Some(Ok(_)) => {
                    let _ = ws
                        .send(Message::Text(
                            serde_json::json!({ "ok": false, "error": "unexpected binary frame" })
                                .to_string()
                                .into(),
                        ))
                        .await;
                }
            },
            event = events.recv() => match event {
                Ok(frame) => {
                    // Échec de send sur un événement : connexion morte —
                    // même traitement que l'échec sur réponse.
                    if ws.send(Message::Text(frame.into())).await.is_err() {
                        return;
                    }
                }
                // Abonné trop lent : des frames ont été perdues, on continue
                // (mieux vaut un canal en retard qu'un éditeur débranché).
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!("fs_events subscriber lagged: {n} pushed frames dropped");
                }
                // Tous les Senders sont tombés : plus aucun événement possible.
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            },
        }
    }
}

/// Ajoute `"id": <req_id>` à la réponse si la requête en portait un (n'importe
/// quel JSON valide — number/string passe, absent → réponse inchangée : les
/// clients legacy gardent le comportement strictement séquentiel).
///
/// Appelé APRÈS dispatch, jamais avant : une frame non-JSON tombe dans les
/// branches d'erreur existantes (`invalid JSON`), l'helper ne fait que copier
/// l'id et laisse ces réponses telles quelles.
fn attach_req_id(resp: serde_json::Value, raw_request: &str) -> serde_json::Value {
    let Ok(req) = serde_json::from_str::<serde_json::Value>(raw_request) else {
        return resp;
    };
    let Some(id) = req.get("id") else {
        return resp;
    };
    match resp {
        serde_json::Value::Object(mut map) => {
            map.insert("id".to_string(), id.clone());
            serde_json::Value::Object(map)
        }
        // Les branches de dispatch rendent toujours des objets ; défensif.
        other => other,
    }
}

/// Parse un message JSON entrant et renvoie le JSON de réponse correspondant.
/// Rejette les messages non JSON avec `{"ok":false,"error":"invalid JSON"}`.
/// Une `op` inconnue → `{"ok":false,"error":"unknown op"}`.
// tooling.sdd D3c — fs.sdd §"Table des ops" : @dispatch_fs_message est LE dispatcheur
// contracté des 9 ops (lecture seule des params, enveloppes JSON d'erreur) — sa taille
// suit la table spec, la scinder diluerait le contrat. Les casts u64→usize (offset,
// limit, depth lus depuis JSON) sont sans perte sur 64 bits, cible unique du pod.
#[allow(clippy::too_many_lines, clippy::cast_possible_truncation)]
pub async fn dispatch_fs_message(state: &AppState, raw: &str) -> serde_json::Value {
    let root = &state.config.sandbox_root;

    let msg: serde_json::Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(_) => {
            return serde_json::json!({ "ok": false, "error": "invalid JSON" });
        }
    };
    let op = match msg["op"].as_str() {
        Some(o) => o.to_string(),
        None => {
            return serde_json::json!({ "ok": false, "error": "missing op" });
        }
    };
    // "root" op — no path required, returns the canonical sandbox root.
    if op == "root" {
        let root_path = match crate::tools_impl::confine_path(root, "") {
            Ok(p) => p.to_string_lossy().into_owned(),
            Err(e) => return serde_json::json!({ "ok": false, "error": e.to_string() }),
        };
        return serde_json::json!({ "ok": true, "root": root_path });
    }
    // "flush-ack" op — no path required either : acquit d'un `flush-request`
    // poussé via fs_events (tâche 08c). L'id du flush voyage dans le champ
    // DÉDIÉ `ackFor`, jamais dans `id` : celui-ci est l'id de corrélation que
    // le SandboxFsClient s'attribue à lui-même avant de spreader les params —
    // un `id` dans les params l'écraserait, le pending ne se résoudrait
    // jamais et la queue FIFO du client mourrait (piège asserti en
    // sandboxWs.spec). La réponse `{ok:true}` nue reçoit l'id du client par
    // attach_req_id dans la boucle, comme toute autre op.
    if op == "flush-ack" {
        let Some(ack_for) = msg["ackFor"].as_u64() else {
            return serde_json::json!({
                "ok": false,
                "error": "flush-ack requires numeric ackFor"
            });
        };
        state.fs_flush.handle_ack(ack_for);
        return serde_json::json!({ "ok": true });
    }
    let path = match msg["path"].as_str() {
        Some(p) => p.to_string(),
        None => return serde_json::json!({ "ok": false, "error": "missing path" }),
    };
    let resolved = match crate::tools_impl::confine_path(root, &path) {
        Ok(p) => p.to_string_lossy().into_owned(),
        Err(e) => return serde_json::json!({ "ok": false, "error": e.to_string() }),
    };
    match &op[..] {
        "read" => {
            let offset = msg["offset"].as_u64().unwrap_or(0);
            let limit = msg["limit"].as_u64().unwrap_or(0);
            let raw = msg["raw"].as_bool().unwrap_or(false);
            let opts = vanyline_tools::filesystem::ReadFileOptions {
                path: resolved.clone(),
                offset: offset as usize,
                limit: limit as usize,
                raw,
            };
            match vanyline_tools::filesystem::read_file(opts).await {
                Ok(text) => {
                    let truncated = !raw && text.contains("truncated");
                    serde_json::json!({ "ok": true, "content": text, "truncated": truncated })
                }
                Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
            }
        }
        "write" => {
            let content = match msg["content"].as_str() {
                Some(c) => c.to_string(),
                None => return serde_json::json!({ "ok": false, "error": "missing content" }),
            };
            let opts = vanyline_tools::filesystem::WriteFileOptions {
                path: resolved.clone(),
                content,
            };
            match vanyline_tools::filesystem::write_file(opts).await {
                Ok(()) => {
                    // health.sdd `Handles` — op d'écriture réussie = déclencheur.
                    state.health.notify_modified();
                    serde_json::json!({ "ok": true, "wrote": resolved })
                }
                Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
            }
        }
        "edit" => {
            let old_string = match msg["old_string"].as_str() {
                Some(s) => s.to_string(),
                None => return serde_json::json!({ "ok": false, "error": "missing old_string" }),
            };
            let new_string = match msg["new_string"].as_str() {
                Some(s) => s.to_string(),
                None => return serde_json::json!({ "ok": false, "error": "missing new_string" }),
            };
            let replace_all = msg["replace_all"].as_bool().unwrap_or(false);
            let opts = vanyline_tools::filesystem::EditFileOptions {
                path: resolved.clone(),
                old_string,
                new_string,
                replace_all,
            };
            match vanyline_tools::filesystem::edit_file(opts).await {
                Ok(text) => {
                    // health.sdd `Handles` — op d'écriture réussie = déclencheur.
                    state.health.notify_modified();
                    serde_json::json!({ "ok": true, "content": text })
                }
                Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
            }
        }
        "delete" => {
            let opts = vanyline_tools::filesystem::DeleteFileOptions {
                path: resolved.clone(),
            };
            match vanyline_tools::filesystem::delete_file(opts).await {
                Ok(()) => {
                    // health.sdd `Handles` — op d'écriture réussie = déclencheur.
                    state.health.notify_modified();
                    serde_json::json!({ "ok": true, "deleted": resolved })
                }
                Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
            }
        }
        "mkdir" => {
            let opts = vanyline_tools::filesystem::MkdirOptions {
                path: resolved.clone(),
            };
            match vanyline_tools::filesystem::mkdir(opts).await {
                Ok(()) => {
                    // health.sdd `Handles` — op d'écriture réussie = déclencheur.
                    state.health.notify_modified();
                    serde_json::json!({ "ok": true, "mkdir": resolved })
                }
                Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
            }
        }
        "rename" => {
            let to = match msg["to"].as_str() {
                Some(t) => t.to_string(),
                None => return serde_json::json!({ "ok": false, "error": "missing to" }),
            };
            let resolved_to = match crate::tools_impl::confine_path(root, &to) {
                Ok(p) => p.to_string_lossy().into_owned(),
                Err(e) => return serde_json::json!({ "ok": false, "error": e.to_string() }),
            };
            let opts = vanyline_tools::filesystem::RenameFileOptions {
                path: resolved.clone(),
                to: resolved_to.clone(),
            };
            match vanyline_tools::filesystem::rename_file(opts).await {
                Ok(()) => {
                    // health.sdd `Handles` — op d'écriture réussie = déclencheur.
                    state.health.notify_modified();
                    serde_json::json!({ "ok": true, "renamed": resolved_to })
                }
                Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
            }
        }
        "list" => {
            let depth = msg["depth"].as_u64().unwrap_or(0);
            let opts = vanyline_tools::filesystem::ListDirectoryOptions {
                path: resolved.clone(),
                depth: depth as usize,
            };
            match vanyline_tools::filesystem::list_directory(opts).await {
                Ok(text) => {
                    let truncated = text.contains("truncated");
                    serde_json::json!({ "ok": true, "entries": text, "truncated": truncated })
                }
                Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
            }
        }
        _ => serde_json::json!({ "ok": false, "error": "unknown op" }),
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

// Helper to create an AppState with a fresh TempDir for each test.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
fn make_state(test_name: &str) -> AppState {
    use crate::auth::test_support;

    let tmpdir = std::env::temp_dir().join(format!("vanyline-sandbox-fs-test/{test_name}"));
    let sandbox_root = std::path::PathBuf::from(format!("{}/sandbox", tmpdir.display()));

    std::fs::create_dir_all(&sandbox_root).unwrap();
    std::fs::create_dir_all(sandbox_root.join("sub")).unwrap();
    std::fs::write(
        sandbox_root.join("sub/file.txt"),
        "hello\nline2\nline3\nline4\nline5\nline6\nline7\nline8\nline9\nline10\nline11\nline12\nline13\nline14\nline15\nline16\nline17\nline18\nline19\nline20\n",
    ).unwrap();

    let config = std::sync::Arc::new(test_support::test_config(&sandbox_root));
    let auth = test_support::auth_state(config.clone());

    let (fs_events, fs_flush) = crate::fs_push_channels();
    AppState {
        vscode: std::sync::Arc::new(crate::vscode::VsCode::new(&config)),
        health: crate::health::CodeHealth::new(config.clone()),
        jobs: std::sync::Arc::new(crate::jobs::Jobs::new(std::sync::Arc::clone(&config))),
        config,
        auth: std::sync::Arc::new(auth),
        tickets: crate::ws::ticket::TicketStore::new(),
        lsp: std::sync::Arc::new(crate::lsp::LspManager::default()),
        fs_events,
        fs_flush,
    }
}

#[cfg(test)]
fn ok(val: &serde_json::Value) -> bool {
    val["ok"].as_bool().unwrap_or(false)
}

// ── Dispatch-tests (no WS needed) ────────────────────────────────────────────

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    // Test 1: read_file_returns_content
    #[tokio::test]
    async fn read_file_returns_content() {
        let state = make_state("read");
        let resp = dispatch_fs_message(&state, r#"{"op":"read","path":"sub/file.txt"}"#).await;
        assert!(ok(&resp));
        let content = resp["content"].as_str().unwrap();
        assert!(
            content.contains("hello"),
            "content should contain 'hello', got: {content}"
        );
        assert!(!resp["truncated"].as_bool().unwrap());
    }

    // Test 2: read_file_with_limit_truncates
    #[tokio::test]
    async fn read_file_with_limit_truncates() {
        let state = make_state("read_limit");
        let resp =
            dispatch_fs_message(&state, r#"{"op":"read","path":"sub/file.txt","limit":10}"#).await;
        assert!(ok(&resp));
        let content = resp["content"].as_str().unwrap();
        assert!(content.contains("truncated"));
        assert!(resp["truncated"].as_bool().unwrap());
    }

    // Test 3: write_file_creates
    #[tokio::test]
    async fn write_file_creates() {
        let state = make_state("write");
        let resp =
            dispatch_fs_message(&state, r#"{"op":"write","path":"new.txt","content":"abc"}"#).await;
        assert!(ok(&resp));
        let wrote = resp["wrote"].as_str().unwrap();
        assert!(
            wrote.ends_with("/new.txt"),
            "wrote path should end with /new.txt, got {wrote}"
        );

        // Verify file exists on disk
        let sandbox_root = &state.config.sandbox_root;
        assert!(
            sandbox_root.join("new.txt").exists(),
            "new.txt should exist on disk"
        );

        // Clean up for subsequent tests
        let _ = std::fs::remove_file(sandbox_root.join("new.txt"));
    }

    // Test 4: edit_file_replaces
    #[tokio::test]
    async fn edit_file_replaces() {
        let state = make_state("edit");
        let resp = dispatch_fs_message(
            &state,
            r#"{"op":"edit","path":"sub/file.txt","old_string":"hello","new_string":"hi"}"#,
        )
        .await;
        assert!(ok(&resp));
        // edit_file returns "edited /path: N replacement(s)"
        let content = resp["content"].as_str().unwrap();
        assert!(
            content.contains("edited") && content.contains("sandbox/sub/file.txt"),
            "expect edit success message, got: {content}"
        );

        // Verify file content on disk
        let sandbox_root = &state.config.sandbox_root;
        let file_content = std::fs::read_to_string(sandbox_root.join("sub/file.txt")).unwrap();
        assert!(
            file_content.contains("hi\n"),
            "file should contain 'hi', got: {file_content}"
        );
    }

    // Test 5: delete_file_removes
    #[tokio::test]
    async fn delete_file_removes() {
        // Re-create the file fresh (edit might have changed it)
        let tmpdir = std::env::temp_dir().join("vanyline-sandbox-fs-test/delete");
        let sandbox_root = tmpdir.join("sandbox");
        std::fs::create_dir_all(&sandbox_root).ok();
        std::fs::create_dir_all(sandbox_root.join("sub")).ok();
        std::fs::write(sandbox_root.join("sub/file.txt"), "delete_me\n").ok();

        let state = make_state("delete");
        let resp = dispatch_fs_message(&state, r#"{"op":"delete","path":"sub/file.txt"}"#).await;
        assert!(ok(&resp));
        let deleted = resp["deleted"].as_str().unwrap();
        assert!(
            deleted.ends_with("/sub/file.txt"),
            "deleted path should end with /sub/file.txt, got {deleted}"
        );
        assert!(
            !sandbox_root.join("sub/file.txt").exists(),
            "deleted file should not exist on disk"
        );
    }

    // Test 6: list_directory_returns_entries
    #[tokio::test]
    async fn list_directory_returns_entries() {
        let state = make_state("list");
        let resp = dispatch_fs_message(&state, r#"{"op":"list","path":"sub"}"#).await;
        assert!(ok(&resp));
        assert!(resp["entries"].is_string());
        let entries: String = resp["entries"].as_str().unwrap().to_string();
        assert!(
            entries.contains("file.txt"),
            "entries should contain file.txt, got {entries}"
        );
    }

    // Test 7: path_escape_rejected — error contains VNL-SBX-001
    #[tokio::test]
    async fn path_escape_rejected() {
        let state = make_state("escape");
        let resp = dispatch_fs_message(&state, r#"{"op":"read","path":"../../etc/passwd"}"#).await;
        assert!(!ok(&resp));
        let err = resp["error"].as_str().unwrap();
        assert!(
            err.contains("VNL-SBX-001"),
            "expected VNL-SBX-001 in error, got: {err}"
        );
    }

    // Test 8: unknown_op_rejected
    #[tokio::test]
    async fn unknown_op_rejected() {
        let state = make_state("unknown_op");
        let resp = dispatch_fs_message(&state, r#"{"op":"bogus","path":"sub"}"#).await;
        assert!(!ok(&resp));
        assert_eq!(resp["error"].as_str().unwrap(), "unknown op");
    }

    // Test 9: invalid_json_rejected
    #[tokio::test]
    async fn invalid_json_rejected() {
        let state = make_state("invalid_json");
        let resp = dispatch_fs_message(&state, "not json").await;
        assert!(!ok(&resp));
        assert_eq!(resp["error"].as_str().unwrap(), "invalid JSON");
    }

    /// Test 10a: raw mode returns untouched content
    #[tokio::test]
    async fn read_raw_returns_untouched_content() {
        let state = make_state("read_raw");
        let resp =
            dispatch_fs_message(&state, r#"{"op":"read","path":"sub/file.txt","raw":true}"#).await;
        assert!(ok(&resp));
        let content = resp["content"].as_str().unwrap();
        // Raw content must NOT have line-number prefix "    1\t"
        assert!(
            !content.contains("  1\t"),
            "raw content must not be numbered, got: {content}"
        );
        // Should contain the original first line
        assert!(
            content.starts_with("hello\n"),
            "raw content should start with file content, got: {content}"
        );
        // Must not mention truncation
        assert!(!content.contains("truncated"));
        // truncated field must be false
        assert!(!resp["truncated"].as_bool().unwrap());
    }

    /// Test 10b: default (non-raw) still numbers lines — regression test
    #[tokio::test]
    async fn read_default_still_numbered() {
        let state = make_state("read_default");
        let resp = dispatch_fs_message(&state, r#"{"op":"read","path":"sub/file.txt"}"#).await;
        assert!(ok(&resp));
        let content = resp["content"].as_str().unwrap();
        // Default mode must start with numbered line
        assert!(
            content.starts_with("    1\t"),
            "default content should start with numbered line, got: {content}"
        );
    }

    // Test 11: ticket_query_required — missing ticket → 401
    // Test 10b: unknown ticket → 401 (and consumed)
    #[tokio::test]
    async fn ticket_query_required() {
        use axum::body::Body;
        use axum::http::{Method, Request, StatusCode};
        use tower::ServiceExt;

        // Build the full app (public router has /ws/fs with auth middleware).
        let state = make_state("ticket");
        let app = crate::build_app(state.clone());

        // No ticket → 401 (MissingTicket)
        // The ws_auth_middleware runs before WebSocketUpgrade, so it doesn't need
        // full WebSocket headers — a plain HTTP GET suffices.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/ws/fs")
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

        // Unknown ticket → 401 (InvalidTicket)
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/ws/fs?ticket=unknown-ticket")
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

        // Verify the ticket is consumed: second redeem of same ticket must fail
        let claims =
            crate::ws::ticket::redeem_from_query(&state.tickets, Some("unknown-ticket".into()));
        assert!(
            claims.is_err(),
            "unknown ticket should be consumed and return error"
        );
        assert!(matches!(
            claims.unwrap_err(),
            crate::ws::ticket::WsAuthError::InvalidTicket
        ));

        // Verify missing ticket still returns MissingTicket error
        let claims = crate::ws::ticket::redeem_from_query(&state.tickets, None);
        assert!(
            claims.is_err(),
            "missing ticket should return MissingTicket error"
        );
        assert!(matches!(
            claims.unwrap_err(),
            crate::ws::ticket::WsAuthError::MissingTicket
        ));
    }

    /// Test 9: `mkdir_creates`
    #[tokio::test]
    async fn mkdir_creates() {
        let state = make_state("mkdir_creates");
        let resp = dispatch_fs_message(&state, r#"{"op":"mkdir","path":"newdir"}"#).await;
        assert!(ok(&resp));
        let mkdir_path = resp["mkdir"].as_str().unwrap();
        assert!(
            mkdir_path.ends_with("/newdir"),
            "mkdir path should end with /newdir, got {mkdir_path}"
        );
        let sandbox_root = &state.config.sandbox_root;
        assert!(
            sandbox_root.join("newdir").exists(),
            "newdir should exist on disk"
        );
    }

    /// Test 10: `mkdir_creates_parents`
    #[tokio::test]
    async fn mkdir_creates_parents() {
        let state = make_state("mkdir_parents");
        let resp = dispatch_fs_message(&state, r#"{"op":"mkdir","path":"a/b/c"}"#).await;
        assert!(ok(&resp));
        let sandbox_root = &state.config.sandbox_root;
        assert!(
            sandbox_root.join("a/b/c").exists(),
            "a/b/c should exist on disk"
        );
    }

    /// Test 11: `rename_moves`
    #[tokio::test]
    async fn rename_moves() {
        let state = make_state("rename_moves");
        let resp = dispatch_fs_message(
            &state,
            r#"{"op":"rename","path":"sub/file.txt","to":"sub/renamed.txt"}"#,
        )
        .await;
        assert!(ok(&resp));
        let renamed = resp["renamed"].as_str().unwrap();
        assert!(
            renamed.ends_with("/sub/renamed.txt"),
            "renamed path should end with /sub/renamed.txt, got {renamed}"
        );
        let sandbox_root = &state.config.sandbox_root;
        assert!(
            !sandbox_root.join("sub/file.txt").exists(),
            "file.txt should no longer exist"
        );
        assert!(
            sandbox_root.join("sub/renamed.txt").exists(),
            "renamed.txt should exist"
        );
        let content = std::fs::read_to_string(sandbox_root.join("sub/renamed.txt")).unwrap();
        assert!(content.contains("hello"));
    }

    /// Test 12: `rename_escape_rejected`
    #[tokio::test]
    async fn rename_escape_rejected() {
        let state = make_state("rename_escape");
        let resp = dispatch_fs_message(
            &state,
            r#"{"op":"rename","path":"sub/file.txt","to":"../../etc/passwd"}"#,
        )
        .await;
        assert!(!ok(&resp));
        let err = resp["error"].as_str().unwrap();
        assert!(
            err.contains("VNL-SBX-001"),
            "expected VNL-SBX-001 in error, got: {err}"
        );
    }

    /// Test 13: `rename_missing_to_rejected`
    #[tokio::test]
    async fn rename_missing_to_rejected() {
        let state = make_state("rename_missing_to");
        let resp = dispatch_fs_message(&state, r#"{"op":"rename","path":"sub/file.txt"}"#).await;
        assert!(!ok(&resp));
        assert_eq!(resp["error"].as_str().unwrap(), "missing to");
    }

    /// Test 14: `root_op_returns_canonical_root`
    #[tokio::test]
    async fn root_op_returns_canonical_root() {
        let state = make_state("root");
        let resp = dispatch_fs_message(&state, r#"{"op":"root"}"#).await;
        assert!(ok(&resp));
        let root = resp["root"].as_str().unwrap();
        assert!(
            root.ends_with("/sandbox"),
            "root should end with /sandbox, got {root}"
        );
        assert!(!root.is_empty(), "root must not be empty");
    }

    /// Test 15: `root_op_needs_no_path`
    #[tokio::test]
    async fn root_op_needs_no_path() {
        let state = make_state("root_nopath");
        let resp = dispatch_fs_message(&state, r#"{"op":"root"}"#).await;
        assert!(ok(&resp));
        assert!(
            resp["root"].as_str().is_some(),
            "root op without path should succeed, not return 'missing path'"
        );
    }

    /// Test 08b-1 (`attach_req_id_echoes_id`): requête avec `"id":7` → réponse
    /// contenant `"id":7` ; requête sans id → réponse strictement inchangée ;
    /// requête non-JSON → inchangée.
    #[test]
    fn attach_req_id_echoes_id() {
        let resp = serde_json::json!({ "ok": true, "content": "x" });

        let out = attach_req_id(resp.clone(), r#"{"op":"read","path":"a","id":7}"#);
        assert_eq!(out["id"], 7, "response must echo numeric id 7, got: {out}");
        assert_eq!(out["ok"], true);
        assert_eq!(out["content"], "x");

        let out = attach_req_id(resp.clone(), r#"{"op":"read","path":"a"}"#);
        assert_eq!(
            out, resp,
            "request without id → response strictly unchanged"
        );

        let out = attach_req_id(resp.clone(), "not json");
        assert_eq!(out, resp, "non-JSON request → response strictly unchanged");
    }

    /// Test 08b-2 (`attach_req_id_preserves_error_response`): réponse d'erreur
    /// `{"ok":false,…}` + requête avec id string `"x1"` → id copié, `ok:false`
    /// (et l'erreur) intacts.
    #[test]
    fn attach_req_id_preserves_error_response() {
        let resp = serde_json::json!({ "ok": false, "error": "unknown op" });
        let out = attach_req_id(resp, r#"{"op":"bogus","id":"x1"}"#);
        assert_eq!(
            out["id"], "x1",
            "string id must be copied verbatim, got: {out}"
        );
        assert_eq!(out["ok"], false, "ok:false must stay intact");
        assert_eq!(out["error"], "unknown op", "error message must stay intact");
    }

    // ── Tests 08c — aller-retour flush avant écriture (R1 sq3, cas B) ────────

    /// Test 08c-1 (`request_flush_resolved_by_ack`): `request_flush` émet la
    /// frame `flush-request` sur le broadcast (forme event/id/path assertie),
    /// l'ack `flush-ack` dispatché la résout `true`, et `attach_req_id` copie
    /// l'id de corrélation du client (99) dans la réponse `{ok:true}` — le
    /// pending du client se solde normalement. Map des waiters vide après.
    #[tokio::test]
    async fn request_flush_resolved_by_ack() {
        use std::time::Duration;

        let state = make_state("flush_ack");
        // Souscription AVANT le spawn : un abonné postérieur pourrait rater la
        // frame émise dès l'exécution de la tâche (le broadcast n'est pas un
        // historique). Le waiter du flush est de toute façon inséré avant le
        // send (anti-course ack-avant-waiter, dans request_flush).
        let mut events = state.fs_events.subscribe();
        let spawned = state.clone();
        let handle = tokio::spawn(async move {
            spawned
                .fs_flush
                .request_flush("a.rs", Duration::from_secs(crate::FS_FLUSH_TIMEOUT_SECS))
                .await
        });

        let raw = events.recv().await.unwrap();
        let frame: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            frame["event"], "flush-request",
            "frame doit être un flush-request, got: {raw}"
        );
        assert_eq!(frame["path"], "a.rs", "la frame porte le path demandé");
        let id = frame["id"].as_u64().expect("l'id doit être numérique");

        // "id":99 = l'id de corrélation que le client réel (SandboxFsClient)
        // donne à CETTE requête ; `ackFor` porte l'id du flush.
        let req = format!(r#"{{"op":"flush-ack","ackFor":{id},"id":99}}"#);
        let resp = dispatch_fs_message(&state, &req).await;
        assert_eq!(
            resp,
            serde_json::json!({ "ok": true }),
            "la réponse nue doit être strictement ok:true, got: {resp}"
        );
        let out = attach_req_id(resp, &req);
        assert_eq!(out["id"], 99, "la boucle doit copier l'id client 99");

        assert!(
            handle.await.unwrap(),
            "request_flush doit résoudre true sur l'ack"
        );
        assert_eq!(
            state.fs_flush.waiter_count(),
            0,
            "map des waiters vide après l'acquit"
        );
    }

    /// Test 08c-2 (`request_flush_times_out_without_ack`): aucun ack → `false`
    /// après le timeout borné, waiter retiré de la map (pas de fuite).
    #[tokio::test]
    async fn request_flush_times_out_without_ack() {
        use std::time::Duration;

        let state = make_state("flush_timeout");
        let _events = state.fs_events.subscribe(); // frontend abonné… muet

        let start = std::time::Instant::now();
        let acked = state
            .fs_flush
            .request_flush("b.rs", Duration::from_millis(50))
            .await;
        assert!(!acked, "aucun ack → false (repli debounce côté 08d)");
        assert!(
            start.elapsed() >= Duration::from_millis(50),
            "l'attente doit être bornée par le timeout, pas court-circuitée"
        );
        assert_eq!(
            state.fs_flush.waiter_count(),
            0,
            "waiter nettoyé au timeout"
        );
    }

    /// Test 08c-3 (`handle_ack_unknown_and_double_noop`): id inconnu → rien ;
    /// double ack → le premier gagne, le second est un no-op sans panique.
    #[tokio::test]
    async fn handle_ack_unknown_and_double_noop() {
        use std::time::Duration;

        let state = make_state("flush_noop");
        state.fs_flush.handle_ack(12345); // id inconnu : rien ne se passe

        let mut events = state.fs_events.subscribe();
        let spawned = state.clone();
        let handle = tokio::spawn(async move {
            spawned
                .fs_flush
                .request_flush("c.rs", Duration::from_secs(2))
                .await
        });
        let raw = events.recv().await.unwrap();
        let frame: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let id = frame["id"].as_u64().unwrap();

        state.fs_flush.handle_ack(id); // premier ack : résout
        state.fs_flush.handle_ack(id); // second : déjà résolu → no-op, pas de panique
        assert!(handle.await.unwrap(), "le premier ack doit gagner");
        assert_eq!(state.fs_flush.waiter_count(), 0);
    }

    /// Test 08c-4 (`flush_ack_malformed_rejected`): `ackFor` absent ou non
    /// numérique → `{ok:false}` message exact, aucun waiter résolu. Avec
    /// `ackFor` présent et un `id` de requête normal, la réponse porte cet id
    /// (non-régression du piège de corrélation : le client solde son pending).
    #[tokio::test]
    async fn flush_ack_malformed_rejected() {
        use std::time::Duration;

        let state = make_state("flush_malformed");
        let mut events = state.fs_events.subscribe();
        let spawned = state.clone();
        let handle = tokio::spawn(async move {
            spawned
                .fs_flush
                .request_flush("d.rs", Duration::from_secs(2))
                .await
        });
        let raw = events.recv().await.unwrap();
        let frame: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let id = frame["id"].as_u64().unwrap();

        let malformed = [
            r#"{"op":"flush-ack","id":5}"#.to_string(),
            format!(r#"{{"op":"flush-ack","ackFor":"{id}","id":5}}"#),
            r#"{"op":"flush-ack","ackFor":-1,"id":5}"#.to_string(),
            format!(r#"{{"op":"flush-ack","ackFor":{id}.5,"id":5}}"#),
        ];
        for req in &malformed {
            let resp = dispatch_fs_message(&state, req).await;
            assert_eq!(resp["ok"], false, "ack malformé rejeté: {req}");
            assert_eq!(
                resp["error"], "flush-ack requires numeric ackFor",
                "message d'erreur exact pour {req}"
            );
        }
        assert_eq!(
            state.fs_flush.waiter_count(),
            1,
            "aucun ack malformé ne résout le waiter"
        );

        // Ack valide : réponse nue ok:true, et l'id de requête normal (42)
        // copié dans la réponse par la boucle — le client résout son pending
        // sur cet id, la queue FIFO continue (piège asserti côté sandboxWs.spec).
        let req = format!(r#"{{"op":"flush-ack","ackFor":{id},"id":42}}"#);
        let resp = dispatch_fs_message(&state, &req).await;
        let out = attach_req_id(resp, &req);
        assert_eq!(out["ok"], true);
        assert_eq!(out["id"], 42, "un id de requête normal reste copié");
        assert!(handle.await.unwrap());
        assert_eq!(state.fs_flush.waiter_count(), 0);
    }
}
