//! Cycle de vie de code-server dans le pod : préparer ses répertoires, le
//! lancer à la demande, en garder une seule instance, le relancer s'il est
//! mort (spec : `./process.sdd`). Le binaire vient de l'image montée en
//! lecture seule (`/toolchains/toolchains.sdd`) ; réglages et extensions
//! sont communs aux sandboxes de l'Owner, le reste de l'état est propre à
//! la sandbox (`dsd/sandbox/vscode.md`, FR-10).

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

/// Réglages de lancement de code-server : chemins tirés de `../config.rs`
/// (`bin`, `state_dir`, `shared_dir`, `workspace`), `runtime_dir`
/// (`/tmp/vanyline-vscode` en production) et `start_timeout` (60 s en
/// production) — spec `./process.sdd`, `@VsCodeSettings`.
pub(crate) struct VsCodeSettings {
    /// Binaire code-server (image montée en lecture seule).
    pub bin: PathBuf,
    /// État propre à cette sandbox (données, bases SQLite, portable).
    pub state_dir: PathBuf,
    /// Réglages et extensions communs aux sandboxes de l'Owner.
    pub shared_dir: PathBuf,
    /// Racine du workspace ouvert par code-server.
    pub workspace: PathBuf,
    /// Sockets locales au pod : le chemin d'une socket Unix est limité à
    /// 108 octets et `state_dir` le dépasse dès que le nom de la sandbox est
    /// long ; le home est un volume réseau.
    pub runtime_dir: PathBuf,
    /// Délai maximum d'attente de la première connexion à `http.sock`.
    pub start_timeout: Duration,
}

/// Échec de démarrage de code-server — le message porte la cause (spec
/// `./process.sdd`, `Raises`).
#[derive(Debug, thiserror::Error)]
pub(crate) enum StartError {
    /// Préparation des répertoires impossible.
    #[error("code-server directories: {0}")]
    Prep(std::io::Error),
    /// Binaire impossible à lancer.
    #[error("code-server launch: {0}")]
    Spawn(std::io::Error),
    /// Processus terminé avant d'être prêt.
    #[error("code-server exited before ready: {0}")]
    Exited(std::process::ExitStatus),
    /// Délai [`VsCodeSettings::start_timeout`] dépassé.
    #[error("code-server did not become ready within {0:?}")]
    Timeout(Duration),
}

/// Superviseure d'une seule instance de code-server par pod : construit
/// sans rien lancer ni toucher au disque, lance à la demande, sérialise les
/// lancements concurrents, tue le processus à la destruction (spec
/// `./process.sdd`, `@Supervisor`).
pub(crate) struct Supervisor {
    settings: VsCodeSettings,
    /// Enfant courant — verrou synchrone jamais tenu à travers un `await`
    /// (spec `./process.sdd`, `Must not`) : les sections critiques ne font
    /// que `try_wait`/`take`/`start_kill`.
    child: std::sync::Mutex<Option<Child>>,
    /// Sérialise les lancements : des appels concurrents pendant un
    /// démarrage attendent le même résultat, un seul processus est créé.
    launch_lock: Mutex<()>,
    http_socket: PathBuf,
    ipc_socket: PathBuf,
}

impl Supervisor {
    /// Construit le superviseur sans rien lancer ni toucher au disque.
    #[must_use]
    pub(crate) fn new(settings: VsCodeSettings) -> Self {
        let http_socket = settings.runtime_dir.join("http.sock");
        let ipc_socket = settings.runtime_dir.join("ipc.sock");
        Self {
            settings,
            child: std::sync::Mutex::new(None),
            launch_lock: Mutex::new(()),
            http_socket,
            ipc_socket,
        }
    }

    /// Chemin de la socket HTTP d'un code-server en vie : le rend
    /// immédiatement si le processus lancé est vivant et prêt ; s'il est
    /// mort, le récolte et en lance un neuf ; attend au plus
    /// [`VsCodeSettings::start_timeout`]. Après un échec, la demande
    /// suivante retente (spec `./process.sdd`, `Must`).
    ///
    /// # Errors
    ///
    /// [`StartError`] : préparation des répertoires impossible, binaire
    /// impossible à lancer, processus terminé avant d'être prêt, délai
    /// dépassé.
    pub(crate) async fn ensure_running(&self) -> Result<PathBuf, StartError> {
        // Sérialisation des lancements (verrou asynchrone : tenu à travers
        // des `await`, contrairement au verrou synchrone de `child`).
        let _guard = self.launch_lock.lock().await;

        // Un enfant n'est enregistré qu'une fois prêt : tant qu'il vit, sa
        // socket est rendue sans le sonder. Une socket muette se traduit par
        // un échec du relais, jamais par la perte des terminaux ouverts.
        if self.child_alive() {
            return Ok(self.http_socket.clone());
        }

        self.prepare_dirs()?;
        self.remove_stale_sockets();
        let mut child = self.spawn()?;
        match self.wait_ready(&mut child).await {
            Ok(()) => {
                *self
                    .child
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(child);
                Ok(self.http_socket.clone())
            }
            Err(err) => {
                // Tuer et récolter : la demande suivante retente sur un
                // processus neuf.
                let _ = child.start_kill();
                let _ = child.wait().await;
                Err(err)
            }
        }
    }

    /// Vrai si l'enfant courant existe et n'est pas terminé ; le retire du
    /// champ s'il est mort (récolté par `try_wait`).
    fn child_alive(&self) -> bool {
        let mut guard = self
            .child
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.as_mut() {
            Some(child) => {
                if matches!(child.try_wait(), Ok(None)) {
                    true
                } else {
                    guard.take();
                    false
                }
            }
            None => false,
        }
    }

    /// Crée ce qui manque, sans jamais écraser l'existant (spec
    /// `./process.sdd`, `Must`).
    fn prepare_dirs(&self) -> Result<(), StartError> {
        use std::os::unix::fs::PermissionsExt;
        let settings = &self.settings;
        std::fs::create_dir_all(&settings.runtime_dir).map_err(StartError::Prep)?;
        std::fs::set_permissions(
            &settings.runtime_dir,
            std::fs::Permissions::from_mode(0o700),
        )
        .map_err(StartError::Prep)?;

        std::fs::create_dir_all(settings.shared_dir.join("extensions"))
            .map_err(StartError::Prep)?;
        let shared_settings = settings.shared_dir.join("settings.json");
        if !shared_settings.exists() {
            std::fs::write(&shared_settings, "{}").map_err(StartError::Prep)?;
        }

        let user_dir = settings.state_dir.join("data").join("User");
        std::fs::create_dir_all(&user_dir).map_err(StartError::Prep)?;
        std::fs::create_dir_all(settings.state_dir.join("portable")).map_err(StartError::Prep)?;

        let link = user_dir.join("settings.json");
        if link.symlink_metadata().is_err() {
            std::os::unix::fs::symlink(&shared_settings, &link).map_err(StartError::Prep)?;
        } else if std::fs::read_link(&link).ok().as_ref() != Some(&shared_settings) {
            // Le chemin existe déjà sans être ce lien : on le laisser
            // (spec `./process.sdd`, `Must`) et on le signale.
            tracing::warn!(
                target: "vanyline_sandbox::vscode",
                path = %link.display(),
                "settings.json already exists and is not the shared symlink — left in place"
            );
        }
        Ok(())
    }

    /// Supprime une `http.sock` ou une `ipc.sock` restée d'une instance
    /// précédente.
    fn remove_stale_sockets(&self) {
        for socket in [&self.http_socket, &self.ipc_socket] {
            match std::fs::remove_file(socket) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    tracing::warn!(
                        target: "vanyline_sandbox::vscode",
                        path = %socket.display(),
                        error = %err,
                        "stale socket could not be removed"
                    );
                }
            }
        }
    }

    /// Lance `bin` avec exactement les arguments contractuels, passés en
    /// argv (jamais par un shell — spec `./process.sdd`, `Must not`).
    fn spawn(&self) -> Result<Child, StartError> {
        let settings = &self.settings;
        let mut command = Command::new(&settings.bin);
        command
            .args(self.argv())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // La requête qui lance peut être abandonnée en plein démarrage :
            // sans cela le processus survivrait, non suivi, et la requête
            // suivante en lancerait un second.
            .kill_on_drop(true);

        // Environnement du serveur (toolchains comprises, sandbox#BR-5),
        // filtré, plus VSCODE_PORTABLE — `env_clear` d'abord : sans lui le
        // processus hériterait de l'environnement brut du parent.
        command.env_clear();
        for (key, value) in std::env::vars() {
            if !is_filtered_env(&key) {
                command.env(key, value);
            }
        }
        command.env("VSCODE_PORTABLE", settings.state_dir.join("portable"));

        let mut child = command.spawn().map_err(StartError::Spawn)?;
        if let Some(stdout) = child.stdout.take() {
            spawn_output_relay(stdout, "stdout");
        }
        if let Some(stderr) = child.stderr.take() {
            spawn_output_relay(stderr, "stderr");
        }
        Ok(child)
    }

    /// Les arguments exacts du contrat (spec `./process.sdd`, `Must`) — ni
    /// `--bind-addr`, ni `--port`, ni `--disable-workspace-trust`.
    // process.sdd (Must) : la liste contractuelle se lit dans l'ordre des
    // pushes ; `vec_init_then_push` est un choix de style, pas un défaut ici.
    #[allow(clippy::vec_init_then_push)]
    fn argv(&self) -> Vec<std::ffi::OsString> {
        let settings = &self.settings;
        let mut args: Vec<std::ffi::OsString> = Vec::with_capacity(15);
        args.push("--auth".into());
        args.push("none".into());
        args.push("--socket".into());
        args.push(self.http_socket.as_os_str().to_owned());
        args.push("--socket-mode".into());
        args.push("600".into());
        args.push("--session-socket".into());
        args.push(self.ipc_socket.as_os_str().to_owned());
        args.push("--disable-proxy".into());
        args.push("--disable-telemetry".into());
        args.push("--disable-update-check".into());
        args.push("--config".into());
        args.push(
            settings
                .state_dir
                .join("config.yaml")
                .as_os_str()
                .to_owned(),
        );
        args.push("--user-data-dir".into());
        args.push(settings.state_dir.join("data").as_os_str().to_owned());
        args.push("--extensions-dir".into());
        args.push(
            settings
                .shared_dir
                .join("extensions")
                .as_os_str()
                .to_owned(),
        );
        args.push(settings.workspace.as_os_str().to_owned());
        args
    }

    /// Attend qu'une connexion à `http.sock` réussisse, au plus
    /// `start_timeout` ; si le processus se termine avant, rend l'erreur
    /// sans attendre (spec `./process.sdd`, `Must`).
    async fn wait_ready(&self, child: &mut Child) -> Result<(), StartError> {
        // Overflow hors contrat : `start_timeout` vaut 60 s en production —
        // un dépassement exigerait un uptime de centaines d'années (même
        // motif que l'exemption de `ws/ticket.rs`, tooling.sdd).
        #[allow(clippy::arithmetic_side_effects)]
        let deadline = tokio::time::Instant::now() + self.settings.start_timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return Err(StartError::Exited(status)),
                Ok(None) => {}
                Err(err) => return Err(StartError::Spawn(err)),
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(StartError::Timeout(self.settings.start_timeout));
            }
            if UnixStream::connect(&self.http_socket).await.is_ok() {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

/// Tue le processus quand le superviseur est détruit (spec `./process.sdd`,
/// `Must`). `start_kill` est synchrone ; la récolte appartient au prochain
/// cycle de vie du processus père.
impl Drop for Supervisor {
    fn drop(&mut self) {
        let taken = self
            .child
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(mut child) = taken {
            let _ = child.start_kill();
        }
    }
}

/// Variable d'environnement filtrée avant transmission à code-server :
/// préfixe `VSCODE_` ou `CODE_SERVER_`, `PASSWORD`, `HASHED_PASSWORD`
/// (spec `./process.sdd`, `Must`). Pure : testable sur entrées synthétiques.
fn is_filtered_env(key: &str) -> bool {
    key.starts_with("VSCODE_")
        || key.starts_with("CODE_SERVER_")
        || key == "PASSWORD"
        || key == "HASHED_PASSWORD"
}

/// Tronçon d'une ligne relayée vers `tracing` (spec `./process.sdd`,
/// `Must` : 4096 octets).
const LOG_LINE_MAX: usize = 4096;

/// Relie la sortie standard ou d'erreur de code-server vers `tracing`
/// (`debug`), lignes tronquées à 4096 octets (spec `./process.sdd`,
/// `Must`).
fn spawn_output_relay<R>(reader: R, stream: &'static str)
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut reader = BufReader::new(reader);
        let mut line: Vec<u8> = Vec::new();
        loop {
            line.clear();
            match reader.read_until(b'\n', &mut line).await {
                Ok(0) => break,
                Ok(_) => {
                    while matches!(line.last(), Some(b'\n' | b'\r')) {
                        line.pop();
                    }
                    if line.len() > LOG_LINE_MAX {
                        line.truncate(LOG_LINE_MAX);
                    }
                    tracing::debug!(
                        target: "vanyline_sandbox::vscode",
                        "{stream}: {}",
                        String::from_utf8_lossy(&line)
                    );
                }
                Err(err) => {
                    tracing::debug!(
                        target: "vanyline_sandbox::vscode",
                        error = %err,
                        "code-server {stream} relay ended"
                    );
                    break;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixListener;

    // ── Harnais : faux binaire + keeper de socket ─────────────────────────────
    //
    // Un script joue le rôle du binaire ; la socket est ouverte par le test
    // (tâches de `./process.sdd`).

    struct Harness {
        dir: tempfile::TempDir,
        argv_file: PathBuf,
        env_file: PathBuf,
        count_file: PathBuf,
        pid_file: PathBuf,
    }

    impl Harness {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            Self {
                argv_file: dir.path().join("argv.txt"),
                env_file: dir.path().join("env.txt"),
                count_file: dir.path().join("count.txt"),
                pid_file: dir.path().join("pid.txt"),
                dir,
            }
        }

        /// Écrit le script-factice : enregistre argv, environnement et pid,
        /// compte les lancements, puis exécute `tail`.
        fn write_bin(&self, tail: &str) -> PathBuf {
            use std::os::unix::fs::PermissionsExt;
            let path = self.dir.path().join("fake-vscode");
            let body = format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nenv > '{}'\necho launch >> '{}'\necho $$ > '{}'\n{tail}\n",
                self.argv_file.display(),
                self.env_file.display(),
                self.count_file.display(),
                self.pid_file.display(),
            );
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        }

        fn settings(&self, bin: PathBuf, start_timeout: Duration) -> VsCodeSettings {
            VsCodeSettings {
                bin,
                state_dir: self.dir.path().join("state"),
                shared_dir: self.dir.path().join("shared"),
                workspace: self.dir.path().join("workspace"),
                runtime_dir: self.dir.path().join("runtime"),
                start_timeout,
            }
        }

        fn count_launches(&self) -> usize {
            match std::fs::read_to_string(&self.count_file) {
                Ok(content) => content.lines().count(),
                Err(_) => 0,
            }
        }
    }

    /// Keeper de `http.sock` : lie le chemin, absorbe les connexions, et
    /// rebondit si le fichier est délié (le superviseur supprime les sockets
    /// restantes avant chaque lancement).
    fn spawn_socket_keeper(socket: PathBuf) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                if let Ok(listener) = UnixListener::bind(&socket) {
                    loop {
                        if std::fs::metadata(&socket).is_err() {
                            break;
                        }
                        match tokio::time::timeout(Duration::from_millis(20), listener.accept())
                            .await
                        {
                            Ok(Ok((_stream, _peer))) => {}
                            Ok(Err(_)) => break,
                            // Timeout : revérifier que le fichier est
                            // toujours lié (rebond si délié).
                            Err(_) => {}
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
    }

    // Scenario: vivant_mais_socket_muette
    #[tokio::test]
    async fn vivant_mais_socket_muette() {
        let h = Harness::new();
        let bin = h.write_bin("exec sleep 600");
        let sup = Supervisor::new(h.settings(bin, Duration::from_secs(10)));
        let keeper = spawn_socket_keeper(sup.http_socket.clone());
        sup.ensure_running().await.unwrap();

        // Le processus vit toujours, mais plus personne n'écoute.
        keeper.abort();
        let _ = keeper.await;

        let socket = tokio::time::timeout(Duration::from_secs(5), sup.ensure_running())
            .await
            .expect("ensure_running ne doit jamais attendre la fin d'un processus vivant")
            .unwrap();
        assert_eq!(socket, sup.http_socket);
        assert_eq!(h.count_launches(), 1);
    }

    // Scenario: demarrage_abandonne
    #[tokio::test]
    async fn demarrage_abandonne() {
        let h = Harness::new();
        let bin = h.write_bin("exec sleep 600");
        let sup = Supervisor::new(h.settings(bin, Duration::from_secs(60)));

        // Aucune socket : le démarrage est en cours quand l'appelant abandonne.
        let abandoned =
            tokio::time::timeout(Duration::from_millis(500), sup.ensure_running()).await;
        assert!(abandoned.is_err(), "le démarrage doit être encore en cours");
        let pid = std::fs::read_to_string(&h.pid_file).unwrap();
        let stat = PathBuf::from(format!("/proc/{}/stat", pid.trim()));

        // Mort = disparu, ou zombie en attente de récolte.
        let dead = || std::fs::read_to_string(&stat).map_or(true, |s| s.contains(") Z "));
        for _ in 0..100 {
            if dead() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(dead(), "le processus abandonné tourne encore");
    }

    // Scenario: preparation_du_disque
    #[tokio::test]
    async fn preparation_du_disque() {
        use std::os::unix::fs::PermissionsExt;
        let h = Harness::new();
        let bin = h.write_bin("exec sleep 600");
        let sup = Supervisor::new(h.settings(bin, Duration::from_secs(10)));
        let _keeper = spawn_socket_keeper(sup.http_socket.clone());

        let socket = sup.ensure_running().await.unwrap();
        assert_eq!(socket, sup.settings.runtime_dir.join("http.sock"));
        assert!(sup.settings.state_dir.join("data/User").is_dir());
        assert!(sup.settings.state_dir.join("portable").is_dir());
        assert!(sup.settings.shared_dir.join("extensions").is_dir());
        assert_eq!(
            std::fs::read_to_string(sup.settings.shared_dir.join("settings.json")).unwrap(),
            "{}"
        );
        assert_eq!(
            std::fs::read_link(sup.settings.state_dir.join("data/User/settings.json")).unwrap(),
            sup.settings.shared_dir.join("settings.json")
        );
        let mode = std::fs::metadata(&sup.settings.runtime_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700, "runtime_dir en mode 0700");
    }

    // Scenario: reglages_existants_conserves
    #[tokio::test]
    async fn reglages_existants_conserves() {
        let h = Harness::new();
        std::fs::create_dir_all(h.dir.path().join("shared")).unwrap();
        std::fs::write(h.dir.path().join("shared/settings.json"), "{\"a\":1}").unwrap();
        let bin = h.write_bin("exec sleep 600");
        let sup = Supervisor::new(h.settings(bin, Duration::from_secs(10)));
        let _keeper = spawn_socket_keeper(sup.http_socket.clone());

        sup.ensure_running().await.unwrap();
        assert_eq!(
            std::fs::read_to_string(sup.settings.shared_dir.join("settings.json")).unwrap(),
            "{\"a\":1}"
        );
    }

    // Scenario: arguments_exacts
    #[tokio::test]
    async fn arguments_exacts() {
        let h = Harness::new();
        let bin = h.write_bin("exec sleep 600");
        let sup = Supervisor::new(h.settings(bin, Duration::from_secs(10)));
        let _keeper = spawn_socket_keeper(sup.http_socket.clone());

        sup.ensure_running().await.unwrap();
        let argv: Vec<String> = std::fs::read_to_string(&h.argv_file)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        let s = &sup.settings;
        assert_eq!(
            argv,
            vec![
                "--auth".to_string(),
                "none".to_string(),
                "--socket".to_string(),
                s.runtime_dir.join("http.sock").display().to_string(),
                "--socket-mode".to_string(),
                "600".to_string(),
                "--session-socket".to_string(),
                s.runtime_dir.join("ipc.sock").display().to_string(),
                "--disable-proxy".to_string(),
                "--disable-telemetry".to_string(),
                "--disable-update-check".to_string(),
                "--config".to_string(),
                s.state_dir.join("config.yaml").display().to_string(),
                "--user-data-dir".to_string(),
                s.state_dir.join("data").display().to_string(),
                "--extensions-dir".to_string(),
                s.shared_dir.join("extensions").display().to_string(),
                s.workspace.display().to_string(),
            ]
        );
    }

    // Scenario: environnement_filtre
    #[tokio::test]
    async fn environnement_filtre() {
        let h = Harness::new();
        let bin = h.write_bin("exec sleep 600");
        let sup = Supervisor::new(h.settings(bin, Duration::from_secs(10)));
        let _keeper = spawn_socket_keeper(sup.http_socket.clone());

        sup.ensure_running().await.unwrap();
        let env: std::collections::HashMap<String, String> = std::fs::read_to_string(&h.env_file)
            .unwrap()
            .lines()
            .filter_map(|line| {
                line.split_once('=')
                    .map(|(k, v)| (k.to_string(), v.to_string()))
            })
            .collect();
        let portable = sup.settings.state_dir.join("portable");
        assert_eq!(
            env.get("VSCODE_PORTABLE").map(String::as_str),
            Some(portable.display().to_string().as_str())
        );
        assert!(
            !env.keys()
                .any(|k| k.starts_with("VSCODE_") && k != "VSCODE_PORTABLE"),
            "aucune autre variable VSCODE_* : {:?}",
            env.keys().collect::<Vec<_>>()
        );
        assert!(
            !env.keys().any(|k| k.starts_with("CODE_SERVER_")),
            "aucune variable CODE_SERVER_*"
        );
        assert!(!env.contains_key("PASSWORD"), "PASSWORD absent");
        assert!(
            !env.contains_key("HASHED_PASSWORD"),
            "HASHED_PASSWORD absent"
        );
        assert!(env.contains_key("PATH"), "l'environnement du serveur passe");

        // Le filtre lui-même, sur entrées synthétiques : le processus de test
        // ne peut pas porter VSCODE_IPC_HOOK_CLI sans mutation unsafe de
        // l'environnement (edition 2024, set_var).
        assert!(is_filtered_env("VSCODE_IPC_HOOK_CLI"));
        assert!(is_filtered_env("CODE_SERVER_PARENT_PID"));
        assert!(is_filtered_env("PASSWORD"));
        assert!(is_filtered_env("HASHED_PASSWORD"));
        assert!(is_filtered_env("VSCODE_PORTABLE"));
        assert!(!is_filtered_env("CARGO_HOME"));
        assert!(!is_filtered_env("PATH"));
    }

    // Scenario: une_seule_instance
    #[tokio::test]
    async fn une_seule_instance() {
        let h = Harness::new();
        let bin = h.write_bin("exec sleep 600");
        let sup = Supervisor::new(h.settings(bin, Duration::from_secs(10)));
        let _keeper = spawn_socket_keeper(sup.http_socket.clone());

        let (a, b) = tokio::join!(sup.ensure_running(), sup.ensure_running());
        let a = a.unwrap();
        let b = b.unwrap();
        let c = sup.ensure_running().await.unwrap();
        assert_eq!(a, c);
        assert_eq!(b, c);
        assert_eq!(h.count_launches(), 1, "un seul lancement");
    }

    // Scenario: relance_apres_la_mort
    #[tokio::test]
    async fn relance_apres_la_mort() {
        let h = Harness::new();
        let bin = h.write_bin("exec sleep 600");
        let sup = Supervisor::new(h.settings(bin, Duration::from_secs(10)));
        let _keeper = spawn_socket_keeper(sup.http_socket.clone());

        let first = sup.ensure_running().await.unwrap();
        let pid: u32 = std::fs::read_to_string(&h.pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        kill_process(pid);
        // Le signal SIGKILL peut mettre quelques microsecondes à être livré :
        // attendre la mort effective, sinon le chemin rapide du superviseur
        // rend la socket du processus mourant (contrat : « en vie et prêt »).
        for _ in 0..40 {
            if !process_running(pid) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let second = sup.ensure_running().await.unwrap();
        assert_eq!(first, second);
        assert_eq!(h.count_launches(), 2, "un second lancement");
        assert!(!process_running(pid), "l'instance tuée ne tourne plus");
    }

    // Scenario: binaire_qui_sort_aussitot
    #[tokio::test]
    async fn binaire_qui_sort_aussitot() {
        let h = Harness::new();
        let bin = h.write_bin("exit 1");
        let sup = Supervisor::new(h.settings(bin, Duration::from_secs(30)));

        let start = std::time::Instant::now();
        let err = sup.ensure_running().await.unwrap_err();
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "l'erreur revient sans attendre le délai de 30 s"
        );
        assert!(matches!(err, StartError::Exited(_)), "{err}");
    }

    // Scenario: delai_depasse
    #[tokio::test]
    async fn delai_depasse() {
        let h = Harness::new();
        let bin = h.write_bin("exec sleep 600");
        let sup = Supervisor::new(h.settings(bin, Duration::from_millis(300)));

        let err = sup.ensure_running().await.unwrap_err();
        assert!(matches!(err, StartError::Timeout(_)), "{err}");
        let pid: u32 = std::fs::read_to_string(&h.pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        for _ in 0..40 {
            if !process_running(pid) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!process_running(pid), "le processus factice ne tourne plus");
    }

    // Doit (sans Scenario dédié) : tuer le processus à la destruction du
    // superviseur.
    #[tokio::test]
    async fn drop_tue_le_processus() {
        let h = Harness::new();
        let bin = h.write_bin("exec sleep 600");
        let sup = Supervisor::new(h.settings(bin, Duration::from_secs(10)));
        let _keeper = spawn_socket_keeper(sup.http_socket.clone());

        sup.ensure_running().await.unwrap();
        let pid: u32 = std::fs::read_to_string(&h.pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        drop(sup);
        for _ in 0..40 {
            if !process_running(pid) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!process_running(pid), "le processus est tué");
    }

    /// Tue un processus par son pid. `kill` n'existe que comme builtin
    /// shell dans cette image (pas de binaire) : `libc::kill`.
    /// process.sdd Scenario `relance_apres_la_mort` ; exemption `unsafe_code`
    /// (deny, tooling.sdd) ciblée sur ce test.
    // SAFETY de l'appel : le pid vient du faux binaire lancé par le test ;
    // SIGKILL ne corrompt rien. cast_possible_wrap : les pid du noyau
    // (et donc ceux du test) tiennent dans `pid_t` (i32 sous Linux).
    #[allow(unsafe_code, clippy::cast_possible_wrap)]
    fn kill_process(pid: u32) {
        let _ = unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
    }

    /// Processus mort : absent de `/proc`, ou zombie (tué mais pas encore
    /// récolté — il ne tourne plus).
    fn process_running(pid: u32) -> bool {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        let Some((_, rest)) = stat.rsplit_once(')') else {
            return true;
        };
        !rest.trim_start().starts_with('Z')
    }
}
