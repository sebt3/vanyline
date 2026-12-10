//! Surface `lib` du crate `vanyline-sandbox` : le câblage HTTP du serveur principal
//! du pod de travail — table de routage axum (MCP, git, tickets WS, WS éditeur),
//! états partagés (`AppState`), atelier de push/flush `/ws/fs` (`FsFlushRequests`)
//! et le serveur d'exploitation (`/health`, `/metrics`) sur port distinct
//! (spec : `./lib.sdd`).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::assert_is_empty
    )
)]

pub mod auth;
/// Configuration de démarrage du binaire : surface CLI/env, validation d'amorçage,
/// source des clés de vérification (spec : `./config.sdd`).
pub mod config;
pub mod git;
/// État de santé du code du pod : machine `CodeHealth`, routes `/code-health/*`
/// (spec : `./health.sdd`).
pub mod health;
/// API de jobs shell durables : registre `Jobs` en mémoire, routes `/jobs*`
/// sur le routeur protégé (spec : `./jobs.sdd`).
pub mod jobs;
pub mod lsp;
pub mod lsp_client;
pub mod maint;
/// Serveur MCP HTTP de la sandbox : `POST /mcp`, JSON-RPC 2.0 sans état, dispatch
/// des tools vers `tools_impl` (spec : `./mcp.sdd`).
pub mod mcp;
pub mod telemetry;
/// Backend des 17 tools MCP de la sandbox : garde de confinement du workspace,
/// dispatchs `filesystem`/`search`/`command`/`lsp`/`edit_and_check`/`code_health`
/// (spec : `./tools_impl.sdd`, `./health.sdd`).
pub mod tools_impl;
pub mod venv;
/// VS Code dans le navigateur via code-server : routes `/vscode/` du port
/// principal, sessions, processus et relais (spec : `./vscode/mod.sdd`).
pub mod vscode;
pub mod ws;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use axum::{
    Json, Router,
    extract::{Extension, Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{any, delete, get, post},
};
use tokio::sync::{broadcast, oneshot};
use tower_http::trace::TraceLayer;

use auth::AuthState;
use config::Config;
pub use lsp::LspManager;
use ws::ticket::TicketStore;

/// État partagé de toutes les routes du serveur principal : configuration,
/// authentification, magasin de tickets WS, manager LSP et atelier de push
/// `/ws/fs` (spec `./lib.sdd`, `@AppState`).
#[derive(Clone)]
pub struct AppState {
    /// Configuration validée du serveur (CLI/env), partagée par toutes les routes.
    pub config: Arc<Config>,
    /// État d'authentification du jeton d'Owner (JWKS, identité de l'Owner).
    pub auth: Arc<AuthState>,
    /// Magasin partagé des tickets WS à usage unique (émis par `POST /ws/ticket`).
    pub tickets: TicketStore,
    /// Processus LSP par toolchain (spawn paresseux, sessions partagées).
    pub lsp: Arc<LspManager>,
    /// Canal de push des sessions `/ws/fs` (tâche 08b) : frames JSON toutes
    /// prêtes (ex: `{"event":"file-changed","path":…}`) diffusées à chaque
    /// client WS abonné. L'émetteur d'événements est `edit_and_check` (08d) ;
    /// ici seul le canal existe.
    pub fs_events: tokio::sync::broadcast::Sender<String>,
    /// Requêtes « flush cet URI » aller-retour (tâche 08c, arbitrage R1 sq3,
    /// cas B de `edit_and_check`) : broadcast `flush-request` sur le canal
    /// ci-dessus, puis attente bornée de l'`flush-ack` qui revient par la WS.
    /// Consommatrice : `edit_and_check` (08d), via
    /// [`FsFlushRequests::request_flush`].
    pub fs_flush: Arc<FsFlushRequests>,
    /// État partagé de la santé du code du pod (spéc `./health.sdd`) : machine
    /// d'état calculée en tâche de fond, lue par `GET /code-health` et (lot H2)
    /// l'outil MCP `code_health`. Décision SOLDÉ 2026-10-09 : champ `Arc` dans
    /// `AppState`, pas de registre statique.
    pub health: Arc<health::CodeHealth>,
    /// Registre en mémoire des jobs shell durables (spec `./jobs.sdd`) : même
    /// forme que `health` (décision 2026-10-10), champ `Arc` partagé par les
    /// routes `/jobs*` du port principal protégé.
    pub jobs: Arc<jobs::Jobs>,
    /// État du module VS Code (spec `./vscode/mod.sdd`) : magasin de sessions
    /// navigateur et, si l'option est active, superviseur de code-server.
    /// Tenu derrière un `Arc` — les routes `/vscode*` le consomment via
    /// `@vscode::handle_vscode`.
    pub vscode: Arc<vscode::VsCode>,
}

/// Capacité du canal `fs_events` (frames de push /ws/fs, tâche 08b).
pub const FS_EVENTS_CAPACITY: usize = 64;

/// Crée le canal `fs_events` d'un `AppState` : le `Sender` seul, capacité
/// [`FS_EVENTS_CAPACITY`]. Helper unique pour que la capacité ne se
/// retrouve pas dupliquée dans les vingt constructeurs d'`AppState`
/// (main + tests http + intégrations). Les sessions `/ws/fs` s'abonnent
/// via `subscribe` après leur upgrade WS.
#[must_use]
pub fn fs_events_channel() -> tokio::sync::broadcast::Sender<String> {
    tokio::sync::broadcast::channel::<String>(FS_EVENTS_CAPACITY).0
}

/// Timeout de référence de l'aller-retour flush/ack (tâche 08c) : la WS est
/// locale (ingress sandbox aller-retour en ms, canal 08b), 2 s est déjà une
/// marge énorme ; le repli sur la fenêtre de debounce en cas de timeout est
/// sain, inutile d'attendre plus longtemps avant d'écrire.
pub const FS_FLUSH_TIMEOUT_SECS: u64 = 2;

/// Atelier du duo push `/ws/fs` d'un `AppState` : le canal `fs_events` et le
/// [`FsFlushRequests`] branché dessus (tâche 08c). Les frames `flush-request`
/// voyagent sur le MÊME canal que celui que les sessions `/ws/fs` relayent —
/// d'où ce helper unique plutôt que deux constructions séparées : les deux
/// champs doivent partager le canal, et le motif reste unique dans les vingt
/// constructeurs d'`AppState` (même esprit que [`fs_events_channel`]).
#[must_use]
pub fn fs_push_channels() -> (broadcast::Sender<String>, Arc<FsFlushRequests>) {
    let tx = fs_events_channel();
    (tx.clone(), Arc::new(FsFlushRequests::new(tx)))
}

/// Requêtes « flush cet URI » émises vers le(s) frontend(s) (design R1 sq3,
/// cas B de `edit_and_check` — tâche 08d consommatrice).
pub struct FsFlushRequests {
    next_id: AtomicU64,
    tx: broadcast::Sender<String>, // clone de fs_events
    waiters: Mutex<HashMap<u64, oneshot::Sender<()>>>,
}

impl FsFlushRequests {
    /// Construit l'atelier en le branchant sur le canal `fs_events` fourni
    /// (le `Sender` est cloné : les frames `flush-request` voyagent sur le
    /// MÊME canal que celui relayé par les sessions `/ws/fs`).
    #[must_use]
    pub fn new(tx: broadcast::Sender<String>) -> Self {
        Self {
            // Ids à partir de 1 : l'id 0 est falsy en JS — un abonné un peu
            // lâche (`if (event.id)`) le jetterait ; le client symétrique
            // (`SandboxFsClient.nextId`) démarre aussi à 1.
            next_id: AtomicU64::new(1),
            tx,
            waiters: Mutex::new(HashMap::new()),
        }
    }

    /// Garde d'accès aux waiters : une lock empoisonnée (panic survenu dans
    /// une section qui ne fait qu'insérer/retirer des entrées) garde une map
    /// intacte — on récupère l'intérieur plutôt que de propager (le crate
    /// interdit `unwrap` hors tests).
    fn waiters(&self) -> std::sync::MutexGuard<'_, HashMap<u64, oneshot::Sender<()>>> {
        self.waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Broadcast `{"event":"flush-request","id":N,"path":<relatif>}` puis
    /// attend l'ack, borné à `timeout`. `true` = ack reçu (le frontend a flush
    /// et acquitté APRÈS son write — ordre FIFO de la queue client). `false` =
    /// timeout (frontend absent/déconnecté/lent) : l'appelant (08d) retombe
    /// sur la fenêtre de debounce et le mentionne dans le rapport.
    /// Le waiter est retiré de la map à l'acquit ET au timeout (pas de fuite).
    pub async fn request_flush(&self, path: &str, timeout: Duration) -> bool {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let frame = serde_json::json!({
            "event": "flush-request",
            "id": id,
            "path": path,
        })
        .to_string();

        let (ack_tx, ack_rx) = oneshot::channel::<()>();
        // Le waiter est inséré AVANT le broadcast (course classique : un
        // client rapide peut acquitter avant que ce code atteigne l'await
        // ci-dessous — si le waiter n'est pas déjà en place, `handle_ack` ne
        // trouve personne et le flush attendrait un ack déjà consommé). La
        // lock est rendue immédiatement : jamais tenue à travers l'await.
        self.waiters().insert(id, ack_tx);
        // Zéro abonné (aucune session `/ws/fs` ouverte) : la frame ne va
        // nulle part et aucun ack ne viendra jamais — cas traité par le
        // chemin timeout ci-dessous, rien de spécial à en faire.
        let _ = self.tx.send(frame);

        if let Ok(Ok(())) = tokio::time::timeout(timeout, ack_rx).await {
            // Ack reçu : `handle_ack` a déjà retiré le waiter de la map.
            true
        } else {
            // Timeout, ou sender déposé sans valeur (cas défensif — le
            // retireur est `handle_ack`) : nettoyage ici, pas de fuite.
            self.waiters().remove(&id);
            false
        }
    }

    /// Appelé par la branche `flush-ack` : résout le waiter (premier ack
    /// gagne ; id inconnu ou déjà résolu → rien).
    pub fn handle_ack(&self, id: u64) {
        // Multi-onglets : le broadcast touche toutes les `fs_session`,
        // chacune acquitte ; le `remove` rend le premier ack gagnant, les
        // suivants trouvent une map sans l'id → no-op.
        if let Some(ack_tx) = self.waiters().remove(&id) {
            // Le récepteur peut être parti (timeout passé) : échec de send
            // silencieux, le repli est déjà pris par l'appelant.
            let _ = ack_tx.send(());
        }
    }

    #[cfg(test)]
    pub(crate) fn waiter_count(&self) -> usize {
        self.waiters().len()
    }
}

/// Construit le routeur principal du port d'écoute (`listen`) : routes
/// protégées par le jeton d'Owner et upgrades WS par ticket, plus les routes
/// `/vscode*` (garde propre à `./vscode/mod.sdd` : ticket puis cookie de
/// session, jamais le jeton d'Owner). AUCUNE autre route publique :
/// `/health` et `/metrics` vivent sur le port d'exploitation
/// ([`build_ops_app`], [`spawn_ops_server`]), jamais ici (spec `./lib.sdd`).
pub fn build_app(state: AppState) -> Router {
    // Tâche de fond de la santé du code (spec `./health.sdd`) : premier calcul
    // dès que le worktree existe, sans bloquer le démarrage ni les sondes.
    // Idempotent : plusieurs `build_app` sur le même `CodeHealth` ne lancent
    // qu'un seul cycle.
    state.health.spawn_background();
    let protected = Router::new()
        .route("/mcp", post(mcp::handle))
        .route("/code-health", get(health::handle_get))
        .route("/code-health/refresh", post(health::handle_refresh))
        .route("/git/status", get(git::handle_status))
        .route("/git/unpushed", get(git::handle_unpushed))
        .route("/git/diff", get(git::handle_diff))
        .route("/git/stage", post(git::handle_stage))
        .route("/git/unstage", post(git::handle_unstage))
        .route("/git/commit", post(git::handle_commit))
        .route("/git/branches", get(git::handle_branches))
        .route("/git/branches", post(git::handle_create_branch))
        .route("/git/checkout", post(git::handle_checkout))
        .route("/git/branches/{name}", delete(git::handle_delete_branch))
        .route("/git/push", post(git::handle_push))
        .route("/git/log", get(git::handle_log))
        .route("/git/ssh-key", get(git::handle_ssh_key_status))
        .route("/git/ssh-key", post(git::handle_ssh_key_create))
        .route("/git/merge", post(git::handle_merge))
        .route("/git/merge/abort", post(git::handle_merge_abort))
        .route("/jobs", post(jobs::handle_create))
        .route("/jobs", delete(jobs::handle_cancel_prefix))
        .route(
            "/jobs/{job_id}",
            get(jobs::handle_get).delete(jobs::handle_cancel),
        )
        .route("/jobs/{job_id}/logs", get(jobs::handle_logs))
        .route("/ws/ticket", post(handle_ws_ticket))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_auth,
        ));

    let ws = Router::new()
        .route(
            "/ws/fs",
            get(crate::ws::fs::handle_ws_fs).layer(middleware::from_fn_with_state(
                state.clone(),
                crate::ws::ticket::ws_auth_middleware,
            )),
        )
        .route(
            "/ws/terminal",
            get(crate::ws::terminal::handle_ws_terminal).layer(middleware::from_fn_with_state(
                state.clone(),
                crate::ws::ticket::ws_auth_middleware,
            )),
        )
        .route(
            "/ws/lsp/{toolchain}",
            get(crate::ws::lsp::handle_ws_lsp).layer(middleware::from_fn_with_state(
                state.clone(),
                crate::ws::ticket::ws_auth_middleware,
            )),
        );

    // VS Code (spec `./vscode/mod.sdd`) : toutes méthodes, ni
    // @require_auth ni garde WS — la garde (ticket puis cookie de session,
    // contrôle d'origine) vit dans @vscode::handle_vscode ; les routes
    // rendent 404 quand l'option est inactive.
    let vscode_routes = Router::new()
        .route("/vscode", any(vscode::handle_vscode))
        .route("/vscode/", any(vscode::handle_vscode))
        .route("/vscode/{*path}", any(vscode::handle_vscode));

    Router::new()
        .merge(protected)
        .merge(ws)
        .merge(vscode_routes)
        .layer(middleware::from_fn(track_metrics))
        // Le @TraceLayer ne doit JAMAIS journaliser la valeur du paramètre
        // de query `ticket` (spec `./lib.sdd`, `Must`) : le span et l'event
        // « incoming request » portent l'URI scrubée (valeur masquée
        // `ticket=***`), méthode et version inchangées, niveau INFO.
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(scrubbed_request_span)
                .on_request(scrubbed_on_request),
        )
        .with_state(state)
}

/// Span du `@TraceLayer` portant l'URI scrubée — même forme que le span par
/// défaut (`request`, `method`/`uri`/`version`, niveau INFO) mais avec la
/// valeur du paramètre `ticket` masquée (spec `./lib.sdd`, `Must`).
fn scrubbed_request_span<B>(req: &axum::http::Request<B>) -> tracing::Span {
    let uri = req.uri().to_string();
    let uri = scrub_ticket_uri(&uri);
    tracing::info_span!(
        "request",
        method = %req.method(),
        uri = %uri,
        version = ?req.version(),
    )
}

/// Masque la valeur du paramètre de query `ticket` dans une URI (spec
/// `./lib.sdd`, `Must` : le `@TraceLayer` ne doit JAMAIS journaliser un
/// ticket — un ticket loggé reste rejouable jusqu'à 30 s, cf.
/// `./ws/ticket.sdd`). Découpage brut de la query sur `&`, clé retenue
/// avant le PREMIER `=`, sans percent-décodage (mêmes règles que
/// l'extraction côté `./ws/ticket.rs`) ; toutes les occurrences de la clé
/// exacte `ticket` sont masquées en `ticket=***`, les autres paramètres et
/// le chemin restent byte-exacts. Rend [`std::borrow::Cow::Borrowed`]
/// quand il n'y a rien à masquer.
#[must_use]
pub(crate) fn scrub_ticket_uri(uri: &str) -> std::borrow::Cow<'_, str> {
    let Some((path, query)) = uri.split_once('?') else {
        return std::borrow::Cow::Borrowed(uri);
    };
    if !query
        .split('&')
        .any(|p| p.split('=').next() == Some("ticket"))
    {
        return std::borrow::Cow::Borrowed(uri);
    }
    let scrubbed: Vec<&str> = query
        .split('&')
        .map(|p| {
            if p.split('=').next() == Some("ticket") {
                "ticket=***"
            } else {
                p
            }
        })
        .collect();
    std::borrow::Cow::Owned(format!("{path}?{}", scrubbed.join("&")))
}

/// Event « requête entrante » du `@TraceLayer`, sur l'URI scrubée (spec
/// `./lib.sdd`, `Must`). Remplace l'event par défaut (`DefaultOnRequest`,
/// niveau DEBUG, sans URI) par un event INFO `méthode + URI scrubée`.
fn scrubbed_on_request<B>(req: &axum::http::Request<B>, span: &tracing::Span) {
    let uri = req.uri().to_string();
    let uri = scrub_ticket_uri(&uri);
    tracing::info!(
        parent: span,
        method = %req.method(),
        uri = %uri,
        "incoming request"
    );
}

/// Construit le routeur d'exploitation nu : exactement `GET /health` et
/// `GET /metrics`, sans état, sans `TraceLayer`, sans `track_metrics`, sans
/// AUCUNE authentification (spec `./lib.sdd`, `@build_ops_app`). Le port
/// d'exploitation n'est jamais publié (ni Service ni Ingress) ; seuls kubelet
/// (sondes) et la supervision y accèdent.
pub fn build_ops_app() -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/metrics", get(metrics_handler))
}

/// Handler for `POST /ws/ticket` — issues a short-lived, single-use ticket
/// for WebSocket upgrade authentication.
async fn handle_ws_ticket(
    State(state): State<AppState>,
    Extension(auth): Extension<auth::AuthInfo>,
) -> impl IntoResponse {
    use ws::ticket::{TICKET_TTL_SECS, TicketClaims};

    let store = &state.tickets;
    let ticket = store.issue(TicketClaims {
        subject: auth.subject,
    });
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "ticket": ticket,
            "expires_in_secs": TICKET_TTL_SECS,
        })),
    )
}

/// Lie `addr` AVANT de rendre la main puis sert le routeur d'exploitation
/// ([`build_ops_app`] : `/health`, `/metrics`) dans une tâche détachée.
/// L'échec de bind est PROPAGÉ (`io::Result`, jamais avalé) : les sondes de
/// santé en dépendent, un pod sans port d'exploitation ne doit jamais démarrer
/// à moitié (spec `./lib.sdd` ; `./main.rs` : fatal, exit 1). Une erreur
/// d'`axum::serve` en service est loggée `warn` dans la tâche détachée.
///
/// # Errors
///
/// `Err` (kind `AddrInUse` typiquement) si le bind sur `addr` échoue —
/// l'échec est propagé, jamais avalé (fatal pour `./main.rs`).
pub async fn spawn_ops_server(addr: std::net::SocketAddr) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!("ops server listening on {addr}");
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, build_ops_app()).await {
            tracing::warn!("ops server error: {e}");
        }
    });
    Ok(())
}

// ── Handlers ──────────────────────────────────────────────────────────────────

/// `GET /health` : `200` + `{"status":"ok"}`, sans auth ni état, sur le seul
/// port d'exploitation ([`build_ops_app`]).
async fn health() -> axum::Json<serde_json::Value> {
    axum::Json(serde_json::json!({ "status": "ok" }))
}

async fn metrics_handler() -> impl IntoResponse {
    match telemetry::render_metrics() {
        Some(body) => (
            StatusCode::OK,
            [("content-type", "text/plain; version=0.0.4; charset=utf-8")],
            body,
        )
            .into_response(),
        None => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

// ── Metrics middleware ────────────────────────────────────────────────────────

async fn track_metrics(req: Request, next: Next) -> Response {
    let method = req.method().to_string();
    // VS Code sert des centaines de fichiers sous `/vscode/` : le label
    // `path` est normalisé sur `/vscode` pour `/vscode` et tout chemin sous
    // `/vscode/` (spec `./lib.sdd`, Must + Scenario
    // metriques_vscode_sur_un_seul_chemin). Pour les autres routes le chemin
    // est utilisé tel quel ; quand des routes à paramètre seront ajoutées,
    // normaliser sur le gabarit de route.
    // Valeur possessive : `req` est moved dans `next.run` juste après.
    let raw_path = req.uri().path();
    let path: String = if raw_path == "/vscode" || raw_path.starts_with("/vscode/") {
        "/vscode".to_string()
    } else {
        raw_path.to_string()
    };
    let start = Instant::now();

    let response = next.run(req).await;

    let status = response.status().as_u16().to_string();
    let duration = start.elapsed().as_secs_f64();

    metrics::counter!("http_requests_total",
        "method" => method.clone(),
        "path"   => path.clone(),
        "status" => status
    )
    .increment(1);

    metrics::histogram!("http_request_duration_seconds",
        "method" => method,
        "path"   => path
    )
    .record(duration);

    response
}

#[cfg(test)]
mod tests {
    use super::scrub_ticket_uri;

    #[test]
    fn scrub_ticket_masque_la_valeur() {
        assert_eq!(
            scrub_ticket_uri("/ws/fs?ticket=abc123"),
            "/ws/fs?ticket=***"
        );
    }

    #[test]
    fn scrub_ticket_laisse_l_uri_sans_query_intacte() {
        assert_eq!(scrub_ticket_uri("/ws/fs"), "/ws/fs");
    }

    #[test]
    fn scrub_ticket_laisse_les_uris_sans_ticket_intactes() {
        assert_eq!(scrub_ticket_uri("/ws/fs?other=val1"), "/ws/fs?other=val1");
        assert_eq!(scrub_ticket_uri("/mcp?a=1&b=2"), "/mcp?a=1&b=2");
        // Query vide (URI finissant par « ? ») : rien à masquer, intact.
        assert_eq!(scrub_ticket_uri("/ws/fs?"), "/ws/fs?");
    }

    #[test]
    fn scrub_ticket_vide_masque_quand_meme() {
        assert_eq!(scrub_ticket_uri("/ws/fs?ticket="), "/ws/fs?ticket=***");
    }

    #[test]
    fn scrub_ticket_sans_signe_equal_masque() {
        assert_eq!(scrub_ticket_uri("/ws/fs?ticket"), "/ws/fs?ticket=***");
    }

    #[test]
    fn scrub_ticket_parametres_autres_intacts() {
        assert_eq!(
            scrub_ticket_uri("/ws/fs?a=1&ticket=xyz&b=2"),
            "/ws/fs?a=1&ticket=***&b=2"
        );
    }

    #[test]
    fn scrub_ticket_duplique_tous_masques() {
        assert_eq!(
            scrub_ticket_uri("/ws/fs?ticket=abc&ticket=def"),
            "/ws/fs?ticket=***&ticket=***"
        );
    }

    #[test]
    fn scrub_ticket_ne_decode_pas_le_percent_encoding() {
        // « %3F » (%26, %3D) dans les AUTRES paramètres restent intacts :
        // découpage brut sur « & »/« = », sans percent-décodage (mêmes
        // règles que l'extraction côté ./ws/ticket.rs).
        assert_eq!(
            scrub_ticket_uri("/ws/fs?q=a%3Fb%26c%3Dd&ticket=x"),
            "/ws/fs?q=a%3Fb%26c%3Dd&ticket=***"
        );
        // Clé percent-encodée : pas la clé exacte « ticket », non masquée
        // (elle n'authentifie pas non plus — même règle côté garde).
        assert_eq!(scrub_ticket_uri("/ws/fs?tick%65t=x"), "/ws/fs?tick%65t=x");
    }

    #[test]
    fn scrub_ticket_ancre_et_valeurs_avec_equal() {
        // La valeur peut contenir des « = » : seule la PREMIÈRE paire clé/
        // valeur compte, le reste de la valeur est masqué avec elle.
        assert_eq!(
            scrub_ticket_uri("/ws/fs?ticket=a=b=c&z=9"),
            "/ws/fs?ticket=***&z=9"
        );
    }

    // ── Tests par Scenario (titres de `lib.sdd`) ───────────────────────────────

    use super::{FS_EVENTS_CAPACITY, FsFlushRequests, fs_events_channel};
    use std::time::Duration;
    use tokio::sync::broadcast::error::TryRecvError;

    // Scenario: routes_git_sans_auth_retourne_401
    #[tokio::test]
    async fn routes_git_sans_auth_retourne_401() {
        use axum::body::Body;
        use axum::http::{Method, Request, StatusCode};
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        let config = std::sync::Arc::new(crate::auth::test_support::test_config(dir.path()));
        let auth = std::sync::Arc::new(crate::auth::test_support::auth_state(config.clone()));
        let (fs_events, fs_flush) = super::fs_push_channels();
        let state = super::AppState {
            vscode: std::sync::Arc::new(crate::vscode::VsCode::new(&config)),
            health: crate::health::CodeHealth::new(config.clone()),
            jobs: std::sync::Arc::new(crate::jobs::Jobs::new(std::sync::Arc::clone(&config))),
            config,
            auth,
            tickets: crate::ws::ticket::TicketStore::new(),
            lsp: std::sync::Arc::new(crate::lsp::LspManager::default()),
            fs_events,
            fs_flush,
        };
        let routes = [
            (Method::GET, "/git/status"),
            (Method::POST, "/git/commit"),
            (Method::DELETE, "/git/branches/x"),
            (Method::GET, "/git/branches"),
            (Method::GET, "/git/log"),
        ];
        for (method, uri) in routes {
            let app = super::build_app(state.clone());
            let req = Request::builder()
                .method(method.clone())
                .uri(uri)
                .body(Body::empty())
                .unwrap();
            let resp = app.oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{method} {uri}");
        }
    }

    // Scenario: flush_sans_abonne_rend_faux_au_timeout
    #[tokio::test]
    async fn flush_sans_abonne_rend_faux_au_timeout() {
        let flush = FsFlushRequests::new(fs_events_channel());
        let ok = flush
            .request_flush("src/a.rs", Duration::from_millis(10))
            .await;
        assert!(!ok);
        assert_eq!(flush.waiter_count(), 0);
    }

    // Scenario: ids_de_flush_uniques_et_monotoniques_depuis_un
    #[tokio::test]
    async fn ids_de_flush_uniques_et_monotoniques_depuis_un() {
        let tx = fs_events_channel();
        let mut rx = tx.subscribe();
        let flush = FsFlushRequests::new(tx);
        for _ in 0..3 {
            assert!(!flush.request_flush("f", Duration::from_millis(5)).await);
        }
        let mut ids = Vec::new();
        for _ in 0..3 {
            let frame = rx.recv().await.unwrap();
            let v: serde_json::Value = serde_json::from_str(&frame).unwrap();
            assert_eq!(v["event"], "flush-request");
            ids.push(v["id"].as_u64().unwrap());
        }
        assert_eq!(ids, vec![1, 2, 3]);
    }

    // Scenario: canal_fs_events_capacite_soixante_quatre
    #[test]
    fn canal_fs_events_capacite_soixante_quatre() {
        assert_eq!(FS_EVENTS_CAPACITY, 64);
        let tx = fs_events_channel();
        let mut rx = tx.subscribe();
        for i in 0..65 {
            let _ = tx.send(format!("frame-{i}"));
        }
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Lagged(_))));
    }

    // Scenario: metriques_vscode_sur_un_seul_chemin
    #[tokio::test]
    async fn metriques_vscode_sur_un_seul_chemin() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;

        // Recorder Prometheus installé une fois par process de test.
        static PROMETHEUS_INIT: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        PROMETHEUS_INIT.get_or_init(|| {
            crate::telemetry::init_prometheus().expect("Prometheus recorder init failed in tests");
        });

        let dir = tempfile::tempdir().unwrap();
        let config = std::sync::Arc::new(crate::auth::test_support::test_config(dir.path()));
        let auth = std::sync::Arc::new(crate::auth::test_support::auth_state(config.clone()));
        let (fs_events, fs_flush) = super::fs_push_channels();
        let state = super::AppState {
            // VS Code inactif : les routes répondent 404, mais
            // @track_metrics enveloppe tout le router fusionné.
            vscode: std::sync::Arc::new(crate::vscode::VsCode::new(&config)),
            health: crate::health::CodeHealth::new(config.clone()),
            jobs: std::sync::Arc::new(crate::jobs::Jobs::new(std::sync::Arc::clone(&config))),
            config,
            auth,
            tickets: crate::ws::ticket::TicketStore::new(),
            lsp: std::sync::Arc::new(crate::lsp::LspManager::default()),
            fs_events,
            fs_flush,
        };
        let app = super::build_app(state);
        for uri in ["/vscode/static/a-unique.js", "/vscode/static/b-unique.js"] {
            let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{uri}");
        }

        let body = crate::telemetry::render_metrics().expect("recorder installé");
        assert!(
            body.contains("path=\"/vscode\""),
            "le label path est normalisé sur /vscode :\n{body}"
        );
        assert!(
            !body.contains("a-unique.js"),
            "chemin brut dans les métriques :\n{body}"
        );
        assert!(
            !body.contains("b-unique.js"),
            "chemin brut dans les métriques :\n{body}"
        );
    }
}
