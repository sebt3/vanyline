//! Terminal WebSocket endpoint: `GET /ws/terminal`.
//!
//! Authentication is performed by a middleware layer (`ws_auth_middleware`)
//! in [`crate::ws::ticket`], which runs before the `WebSocketUpgrade`
//! extractor.
//!
//! Protocol :
//! - frame WS **binaire** entrante → octets écrits sur le stdin du PTY (master writer) ;
//! - octets lus du PTY (master reader) → frame WS **binaire** sortante ;
//! - frame WS **texte** entrante = JSON de contrôle ;
//!   `{"type":"resize","cols":N,"rows":M}` → resize du PTY ; tout autre JSON ignoré ;
//! - Close/erreur/fin de stream → fermer la session et tuer le groupe de processus.

use crate::AppState;
use axum::extract::ws::{Message, Utf8Bytes, WebSocket};
use axum::extract::{State, WebSocketUpgrade};
use axum::response::IntoResponse;
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use std::io::{Read, Write};

const PTY_BUF_SIZE: usize = 16 * 1024;

/// Handler de `GET /ws/terminal`. Le middleware
/// [`crate::ws::ticket::ws_auth_middleware`] a déjà validé et consommé le ticket.
/// Ouvre un PTY, spawn un shell dans `sandbox_root`, puis sert la session bidirectionnelle.
pub async fn handle_ws_terminal(
    State(state): State<AppState>,
    upgrade: WebSocketUpgrade,
) -> impl IntoResponse {
    upgrade.on_upgrade(|ws| terminal_session(ws, state))
}

async fn terminal_session(mut ws: WebSocket, state: AppState) {
    let cwd = state.config.sandbox_root.clone();
    let size = PtySize {
        rows: 24,
        cols: 80,
        pixel_width: 0,
        pixel_height: 0,
    };

    let (master, mut child) = match spawn_shell(&cwd, size) {
        Ok(pair) => pair,
        Err(e) => {
            tracing::error!("PTY spawn error: {e}");
            return;
        }
    };

    // Reader: read from PTY master in spawn_blocking, send chunks to async channel.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(PTY_BUF_SIZE);
    let mut reader = match master.try_clone_reader() {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("PTY reader error: {e}");
            return;
        }
    };
    let _reader_handle = tokio::task::spawn_blocking(move || {
        let mut buf = vec![0u8; PTY_BUF_SIZE];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break, // EOF
                Ok(n) if tx.blocking_send(buf[..n].to_vec()).is_err() => break,
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::yield_now();
                }
                Err(_) => break,
            }
        }
    });

    let mut writer = match master.take_writer() {
        Ok(w) => w,
        Err(e) => {
            tracing::error!("PTY writer error: {e}");
            return;
        }
    };

    // We no longer need to access master after taking writer, except for resize.
    // The _reader_handle drops the cloned reader when terminal_session ends.

    // Keep the master available for resize via a reference — but we can't borrow
    // mutably while writer mutably borrows. Instead, collect resize commands
    // and apply them lazily. For simplicity, just keep the master around.
    // Actually the writer was taken from master, master is still accessible.
    // Let's just move the writer borrow to the select loop and keep master
    // available for resize too—we'll need to restructure slightly.

    loop {
        // Re-cloning reader is not possible (already consumed). The reader handle
        // was moved into the spawn_blocking task. The writer handle is borrowed
        // mutably here (for write_all), which means we can't access master.resize
        // simultaneously.

        // To allow resize, we restructure: only access master for resize when
        // we receive a text frame (not in the binary write path).
        // Since writer is a separate fd clone, resize works on the master directly.

        tokio::select! {
            // Pas de `biased` : un flux PTY continu (ex. commande verbeuse)
            // rendrait `rx.recv()` quasi-toujours prêt en premier, ce qui
            // affamerait indéfiniment `ws.recv()` — donc le clavier de
            // l'utilisateur (Ctrl-C compris) tant que la sortie ne se tarit
            // pas. Le tirage pseudo-aléatoire par défaut évite ce cas.
            received = rx.recv() => {
                match received {
                    Some(data) => {
                        if ws.send(Message::Binary(data.into())).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                }
            }

            frame = ws.recv() => {
                match frame {
                    Some(Ok(Message::Binary(data))) => {
                        if let Err(e) = writer.write_all(&data) {
                            tracing::warn!("PTY write error: {e}");
                            break;
                        }
                        if let Err(e) = writer.flush() {
                            tracing::warn!("PTY flush error: {e}");
                        }
                    }
                    Some(Ok(Message::Text(text))) => {
                        if let Some(obj) = parse_text_frame(&text)
                            && let Err(e) = master.resize(obj) {
                                tracing::warn!("PTY resize error: {e}");
                            }
                    }
                    Some(Ok(Message::Close(_)) | Err(_)) | None => {
                        break;
                    }
                    // axum répond automatiquement aux Ping par un Pong ; ces
                    // frames n'appellent aucune action ici. Les traiter comme
                    // une fermeture (comme avant ce correctif) coupait le
                    // terminal au premier keepalive envoyé par un proxy/client.
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                }
            }

            else => break,
        }
    }

    kill_process_group(&mut child);
}

/// Parses a text frame as JSON. Returns `Some(PtySize)` for resize frames,
/// `None` for all other cases (including non-JSON and unknown control types).
// tooling.sdd D3c — terminal.sdd Must (lignes cols/rows) : « les cols/rows u64 passent
// par un cast as u16 TRONQUANT » nommément contracté (65616 → 80) — try_from changerait
// le contrat (None au lieu du repli tronqué).
#[allow(clippy::cast_possible_truncation)]
fn parse_text_frame(text: &Utf8Bytes) -> Option<PtySize> {
    let map: serde_json::Value = serde_json::from_str(text).ok()?;
    let obj = map.as_object()?;
    if obj.get("type")?.as_str()? != "resize" {
        return None;
    }
    let cols = obj.get("cols")?.as_u64()? as u16;
    let rows = obj.get("rows")?.as_u64()? as u16;
    Some(PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    })
}

/// Opens a PTY and spawns `$SHELL` (or `/bin/bash`) in `cwd`.
///
/// Environnement hérité, avec overlay `.venv/` depuis `cwd` (cf. `venv.rs`).
/// Retourne le master (contrôle/lecture/écriture)
/// et l'enfant (le shell, leader de session — son `process_id()` == pgid).
///
/// Erreurs : ouverture PTY, spawn du shell → `anyhow::Result`.
///
/// # Errors
///
/// Toute erreur d'ouverture du PTY (`openpty`) ou de spawn du shell
/// (`slave.spawn_command`), propagée depuis `portable-pty`.
pub fn spawn_shell(
    cwd: &std::path::Path,
    size: PtySize,
) -> anyhow::Result<(
    Box<dyn portable_pty::MasterPty + Send>,
    Box<dyn portable_pty::Child + Send + Sync>,
)> {
    let pty_system = native_pty_system();
    let pair = pty_system.openpty(size)?;

    let shell = std::env::var("SHELL")
        .ok()
        .unwrap_or_else(|| "/bin/bash".to_string());

    let mut cmd = CommandBuilder::new(shell);
    cmd.set_controlling_tty(true);
    cmd.cwd(cwd);

    // Overlay `.venv/` (feature python-support) : recalculé à chaque spawn —
    // terminal ouvert après un `python -m venv .venv` déjà activé. cwd vaut
    // sandbox_root au seul site d'appel réel (config process, pas une entrée
    // utilisateur). N'affecte QUE ce shell : le LSP est un process séparé.
    for (k, v) in crate::venv::venv_overlay(cwd) {
        cmd.env(k, v);
    }

    let child = pair.slave.spawn_command(cmd)?;
    Ok((pair.master, child))
}

/// Tue le shell et ses jobs **foreground** — pas ses jobs explicitement
/// détachés (`cmd &`, `nohup`, `disown`), qui survivent par design. Pas
/// qu'une tolérance de la sémantique Unix : nécessaire pour la feature
/// "service de dev en arrière-plan" déjà prévue à court terme (`npm run dev
/// &` ou équivalent, exposé ensuite via un Service/Ingress créés par le
/// controller) — tuer les jobs backgroundés à la fermeture du terminal
/// casserait ce cas d'usage.
///
/// Deux mécanismes combinés, pas un seul :
/// - `kill(-pid, SIGKILL)` sur le pgid du shell tue le shell lui-même (leader
///   de session, `setsid` fait pgid == pid).
/// - la mort du leader de session déclenche un hangup **noyau** du terminal
///   contrôlant, qui envoie SIGHUP au groupe de processus **actuellement
///   foreground** de ce terminal — sous contrôle de job (shell interactif
///   attaché à un pty), CHAQUE commande externe reçoit son propre pgid,
///   foreground ou backgroundée ; c'est ce hangup, pas le `kill(-pid)`
///   lui-même, qui tue un job foreground en cours. Un job backgroundé n'est
///   jamais le groupe foreground du terminal, donc n'est jamais atteint par
///   ce hangup — vérifié empiriquement (`/proc/<pid>/stat`, champ pgrp)
///   avant d'écrire ce commentaire, pas une supposition.
///
/// Best-effort : une erreur (déjà mort) n'est pas remontée.
pub fn kill_process_group(child: &mut Box<dyn portable_pty::Child + Send + Sync>) {
    let pid = child.process_id();
    if let Some(pid) = pid {
        // tooling.sdd D3c — kill(2) sur pgid négatif (terminal.sdd §kill_process_group,
        // exemption SAFETY déjà portée) : négation d'un pid < INT_MAX (pid_max du pod),
        // le wrap/neg-overflow sont hors plage réaliste ; la correction exige des
        // branches d'erreur non contractées pour un cas impossible.
        #[allow(clippy::arithmetic_side_effects, clippy::cast_possible_wrap)]
        #[allow(unsafe_code)]
        // SAFETY: kill(2) sur pgid negatif — operation Unix standard, voir commentaire
        unsafe {
            // Safety: we only call libc::kill with a negative process group ID,
            // which is a standard Unix operation. The child process may already be
            // dead — that's handled by ignoring the return value.
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use crate::auth::test_support;
    use crate::{AppState, build_app};
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use std::io::Write;
    use std::sync::Arc;
    use tower::ServiceExt;

    fn make_state(test_name: &str) -> AppState {
        use crate::ws::ticket::TicketStore;

        let tmpdir =
            std::env::temp_dir().join(format!("vanyline-sandbox-terminal-test/{test_name}"));
        let sandbox_root = tmpdir.join("sandbox");

        std::fs::create_dir_all(&sandbox_root).unwrap();

        let config = Arc::new(test_support::test_config(&sandbox_root));
        let auth = test_support::auth_state(config.clone());

        let (fs_events, fs_flush) = crate::fs_push_channels();
        AppState {
            vscode: std::sync::Arc::new(crate::vscode::VsCode::new(&config)),
            health: crate::health::CodeHealth::new(config.clone()),
            jobs: Arc::new(crate::jobs::Jobs::new(Arc::clone(&config))),
            config,
            auth: Arc::new(auth),
            tickets: TicketStore::new(),
            lsp: std::sync::Arc::new(crate::lsp::LspManager::default()),
            fs_events,
            fs_flush,
        }
    }

    // Test 1: spawn_shell_writes_and_reads
    #[test]
    fn spawn_shell_writes_and_reads() {
        let state = make_state("pty_hello");

        // Spawn a fresh shell to ensure we start at a clean prompt.
        let (master, _child) = spawn_shell(&state.config.sandbox_root, PtySize::default())
            .expect("spawn_shell should succeed again");

        let mut reader = master.try_clone_reader().expect("should have a reader");
        let mut writer = master.take_writer().expect("should have a writer");

        writeln!(writer, "echo pty_hello\r").unwrap();

        // Read with timeout
        let start = std::time::Instant::now();
        let mut output = String::new();
        while start.elapsed().as_secs() < 10 {
            let mut buf: [u8; 4096] = [0; 4096];
            match reader.read(&mut buf) {
                Ok(0) => {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    continue;
                }
                Ok(n) => {
                    output.push_str(&String::from_utf8_lossy(&buf[..n]));
                }
                Err(_) => break,
            }
            if output.contains("pty_hello") {
                break;
            }
            if start.elapsed().as_secs() >= 10 {
                break;
            }
        }

        assert!(
            output.contains("pty_hello"),
            "pty_hello not found in output: {}",
            output.lines().take(20).collect::<Vec<_>>().join("\n")
        );
    }

    /// Bloque jusqu'au premier octet reçu du PTY (le prompt initial de bash),
    /// ou jusqu'au timeout. Remplace un `sleep` fixe par une synchronisation
    /// réelle : le temps de démarrage de `bash` (fork/exec, rc file éventuel)
    /// varie avec la charge de la machine, un délai figé ne fait que déplacer
    /// le seuil de flakiness plutôt que l'éliminer. Volontairement PAS un
    /// `echo <marqueur>` suivi d'une attente du marqueur : le pty réécho les
    /// octets tapés indépendamment de leur exécution par bash (écho canonique
    /// du driver tty), donc un marqueur choisi par l'appelant se retrouverait
    /// dans sa propre frappe et le test ne synchroniserait sur rien de réel
    /// (piège constaté en pratique — la première version de ce helper faisait
    /// exactement ça). Attendre le tout premier octet, avant d'avoir rien
    /// tapé, n'a pas cette ambiguïté : bash n'écrit son prompt qu'une fois
    /// son initialisation terminée et son `read()` sur stdin effectivement
    /// bloquant.
    fn wait_for_shell_ready(reader: &mut (impl Read + ?Sized), timeout: std::time::Duration) {
        let start = std::time::Instant::now();
        let mut buf = [0u8; 4096];
        while start.elapsed() < timeout {
            match reader.read(&mut buf) {
                Ok(0) => std::thread::sleep(std::time::Duration::from_millis(20)),
                Ok(_) => return,
                Err(_) => break,
            }
        }
        panic!("timed out waiting for the shell's initial prompt");
    }

    // Test 2a: kill_process_group_kills_foreground_child — la garantie réelle.
    // Un job FOREGROUND (pas de `&`) meurt à la fermeture : la mort du leader
    // de session (le shell) déclenche un hangup noyau du terminal contrôlant,
    // qui SIGHUP le groupe de processus actuellement foreground.
    #[test]
    fn kill_process_group_kills_foreground_child() {
        let state = make_state("kill_fg_child");
        let marker = state.config.sandbox_root.join("_should_not_exist");

        let (master, mut child) = spawn_shell(&state.config.sandbox_root, PtySize::default())
            .expect("spawn_shell should succeed");

        let mut reader = master.try_clone_reader().expect("should have a reader");
        let mut writer = master.take_writer().expect("should have a writer");

        // Attendre le prompt initial élimine la variance de démarrage de bash
        // avant d'envoyer la vraie commande.
        wait_for_shell_ready(&mut reader, std::time::Duration::from_secs(10));

        // Job foreground : pas de `&`, le shell attend dessus.
        write!(writer, "sleep 2 && touch _should_not_exist\r\n").unwrap();

        // bash est déjà chaud (sondé ci-dessus) : le fork du job lui-même est
        // rapide et stable, une marge modeste suffit ici.
        std::thread::sleep(std::time::Duration::from_millis(300));

        kill_process_group(&mut child);

        // Drop les handles PTY pour accéder au marker depuis le process de test.
        drop(reader);
        drop(writer);
        drop(master);
        drop(child);

        // Laisser le temps au sleep+touch de se terminer (ou d'être tué).
        std::thread::sleep(std::time::Duration::from_secs(3));

        assert!(
            !marker.exists(),
            "marker file should not exist — foreground child killed via session-leader hangup"
        );
    }

    // Test 2b: detached_background_job_survives_by_design — comportement
    // Unix voulu, pas un manque. Un job explicitement backgroundé (`&`) a son
    // propre groupe de processus et n'est jamais le foreground du terminal :
    // ni le kill(-pgid) du shell, ni le hangup noyau qui suit sa mort ne
    // l'atteignent. C'est exactement ce qui permet à `nohup`/`disown` de
    // fonctionner ailleurs — un choix utilisateur qu'on n'a pas à juger ici.
    #[test]
    fn detached_background_job_survives_by_design() {
        let state = make_state("bg_survives");
        let marker = state.config.sandbox_root.join("_should_exist");

        let (master, mut child) = spawn_shell(&state.config.sandbox_root, PtySize::default())
            .expect("spawn_shell should succeed");

        let mut reader = master.try_clone_reader().expect("should have a reader");
        let mut writer = master.take_writer().expect("should have a writer");

        // Même synchronisation que le test jumeau ci-dessus.
        wait_for_shell_ready(&mut reader, std::time::Duration::from_secs(10));

        write!(writer, "(sleep 2 && touch _should_exist) &\r\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));

        kill_process_group(&mut child);

        drop(reader);
        drop(writer);
        drop(master);
        drop(child);

        std::thread::sleep(std::time::Duration::from_secs(3));

        assert!(
            marker.exists(),
            "backgrounded job should survive session close — deliberate Unix semantics, not a bug"
        );
        let _ = std::fs::remove_file(&marker);
    }

    // Test 3: resize_updates_pty_size
    #[test]
    fn resize_updates_pty_size() {
        let tmpdir = std::env::temp_dir().join("vanyline-sandbox-terminal-test/resize_pty_size");
        let sandbox_root = tmpdir.join("sandbox");
        std::fs::create_dir_all(&sandbox_root).unwrap();

        let config = Arc::new(test_support::test_config(&sandbox_root));
        let auth = test_support::auth_state(config.clone());

        let (fs_events, fs_flush) = crate::fs_push_channels();
        let state = AppState {
            vscode: std::sync::Arc::new(crate::vscode::VsCode::new(&config)),
            health: crate::health::CodeHealth::new(config.clone()),
            jobs: Arc::new(crate::jobs::Jobs::new(Arc::clone(&config))),
            config,
            auth: Arc::new(auth),
            tickets: crate::ws::ticket::TicketStore::new(),
            lsp: std::sync::Arc::new(crate::lsp::LspManager::default()),
            fs_events,
            fs_flush,
        };

        let (master, _child) = spawn_shell(&state.config.sandbox_root, PtySize::default())
            .expect("spawn_shell should succeed");

        // Resize to 40 rows × 100 cols.
        master
            .resize(PtySize {
                rows: 40,
                cols: 100,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("resize should succeed");

        let size = master.get_size().expect("get_size should succeed");
        assert_eq!(size.rows, 40, "rows should be 40");
        assert_eq!(size.cols, 100, "cols should be 100");
    }

    // Test 4: terminal_ticket_required — missing → 401, unknown → 401
    #[tokio::test]
    async fn terminal_ticket_required() {
        let state = make_state("ticket_terminal");
        let app = build_app(state);

        // No ticket → 401
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/ws/terminal")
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
                    .uri("/ws/terminal?ticket=unknown")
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

    // Test 5: spawn_shell_active_le_venv_du_cwd (feature python-support) —
    // overlay `.venv/` posé par spawn_shell depuis cwd (= sandbox_root). Le
    // marqueur distincteur : la frappe contient le NOM du script
    // (`vnl-term-marker`), jamais sa sortie `term-venv-ok` — celle-ci ne
    // peut provenir QUE de l'exécution rendue possible par l'overlay.
    #[test]
    fn spawn_shell_active_le_venv_du_cwd() {
        use std::os::unix::fs::PermissionsExt;

        let state = make_state("pty_venv");
        let root = &state.config.sandbox_root;
        let venv_bin = root.join(".venv").join("bin");
        std::fs::create_dir_all(&venv_bin).unwrap();
        std::fs::write(root.join(".venv").join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        let script = venv_bin.join("vnl-term-marker");
        std::fs::write(&script, "#!/bin/sh\necho term-venv-ok\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Le `.venv` est créé AVANT le spawn : l'overlay doit être posé.
        let (master, _child) =
            spawn_shell(root, PtySize::default()).expect("spawn_shell should succeed");

        let mut reader = master.try_clone_reader().expect("should have a reader");
        let mut writer = master.take_writer().expect("should have a writer");

        wait_for_shell_ready(&mut reader, std::time::Duration::from_secs(10));

        // Résolution par `$VIRTUAL_ENV/bin/…` plutôt que par le PATH préfixé :
        // le nom nu exigerait que le PATH posé au spawn survive aux fichiers
        // d'init du shell — vrai sur l'image sandbox et les runners CI
        // (bashrc standard), faux sur la machine de dev dont le ~/.bashrc
        // source /etc/profile (qui RÉASSIGNE PATH sans $PATH). VIRTUAL_ENV,
        // elle, n'est touchée par aucun rc et ne peut venir que de l'overlay
        // : sans lui la frappe devient `/bin/vnl-term-marker` → échec. Le
        // aspect PATH-en-tête est couvert hermétiquement par `sh -c` ailleurs
        // (execute_envs_path_tete_de_LISTE + http tools_call_execute_command_
        // active_le_venv_du_workspace).
        write!(writer, "\"$VIRTUAL_ENV/bin/vnl-term-marker\"\r\n").unwrap();
        // Sécurité de terminaison (comme le test historique `echo`+lecture) :
        // si le marqueur n'apparaît jamais, `exit` provoque EOF/EIO sur le
        // master et la boucle se termine sur un échec d'assertion — pas un
        // blocage. Le marqueur, lui, doit arriver AVANT (bash exécute les
        // lignes dans l'ordre).
        write!(writer, "exit\r\n").unwrap();

        let start = std::time::Instant::now();
        let mut output = String::new();
        while start.elapsed().as_secs() < 10 {
            let mut buf: [u8; 4096] = [0; 4096];
            match reader.read(&mut buf) {
                Ok(0) => {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    continue;
                }
                Ok(n) => {
                    output.push_str(&String::from_utf8_lossy(&buf[..n]));
                }
                Err(_) => break,
            }
            if output.contains("term-venv-ok") {
                break;
            }
        }

        assert!(
            output.contains("term-venv-ok"),
            "term-venv-ok not found in output: {}",
            output.lines().take(40).collect::<Vec<_>>().join("\n")
        );
    }

    // Test 6: spawn_shell_sans_venv_pas_de_VIRTUAL_ENV (feature
    // python-support) — pas de marqueur ⟹ pas d'overlay. Le `[]` lu ne peut
    // PAS provenir de la frappe : le texte tapé contient `$VIRTUAL_ENV`
    // (avec le `$`), jamais `[]` accolés.
    // Nom de test imposé verbatim par la tâche 05 (`VIRTUAL_ENV` = nom de la
    // variable d'env) — d'où l'allow ciblé plutôt qu'un renommage.
    #[allow(non_snake_case)]
    #[test]
    fn spawn_shell_sans_venv_pas_de_VIRTUAL_ENV() {
        let state = make_state("pty_novenv");
        assert!(
            !state
                .config
                .sandbox_root
                .join(".venv")
                .join("pyvenv.cfg")
                .exists(),
            "préalable : pas de .venv dans ce sandbox_root"
        );

        let (master, _child) = spawn_shell(&state.config.sandbox_root, PtySize::default())
            .expect("spawn_shell should succeed");

        let mut reader = master.try_clone_reader().expect("should have a reader");
        let mut writer = master.take_writer().expect("should have a writer");

        wait_for_shell_ready(&mut reader, std::time::Duration::from_secs(10));

        write!(writer, "echo \"[$VIRTUAL_ENV]\"\r\n").unwrap();
        // Même sécurité de terminaison que le test jumeau ci-dessus.
        write!(writer, "exit\r\n").unwrap();

        let start = std::time::Instant::now();
        let mut output = String::new();
        while start.elapsed().as_secs() < 10 {
            let mut buf: [u8; 4096] = [0; 4096];
            match reader.read(&mut buf) {
                Ok(0) => {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    continue;
                }
                Ok(n) => {
                    output.push_str(&String::from_utf8_lossy(&buf[..n]));
                }
                Err(_) => break,
            }
            if output.contains("[]") {
                break;
            }
        }

        assert!(
            output.contains("[]"),
            "empty VIRTUAL_ENV not found in output: {}",
            output.lines().take(40).collect::<Vec<_>>().join("\n")
        );
    }
}
