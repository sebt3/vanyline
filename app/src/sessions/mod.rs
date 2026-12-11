//! Sessions lymaille de l'app : hébergement des sessions par miryad-core — contrat :
//! `mod.sdd`. L'hôte vit dans ./host.rs, le catalogue dans ./catalog.rs, les événements dans
//! ./events.rs ; ce fichier porte le MONTAGE : l'unique hôte fourni à miryad-core, le
//! `SessionManager` et les routes de conversation sous `/api/v1/lymaille`, et le refus fermé
//! sans hôte (`FR-1`).

pub(crate) mod catalog;
#[allow(dead_code)]
// `publish_host`/`HostEvent` : aucun publieur branché avant la Solution `app/ui-actions`
// (`./events.sdd` `Tasks`) — le montage B9 branche l'hôte et le catalogue, pas les
// événements — tooling.sdd
mod events;
mod host;
mod toolsets;

/// Formes des identifiants de contexte `H_…` (`./host.sdd`), consommées par `widgets/run.rs`.
pub(crate) use host::{h_project_id, h_sandbox_id};

use std::sync::Arc;

use axum::Router;
use sea_orm::DatabaseConnection;

use lymaille::TurnGate;
use miryad_core::lymaille::EnvSecretResolver;
use miryad_core::lymaille::EventHub;
use miryad_core::lymaille::SharedHost;
use miryad_core::lymaille::conversations_router;
use miryad_core::lymaille::interactive::assemble::AssembleDeps;
use miryad_core::lymaille::interactive::manager::{Limits, ManagerDeps, SessionManager};
use miryad_core::lymaille::resource_module::ResourceRegistry;

use vanyline_lib::k8s::VnlK8sClient;

use crate::AppState;
use crate::error::AppError;
use host::K8sHostGateway;
use host::VnlLymailleHost;

/// File par session du hub d'événements — le défaut conseillé par `EventHub::new` de
/// miryad-core (borné à `[16, 4096]` par la crate).
const CAPACITE_HUB: usize = 256;

/// L'unique implémentation de `LymailleHost` de l'app (`mod.sdd` `Must`, `FR-1`) : la
/// connexion de l'état miryad-core et le gateway branché sur le SLOT K8s lazy partagé avec
/// `AppState::k8s` — aucun second client, aucun second cache de jeton (`DEC-3`). Construction
/// sans I/O ni échec : la panne de l'hôte est fermée à l'usage, dans ./host.rs.
#[must_use]
pub(crate) fn lymaille_shared_host(state: &AppState) -> Arc<VnlLymailleHost> {
    lymaille_shared_host_des(
        state.auth.db.clone(),
        Arc::clone(&state.k8s),
        state.config.k8s_namespace.clone(),
    )
}

/// Même hôte, construit sur ses parties (connexion, slot K8s lazy, namespace) : le démarrage
/// (`../main.rs`) le construit AVANT l'`AppState`, qui porte le `WidgetService` partageant cet
/// hôte (`main.sdd` étape 10ter). Sans I/O ni échec.
#[must_use]
pub(crate) fn lymaille_shared_host_des(
    db: DatabaseConnection,
    k8s: Arc<tokio::sync::Mutex<Option<VnlK8sClient>>>,
    namespace: Option<String>,
) -> Arc<VnlLymailleHost> {
    Arc::new(VnlLymailleHost::new(
        db,
        Arc::new(K8sHostGateway::new(k8s, namespace)),
    ))
}

/// Le `SessionManager` de l'app : deps d'assemblage de miryad-core avec l'hôte fourni au
/// montage — `AssembleDeps::host` est le SEUL point où miryad-core 0.4.0 accepte l'hôte
/// (`MiryadAuthState` ne porte aucun champ hôte) — secrets par variable d'environnement
/// (`EnvSecretResolver`) et registre de ressources vide (les modules d'hôte ne sont pas
/// montés dans cette tranche). Séam `pub(crate)` (jurisprudence `start_with`) : les Scenario
/// d'ouverture par écran l'exercent sans servir de HTTP.
pub(crate) fn lymaille_session_manager(
    host: Option<SharedHost>,
    db: DatabaseConnection,
) -> SessionManager {
    let mut assemble = AssembleDeps::new(
        db,
        Arc::new(ResourceRegistry::new()),
        Arc::new(EnvSecretResolver),
        Arc::new(EventHub::new(None, CAPACITE_HUB)),
    );
    assemble.host = host;
    SessionManager::new(ManagerDeps {
        assemble,
        gate: TurnGate::new(),
        turn_lock: None,
        limits: Limits::default(),
    })
}

/// Les routes de conversation de miryad-core (`conversations_router`, préfixe
/// `/api/v1/lymaille` FIGÉ par la crate — l'app ne sert aucune route de conversation propre
/// et ne proxy pas le SSE). Refus fermé (`FR-1`, Scenario « montage refusé sans hôte ») :
/// sans hôte fourni, AUCUNE route n'est montée et l'erreur cite `VNL-APP-SES-109` — la suite
/// des identifiants de montage après `VNL-APP-SES-101..107` (./host.rs) et `108`
/// (./catalog.rs, ./events.rs).
///
/// # Errors
///
/// [`AppError::InternalError`] citant `VNL-APP-SES-109` quand aucun hôte n'est fourni.
pub(crate) fn lymaille_router(
    host: Option<SharedHost>,
    db: DatabaseConnection,
) -> Result<Router<AppState>, AppError> {
    let Some(host) = host else {
        return Err(AppError::InternalError(
            "VNL-APP-SES-109: montage des sessions lymaille refusé — aucun hôte fourni".to_string(),
        ));
    };
    Ok(conversations_router::<AppState>(lymaille_session_manager(
        Some(host),
        db,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::db::entities::owner_links;
    use crate::db::test_support::real_db;
    use crate::sessions::catalog::{
        G_CONFIG, G_HOME, G_VANYLINE_CONFIG, G_VANYLINE_HOME, G_VANYLINE_PROJECT,
        agent_pour_contexte, ensure_catalog,
    };
    use crate::sessions::host::{HostEntity, HostGatewayError, h_project_id, h_sandbox_id};
    use chrono::Utc;
    use sea_orm::{ActiveModelTrait, ActiveValue::NotSet, Set};
    use std::collections::HashSet;
    use std::future::Future;
    use std::pin::Pin;
    use vanyline_lib::k8s::OwnerToken;

    /// Gateway factice de test : seuls les Projects existent (les contextes `H_` d'ouverture
    /// par écran) ; passe par le séam `HostGateway` (convention anti-mock `lib/src/k8s.sdd`).
    struct PorteurFactice {
        projects: HashSet<(String, String)>,
    }

    impl PorteurFactice {
        fn avec_project(owner: &str, nom: &str) -> Self {
            Self {
                projects: HashSet::from([(owner.to_string(), nom.to_string())]),
            }
        }
    }

    impl crate::sessions::host::HostGateway for PorteurFactice {
        fn sandbox_mcp_url<'a>(
            &'a self,
            _owner: &'a str,
            _name: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<String, HostGatewayError>> + Send + 'a>> {
            Box::pin(async { Ok("http://sandbox-web.ana-ns.svc:3000/mcp".to_string()) })
        }
        fn owner_token<'a>(
            &'a self,
            _owner: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<OwnerToken, HostGatewayError>> + Send + 'a>>
        {
            Box::pin(async {
                Ok(OwnerToken {
                    token: "jwt-du-sa-d-ana".to_string(),
                    expires_at: Utc::now(),
                })
            })
        }
        fn sandbox<'a>(
            &'a self,
            _owner: &'a str,
            _name: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<HostEntity, HostGatewayError>> + Send + 'a>>
        {
            Box::pin(async { Err(HostGatewayError::Refused) })
        }
        fn project<'a>(
            &'a self,
            owner: &'a str,
            name: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<HostEntity, HostGatewayError>> + Send + 'a>>
        {
            let existants = &self.projects;
            Box::pin(async move {
                let cle = (owner.to_string(), name.to_string());
                if existants.contains(&cle) {
                    Ok(HostEntity {
                        name: name.to_string(),
                        namespace: Some(format!("vanyline-{owner}")),
                    })
                } else {
                    Err(HostGatewayError::Refused)
                }
            })
        }
    }

    /// Scenario : « montage refusé sans hôte » (`mod.sdd`) — aucun hôte fourni au montage
    /// n'EST PAS une option : `lymaille_router` rend une erreur citant `VNL-APP-SES-109` et
    /// aucune route de conversation n'existe (`FR-1`, échec fermé — le démarrage de l'app
    /// convertit cette erreur en sortie fatale, ./../main.rs).
    #[tokio::test]
    async fn montage_refuse_sans_hote() {
        let db = real_db().await;

        let Err(err) = lymaille_router(None, db) else {
            panic!("un montage sans hôte doit être refusé, jamais servir des routes");
        };
        let rendu = err.to_string();
        assert!(
            rendu.contains("VNL-APP-SES-109"),
            "l'erreur doit porter l'identifiant de montage : {rendu}"
        );
    }

    /// Scenario : « routes sous lymaille et pas ailleurs » (volet montage en base réelle) —
    /// avec l'hôte fourni, le routeur est construit ; la table complète des routes servies
    /// sous `/api/v1/lymaille` et nulle part ailleurs est verrouillée par le test du routeur
    /// complet de ./../main.rs (`routes_sous_lymaille_et_pas_ailleurs`).
    #[tokio::test]
    async fn montage_avec_hote_construit_le_routeur() {
        let db = real_db().await;
        let hote: SharedHost = Arc::new(VnlLymailleHost::new(
            db.clone(),
            Arc::new(PorteurFactice::avec_project("ana", "p")),
        ));

        drop(
            lymaille_router(Some(hote), db).expect("avec l'hôte, le montage construit le routeur"),
        );
    }

    /// Scenario : « ouverture selon l'écran (`AC-4`) » — integration réelle sur Postgres de
    /// test (sqlite mémoire) : `ensure_catalog` puis ouverture par le `SessionManager`
    /// monté, SANS que l'appelant nomme d'agent pour les contextes stockés (`DEC-7`) et avec
    /// l'agent de la table compilée pour les `H_` (`DEC-6`). Le SSE multi-sessions réel et
    /// les tours d'agent relèvent du cluster (aucun fournisseur de modèle monté ici) —
    /// signalé au rapport.
    #[tokio::test]
    async fn ouverture_par_ecran_apres_catalogue() {
        let db = real_db().await;
        ensure_catalog(&db).await.expect("catalogue publié");
        let user = miryad_core::users::resolve_user(&db, "sub-ana", None)
            .await
            .expect("utilisateur miryad résolu");
        owner_links::ActiveModel {
            id: NotSet,
            user_id: Set(user.id),
            k8s_owner_name: Set(Some("ana".to_string())),
        }
        .insert(&db)
        .await
        .expect("lien d'owner posé");

        let hote: SharedHost = Arc::new(VnlLymailleHost::new(
            db.clone(),
            Arc::new(PorteurFactice::avec_project("ana", "mon-projet")),
        ));
        let manager = lymaille_session_manager(Some(hote), db.clone());

        // Accueil (`DEC-7`) : nature et agent viennent du type, l'appelant ne nomme rien.
        let accueil = manager
            .open("sub-ana", G_HOME, None)
            .await
            .expect("l'accueil ouvre une session");
        assert_eq!(accueil.kind, lymaille::SessionKind::Work);
        assert_eq!(accueil.agent_id, G_VANYLINE_HOME);
        assert_eq!(accueil.context, G_HOME);

        // Configuration : la nature `Config` et son agent viennent aussi du type.
        let config = manager
            .open("sub-ana", G_CONFIG, None)
            .await
            .expect("la configuration ouvre une session");
        assert_eq!(config.kind, lymaille::SessionKind::Config);
        assert_eq!(config.agent_id, G_VANYLINE_CONFIG);

        // Écran projet (`DEC-6`) : l'identifiant `H_` ouvre avec l'agent de la table
        // compilée — c'est le montage qui le nomme, pas l'utilisateur.
        let id = h_project_id("mon-projet");
        let agent = agent_pour_contexte(&id).expect("l'écran projet désigne son agent");
        let projet = manager
            .open("sub-ana", &id, Some(agent))
            .await
            .expect("le projet ouvre une session sur son H_");
        assert_eq!(projet.kind, lymaille::SessionKind::Work);
        assert_eq!(projet.agent_id, G_VANYLINE_PROJECT);

        // Un `H_` sans agent explicite est refusé par miryad-core : la table compilée est
        // BIEN ce qui rend l'ouverture par écran possible (`DEC-6`).
        assert!(
            manager.open("sub-ana", &id, None).await.is_err(),
            "un contexte hôte sans agent explicite ne doit rien ouvrir"
        );
    }

    // ── Scenario `AC-9` (`dsd/app/sessions.md`) : sessions réellement assemblées, un
    // agent par écran, chacun appelle une fonction de `G_vanyline_resources` ; seule la
    // session sandbox appelle une fonction de `G_vanyline_sandbox`, qui atteint le
    // serveur MCP (`DEC-12`, `FR-13`, `FR-14`). ──

    /// Gateway factice de l'`AC-9` : le projet `mon-projet` et la sandbox `ma-sandbox`
    /// existent à portée d'Ana ; l'URL MCP de la sandbox est celle du serveur factice ;
    /// le jeton d'Owner porte une expiration future — `resolve_role` refuse un jeton
    /// expiré (échec fermé, `miryad-core/mcp_access`).
    struct PasserelleAc9 {
        mcp_url: String,
    }

    impl crate::sessions::host::HostGateway for PasserelleAc9 {
        fn sandbox_mcp_url<'a>(
            &'a self,
            _owner: &'a str,
            _name: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<String, HostGatewayError>> + Send + 'a>> {
            Box::pin(async { Ok(self.mcp_url.clone()) })
        }
        fn owner_token<'a>(
            &'a self,
            _owner: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<OwnerToken, HostGatewayError>> + Send + 'a>>
        {
            Box::pin(async {
                Ok(OwnerToken {
                    token: "jwt-du-sa-d-ana".to_string(),
                    expires_at: Utc::now()
                        .checked_add_signed(chrono::Duration::hours(1))
                        .expect("l'heure future se calcule"),
                })
            })
        }
        fn sandbox<'a>(
            &'a self,
            _owner: &'a str,
            _name: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<HostEntity, HostGatewayError>> + Send + 'a>>
        {
            Box::pin(async {
                Ok(HostEntity {
                    name: "ma-sandbox".to_string(),
                    namespace: Some("vanyline-ana".to_string()),
                })
            })
        }
        fn project<'a>(
            &'a self,
            _owner: &'a str,
            _name: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<HostEntity, HostGatewayError>> + Send + 'a>>
        {
            Box::pin(async {
                Ok(HostEntity {
                    name: "mon-projet".to_string(),
                    namespace: Some("vanyline-ana".to_string()),
                })
            })
        }
    }

    /// Serveur MCP factice (streamable HTTP, jurisprudence du faux serveur de
    /// `lymaille/modules/mcp_client.rs`) : répond `initialize` (version de protocole
    /// `2025-11-25`), `tools/list` (un seul outil `read_file`, schéma d'entrée valide —
    /// `mcp_module` le compile) et `tools/call`, et note chaque appel d'outil reçu. Le
    /// connecteur rmcp s'ouvre pendant l'assemblage (`mcp_module` liste les outils à la
    /// construction du module) : le serveur doit donc répondre durant `assemble_session`.
    struct FausseSandboxMcp {
        url: String,
        appels: Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>,
    }

    impl FausseSandboxMcp {
        async fn demarrer() -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("un port local se lie");
            let addr = listener
                .local_addr()
                .expect("un listener lié a une adresse");
            let appels: Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>> =
                Arc::new(std::sync::Mutex::new(Vec::new()));
            let notees = Arc::clone(&appels);
            tokio::spawn(async move {
                while let Ok((connexion, _pair)) = listener.accept().await {
                    let notees = Arc::clone(&notees);
                    tokio::spawn(async move {
                        servir_connexion(connexion, notees).await;
                    });
                }
            });
            Self {
                url: format!("http://{addr}/mcp"),
                appels,
            }
        }

        /// Les appels d'outil reçus, `(nom, arguments)`.
        fn appels(&self) -> Vec<(String, serde_json::Value)> {
            self.appels
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }

    /// Lit une requête HTTP (une seule par connexion, `connection: close`) et répond.
    async fn servir_connexion(
        mut connexion: tokio::net::TcpStream,
        appels: Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>,
    ) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let mut tampon = Vec::new();
        let mut morceau = [0u8; 1024];
        let fin_tete: Option<usize> = loop {
            if let Some(position) = tampon.windows(4).position(|fenetre| fenetre == b"\r\n\r\n") {
                break Some(position);
            }
            match connexion.read(&mut morceau).await {
                Ok(0) | Err(_) => break None,
                Ok(lu) => tampon.extend_from_slice(&morceau[..lu]),
            }
        };
        let Some(fin_tete) = fin_tete else {
            return;
        };
        let entete = String::from_utf8_lossy(&tampon[..fin_tete]).into_owned();
        let longueur: usize = entete
            .lines()
            .find_map(|ligne| {
                let (nom, valeur) = ligne.split_once(':')?;
                nom.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| valeur.trim().parse().ok())?
            })
            .unwrap_or(0);
        let mut corps = tampon.split_at(fin_tete).1.get(4..).unwrap_or(&[]).to_vec();
        while corps.len() < longueur {
            match connexion.read(&mut morceau).await {
                Ok(0) | Err(_) => return,
                Ok(lu) => corps.extend_from_slice(&morceau[..lu]),
            }
        }

        let message: serde_json::Value =
            serde_json::from_slice(&corps).unwrap_or(serde_json::Value::Null);
        let methode = message
            .get("method")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let identifiant = message.get("id").cloned();
        let resultat = match methode {
            "initialize" => Some(serde_json::json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "fausse-sandbox", "version": "0.0.0"},
            })),
            "tools/list" => Some(serde_json::json!({"tools": [{
                "name": "read_file",
                "description": "Lit un fichier de la sandbox.",
                "inputSchema": {
                    "type": "object",
                    "properties": {"path": {"type": "string"}},
                    "required": ["path"],
                },
            }]})),
            "tools/call" => {
                let nom = message
                    .pointer("/params/name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let arguments = message
                    .pointer("/params/arguments")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                appels
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push((nom, arguments));
                Some(serde_json::json!({
                    "content": [{"type": "text", "text": "1: contenu du fichier"}],
                }))
            }
            _ => None,
        };
        let (statut, texte) = match (identifiant, resultat) {
            (Some(identifiant), Some(resultat)) => (
                200,
                serde_json::json!({"jsonrpc": "2.0", "id": identifiant, "result": resultat})
                    .to_string(),
            ),
            _ => (202, String::new()),
        };
        let reponse = format!(
            "HTTP/1.1 {statut} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{texte}",
            texte.len()
        );
        let _ = connexion.write_all(reponse.as_bytes()).await;
        let _ = connexion.shutdown().await;
    }

    /// Scenario `AC-9` : quatre sessions réellement assemblées — accueil, configuration,
    /// projet, sandbox — l'agent de chaque écran appelle une fonction de
    /// `G_vanyline_resources` ; seule la session sandbox appelle une fonction de
    /// `G_vanyline_sandbox`, qui atteint le serveur MCP factice ; aucun avis
    /// d'omission de rôle sur aucune session.
    #[tokio::test(flavor = "multi_thread")]
    async fn ac9_les_agents_de_chaque_ecran_agissent() {
        use miryad_core::lymaille::{
            CallerPrincipal, Identity, interactive::assemble::AssembleDeps,
        };

        let db = real_db().await;
        ensure_catalog(&db).await.expect("catalogue publié");
        semer_configuration_modelle(&db).await;
        lier_ana(&db).await;

        let mcp = FausseSandboxMcp::demarrer().await;
        let hote: SharedHost = Arc::new(VnlLymailleHost::new(
            db.clone(),
            Arc::new(PasserelleAc9 {
                mcp_url: mcp.url.clone(),
            }),
        ));
        let manager = lymaille_session_manager(Some(Arc::clone(&hote)), db.clone());

        // Les quatre sessions, ouvertes par écran — les `H_` avec l'agent de la table
        // compilée (`DEC-6`), les stockés sans agent nommé (`DEC-7`).
        let accueil = manager
            .open("sub-ana", G_HOME, None)
            .await
            .expect("accueil");
        let config = manager
            .open("sub-ana", G_CONFIG, None)
            .await
            .expect("configuration");
        let id_projet = h_project_id("mon-projet");
        let projet = manager
            .open(
                "sub-ana",
                &id_projet,
                Some(crate::sessions::catalog::G_VANYLINE_PROJECT),
            )
            .await
            .expect("projet");
        let id_sandbox = h_sandbox_id("ana", "ma-sandbox");
        let sandbox = manager
            .open(
                "sub-ana",
                &id_sandbox,
                Some(crate::sessions::catalog::G_VANYLINE_SANDBOX),
            )
            .await
            .expect("sandbox");

        // Les dépendances d'assemblage, montées comme en production (`mod.rs`) : l'hôte
        // fourni, le registre de ressources vide (`toolsets.sdd` `Must not`), les secrets
        // par variable d'environnement.
        let mut assemble = AssembleDeps::new(
            db.clone(),
            Arc::new(ResourceRegistry::new()),
            Arc::new(EnvSecretResolver),
            Arc::new(EventHub::new(None, CAPACITE_HUB)),
        );
        assemble.host = Some(hote);

        let caller: CallerPrincipal = Identity::new(db.clone())
            .resolve("sub-ana")
            .await
            .expect("principal relu");

        // Chaque écran : la session s'assemble, l'agent appelle `describe` du toolset des
        // ressources ; seule la sandbox atteint son outil.
        for anse in [&accueil, &config, &projet, &sandbox] {
            verifier_session_ac9(&assemble, &caller, anse, &id_sandbox).await;
        }

        // Le serveur MCP factice a bien reçu l'appel d'outil — la chaîne complète
        // toolset → rôle → connecteur → serveur est prouvée.
        let appels = mcp.appels();
        assert_eq!(
            appels.len(),
            1,
            "un seul appel d'outil, sur la session sandbox : {appels:?}"
        );
        assert_eq!(appels[0].0, "read_file");
        assert_eq!(
            appels[0].1,
            serde_json::json!({"path": "a"}),
            "l'argument traverse l'enrobage sans transformation"
        );
    }

    /// Sème le profil `default` (le réglage `default_profile` absent retombe dessus) et
    /// son fournisseur — auth `None` : aucune résolution de secret, le client d'inférence
    /// est construit sans appel réseau. L'écriture de la configuration de modèle est
    /// réservée aux administrateurs (`miryad-core/store/catalog.rs`).
    async fn semer_configuration_modelle(db: &DatabaseConnection) {
        use lymaille::{
            ModelProfile, ProfileStore as _, Provider, ProviderLevel, ProviderStore as _,
        };
        use miryad_core::lymaille::LymailleStores;
        use miryad_core::users::{ADMIN_GROUP_NAME, resolve_user, sync_group_memberships};

        let admin = resolve_user(db, "sub-admin", None)
            .await
            .expect("compte administrateur créé");
        sync_group_memberships(db, admin.id, &[ADMIN_GROUP_NAME.to_string()])
            .await
            .expect("appartenance au groupe admin");
        let stores = LymailleStores::new(db.clone(), "sub-admin");
        stores
            .profiles()
            .put_profile(
                &ModelProfile::new(
                    "default".to_string(),
                    "local".to_string(),
                    "modele-test".to_string(),
                )
                .with_context_size(8192),
            )
            .await
            .expect("le profil par défaut est semé");
        stores
            .providers()
            .put_provider(
                &Provider::new(
                    "local".to_string(),
                    "openai".to_string(),
                    "http://127.0.0.1:9/v1".to_string(),
                    None,
                    ProviderLevel::User,
                )
                .expect("des références simples font un provider"),
            )
            .await
            .expect("le fournisseur est semé");
    }

    /// Lie l'utilisatrice `sub-ana` à l'owner `ana` — le projet et la sandbox sont à sa
    /// portée (`FR-2`).
    async fn lier_ana(db: &DatabaseConnection) {
        let ana = miryad_core::users::resolve_user(db, "sub-ana", None)
            .await
            .expect("compte d'Ana créé");
        owner_links::ActiveModel {
            id: NotSet,
            user_id: Set(ana.id),
            k8s_owner_name: Set(Some("ana".to_string())),
        }
        .insert(db)
        .await
        .expect("lien d'owner posé");
    }

    /// Une session assemblée pour de vrai (`AC-9`) : l'agent appelle une fonction de
    /// `G_vanyline_resources` ; la fonction sandbox n'atteint le serveur MCP factice que
    /// sur la session sandbox (`NotFound` ailleurs — module non monté). Aucun avis
    /// d'omission de rôle ne subsiste.
    async fn verifier_session_ac9(
        assemble: &miryad_core::lymaille::interactive::assemble::AssembleDeps,
        caller: &miryad_core::lymaille::CallerPrincipal,
        anse: &miryad_core::lymaille::interactive::manager::SessionHandle,
        id_sandbox: &str,
    ) {
        use lymaille::{
            CancelHandle, Redactor, RunEnv, RunStatus, Scratchpad, ScriptErrorClass, SystemClock,
        };
        use miryad_core::lymaille::interactive::assemble::assemble_session;

        let assembled = assemble_session(
            assemble,
            caller,
            anse.kind,
            &anse.agent_id,
            &anse.id,
            None,
            None,
        )
        .await
        .unwrap_or_else(|erreur| panic!("la session {} s'assemble : {erreur}", anse.context));
        assert!(
            assembled
                .notices()
                .iter()
                .all(|avis| !avis.contains("omitted")),
            "aucun rôle omis sur {}, avis : {:?}",
            anse.context,
            assembled.notices()
        );
        let pad = Scratchpad::new(assembled.engine());
        let clock = SystemClock::new();
        let redactor = Redactor::default();
        let env = RunEnv::new(anse.agent_id.as_str(), &redactor, &clock);
        let sortie = pad
            .run(
                "G_vanyline_resources::describe()",
                &CancelHandle::new(),
                &env,
            )
            .await;
        assert!(
            matches!(sortie.status(), RunStatus::Ok),
            "l'agent de {} appelle une fonction de `G_vanyline_resources` : {:?}",
            anse.context,
            sortie.status()
        );
        let sortie = pad
            .run(
                "G_vanyline_sandbox::read_file(#{path: \"a\"})",
                &CancelHandle::new(),
                &env,
            )
            .await;
        if anse.context == id_sandbox {
            assert!(
                matches!(sortie.status(), RunStatus::Ok),
                "l'agent de la sandbox appelle son outil : {:?}",
                sortie.status()
            );
        } else {
            assert!(
                matches!(
                    sortie.status(),
                    RunStatus::Failed(ScriptErrorClass::NotFound)
                ),
                "l'agent de {} ne voit pas le toolset sandbox : {:?}",
                anse.context,
                sortie.status()
            );
        }
    }
}
