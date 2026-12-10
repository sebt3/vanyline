//! VS Code dans la sandbox : routes `/vscode/` du port principal
//! (spec : `./mod.sdd`). Sous-modules : sessions navigateur
//! (`./session.sdd`), processus code-server (`./process.sdd`), relais
//! HTTP/WebSocket (`./proxy.sdd`).

mod process;
mod proxy;
mod session;

use std::path::PathBuf;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{
    HeaderMap, HeaderValue, Method, StatusCode,
    header::{HOST, LOCATION, ORIGIN, SET_COOKIE, UPGRADE},
};
use axum::response::{IntoResponse, Response};

use crate::AppState;
use crate::config::Config;

use process::{Supervisor, VsCodeSettings};
use session::{SessionStore, session_from_headers, set_cookie_value};

/// Répertoire des sockets locales au pod (spec `./process.sdd` :
/// `runtime_dir` en production) : le chemin d'une socket Unix est limité à
/// 108 octets et le home est un volume réseau.
const RUNTIME_DIR: &str = "/tmp/vanyline-vscode";

/// Attente maximale de la première connexion à `http.sock` (spec
/// `./process.sdd` : `start_timeout` en production).
const START_TIMEOUT: Duration = Duration::from_secs(60);

/// État du module : le magasin de sessions navigateur et, si l'option est
/// active, le superviseur de code-server (spec `./mod.sdd`, `@VsCode`).
/// Tenu dans [`AppState`] derrière un `Arc`.
pub struct VsCode {
    /// Vrai si et seulement si [`Config::vscode_bin`] est posé.
    enabled: bool,
    /// Magasin de sessions navigateur en mémoire (`./session.sdd`).
    sessions: SessionStore,
    /// Superviseur d'une seule instance de code-server par pod
    /// (`./process.sdd`) — absent quand l'option est inactive.
    supervisor: Option<Supervisor>,
}

impl VsCode {
    /// Construit l'état du module. L'option est active si et seulement si
    /// [`Config::vscode_bin`] est posé ; dans ce cas le superviseur de
    /// code-server est construit, sans rien lancer ni toucher au disque
    /// (premier lancement à la première requête authentifiée). La racine du
    /// workspace ouverte par code-server est `sandbox_root` (config.sdd :
    /// racine de confinement fs/git/PTY).
    #[must_use]
    pub fn new(config: &Config) -> Self {
        let supervisor = match (&config.vscode_bin, &config.vscode_state_dir) {
            (Some(bin), Some(state_dir)) => Some(Supervisor::new(VsCodeSettings {
                bin: bin.clone(),
                state_dir: state_dir.clone(),
                shared_dir: config.vscode_shared_dir.clone(),
                workspace: config.sandbox_root.clone(),
                runtime_dir: PathBuf::from(RUNTIME_DIR),
                start_timeout: START_TIMEOUT,
            })),
            // `Config::validate` refuse `vscode_bin` sans
            // `vscode_state_dir` (config.sdd) : ce couplage ne peut casser
            // que hors amorçage — pas de superviseur, et les routes rendent
            // alors `502` (règle 6 de `./mod.sdd`).
            _ => None,
        };
        Self {
            enabled: config.vscode_bin.is_some(),
            sessions: SessionStore::new(),
            supervisor,
        }
    }

    /// Vrai si et seulement si [`Config::vscode_bin`] est posé (spec
    /// `./mod.sdd`, `@VsCode::enabled`).
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.enabled
    }
}

/// Rejets des routes `/vscode/`, rendus en JSON
/// `{"error": "<identifiant>: <message>"}` (spec `./mod.sdd`,
/// `@VsCodeError`).
#[derive(Debug, thiserror::Error)]
pub enum VsCodeError {
    /// `VNL-SBX-VSC-001` — cookie de session absent, inconnu ou expiré
    /// (`401`).
    #[error("VNL-SBX-VSC-001: missing or expired session")]
    NoSession,
    /// `VNL-SBX-VSC-002` — origine d'une autre sandbox (`403`).
    #[error("VNL-SBX-VSC-002: origin refused")]
    OriginRefused,
    /// `VNL-SBX-VSC-003` — code-server impossible à démarrer (`502`).
    #[error("VNL-SBX-VSC-003: code-server failed to start")]
    StartFailed,
    /// `VNL-SBX-VSC-004` — code-server injoignable (`502`).
    #[error("VNL-SBX-VSC-004: code-server unreachable")]
    Unreachable,
}

impl VsCodeError {
    /// Statut HTTP du rejet (spec `./mod.sdd`, `@VsCodeError`).
    fn status(&self) -> StatusCode {
        match self {
            Self::NoSession => StatusCode::UNAUTHORIZED,
            Self::OriginRefused => StatusCode::FORBIDDEN,
            Self::StartFailed | Self::Unreachable => StatusCode::BAD_GATEWAY,
        }
    }
}

impl IntoResponse for VsCodeError {
    fn into_response(self) -> Response {
        let status = self.status();
        let body = axum::Json(serde_json::json!({ "error": self.to_string() }));
        (status, body).into_response()
    }
}

/// Handler unique de toutes les méthodes sur `/vscode`, `/vscode/` et
/// `/vscode/{*path}` (spec `./mod.sdd`, `@handle_vscode`). Les règles sont
/// traitées dans l'ordre du contrat, la première qui s'applique l'emporte :
///
/// 1. option inactive → `404` sans corps ;
/// 2. chemin exactement `/vscode` → `308` vers `/vscode/`, query conservée ;
/// 3. `GET /vscode/` avec un paramètre `ticket` → échange du ticket ;
/// 4. session absente, inconnue ou expirée → `401` `VNL-SBX-VSC-001` ;
/// 5. contrôle d'origine refusé → `403` `VNL-SBX-VSC-002` ;
/// 6. code-server impossible à démarrer → `502` `VNL-SBX-VSC-003` ;
/// 7. relais ; son échec → `502` `VNL-SBX-VSC-004`.
///
/// La session et l'origine sont évaluées AVANT tout lancement de
/// processus : une requête rejetée ne démarre rien.
pub async fn handle_vscode(State(state): State<AppState>, mut req: Request<Body>) -> Response {
    let vscode = &state.vscode;

    // Règle 1 : option inactive — 404 sans corps, quels que soit la méthode,
    // le chemin, le ticket et le cookie.
    if !vscode.enabled() {
        return StatusCode::NOT_FOUND.into_response();
    }

    // HTTP/2 n'a pas d'en-tête `Host` : l'autorité de l'URI en tient lieu,
    // pour le contrôle d'origine comme pour code-server.
    if !req.headers().contains_key(HOST)
        && let Some(authority) = req.uri().authority()
        && let Ok(host) = HeaderValue::from_str(authority.as_str())
    {
        req.headers_mut().insert(HOST, host);
    }

    let path = req.uri().path();

    // Règle 2 : `/vscode` sans le slash final — 308 vers `/vscode/`, query
    // conservée telle quelle (octet pour octet).
    if path == "/vscode" {
        let target = match req.uri().query() {
            Some(query) => format!("/vscode/?{query}"),
            None => "/vscode/".to_string(),
        };
        let mut headers = HeaderMap::new();
        if let Ok(value) = HeaderValue::from_str(&target) {
            headers.insert(LOCATION, value);
        }
        return (StatusCode::PERMANENT_REDIRECT, headers).into_response();
    }

    // Règle 3 : échange du ticket à usage unique — uniquement sur `GET` de
    // exactement `/vscode/` portant un paramètre `ticket`.
    if path == "/vscode/"
        && *req.method() == Method::GET
        && let Some(ticket) = ticket_from_query(req.uri())
    {
        return exchange_ticket(&state, &ticket);
    }

    // Règle 4 : cookie de session absent, inconnu ou expiré — avant tout
    // lancement de processus. `touch` repousse l'expiration d'inactivité.
    let Some(value) = session_from_headers(req.headers()) else {
        return VsCodeError::NoSession.into_response();
    };
    if !vscode.sessions.touch(value) {
        return VsCodeError::NoSession.into_response();
    }

    // Règle 5 : contrôle d'origine pour l'upgrade WebSocket et toute méthode
    // qui modifie un état — là aussi avant tout lancement.
    if needs_origin_check(req.method(), req.headers()) && !origin_allowed(req.headers()) {
        return VsCodeError::OriginRefused.into_response();
    }

    // Règle 6 : code-server lancé à la demande, une seule instance par pod.
    let Some(supervisor) = vscode.supervisor.as_ref() else {
        // `Config::validate` refuse ce couplage (config.sdd) : hors amorçage
        // seulement — rien à lancer.
        tracing::warn!(
            target: "vanyline_sandbox::vscode",
            "code-server supervisor absent — config incomplète"
        );
        return VsCodeError::StartFailed.into_response();
    };
    let socket = match supervisor.ensure_running().await {
        Ok(socket) => socket,
        Err(err) => {
            tracing::warn!(
                target: "vanyline_sandbox::vscode",
                error = %err,
                "code-server a échoué au démarrage"
            );
            return VsCodeError::StartFailed.into_response();
        }
    };

    // Règle 7 : relais HTTP/WebSocket vers la socket Unix.
    match proxy::relay(&socket, req).await {
        Ok(response) => response,
        Err(err) => {
            tracing::warn!(
                target: "vanyline_sandbox::vscode",
                error = %err,
                "code-server injoignable"
            );
            VsCodeError::Unreachable.into_response()
        }
    }
}

/// Échange du ticket (spec `./mod.sdd`, `Must`) : rachat par le MÊME
/// [`crate::ws::ticket::TicketStore`] que les WebSocket de l'éditeur.
/// Rachat réussi : ouvre une session navigateur et répond `302` vers
/// `/vscode/` avec le cookie de `./session.sdd`, `Cache-Control: no-store`
/// et `Referrer-Policy: no-referrer`. Rachat refusé : `401` avec
/// l'enveloppe `VNL-SBX-WS-002`, sans `Set-Cookie`, même si la requête
/// porte un cookie valide. Le ticket et le cookie ne sont jamais
/// journalisés.
fn exchange_ticket(state: &AppState, ticket: &str) -> Response {
    match state.tickets.redeem(ticket) {
        Some(_claims) => {
            let value = state.vscode.sessions.open();
            tracing::debug!(target: "vanyline_sandbox::vscode", "session navigateur ouverte");
            let mut headers = HeaderMap::new();
            headers.insert(LOCATION, HeaderValue::from_static("/vscode/"));
            if let Ok(value) = HeaderValue::from_str(&set_cookie_value(&value)) {
                headers.insert(SET_COOKIE, value);
            }
            headers.insert(
                axum::http::header::CACHE_CONTROL,
                HeaderValue::from_static("no-store"),
            );
            headers.insert(
                axum::http::header::REFERRER_POLICY,
                HeaderValue::from_static("no-referrer"),
            );
            (StatusCode::FOUND, headers).into_response()
        }
        None => crate::ws::ticket::WsAuthError::InvalidTicket.into_response(),
    }
}

/// Extrait le paramètre de query `ticket` avec les MÊMES règles que
/// `../ws/ticket.sdd` (découpage brut de la query sur `&` et le premier
/// `=`, première occurrence gagnante, sans percent-décodage). `None` si la
/// query ne porte aucun paramètre `ticket`.
fn ticket_from_query(uri: &axum::http::Uri) -> Option<String> {
    let query = uri.query()?;
    for pair in query.split('&') {
        if let Some((key, value)) = pair.split_once('=')
            && key == "ticket"
        {
            return Some(value.to_string());
        }
    }
    None
}

/// Vrai si la requête est soumise au contrôle d'origine (spec `./mod.sdd`,
/// `Must`) : elle demande un upgrade WebSocket, ou sa méthode n'est ni
/// `GET`, ni `HEAD`, ni `OPTIONS`.
fn needs_origin_check(method: &Method, headers: &HeaderMap) -> bool {
    if headers.contains_key(UPGRADE) {
        return true;
    }
    !(*method == Method::GET || *method == Method::HEAD || *method == Method::OPTIONS)
}

/// Accepte une origine si et seulement si l'en-tête `Origin` vaut `https://`
/// suivi de la valeur de l'en-tête `Host` de la requête (autorité de l'URI en
/// HTTP/2), comparaison insensible à la casse. `Origin` absent, `null`, en
/// `http://`, ou `Host` absent : refus (spec `./mod.sdd`, `Must`).
fn origin_allowed(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(ORIGIN).and_then(|value| value.to_str().ok()) else {
        return false;
    };
    let Some(host) = headers.get(HOST).and_then(|value| value.to_str().ok()) else {
        return false;
    };
    origin.eq_ignore_ascii_case(&format!("https://{host}"))
}
