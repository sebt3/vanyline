//! Relais HTTP et WebSocket du port principal vers la socket Unix de
//! code-server (spec : `./proxy.sdd`). Transport seul : la requête est
//! déjà autorisée à ce point (`./mod.sdd`). Une connexion par requête,
//! corps en flux, upgrade `101` tunnelisé.

use std::path::Path;

use axum::body::Body;
use axum::http::{
    HeaderMap, HeaderName, HeaderValue, Request, StatusCode,
    header::{AUTHORIZATION, CONNECTION, SET_COOKIE, TE, TRAILER, TRANSFER_ENCODING, UPGRADE},
};
use axum::response::Response;
use hyper_util::rt::TokioIo;
use tokio::net::UnixStream;

use super::session::{SESSION_COOKIE, strip_session_cookie};

/// En-tête `Keep-Alive` : non standard dans la crate `http` (pas de
/// constante), donc épinglé ici — en-tête de saut à retirer (spec
/// `./proxy.sdd`, `Must`).
const KEEP_ALIVE: HeaderName = HeaderName::from_static("keep-alive");

/// Échec du relais : connexion à la socket impossible, ou échange HTTP
/// interrompu avant les en-têtes de réponse (spec `./proxy.sdd`,
/// `Raises`).
#[derive(Debug, thiserror::Error)]
pub(crate) enum RelayError {
    /// Connexion à la socket Unix impossible.
    #[error("vscode relay: connect: {0}")]
    Connect(std::io::Error),
    /// Échange HTTP interrompu avant les en-têtes de réponse.
    #[error("vscode relay: exchange: {0}")]
    Exchange(std::io::Error),
}

/// Relaie `request` vers la socket Unix `socket` : préfixe `/vscode`
/// retiré du chemin (octet pour octet), secrets et en-têtes de saut
/// retirés, réponse rendue telle quelle, upgrade `101` tunnelisé
/// (spec `./proxy.sdd`, `Must`).
///
/// # Errors
///
/// [`RelayError`] : connexion à la socket impossible, ou échange HTTP
/// interrompu avant les en-têtes de réponse.
pub(crate) async fn relay(
    socket: &Path,
    mut request: Request<Body>,
) -> Result<Response, RelayError> {
    // Détection d'upgrade : même condition que celle sous laquelle le
    // serveur hyper attache `OnUpgrade` à la requête — présence de
    // l'en-tête `Upgrade` (spec `./proxy.sdd`, `Must`).
    let upgrade = request.headers().contains_key(UPGRADE);
    // IO côté navigateur : à retirer avant que la requête ne parte chez le
    // client HTTP.
    let browser_upgrade = upgrade.then(|| hyper::upgrade::on(&mut request));

    // Préfixe `/vscode` retiré, octet pour octet : `/vscode/` devient `/`,
    // `/vscode/a/b?q=1` devient `/a/b?q=1` (spec `./proxy.sdd`, `Must`).
    let raw = request.uri().path_and_query().map_or("/", |pq| pq.as_str());
    let target: std::borrow::Cow<'_, str> = if raw == "/vscode" {
        std::borrow::Cow::Borrowed("/")
    } else if let Some(rest) = raw.strip_prefix("/vscode/") {
        std::borrow::Cow::Owned(format!("/{rest}"))
    } else {
        std::borrow::Cow::Borrowed(raw)
    };
    let uri = axum::http::uri::Builder::new()
        .path_and_query(target.as_ref())
        .build()
        .map_err(|err| {
            // Inatteignable : l'URI entrante a déjà été parsée par le
            // serveur — les caractères sont valides par construction.
            RelayError::Exchange(std::io::Error::new(std::io::ErrorKind::InvalidInput, err))
        })?;
    *request.uri_mut() = uri;

    // Ni secret ni en-tête de saut ne partent à code-server (spec
    // `./proxy.sdd`, `Must`).
    request.headers_mut().remove(AUTHORIZATION);
    strip_session_cookie(request.headers_mut());
    strip_hop(request.headers_mut(), upgrade);

    // Une connexion par requête, toujours vers la socket reçue (spec
    // `./proxy.sdd`, `Must`).
    let stream = UnixStream::connect(socket)
        .await
        .map_err(RelayError::Connect)?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|err| RelayError::Connect(std::io::Error::other(err)))?;
    // La connexion est pilotée en tâche de fond ; `with_upgrades` permet au
    // `101` de rendre l'IO brut au relais.
    tokio::spawn(connection.with_upgrades());

    let mut response = sender
        .send_request(request)
        .await
        .map_err(|err| RelayError::Exchange(std::io::Error::other(err)))?;

    // `101` : rendu au navigateur puis tunnel d'octets dans les deux sens
    // jusqu'à la fermeture d'un côté (spec `./proxy.sdd`, `Must`).
    if response.status() == StatusCode::SWITCHING_PROTOCOLS {
        let server_upgrade = hyper::upgrade::on(&mut response);
        let mut headers = response.headers().clone();
        strip_hop(&mut headers, true);
        strip_session_set_cookies(&mut headers);
        let mut resp = Response::new(Body::empty());
        *resp.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
        *resp.headers_mut() = headers;
        if let Some(browser_upgrade) = browser_upgrade {
            // Le tunnel DOIT être spawné : l'`OnUpgrade` navigateur ne se
            // résout qu'après écriture du `101` — l'await dans le handler
            // deadlocked (la réponse n'est écrite qu'après le retour du
            // handler).
            tokio::spawn(async move {
                let Ok(browser) = browser_upgrade.await else {
                    return;
                };
                let Ok(server) = server_upgrade.await else {
                    return;
                };
                let mut browser = TokioIo::new(browser);
                let mut server = TokioIo::new(server);
                // Copie jusqu'à la fermeture d'un côté ; le drop des deux
                // `Upgraded` ferme alors l'autre (spec `./proxy.sdd`,
                // `Must`).
                let _ = tokio::io::copy_bidirectional(&mut browser, &mut server).await;
            });
        }
        return Ok(resp);
    }

    // Réponse ordinaire : statut, en-têtes et corps rendus tels quels
    // (spec `./proxy.sdd`, `Must`), corps en flux.
    let status = response.status();
    let mut headers = response.headers().clone();
    strip_hop(&mut headers, false);
    strip_session_set_cookies(&mut headers);
    let mut resp = Response::new(Body::new(response.into_body()));
    *resp.status_mut() = status;
    *resp.headers_mut() = headers;
    Ok(resp)
}

/// Retire les en-têtes propres à un saut (spec `./proxy.sdd`, `Must`) :
/// `Connection`, `Keep-Alive`, `Proxy-*`, `TE`, `Trailer`,
/// `Transfer-Encoding`, `Upgrade` et ceux que `Connection` nomme — sauf
/// pour un upgrade, où `Connection` et `Upgrade` sont conservés.
fn strip_hop(headers: &mut HeaderMap, keep_upgrade: bool) {
    // En-têtes nommés par `Connection` : collectés avant son retrait.
    let mut named: Vec<HeaderName> = Vec::new();
    for value in headers.get_all(CONNECTION) {
        let Ok(value) = value.to_str() else {
            continue;
        };
        for token in value.split(',') {
            let token = token.trim();
            if token.is_empty() {
                continue;
            }
            if keep_upgrade && token.eq_ignore_ascii_case("upgrade") {
                continue;
            }
            if let Ok(name) = HeaderName::from_bytes(token.to_ascii_lowercase().as_bytes()) {
                named.push(name);
            }
        }
    }
    // `HeaderMap` n'a pas de `retain` : on collecte les clés à retirer,
    // puis on les retire une à une.
    let to_remove: Vec<HeaderName> = headers
        .keys()
        .filter(|name| is_hop_name(name, keep_upgrade) || named.contains(name))
        .cloned()
        .collect();
    for name in to_remove {
        headers.remove(name);
    }
}

/// Vrai si `name` est un en-tête de saut à retirer (spec `./proxy.sdd`,
/// `Must`) ; `Keep-Alive` n'a pas de constante dans la crate `http`.
fn is_hop_name(name: &HeaderName, keep_upgrade: bool) -> bool {
    if keep_upgrade && (*name == CONNECTION || *name == UPGRADE) {
        return false;
    }
    *name == CONNECTION
        || *name == KEEP_ALIVE
        || *name == TE
        || *name == TRAILER
        || *name == TRANSFER_ENCODING
        || *name == UPGRADE
        || name.as_str().starts_with("proxy-")
}

/// Retire tout `Set-Cookie` nommant le cookie de session
/// ([`SESSION_COOKIE`]) ; les autres `Set-Cookie` restent dans leur ordre
/// (spec `./proxy.sdd`, `Must`).
fn strip_session_set_cookies(headers: &mut HeaderMap) {
    let mut kept: Vec<HeaderValue> = Vec::new();
    let mut dropped = false;
    for value in headers.get_all(SET_COOKIE) {
        let names_session = value.to_str().is_ok_and(|s| {
            s.split(';').next().is_some_and(|pair| {
                pair.trim()
                    .split('=')
                    .next()
                    .is_some_and(|name| name.trim() == SESSION_COOKIE)
            })
        });
        if names_session {
            dropped = true;
        } else {
            kept.push(value.clone());
        }
    }
    if dropped {
        headers.remove(SET_COOKIE);
        for value in kept {
            headers.append(SET_COOKIE, value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use axum::http::Method;
    use axum::http::header::{AUTHORIZATION, COOKIE, HOST, LOCATION, ORIGIN};
    use axum::response::IntoResponse;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream, UnixListener};

    // ── Harnais : faux serveur HTTP sur socket Unix ───────────────────────────
    //
    // Lit une requête (en-têtes puis corps `Content-Length`), répond selon
    // la closure fournie, puis ferme. Une connexion par requête.

    /// Requête telle que le faux serveur l'a reçue sur le fil.
    struct Received {
        method: String,
        /// Chemin + query, octets bruts du `request-line`.
        target: String,
        headers: HeaderMap,
        body: Vec<u8>,
    }

    /// Réponse du faux serveur : statut, en-têtes, corps.
    type Reply = (u16, Vec<(&'static str, &'static str)>, Vec<u8>);

    /// Faux serveur : lie `socket` (synchronement — le socket existe au
    /// retour de la fonction, pas de course avec le test), puis répond à
    /// chaque connexion selon `reply`. Le handle tourne tant que le test
    /// vit.
    // Harnais de test de ./proxy.sdd : le chemin est moved dans la tâche
    // (boucle de rebond) puis boronné — le passage par valeur est voulu ;
    // une référence ne traverserait pas la frontière de la tâche.
    #[allow(clippy::needless_pass_by_value)]
    fn spawn_fake(
        socket: std::path::PathBuf,
        reply: impl Fn(&Received) -> Reply + Send + Sync + 'static,
    ) -> tokio::task::JoinHandle<()> {
        let listener = UnixListener::bind(&socket).unwrap();
        let reply = Arc::new(reply);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _peer)) = listener.accept().await else {
                    break;
                };
                let reply = Arc::clone(&reply);
                tokio::spawn(async move {
                    let received = {
                        let mut reader = tokio::io::BufReader::new(&mut stream);
                        let mut head = Vec::new();
                        let mut line = Vec::new();
                        loop {
                            line.clear();
                            match reader.read_until(b'\n', &mut line).await {
                                Ok(0) | Err(_) => return,
                                Ok(_) => {}
                            }
                            head.extend_from_slice(&line);
                            if head.ends_with(b"\r\n\r\n") || head.ends_with(b"\n\n") {
                                break;
                            }
                        }
                        let head_str = String::from_utf8_lossy(&head);
                        let mut lines = head_str.lines();
                        let Some(request_line) = lines.next() else {
                            return;
                        };
                        let mut parts = request_line.split(' ');
                        let method = parts.next().unwrap_or_default().to_string();
                        let target = parts.next().unwrap_or_default().to_string();
                        let mut headers = HeaderMap::new();
                        let mut content_length = 0usize;
                        for line in lines {
                            let Some((name, value)) = line.split_once(':') else {
                                continue;
                            };
                            let name = name.trim();
                            let value = value.trim();
                            if name.eq_ignore_ascii_case("content-length") {
                                content_length = value.parse().unwrap_or(0);
                            }
                            if let (Ok(name), Ok(value)) = (
                                HeaderName::from_bytes(name.to_ascii_lowercase().as_bytes()),
                                HeaderValue::from_str(value),
                            ) {
                                headers.append(name, value);
                            }
                        }
                        let mut body = vec![0u8; content_length];
                        if content_length > 0 && reader.read_exact(&mut body).await.is_err() {
                            return;
                        }
                        Received {
                            method,
                            target,
                            headers,
                            body,
                        }
                    };
                    let (status, resp_headers, resp_body) = reply(&received);
                    let mut out: Vec<u8> = format!("HTTP/1.1 {status} X\r\n").into_bytes();
                    for (name, value) in &resp_headers {
                        out.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
                    }
                    out.extend_from_slice(
                        format!("Content-Length: {}\r\n\r\n", resp_body.len()).as_bytes(),
                    );
                    out.extend_from_slice(&resp_body);
                    if stream.write_all(&out).await.is_err() {
                        return;
                    }
                    let _ = stream.shutdown().await;
                });
            }
        })
    }

    /// Corps d'une réponse, tout en mémoire (taille bornée par les tests).
    async fn body_of(resp: Response) -> Vec<u8> {
        to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec()
    }

    /// Corps = tous les en-têtes reçus, une ligne `nom: valeur` par ligne.
    fn echo_headers(reply: &Received) -> Reply {
        let mut body = Vec::new();
        for (name, value) in &reply.headers {
            body.extend_from_slice(
                format!("{}: {}\n", name, value.to_str().unwrap_or("?")).as_bytes(),
            );
        }
        (200, Vec::new(), body)
    }

    fn get(uri: &str) -> Request<Body> {
        Request::builder()
            .method(Method::GET)
            .uri(uri)
            .header(HOST, "a.sandboxes.example")
            .body(Body::empty())
            .unwrap()
    }

    // Scenario: prefixe_retire
    #[tokio::test]
    async fn prefixe_retire() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("http.sock");
        let _server = spawn_fake(socket.clone(), |req| {
            (200, Vec::new(), req.target.as_bytes().to_vec())
        });

        let resp = relay(&socket, get("/vscode/")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(&body_of(resp).await[..], b"/");

        let resp = relay(&socket, get("/vscode/a%20b/c?q=1&r=%2F"))
            .await
            .unwrap();
        assert_eq!(
            &body_of(resp).await[..],
            b"/a%20b/c?q=1&r=%2F",
            "chemé et query transmis octet pour octet"
        );
    }

    // Scenario: hote_et_origine_conserves
    #[tokio::test]
    async fn hote_et_origine_conserves() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("http.sock");
        let _server = spawn_fake(socket.clone(), echo_headers);

        let resp = relay(&socket, get("/vscode/x")).await.unwrap();
        let body = String::from_utf8(body_of(resp).await).unwrap();
        assert!(
            body.contains("host: a.sandboxes.example"),
            "Host transmis inchangé : {body}"
        );
        assert!(
            body.contains("origin: https://a.sandboxes.example") || !body.contains("origin"),
            "Origin absent de la requête : rien à transmettre"
        );

        // Avec Origin cette fois.
        let req = Request::builder()
            .method(Method::GET)
            .uri("/vscode/x")
            .header(HOST, "a.sandboxes.example")
            .header(ORIGIN, "https://a.sandboxes.example")
            .body(Body::empty())
            .unwrap();
        let resp = relay(&socket, req).await.unwrap();
        let body = String::from_utf8(body_of(resp).await).unwrap();
        assert!(
            body.contains("origin: https://a.sandboxes.example"),
            "Origin transmis inchangé : {body}"
        );
    }

    // Scenario: secrets_non_transmis
    #[tokio::test]
    async fn secrets_non_transmis() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("http.sock");
        let _server = spawn_fake(socket.clone(), echo_headers);

        let req = Request::builder()
            .method(Method::GET)
            .uri("/vscode/x")
            .header(HOST, "a.sandboxes.example")
            .header(COOKIE, "__Host-vnl-vscode=secret; a=1")
            .header(AUTHORIZATION, "Bearer jeton-owner")
            .body(Body::empty())
            .unwrap();
        let resp = relay(&socket, req).await.unwrap();
        let body = String::from_utf8(body_of(resp).await).unwrap();
        assert!(
            body.contains("cookie: a=1"),
            "cookie de session retiré, les autres conservés : {body}"
        );
        assert!(
            !body.contains("authorization"),
            "Authorization retiré : {body}"
        );
        assert!(
            !body.contains("secret"),
            "la valeur du cookie ne part pas : {body}"
        );
    }

    // Scenario: statut_et_redirection_rendus_tels_quels
    #[tokio::test]
    async fn statut_et_redirection_rendus_tels_quels() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("http.sock");
        let _server = spawn_fake(socket.clone(), |_| {
            (302, vec![("location", "./?folder=/w")], Vec::new())
        });

        let resp = relay(&socket, get("/vscode/somewhere")).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FOUND,
            "la redirection n'est pas suivie"
        );
        assert_eq!(
            resp.headers().get(LOCATION),
            Some(&HeaderValue::from_static("./?folder=/w"))
        );
    }

    // Scenario: cookie_de_session_non_ecrasable
    #[tokio::test]
    async fn cookie_de_session_non_ecrasable() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("http.sock");
        let _server = spawn_fake(socket.clone(), |_| {
            (
                200,
                vec![("set-cookie", "__Host-vnl-vscode=x"), ("set-cookie", "b=2")],
                Vec::new(),
            )
        });

        let resp = relay(&socket, get("/vscode/")).await.unwrap();
        let cookies: Vec<&HeaderValue> = resp.headers().get_all(SET_COOKIE).into_iter().collect();
        assert_eq!(
            cookies,
            vec![&HeaderValue::from_static("b=2")],
            "seul le Set-Cookie tiers survit"
        );
    }

    // Scenario: corps_volumineux_relaye
    #[tokio::test]
    async fn corps_volumineux_relaye() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("http.sock");
        let _server = spawn_fake(socket.clone(), |req| {
            assert_eq!(req.method, "POST", "la méthode est transmise");
            (200, Vec::new(), req.body.clone())
        });

        // 8 Mio : motif répétitif sans arithmetic (harnais).
        let pattern = [1u8, 203, 57, 166];
        let payload: Vec<u8> = pattern.iter().copied().cycle().take(8usize << 20).collect();
        let req = Request::builder()
            .method(Method::POST)
            .uri("/vscode/upload")
            .header(HOST, "a.sandboxes.example")
            .body(Body::from(payload.clone()))
            .unwrap();
        let resp = relay(&socket, req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_of(resp).await;
        assert_eq!(body.len(), payload.len());
        assert_eq!(body, payload, "corps identique dans les deux sens");
    }

    // ── Harnais WebSocket : faux serveur + client TCP brut ────────────────────

    /// Faux serveur WebSocket : lie `socket` synchronement, répond `101`
    /// au handshake puis renvoie en écho (démasqué) chaque trame reçue ;
    /// pose `closed` à la fermeture.
    // Harnais de test de ./proxy.sdd : le chemin est moved dans la tâche —
    // le passage par valeur est voulu (cf. spawn_fake).
    #[allow(clippy::needless_pass_by_value)]
    fn spawn_fake_ws(
        socket: std::path::PathBuf,
        closed: Arc<AtomicBool>,
    ) -> tokio::task::JoinHandle<()> {
        let listener = UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            let Ok((stream, _peer)) = listener.accept().await else {
                return;
            };
            let (reader, mut writer) = tokio::io::split(stream);
            let mut reader = tokio::io::BufReader::new(reader);

            // Handshake : tout jeter jusqu'à la ligne vide.
            let mut line = Vec::new();
            loop {
                line.clear();
                if reader.read_until(b'\n', &mut line).await.unwrap_or(0) == 0 {
                    return;
                }
                if line == b"\r\n" || line == b"\n" {
                    break;
                }
            }
            let handshake = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: upgrade\r\n\r\n";
            if writer.write_all(handshake).await.is_err() {
                return;
            }

            // Écho de trames jusqu'à la fermeture.
            loop {
                let mut hdr = [0u8; 2];
                if reader.read_exact(&mut hdr).await.is_err() {
                    closed.store(true, Ordering::SeqCst);
                    return;
                }
                let masked = hdr[1] & 0x80 != 0;
                let len = (hdr[1] & 0x7f) as usize;
                if len >= 126 {
                    // Trame volumineuse hors contrat de test : on s'arrête.
                    closed.store(true, Ordering::SeqCst);
                    return;
                }
                let mut mask = [0u8; 4];
                if masked && reader.read_exact(&mut mask).await.is_err() {
                    closed.store(true, Ordering::SeqCst);
                    return;
                }
                let mut payload = vec![0u8; len];
                if reader.read_exact(&mut payload).await.is_err() {
                    closed.store(true, Ordering::SeqCst);
                    return;
                }
                if masked {
                    for (byte, key) in payload.iter_mut().zip(mask.iter().cycle()) {
                        *byte ^= *key;
                    }
                }
                let mut frame = vec![0x81u8, u8::try_from(len).unwrap()];
                frame.extend_from_slice(&payload);
                if writer.write_all(&frame).await.is_err() {
                    closed.store(true, Ordering::SeqCst);
                    return;
                }
            }
        })
    }

    // Scenario: websocket_relaye_dans_les_deux_sens
    #[tokio::test]
    async fn websocket_relaye_dans_les_deux_sens() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("ws.sock");
        let closed = Arc::new(AtomicBool::new(false));
        let _ws = spawn_fake_ws(socket.clone(), Arc::clone(&closed));

        // Serveur axum réel : le handler reçoit une requête d'une vraie
        // connexion hyper (extension `OnUpgrade` présente), comme en
        // production.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app_socket = socket.clone();
        let app = axum::Router::new().fallback(move |req: Request<Body>| {
            let socket = app_socket.clone();
            async move {
                match relay(&socket, req).await {
                    Ok(resp) => resp,
                    Err(_) => StatusCode::BAD_GATEWAY.into_response(),
                }
            }
        });
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // Client TCP brut : handshake WebSocket.
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(
                b"GET /vscode/ HTTP/1.1\r\nHost: a.sandboxes.example\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
            )
            .await
            .unwrap();
        let head = {
            let mut reader = tokio::io::BufReader::new(&mut stream);
            let mut head = Vec::new();
            let mut line = Vec::new();
            loop {
                line.clear();
                assert_ne!(reader.read_until(b'\n', &mut line).await.unwrap(), 0);
                head.extend_from_slice(&line);
                if head.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            head
        };
        let head_str = String::from_utf8_lossy(&head);
        assert!(
            head_str.starts_with("HTTP/1.1 101"),
            "le 101 revient au client : {head_str}"
        );

        // Trame texte masquée « ping » (obligatoire côté client).
        let mask = [0xde, 0xad, 0xbe, 0xef];
        let payload = b"ping";
        let mut frame = vec![0x81u8, 0x80 | u8::try_from(payload.len()).unwrap()];
        frame.extend_from_slice(&mask);
        frame.extend(
            payload
                .iter()
                .zip(mask.iter().cycle())
                .map(|(byte, key)| byte ^ key),
        );
        stream.write_all(&frame).await.unwrap();

        // Écho : en-tête de 2 octets (pas de masque côté serveur) + payload.
        let echoed = {
            let mut reader = tokio::io::BufReader::new(&mut stream);
            let mut hdr = [0u8; 2];
            reader.read_exact(&mut hdr).await.unwrap();
            assert_eq!(hdr[0], 0x81, "trame texte");
            assert_eq!(
                hdr[1],
                u8::try_from(payload.len()).unwrap(),
                "sans masque, même longueur"
            );
            let mut echoed = vec![0u8; payload.len()];
            reader.read_exact(&mut echoed).await.unwrap();
            echoed
        };
        assert_eq!(&echoed[..], payload, "l'écho revient au client");

        // Fermeture : le faux serveur doit voir la connexion fermée.
        // `shutdown()` de tokio ferme l'écriture ; le lecteur du faux
        // serveur voit alors la fermeture.
        stream.shutdown().await.unwrap();
        for _ in 0..100 {
            if closed.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            closed.load(Ordering::SeqCst),
            "le serveur factice voit la connexion fermée"
        );
    }

    // Scenario: socket_absente
    #[tokio::test]
    async fn socket_absente() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("absente.sock");
        let err = relay(&socket, get("/vscode/")).await.unwrap_err();
        assert!(
            matches!(err, RelayError::Connect(_)),
            "connexion impossible : {err}"
        );
    }
}
