//! Tests d'intégration des routes `/vscode/` de `build_app` (spec :
//! `src/vscode/mod.sdd` — porte d'entrée des quatre fichiers de `src/vscode/`) :
//! une-request-une-assertion sur l'app complète. La garde est testée telle
//! qu'elle sera en production (ni `require_auth` ni garde WS sur ces routes) ;
//! code-server est faké : un script compte ses lancements, et un keeper de
//! socket Unix joue le serveur factice du scénario « lecture acceptée ».
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::assert_is_empty
    )
)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{
    Method, Request, StatusCode,
    header::{CONNECTION, COOKIE, HOST, LOCATION, ORIGIN, REFERRER_POLICY, SET_COOKIE, UPGRADE},
};
use http_body_util::BodyExt;
use tower::ServiceExt;
use vanyline_sandbox::auth::test_support;
use vanyline_sandbox::config::Config;
use vanyline_sandbox::ws::ticket::TicketClaims;
use vanyline_sandbox::{AppState, build_app};

/// Nom du cookie de session — épinglé ici comme le ferait un navigateur
/// (le contrat vit dans `src/vscode/session.sdd`).
const COOKIE_NAME: &str = "__Host-vnl-vscode";

/// Hôte de la sandbox dans les tests (les requêtes portent toujours un `Host`
/// : le contrôle d'origine en dérive).
const HOST_HEADER: &str = "a.sandboxes.example";

/// Le `runtime_dir` des sockets est fixé au pod (`process.sdd` :
/// `/tmp/vanyline-vscode` en production) — les deux Scenarios qui atteignent
/// le lancement de code-server (`lecture_sans_origine_acceptee` et
/// `demarrage_impossible_rend_502`) se serialisent dessus.
static RUNTIME_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// ── Harnais ───────────────────────────────────────────────────────────────────

/// `AppState` sur une config donnée (VS Code y compris).
fn app_state(config: Config) -> AppState {
    let config = Arc::new(config);
    let auth = Arc::new(test_support::auth_state(config.clone()));
    let (fs_events, fs_flush) = vanyline_sandbox::fs_push_channels();
    // Le champ `vscode` est construit avant le move de `config` dans le
    // littéral (ordre d'évaluation des champs).
    let vscode = Arc::new(vanyline_sandbox::vscode::VsCode::new(&config));
    AppState {
        health: vanyline_sandbox::health::CodeHealth::new(config.clone()),
        jobs: Arc::new(vanyline_sandbox::jobs::Jobs::new(Arc::clone(&config))),
        config,
        auth,
        tickets: vanyline_sandbox::ws::ticket::TicketStore::new(),
        lsp: Arc::new(vanyline_sandbox::lsp::LspManager::default()),
        fs_events,
        fs_flush,
        vscode,
    }
}

/// Config avec l'option active : binaire `bin`, état et dossier partagé sous
/// `root` (jamais le vrai home).
fn enabled_config(root: &Path, bin: PathBuf) -> Config {
    let mut config = test_support::test_config(&root.join("workspace"));
    config.vscode_bin = Some(bin);
    config.vscode_state_dir = Some(root.join("state"));
    config.vscode_shared_dir = root.join("shared");
    config
}

/// Faux code-server : compte chaque lancement dans `count_file`, puis exécute
/// `tail` (typiquement `exec sleep 600` pour rester vivant).
fn counting_bin(dir: &Path, count_file: &Path, tail: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("fake-code-server");
    let body = format!(
        "#!/bin/sh\necho launch >> '{}'\n{tail}\n",
        count_file.display()
    );
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// Nombre de lancements du faux binaire (0 si jamais lancé).
fn launches(count_file: &Path) -> usize {
    match std::fs::read_to_string(count_file) {
        Ok(content) => content.lines().filter(|l| !l.trim().is_empty()).count(),
        Err(_) => 0,
    }
}

/// Requête sous `/vscode/` avec `Host` de la sandbox, cookie et origine
/// optionnels.
fn vscode_req(
    method: Method,
    uri: &str,
    cookie: Option<&str>,
    origin: Option<&str>,
) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(HOST, HOST_HEADER);
    if let Some(cookie) = cookie {
        builder = builder.header(COOKIE, format!("{COOKIE_NAME}={cookie}"));
    }
    if let Some(origin) = origin {
        builder = builder.header(ORIGIN, origin);
    }
    builder.body(Body::empty()).unwrap()
}

async fn body_bytes(resp: axum::response::Response) -> Vec<u8> {
    resp.into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec()
}

/// Ouvre une session navigateur par l'échange du ticket et rend la valeur du
/// cookie obtenu.
async fn open_session(state: &AppState) -> String {
    let ticket = state.tickets.issue(TicketClaims {
        subject: "system:serviceaccount:ns:owner-alice".into(),
    });
    let app = build_app(state.clone());
    let resp = app
        .oneshot(vscode_req(
            Method::GET,
            &format!("/vscode/?ticket={ticket}"),
            None,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FOUND);
    session_cookie_value(&resp)
}

/// Valeur du cookie de session dans les `Set-Cookie` d'une réponse.
fn session_cookie_value(resp: &axum::response::Response) -> String {
    let headers = resp.headers();
    for value in headers.get_all(SET_COOKIE) {
        let value = value.to_str().unwrap();
        if let Some(rest) = value.strip_prefix(&format!("{COOKIE_NAME}=")) {
            return rest.split(';').next().unwrap().to_string();
        }
    }
    panic!("aucun cookie de session dans la réponse");
}

/// Faux code-server sur une socket Unix : répond à chaque requête par la
/// cible reçue (`code-server-factice <cible>`), HTTP/1.1, une connexion par
/// requête. Reboucle si le fichier est délié — le superviseur retire les
/// sockets restantes avant chaque lancement.
fn spawn_fake_code_server(socket: PathBuf) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        loop {
            let Ok(binding) = tokio::net::UnixListener::bind(&socket) else {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                continue;
            };
            loop {
                if std::fs::metadata(&socket).is_err() {
                    break;
                }
                match tokio::time::timeout(std::time::Duration::from_millis(20), binding.accept())
                    .await
                {
                    Ok(Ok((mut stream, _peer))) => {
                        let mut reader = tokio::io::BufReader::new(&mut stream);
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                            continue;
                        }
                        let target = line.split(' ').nth(1).unwrap_or("/").to_string();
                        let body = format!("code-server-factice {target}");
                        let head =
                            format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", body.len());
                        let _ = stream.write_all(head.as_bytes()).await;
                        let _ = stream.write_all(body.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    }
                    Ok(Err(_)) => break,
                    // Timeout : revérifier que le fichier est toujours lié.
                    Err(_) => {}
                }
            }
        }
    })
}

// ── Scenarios (`mod.sdd`) ─────────────────────────────────────────────────────

// Scenario: vscode_inactif_repond_404
#[tokio::test]
async fn vscode_inactif_repond_404() {
    let dir = tempfile::tempdir().unwrap();
    let state = app_state(test_support::test_config(dir.path()));
    let ticket = state.tickets.issue(TicketClaims {
        subject: "system:serviceaccount:ns:owner-alice".into(),
    });
    let app = build_app(state.clone());

    let requests: [(Method, String); 4] = [
        (Method::GET, "/vscode".to_string()),
        (Method::GET, "/vscode/".to_string()),
        (Method::GET, format!("/vscode/?ticket={ticket}")),
        (Method::POST, "/vscode/x".to_string()),
    ];
    for (method, uri) in &requests {
        let resp = app
            .clone()
            .oneshot(vscode_req(method.clone(), uri, None, None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{method} {uri}");
        assert!(
            body_bytes(resp).await.is_empty(),
            "{method} {uri} : corps vide"
        );
    }
    assert!(
        state.tickets.redeem(&ticket).is_some(),
        "le ticket reste rachetable"
    );
}

// Scenario: vscode_sans_slash_redirige
#[tokio::test]
async fn vscode_sans_slash_redirige() {
    let dir = tempfile::tempdir().unwrap();
    // Le binaire n'est jamais lancé : la règle 2 précède tout lancement.
    let state = app_state(enabled_config(dir.path(), dir.path().join("absent")));
    let app = build_app(state);

    let resp = app
        .oneshot(vscode_req(Method::GET, "/vscode?ticket=abc", None, None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PERMANENT_REDIRECT);
    assert_eq!(
        resp.headers().get(LOCATION),
        Some(&axum::http::HeaderValue::from_static("/vscode/?ticket=abc"))
    );
}

// Scenario: ticket_valide_ouvre_une_session
#[tokio::test]
async fn ticket_valide_ouvre_une_session() {
    let dir = tempfile::tempdir().unwrap();
    let count_file = dir.path().join("count.txt");
    let bin = counting_bin(dir.path(), &count_file, "exec sleep 600");
    let state = app_state(enabled_config(dir.path(), bin));
    let ticket = state.tickets.issue(TicketClaims {
        subject: "system:serviceaccount:ns:owner-alice".into(),
    });
    let app = build_app(state);

    let resp = app
        .oneshot(vscode_req(
            Method::GET,
            &format!("/vscode/?ticket={ticket}"),
            None,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FOUND);
    assert_eq!(
        resp.headers().get(LOCATION),
        Some(&axum::http::HeaderValue::from_static("/vscode/"))
    );
    assert_eq!(
        resp.headers().get("cache-control"),
        Some(&axum::http::HeaderValue::from_static("no-store"))
    );
    assert_eq!(
        resp.headers().get(REFERRER_POLICY),
        Some(&axum::http::HeaderValue::from_static("no-referrer"))
    );
    let cookies: Vec<String> = resp
        .headers()
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok().map(str::to_string))
        .collect();
    assert!(
        cookies
            .iter()
            .any(|c| c.starts_with(&format!("{COOKIE_NAME}=")) && c.contains("HttpOnly")),
        "cookie de session posé : {cookies:?}"
    );
    assert_eq!(
        launches(&count_file),
        0,
        "aucun processus code-server n'est lancé"
    );
}

// Scenario: ticket_rejoue_est_refuse
#[tokio::test]
async fn ticket_rejoue_est_refuse() {
    let dir = tempfile::tempdir().unwrap();
    let count_file = dir.path().join("count.txt");
    let bin = counting_bin(dir.path(), &count_file, "exec sleep 600");
    let state = app_state(enabled_config(dir.path(), bin));
    let ticket = state.tickets.issue(TicketClaims {
        subject: "system:serviceaccount:ns:owner-alice".into(),
    });
    let app = build_app(state);

    let resp = app
        .clone()
        .oneshot(vscode_req(
            Method::GET,
            &format!("/vscode/?ticket={ticket}"),
            None,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FOUND);
    let cookie = session_cookie_value(&resp);

    // Le même ticket, une seconde fois, cookie valide en plus : refus.
    let resp = app
        .oneshot(vscode_req(
            Method::GET,
            &format!("/vscode/?ticket={ticket}"),
            Some(&cookie),
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert!(
        resp.headers().get_all(SET_COOKIE).into_iter().count() == 0,
        "aucun Set-Cookie sur un rachat refusé"
    );
    assert_eq!(
        body_bytes(resp).await,
        br#"{"error":"VNL-SBX-WS-002: invalid or expired ticket"}"#
    );
}

// Scenario: sans_session_401
#[tokio::test]
async fn sans_session_401() {
    let dir = tempfile::tempdir().unwrap();
    let count_file = dir.path().join("count.txt");
    let bin = counting_bin(dir.path(), &count_file, "exec sleep 600");
    let state = app_state(enabled_config(dir.path(), bin));
    let app = build_app(state);

    let token = test_support::mint_owner_token(
        test_support::TEST_OWNER,
        test_support::TEST_AUDIENCE,
        test_support::TEST_ISSUER,
        600,
    );
    let requests: Vec<Request<Body>> = vec![
        vscode_req(Method::GET, "/vscode/", None, None),
        vscode_req(Method::GET, "/vscode/", Some("valeur-inconnue"), None),
        // Le jeton d'Owner ne remplace pas la session sur ces routes.
        Request::builder()
            .method(Method::GET)
            .uri("/vscode/")
            .header(HOST, HOST_HEADER)
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap(),
    ];
    for req in requests {
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            body_bytes(resp).await,
            br#"{"error":"VNL-SBX-VSC-001: missing or expired session"}"#
        );
    }
    assert_eq!(
        launches(&count_file),
        0,
        "aucun processus code-server n'est lancé"
    );
}

// Scenario: cookie_sans_valeur_hors_de_vscode
#[tokio::test]
async fn cookie_sans_valeur_hors_de_vscode() {
    let dir = tempfile::tempdir().unwrap();
    let count_file = dir.path().join("count.txt");
    let bin = counting_bin(dir.path(), &count_file, "exec sleep 600");
    let state = app_state(enabled_config(dir.path(), bin));
    let cookie = open_session(&state).await;
    let app = build_app(state);

    // Le cookie ne donne accès à aucune route hors de `/vscode/` : sans
    // jeton d'Owner, `/mcp` et `/git/status` restent 401.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/mcp")
                .header(HOST, HOST_HEADER)
                .header(COOKIE, format!("{COOKIE_NAME}={cookie}"))
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    let resp = app
        .oneshot(vscode_req(Method::GET, "/git/status", Some(&cookie), None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

// Scenario: websocket_d_une_autre_origine_refusee
#[tokio::test]
async fn websocket_d_une_autre_origine_refuse() {
    let dir = tempfile::tempdir().unwrap();
    let count_file = dir.path().join("count.txt");
    let bin = counting_bin(dir.path(), &count_file, "exec sleep 600");
    let state = app_state(enabled_config(dir.path(), bin));
    let cookie = open_session(&state).await;
    let app = build_app(state);

    let origins: [Option<&str>; 4] = [
        Some("https://b.sandboxes.example"),
        None,
        Some("http://a.sandboxes.example"),
        Some("null"),
    ];
    for origin in origins {
        let mut builder = Request::builder()
            .method(Method::GET)
            .uri("/vscode/stable/")
            .header(HOST, HOST_HEADER)
            .header(COOKIE, format!("{COOKIE_NAME}={cookie}"))
            .header(CONNECTION, "Upgrade")
            .header(UPGRADE, "websocket");
        if let Some(origin) = origin {
            builder = builder.header(ORIGIN, origin);
        }
        let resp = app
            .clone()
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "origine {origin:?}");
        assert_eq!(
            body_bytes(resp).await,
            br#"{"error":"VNL-SBX-VSC-002: origin refused"}"#
        );
    }
    assert_eq!(
        launches(&count_file),
        0,
        "une requête rejetée ne démarre rien"
    );
}

// Scenario: mutation_d_une_autre_origine_refusee
#[tokio::test]
async fn mutation_d_une_autre_origine_refusee() {
    let dir = tempfile::tempdir().unwrap();
    let count_file = dir.path().join("count.txt");
    let bin = counting_bin(dir.path(), &count_file, "exec sleep 600");
    let state = app_state(enabled_config(dir.path(), bin));
    let cookie = open_session(&state).await;
    let app = build_app(state);

    let resp = app
        .oneshot(vscode_req(
            Method::POST,
            "/vscode/x",
            Some(&cookie),
            Some("https://b.sandboxes.example"),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        body_bytes(resp).await,
        br#"{"error":"VNL-SBX-VSC-002: origin refused"}"#
    );
}

// Scenario: origine_en_http2_sans_en_tete_host
#[tokio::test]
async fn origine_en_http2_sans_en_tete_host() {
    let dir = tempfile::tempdir().unwrap();
    let state = app_state(enabled_config(dir.path(), dir.path().join("absent")));
    let cookie = open_session(&state).await;
    let app = build_app(state);
    let _runtime = RUNTIME_LOCK.lock().await;

    // HTTP/2 : pas de `Host`, l'autorité est dans l'URI.
    let request = Request::builder()
        .method(Method::POST)
        .uri(format!("https://{HOST_HEADER}/vscode/x"))
        .header(COOKIE, format!("{COOKIE_NAME}={cookie}"))
        .header(ORIGIN, format!("https://{HOST_HEADER}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(request).await.unwrap();
    // L'origine est acceptée : on va jusqu'au lancement, qui échoue.
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
}

// Scenario: lecture_sans_origine_acceptee
#[tokio::test]
async fn lecture_sans_origine_acceptee() {
    let _runtime = RUNTIME_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let count_file = dir.path().join("count.txt");
    let bin = counting_bin(dir.path(), &count_file, "exec sleep 600");
    let state = app_state(enabled_config(dir.path(), bin));
    let cookie = open_session(&state).await;

    // `runtime_dir` fixé au pod (process.sdd) : le keeper y joue le
    // code-server factice ; le superviseur lancera le script à côté.
    let runtime_dir = std::path::Path::new("/tmp/vanyline-vscode");
    std::fs::create_dir_all(runtime_dir).unwrap();
    let _keeper = spawn_fake_code_server(runtime_dir.join("http.sock"));

    let app = build_app(state);
    let resp = app
        .oneshot(vscode_req(Method::GET, "/vscode/x", Some(&cookie), None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_bytes(resp).await, b"code-server-factice /x");
}

// Scenario: demarrage_impossible_rend_502
#[tokio::test]
async fn demarrage_impossible_rend_502() {
    let _runtime = RUNTIME_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    // Binaire inexistant : le lancement échoue, la socket n'est jamais prête.
    let state = app_state(enabled_config(
        dir.path(),
        dir.path().join("absent-code-server"),
    ));
    let cookie = open_session(&state).await;
    let app = build_app(state);

    let resp = app
        .oneshot(vscode_req(Method::GET, "/vscode/", Some(&cookie), None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        body_bytes(resp).await,
        br#"{"error":"VNL-SBX-VSC-003: code-server failed to start"}"#
    );
}
