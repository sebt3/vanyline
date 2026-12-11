//! Ouverture et reprise d'une session lymaille, partagée par `chat` et `run`.
//! Contrat : `session_open.sdd`.

use std::collections::BTreeMap;
use std::fmt::Display;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use lymaille::{
    AgentDefinition, AgentRef, CancelHandle, Capabilities, Clock, DEFAULT_SUMMARY_PROMPT,
    DefaultStrategy, EventSink, InferenceError, InferenceProvider, InferenceRequest,
    InferenceResponse, McpClientConfig, McpConnector, McpEnv, McpRetryPolicy, ModelSnapshot,
    Presentation, ProfileStore as _, Provenance, Provider, ProviderStore as _, Redactor,
    ReplayMode, ResolvedProfile, RigConfig, RigProvider, RmcpConnector, Scratchpad,
    ScratchpadEngine, ScratchpadLimits, SegmentContext, SessionId, SessionState, SystemClock,
    ToolsetContext, ToolsetStore as _, TurnConfig, TurnRunner, assemble, builtin_rhai_pad_skill,
    mcp_module, resolve_start, restore_session, rhai_pad_definition,
};
use thiserror::Error;
use vanyline_lib::sandbox_toolset::SANDBOX_DEPENDENCY;

use crate::host::HostError;
use crate::host::audit::{AuditLog, AuditSink};
use crate::host::catalog_store::FileCatalog;
use crate::host::context_derive::{ClusterSource, DerivedContext, derive_context};
use crate::host::layers::Layers;
use crate::host::owner_auth::OwnerAuth;
use crate::host::process_lock::SessionLock;
use crate::host::secrets::{SecretValue, Secrets};
use crate::host::session_index::FileSessionIndex;
use crate::host::session_store::FileSessionStore;
use crate::host::toolset_store::FileToolsets;
use crate::summarizer::ProviderSummarizer;
use crate::toolset_cmd::PLAFOND_RENDU_TOOLSET;

/// Marqueur d'une identifiant, un profil, un agent ou un contexte inconnu.
const UNKNOWN: &str = "VNL-CLI-SES-001";
/// Marqueur d'un refus de lymaille (agent, profil, moteur, restauration).
const LYMAILLE: &str = "VNL-CLI-SES-002";
/// Marqueur d'un module MCP de la sandbox indisponible.
const SANDBOX: &str = "VNL-CLI-SES-003";
/// Taille maximale du rendu d'un résultat, en caractères (budget du contexte).
pub const RENDU_MAX_CARACTERES: u64 = 12_000;

/// Fournisseur de la session, partagé avec son résumeur : le tour et la compaction interrogent le MÊME fournisseur
/// (`summarizer.sdd`, `session_open.sdd`, Handles).
pub struct SharedProvider<P>(Arc<P>);

/// Runner de tours d'une session ouverte : son fournisseur est partagé avec son résumeur de compaction.
pub type SessionRunner<P> =
    TurnRunner<SharedProvider<P>, DefaultStrategy<ProviderSummarizer<P>>, FileSessionStore>;

impl<P: InferenceProvider> InferenceProvider for SharedProvider<P> {
    fn complete(
        &self,
        request: InferenceRequest,
    ) -> impl Future<Output = Result<InferenceResponse, InferenceError>> + Send {
        self.0.complete(request)
    }

    fn stream<F>(
        &self,
        request: InferenceRequest,
        fragments: F,
    ) -> impl Future<Output = Result<InferenceResponse, InferenceError>> + Send
    where
        F: FnMut(&str) + Send,
    {
        self.0.stream(request, fragments)
    }
}

/// Où `open` lit la configuration et la session, et comment il atteint le cluster et le fournisseur.
pub trait OpenEnv: Send + Sync {
    /// Source de lectures du cluster (`context_derive`).
    type Cluster: ClusterSource + Send + Sync;
    /// Fournisseur d'inférence construit depuis la référence du provider.
    type Provider: InferenceProvider + Send + Sync + 'static;
    /// Connecteur MCP vers la sandbox.
    type Connector: McpConnector + Send + Sync + 'static;

    /// Répertoire personnel de l'utilisateur.
    fn home(&self) -> PathBuf;
    /// Répertoire de travail du processus.
    fn cwd(&self) -> PathBuf;
    /// Ouvre la source du cluster, dans le namespace demandé (ou celui du kubeconfig).
    fn connect<'a>(
        &'a self,
        namespace: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<Self::Cluster, String>> + Send + 'a>>;
    /// Construit le fournisseur d'inférence de `provider`, avec sa clé résolue si elle existe.
    fn provider(&self, provider: &Provider, key: Option<&str>) -> Result<Self::Provider, String>;
    /// Construit le connecteur MCP vers la sandbox `url`, authentifié comme l'Owner `owner`. Le connecteur est partagé
    /// (`Arc`) : le module MCP de lymaille le garde pour toute la durée de la session ou du script.
    fn sandbox_connector(
        &self,
        cluster: &Self::Cluster,
        owner: &str,
        url: &str,
    ) -> Result<Arc<Self::Connector>, String>;
}

/// Environnement de production : kubeconfig, inférence compatible `OpenAI` (`RigProvider`), MCP authentifié.
pub struct KubeEnv;

impl OpenEnv for KubeEnv {
    type Cluster = vanyline_lib::k8s::VnlK8sClient;
    type Provider = RigProvider;
    type Connector = RmcpConnector<OwnerAuth>;

    fn home(&self) -> PathBuf {
        dirs::home_dir().unwrap_or_default()
    }

    fn cwd(&self) -> PathBuf {
        std::env::current_dir().unwrap_or_default()
    }

    fn connect<'a>(
        &'a self,
        namespace: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<Self::Cluster, String>> + Send + 'a>> {
        Box::pin(async move {
            vanyline_lib::k8s::VnlK8sClient::discover(namespace.map(str::to_owned))
                .await
                .map_err(|erreur| format!("VNL-K8S-001: {erreur}"))
        })
    }

    fn provider(&self, provider: &Provider, key: Option<&str>) -> Result<RigProvider, String> {
        let config = RigConfig::new(provider.address().to_owned(), key.map(str::to_owned));
        Ok(RigProvider::new(&config))
    }

    fn sandbox_connector(
        &self,
        cluster: &vanyline_lib::k8s::VnlK8sClient,
        owner: &str,
        url: &str,
    ) -> Result<Arc<RmcpConnector<OwnerAuth>>, String> {
        let auth = Arc::new(OwnerAuth::new(cluster.clone(), owner.to_owned()));
        Ok(Arc::new(RmcpConnector::new(
            McpClientConfig::new(url),
            auth,
        )))
    }
}

/// Ce que l'appelant demande pour ouvrir une session.
#[derive(Debug, Clone)]
pub struct SessionRequest {
    /// Projet du contexte de travail.
    pub context: String,
    /// Owner K8s dont le namespace porte le projet et la sandbox.
    pub owner: String,
    /// Sandbox de travail, si `--sandbox`.
    pub sandbox: Option<String>,
    /// Session neuve, dernière du contexte, ou identifiée.
    pub resume: Resume,
    /// Profil de modèle (`-m`) ; absent, celui de l'agent.
    pub profile: Option<String>,
    /// Dépôt de configuration partagé, si explicite.
    pub repo: Option<PathBuf>,
    /// Namespace d'application (kubeconfig si absent).
    pub namespace: Option<String>,
}

/// Choix de la session à ouvrir (`-c`, `--resume`, sinon neuve).
#[derive(Debug, Clone)]
pub enum Resume {
    /// Session neuve.
    New,
    /// Dernière session du contexte (`-c`).
    Last,
    /// Session identifiée (`--resume`).
    Id(SessionId),
}

/// Session lymaille prête à conduire un tour.
pub struct OpenedSession<P, N>
where
    P: InferenceProvider + 'static,
    N: EventSink + 'static,
{
    /// Runner de tours de la session, avec son état. Sa compaction demande le résumé au fournisseur de la session.
    pub runner: SessionRunner<P>,
    /// Handle d'annulation du tour.
    pub cancel: CancelHandle,
    /// Puits d'audit ; ses échecs d'écriture se récupèrent par `take_failures`.
    pub audit: Arc<AuditSink<N>>,
    /// Verrou de la session, gardé tant que la session est ouverte.
    pub lock: SessionLock,
    /// Contexte dérivé du cluster pour cette session.
    pub derived: DerivedContext,
    /// Messages à afficher à l'ouverture (reprise sans session, restauration).
    pub notices: Vec<String>,
}

/// Erreur d'ouverture de session.
#[derive(Debug, Error)]
pub enum OpenError {
    /// Erreur de l'hôte (verrou, lecture, validation, cluster).
    #[error(transparent)]
    Host(#[from] HostError),
    /// Cluster injoignable, avec sa cause (`VNL-K8S-001`).
    #[error("{cause}")]
    Cluster {
        /// Cause avec son marqueur.
        cause: String,
    },
    /// Identifiant, profil ou agent inconnu, nommé dans la cause (`VNL-CLI-SES-001`).
    #[error("{cause}")]
    Unknown {
        /// Cause avec son marqueur.
        cause: String,
    },
    /// Refus de lymaille (agent, moteur, restauration) (`VNL-CLI-SES-002`).
    #[error("{cause}")]
    Lymaille {
        /// Cause avec son marqueur.
        cause: String,
    },
    /// Module MCP de la sandbox indisponible (`VNL-CLI-SES-003`).
    #[error("{cause}")]
    Sandbox {
        /// Cause avec son marqueur.
        cause: String,
    },
}

/// Ouvre ou reprend une session selon `demande`, avec l'environnement `env`, en écrivant les événements dans `sink`.
///
/// # Errors
///
/// Returns [`OpenError`] for a cluster, host, lymaille or sandbox refusal, and for an unknown identifier or profile.
pub async fn open<E: OpenEnv, N: EventSink + 'static>(
    env: &E,
    demande: &SessionRequest,
    sink: N,
) -> Result<OpenedSession<E::Provider, N>, OpenError> {
    let layers = Layers::discover(
        &env.home(),
        &env.cwd(),
        demande.repo.as_deref(),
        Path::exists,
    );
    let stock = FileToolsets::new(&layers, PLAFOND_RENDU_TOOLSET);
    let cluster = env
        .connect(demande.namespace.as_deref())
        .await
        .map_err(|cause| OpenError::Cluster { cause })?;
    let derived = derive_context(
        &cluster,
        &demande.owner,
        &demande.context,
        demande.sandbox.as_deref(),
    )
    .await?;
    let contexte = contexte_nom(&derived.context)?;

    // Session : choisie puis verrouillée avant toute lecture de son état.
    let store = FileSessionStore::new(&layers);
    let (id, mut notices) = choisir_session(&layers, &store, demande, &contexte)?;
    let lock = SessionLock::acquire(&layers, &id)?;
    let existant = store.read(&id)?;
    match &existant {
        Some(etat) if etat.toolset_context() != contexte => {
            return Err(inconnu_session(&id, &contexte));
        }
        None if matches!(demande.resume, Resume::Id(_)) => {
            return Err(inconnu_session(&id, &contexte));
        }
        _ => {}
    }

    // Agent, profil, provider.
    let catalogue = FileCatalog::new(&layers);
    let agent = agent_du_contexte(&catalogue, &derived, &contexte).await?;
    let (resolu, fournisseur, cle) =
        profil_et_fournisseur(&catalogue, &layers, demande, &agent).await?;
    let inference = Arc::new(
        env.provider(&fournisseur, cle.as_ref().map(SecretValue::expose))
            .map_err(|cause| lymaille_texte(&cause))?,
    );

    // Puits partagé : le puits possède son journal, lymaille le tient en `'static`.
    let audit = Arc::new(AuditSink::new(AuditLog::new(&layers), sink));
    let puits: Arc<dyn EventSink> = audit.clone();
    let clock: Arc<dyn Clock> = Arc::new(SystemClock::new());

    let engine = moteur(
        env, &cluster, &derived, demande, &stock, &puits, &clock, &id,
    )
    .await?;

    let cancel = CancelHandle::new();
    let (segment, config) = tour(&agent, &resolu, &clock, &puits, &cancel)?;

    // État : restauré si la session existe, neuf sinon.
    let (etat, pad, notes) = match existant {
        Some(_) => {
            let provenance = Provenance::new(agent.fingerprint(), BTreeMap::new());
            restore_session(&store, &id, Arc::clone(&engine), &provenance)
                .await
                .map_err(lymaille_erreur)?
                .into_parts()
        }
        None => (
            SessionState::new(
                id.clone(),
                AgentRef::new(agent.id(), agent.fingerprint()),
                contexte.clone(),
                BTreeMap::new(),
                clock.now(),
            ),
            Scratchpad::new(Arc::clone(&engine)),
            Vec::new(),
        ),
    };
    notices.extend(notes);

    let resumeur = ProviderSummarizer::new(Arc::clone(&inference), resolu.clone());
    let runner = TurnRunner::new(
        SharedProvider(inference),
        DefaultStrategy::new(resumeur, ReplayMode::None),
        resolu,
        segment,
        pad,
        FileSessionStore::new(&layers),
        etat,
        config,
    );
    Ok(OpenedSession {
        runner,
        cancel,
        audit,
        lock,
        derived,
        notices,
    })
}

/// Identifiant de la session à ouvrir, et les notices de son choix. `Last` sans session ouvre une neuve, avec notice.
fn choisir_session(
    layers: &Layers,
    store: &FileSessionStore,
    demande: &SessionRequest,
    contexte: &str,
) -> Result<(SessionId, Vec<String>), OpenError> {
    match &demande.resume {
        Resume::New => Ok((nouvel_identifiant()?, Vec::new())),
        Resume::Last => match FileSessionIndex::new(store, &AuditLog::new(layers))
            .latest_for_context(contexte)
        {
            Some(id) => Ok((id, Vec::new())),
            None => Ok((
                nouvel_identifiant()?,
                vec![format!(
                    "aucune session pour le contexte `{contexte}` : une session neuve est ouverte"
                )],
            )),
        },
        Resume::Id(id) => Ok((id.clone(), Vec::new())),
    }
}

/// Agent par défaut du contexte, lu dans le catalogue (ou livré avec la CLI).
async fn agent_du_contexte(
    catalogue: &FileCatalog,
    derived: &DerivedContext,
    contexte: &str,
) -> Result<AgentDefinition, OpenError> {
    let cible = resolve_start(&derived.context_type, catalogue)
        .await
        .map_err(lymaille_erreur)?
        .ok_or_else(|| {
            lymaille_texte(&format!(
                "aucun agent par défaut pour le contexte `{contexte}`"
            ))
        })?;
    Ok(cible.agent().clone())
}

/// Profil de modèle résolu, provider du catalogue et clé résolue du provider (absente sans référence).
async fn profil_et_fournisseur(
    catalogue: &FileCatalog,
    layers: &Layers,
    demande: &SessionRequest,
    agent: &AgentDefinition,
) -> Result<(ResolvedProfile, Provider, Option<SecretValue>), OpenError> {
    let nom_profil = match (&demande.profile, agent.profile()) {
        (Some(nom), _) => nom.clone(),
        (None, Some(nom)) => nom.to_owned(),
        (None, None) => {
            return Err(inconnu_texte(&format!(
                "aucun profil pour l'agent `{}` : passer -m ou définir un profil à l'agent",
                agent.id()
            )));
        }
    };
    let profil = catalogue
        .get_profile(&nom_profil)
        .await
        .map_err(lymaille_erreur)?
        .ok_or_else(|| inconnu_texte(&format!("profil `{nom_profil}` absent du catalogue")))?;
    let resolu = profil.resolve(None).map_err(lymaille_erreur)?;
    let fournisseur = catalogue
        .get_provider(resolu.provider())
        .await
        .map_err(lymaille_erreur)?
        .ok_or_else(|| {
            inconnu_texte(&format!(
                "provider `{}` absent du catalogue",
                resolu.provider()
            ))
        })?;
    let cle = match fournisseur.auth() {
        Some(nom) => Some(Secrets::new(layers).resolve(nom)?),
        None => None,
    };
    Ok((resolu, fournisseur, cle))
}

/// Contexte du tour (prompt de l'agent, skill et définition du pad) et configuration du tour (budget, puits, annulation).
fn tour(
    agent: &AgentDefinition,
    resolu: &ResolvedProfile,
    clock: &Arc<dyn Clock>,
    puits: &Arc<dyn EventSink>,
    cancel: &CancelHandle,
) -> Result<(SegmentContext, TurnConfig), OpenError> {
    let skill = builtin_rhai_pad_skill(&ScratchpadLimits::new()).map_err(lymaille_erreur)?;
    let systeme = format!("{}\n\n{}", agent.prompt(), skill.body());
    let segment = SegmentContext::new(
        systeme,
        vec![rhai_pad_definition()],
        ModelSnapshot::new(resolu.model(), ReplayMode::None),
    );
    let invite_resume = u64::try_from(DEFAULT_SUMMARY_PROMPT.chars().count()).unwrap_or(u64::MAX);
    let budget = resolu.budget(invite_resume, RENDU_MAX_CARACTERES);
    let config = TurnConfig::new(
        Arc::clone(clock),
        Redactor::new(),
        Arc::clone(puits),
        cancel.clone(),
        budget,
    )
    .with_agent(agent.id().to_owned());
    Ok((segment, config))
}

/// Moteur de script de la session : la `Presentation` que rend l'assemblage des toolsets nommés par le contexte, sur
/// le registre des capacités (le module MCP `sandbox` n'y entre que si la sandbox est demandée).
#[allow(clippy::too_many_arguments)] // session_open.sdd, Handles : l'assemblage (registre puis présentation) est l'unique construction partagée avec `script` ; ses entrées sont ses dépendances réelles.
async fn moteur<E: OpenEnv>(
    env: &E,
    cluster: &E::Cluster,
    derived: &DerivedContext,
    demande: &SessionRequest,
    stock: &FileToolsets,
    puits: &Arc<dyn EventSink>,
    clock: &Arc<dyn Clock>,
    id: &SessionId,
) -> Result<Arc<ScratchpadEngine>, OpenError> {
    let presentation = accorder(
        env,
        cluster,
        derived,
        &demande.owner,
        stock,
        puits,
        clock,
        id,
    )
    .await?;
    let engine = ScratchpadEngine::builder(ScratchpadLimits::new(), presentation)
        .build()
        .map_err(lymaille_erreur)?;
    Ok(Arc::new(engine))
}

/// Ce que le contexte accorde à une session ou à un script (`cli#BR-3`) : le registre des capacités, puis la
/// `Presentation` que rend `assemble` des toolsets nommés par le contexte dérivé. Le module MCP `sandbox` n'entre au
/// registre que si la sandbox est dérivée ; un toolset omis par l'assemblage, ou nommé par le contexte et introuvable,
/// fait échouer l'appel (`VNL-CLI-SES-003`, qui nomme le toolset et la raison). Partagé par `open` et par `script`
/// (`script.sdd`, Handles).
///
/// # Errors
///
/// [`OpenError::Sandbox`] si le connecteur ou le module MCP de la sandbox est indisponible, si le module est refusé au
/// registre, si l'assemblage omet un toolset, ou si un toolset nommé par le contexte est introuvable ;
/// [`OpenError::Lymaille`] si un toolset nommé est illisible ou si la résolution du contexte est refusée.
#[allow(clippy::too_many_arguments)] // session_open.sdd, Handles : l'assemblage (registre puis présentation) est l'unique construction partagée avec `script` ; ses entrées sont ses dépendances réelles.
pub(crate) async fn accorder<E: OpenEnv>(
    env: &E,
    cluster: &E::Cluster,
    derived: &DerivedContext,
    owner: &str,
    stock: &FileToolsets,
    puits: &Arc<dyn EventSink>,
    horloge: &Arc<dyn Clock>,
    id: &SessionId,
) -> Result<Presentation, OpenError> {
    let mut capacites = Capabilities::compiled();
    if let Some(url) = &derived.mcp_url {
        let connecteur = env
            .sandbox_connector(cluster, owner, url)
            .map_err(sandbox_erreur)?;
        let mcp_env = McpEnv::new(
            Arc::new(Redactor::new()),
            Arc::clone(puits),
            Arc::clone(horloge),
            id.clone(),
            McpRetryPolicy::default(),
        );
        let module = mcp_module(SANDBOX_DEPENDENCY, connecteur, mcp_env)
            .await
            .map_err(sandbox_erreur)?;
        capacites = capacites
            .with_module(SANDBOX_DEPENDENCY, rhai::Shared::new(module))
            .ok_or_else(|| sandbox_texte("module `sandbox` refusé par lymaille"))?;
    }
    let mut toolsets = Vec::new();
    for nom in derived.context.toolset_names() {
        match stock.get_active(nom).await {
            Ok(Some(toolset)) => toolsets.push(toolset),
            // Un toolset nommé par le contexte et introuvable fait échouer l'ouverture
            // (`session_open.sdd`, Handles) : une session sans l'outil demandé ne démarre pas.
            Ok(None) => {
                return Err(sandbox_texte(&format!(
                    "toolset `{nom}` introuvable : le contexte le nomme mais aucun niveau ne le rend"
                )));
            }
            Err(cause) => {
                return Err(lymaille_texte(&format!(
                    "toolset `{nom}` illisible : {cause}"
                )));
            }
        }
    }
    let resolu = derived
        .context
        .resolve(Vec::<(String, String, serde_json::Value)>::new())
        .map_err(lymaille_erreur)?;
    let assemble = assemble(&toolsets, &capacites, &resolu, &ScratchpadLimits::new());
    if let Some(echec) = assemble.failures().first() {
        return Err(sandbox_texte(&format!(
            "toolset omis par l'assemblage : {echec}"
        )));
    }
    Ok(assemble.presentation().clone())
}

/// Erreur d'une session absente, ou d'une session d'un autre contexte.
fn inconnu_session(id: &SessionId, contexte: &str) -> OpenError {
    inconnu_texte(&format!(
        "session `{}` inconnue du contexte `{contexte}`",
        id.as_str()
    ))
}

fn inconnu_texte(cause: &str) -> OpenError {
    OpenError::Unknown {
        cause: format!("{UNKNOWN}: {cause}"),
    }
}

fn lymaille_texte(cause: &str) -> OpenError {
    OpenError::Lymaille {
        cause: format!("{LYMAILLE}: {cause}"),
    }
}

fn lymaille_erreur(erreur: impl Display) -> OpenError {
    lymaille_texte(&erreur.to_string())
}

fn sandbox_texte(cause: &str) -> OpenError {
    OpenError::Sandbox {
        cause: format!("{SANDBOX}: {cause}"),
    }
}

fn sandbox_erreur(erreur: impl Display) -> OpenError {
    sandbox_texte(&erreur.to_string())
}

/// Identifiant neuf d'une session (UUID v4).
pub(crate) fn nouvel_identifiant() -> Result<SessionId, OpenError> {
    SessionId::new(uuid::Uuid::new_v4().to_string())
        .ok_or_else(|| lymaille_texte("identifiant de session vide"))
}

/// Nom du contexte dérivé, tel que lymaille le range dans l'état d'une session. Lu par sérialisation : le nom
/// n'a pas d'accesseur public.
fn contexte_nom(contexte: &ToolsetContext) -> Result<String, OpenError> {
    serde_json::to_value(contexte)
        .ok()
        .and_then(|valeur| {
            valeur
                .get("name")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
        .ok_or_else(|| lymaille_texte("nom du contexte illisible"))
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};
    use std::future::Future;
    use std::path::{Path, PathBuf};
    use std::pin::Pin;
    use std::sync::Arc;
    use std::time::Duration;

    use lymaille::{
        AgentRef, Clock, ContextLevel, DEFAULT_SUMMARY_PROMPT, EventSink, InferenceError,
        InferenceProvider, InferenceRequest, InferenceResponse, McpTool, Message, ModelProfile,
        Outcome, Provider, ProviderLevel, RHAI_PAD_TOOL, RecordingSink, ScriptedConnector,
        ScriptedProvider, SessionId, SessionState, SessionStore as _, SystemClock, Timestamp,
        ToolCall, ToolsetContext,
    };
    use serde_json::json;
    use vanyline_crds::{Project, ProjectSpec, Sandbox, SandboxSpec, SandboxStatus};

    use super::{OpenEnv, OpenError, Resume, SessionRequest, accorder, open};
    use crate::host::catalog_store::FileCatalog;
    use crate::host::context_derive::{
        ClusterRefusal, ClusterSource, DerivedContext, cli_context_type, derive_context,
    };
    use crate::host::layers::{Layers, Level};
    use crate::host::process_lock::SessionLock;
    use crate::host::session_store::FileSessionStore;
    use crate::host::toolset_store::FileToolsets;

    /// Faux cluster : le projet `demo` et la sandbox `demo-dev` (Running). Absent = `NotFound`.
    struct FauxCluster {
        sandboxes: HashMap<String, Sandbox>,
    }

    impl ClusterSource for FauxCluster {
        fn project<'a>(
            &'a self,
            _owner: &'a str,
            name: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<Project, ClusterRefusal>> + Send + 'a>> {
            Box::pin(async move {
                if name == "demo" {
                    Ok(projet())
                } else {
                    Err(ClusterRefusal::NotFound)
                }
            })
        }

        fn sandbox<'a>(
            &'a self,
            _owner: &'a str,
            name: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<Sandbox, ClusterRefusal>> + Send + 'a>> {
            Box::pin(async move {
                self.sandboxes
                    .get(name)
                    .cloned()
                    .ok_or(ClusterRefusal::NotFound)
            })
        }

        fn sandbox_mcp_url<'a>(
            &'a self,
            _owner: &'a str,
            name: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<String, ClusterRefusal>> + Send + 'a>> {
            Box::pin(async move { Ok(format!("http://{name}.vanyline-app-alice.svc:3000/mcp")) })
        }
    }

    fn projet() -> Project {
        let spec: ProjectSpec = serde_json::from_value(json!({
            "owner": "alice",
            "repoUrl": "https://example.invalid/demo.git",
            "defaultBranch": "main"
        }))
        .expect("spec de projet valide");
        let mut projet = Project::new("demo", spec);
        projet.metadata.namespace = Some("vanyline-app-alice".to_owned());
        projet
    }

    fn sandbox_running() -> Sandbox {
        let spec: SandboxSpec =
            serde_json::from_value(json!({"project": "demo", "branch": "main"}))
                .expect("spec de sandbox valide");
        let mut sandbox = Sandbox::new("demo-dev", spec);
        sandbox.metadata.namespace = Some("vanyline-app-alice".to_owned());
        sandbox.status = Some(SandboxStatus {
            phase: Some("Running".to_owned()),
            ..SandboxStatus::default()
        });
        sandbox
    }

    /// Environnement de test : cluster simulé (joignable ou non), fournisseur et connecteur scriptés, répertoires temporaires.
    struct FakeEnv {
        home: PathBuf,
        joignable: bool,
        fournisseur: Arc<ScriptedProvider>,
        connecteur: Arc<ScriptedConnector>,
    }

    /// Un connecteur vide : la sandbox simulée n'expose aucun outil.
    fn connecteur_vide() -> Arc<ScriptedConnector> {
        Arc::new(ScriptedConnector::new(Vec::new()))
    }

    /// Fournisseur partagé entre l'environnement et le test : le test lit les requêtes du tour et du résumé.
    struct Partage(Arc<ScriptedProvider>);

    impl InferenceProvider for Partage {
        fn complete(
            &self,
            request: InferenceRequest,
        ) -> impl Future<Output = Result<InferenceResponse, InferenceError>> + Send {
            self.0.complete(request)
        }
    }

    /// Réponse scriptée de l'assistant.
    fn reponse(texte: &str) -> InferenceResponse {
        InferenceResponse::new(Message::assistant(texte.to_owned(), None, Vec::new()), None)
    }

    impl OpenEnv for FakeEnv {
        type Cluster = FauxCluster;
        type Provider = Partage;
        type Connector = ScriptedConnector;

        fn home(&self) -> PathBuf {
            self.home.clone()
        }

        fn cwd(&self) -> PathBuf {
            self.home.clone()
        }

        fn connect<'a>(
            &'a self,
            _namespace: Option<&'a str>,
        ) -> Pin<Box<dyn Future<Output = Result<FauxCluster, String>> + Send + 'a>> {
            Box::pin(async move {
                if self.joignable {
                    Ok(FauxCluster {
                        sandboxes: HashMap::from([("demo-dev".to_owned(), sandbox_running())]),
                    })
                } else {
                    Err("VNL-K8S-001: kubeconfig injoignable".to_owned())
                }
            })
        }

        fn provider(&self, _provider: &Provider, _key: Option<&str>) -> Result<Partage, String> {
            Ok(Partage(Arc::clone(&self.fournisseur)))
        }

        fn sandbox_connector(
            &self,
            _cluster: &FauxCluster,
            _owner: &str,
            _url: &str,
        ) -> Result<Arc<ScriptedConnector>, String> {
            Ok(Arc::clone(&self.connecteur))
        }
    }

    /// Couches du test : le répertoire personnel sert aussi de répertoire de travail, sans dépôt.
    fn couches(home: &Path) -> Layers {
        Layers::discover(home, home, None, Path::exists)
    }

    /// Un profil `test` et un provider `fournisseur` au niveau utilisateur, sans secret.
    fn catalogue_de_test(home: &Path) {
        let catalogue = FileCatalog::new(&couches(home));
        let profil = ModelProfile::new(
            "test".to_owned(),
            "fournisseur".to_owned(),
            "modele".to_owned(),
        )
        .with_context_size(131_072)
        .with_max_response(8_192);
        catalogue
            .put_profile_at(Level::User, &profil)
            .expect("le profil de test doit s'écrire");
        let fournisseur = Provider::new(
            "fournisseur".to_owned(),
            "openai".to_owned(),
            "http://llm.invalid/v1".to_owned(),
            None,
            ProviderLevel::User,
        )
        .expect("le provider de test doit être valide");
        catalogue
            .put_provider_at(Level::User, &fournisseur)
            .expect("le provider de test doit s'écrire");
    }

    fn demande(resume: Resume) -> SessionRequest {
        SessionRequest {
            context: "demo".to_owned(),
            owner: "alice".to_owned(),
            sandbox: None,
            resume,
            profile: Some("test".to_owned()),
            repo: None,
            namespace: None,
        }
    }

    /// Nom du contexte dérivé pour `demo` sans sandbox, tel que `open` le calcule.
    async fn nom_du_contexte(home: &Path) -> String {
        let source = FauxCluster {
            sandboxes: HashMap::new(),
        };
        let derive = derive_context(&source, "alice", "demo", None)
            .await
            .expect("le contexte de test doit se dériver");
        serde_json::to_value(&derive.context).expect("sérialisable")["name"]
            .as_str()
            .map_or_else(
                || panic!("nom de contexte attendu sous {}", home.display()),
                str::to_owned,
            )
    }

    /// Enregistre une session `id` du contexte `contexte`, sauvegardée dans le répertoire de test.
    async fn sauver(home: &Path, id: &str, contexte: &str) {
        let state = SessionState::new(
            SessionId::new(id).expect("identifiant non vide"),
            AgentRef::new("vanyline-cli", "fp-test"),
            contexte,
            BTreeMap::new(),
            Timestamp::from_millis(1_000),
        );
        FileSessionStore::new(&couches(home))
            .save(&state)
            .await
            .expect("la session de test doit se sauvegarder");
    }

    #[tokio::test]
    async fn session_neuve_prend_le_verrou_et_l_agent_du_contexte() {
        let home = tempfile::tempdir().expect("répertoire personnel temporaire");
        catalogue_de_test(home.path());
        let env = FakeEnv {
            home: home.path().to_path_buf(),
            joignable: true,
            fournisseur: Arc::new(ScriptedProvider::new(Vec::new())),
            connecteur: connecteur_vide(),
        };

        let ouverte = open(&env, &demande(Resume::New), RecordingSink::new())
            .await
            .expect("une session neuve doit s'ouvrir");

        assert_eq!(ouverte.runner.state().agent().name(), "vanyline-cli");
        let verrou = SessionLock::acquire(&couches(home.path()), ouverte.runner.state().id());
        assert!(
            verrou.is_err(),
            "le verrou de la session doit être tenu pendant l'ouverture"
        );
    }

    #[tokio::test]
    async fn reprise_de_la_derniere_session_du_contexte() {
        let home = tempfile::tempdir().expect("répertoire personnel temporaire");
        catalogue_de_test(home.path());
        let contexte = nom_du_contexte(home.path()).await;
        sauver(home.path(), "ancienne", &contexte).await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        sauver(home.path(), "recente", &contexte).await;
        let env = FakeEnv {
            home: home.path().to_path_buf(),
            joignable: true,
            fournisseur: Arc::new(ScriptedProvider::new(Vec::new())),
            connecteur: connecteur_vide(),
        };

        let ouverte = open(&env, &demande(Resume::Last), RecordingSink::new())
            .await
            .expect("la dernière session doit se reprendre");

        assert_eq!(ouverte.runner.state().id().as_str(), "recente");
    }

    #[tokio::test]
    async fn last_sans_session_ouvre_une_neuve_avec_notice() {
        let home = tempfile::tempdir().expect("répertoire personnel temporaire");
        catalogue_de_test(home.path());
        let env = FakeEnv {
            home: home.path().to_path_buf(),
            joignable: true,
            fournisseur: Arc::new(ScriptedProvider::new(Vec::new())),
            connecteur: connecteur_vide(),
        };

        let ouverte = open(&env, &demande(Resume::Last), RecordingSink::new())
            .await
            .expect("sans session, `Last` doit ouvrir une neuve");

        assert!(
            !ouverte.notices.is_empty(),
            "une notice doit dire qu'aucune session n'existait"
        );
    }

    #[tokio::test]
    async fn session_deja_ouverte_est_refusee_sans_chargement() {
        let home = tempfile::tempdir().expect("répertoire personnel temporaire");
        catalogue_de_test(home.path());
        let contexte = nom_du_contexte(home.path()).await;
        sauver(home.path(), "tenue", &contexte).await;
        let autre = SessionLock::acquire(
            &couches(home.path()),
            &SessionId::new("tenue").expect("identifiant"),
        )
        .expect("le verrou de test doit se prendre");
        let env = FakeEnv {
            home: home.path().to_path_buf(),
            joignable: true,
            fournisseur: Arc::new(ScriptedProvider::new(Vec::new())),
            connecteur: connecteur_vide(),
        };

        let refus = open(
            &env,
            &demande(Resume::Id(SessionId::new("tenue").expect("identifiant"))),
            RecordingSink::new(),
        )
        .await;

        assert!(
            matches!(
                refus,
                Err(OpenError::Host(crate::host::HostError::Locked { .. }))
            ),
            "une session tenue par un autre processus doit être refusée"
        );
        drop(autre);
    }

    #[tokio::test]
    async fn identifiant_d_un_autre_contexte_est_inconnu() {
        let home = tempfile::tempdir().expect("répertoire personnel temporaire");
        catalogue_de_test(home.path());
        sauver(home.path(), "etrangere", "autre-contexte").await;
        let env = FakeEnv {
            home: home.path().to_path_buf(),
            joignable: true,
            fournisseur: Arc::new(ScriptedProvider::new(Vec::new())),
            connecteur: connecteur_vide(),
        };

        let refus = open(
            &env,
            &demande(Resume::Id(
                SessionId::new("etrangere").expect("identifiant"),
            )),
            RecordingSink::new(),
        )
        .await;

        assert!(
            matches!(refus, Err(OpenError::Unknown { .. })),
            "une session d'un autre contexte doit être inconnue ici"
        );
    }

    #[tokio::test]
    async fn cluster_injoignable_sans_verrou_conserve() {
        let home = tempfile::tempdir().expect("répertoire personnel temporaire");
        catalogue_de_test(home.path());
        let contexte = nom_du_contexte(home.path()).await;
        sauver(home.path(), "hors-ligne", &contexte).await;
        let env = FakeEnv {
            home: home.path().to_path_buf(),
            joignable: false,
            fournisseur: Arc::new(ScriptedProvider::new(Vec::new())),
            connecteur: connecteur_vide(),
        };

        let refus = open(
            &env,
            &demande(Resume::Id(
                SessionId::new("hors-ligne").expect("identifiant"),
            )),
            RecordingSink::new(),
        )
        .await;

        match refus {
            Err(OpenError::Cluster { cause }) => assert!(cause.contains("VNL-K8S-001"), "{cause}"),
            autre => panic!(
                "une erreur de cluster est attendue, obtenu {:?}",
                autre.err()
            ),
        }
        assert!(
            SessionLock::acquire(
                &couches(home.path()),
                &SessionId::new("hors-ligne").expect("identifiant")
            )
            .is_ok(),
            "aucun verrou ne doit rester après un cluster injoignable"
        );
    }

    #[tokio::test]
    async fn profil_inconnu_est_refuse() {
        let home = tempfile::tempdir().expect("répertoire personnel temporaire");
        catalogue_de_test(home.path());
        let env = FakeEnv {
            home: home.path().to_path_buf(),
            joignable: true,
            fournisseur: Arc::new(ScriptedProvider::new(Vec::new())),
            connecteur: connecteur_vide(),
        };
        let mut requete = demande(Resume::New);
        requete.profile = Some("inconnu".to_owned());

        let refus = open(&env, &requete, RecordingSink::new()).await;

        assert!(
            matches!(refus, Err(OpenError::Unknown { .. })),
            "un profil absent du catalogue doit être inconnu"
        );
    }

    #[tokio::test]
    async fn sandbox_branche_le_module_mcp() {
        let home = tempfile::tempdir().expect("répertoire personnel temporaire");
        catalogue_de_test(home.path());
        let env = FakeEnv {
            home: home.path().to_path_buf(),
            joignable: true,
            fournisseur: Arc::new(ScriptedProvider::new(Vec::new())),
            connecteur: connecteur_vide(),
        };
        let mut requete = demande(Resume::New);
        requete.sandbox = Some("dev".to_owned());

        let ouverte = open(&env, &requete, RecordingSink::new())
            .await
            .expect("une session sur une sandbox Running doit s'ouvrir");

        assert!(
            ouverte.derived.mcp_url.is_some(),
            "l'URL MCP de la sandbox doit être dérivée"
        );
    }

    /// Une session de seize tours de mille caractères, puis un tour après réouverture avec un profil à petit contexte :
    /// la compaction est due avant ce tour, son résumé est demandé au MÊME fournisseur que la session (`session_open.sdd`,
    /// Handles, Compaction ; `summarizer.sdd`).
    #[tokio::test]
    async fn compaction_demandee_au_fournisseur_de_la_session() {
        let home = tempfile::tempdir().expect("répertoire personnel temporaire");
        catalogue_de_test(home.path());
        let petit = ModelProfile::new(
            "petit".to_owned(),
            "fournisseur".to_owned(),
            "modele".to_owned(),
        )
        .with_context_size(16_000)
        .with_max_response(1_000);
        FileCatalog::new(&couches(home.path()))
            .put_profile_at(Level::User, &petit)
            .expect("le profil à petit contexte doit s'écrire");
        let script: Vec<_> = (0..16)
            .map(|_| Ok(reponse(&"a".repeat(1_000))))
            .chain([
                Ok(reponse("résumé du passé")),
                Ok(reponse("réponse finale")),
            ])
            .collect();
        let fournisseur = Arc::new(ScriptedProvider::new(script));
        let env = FakeEnv {
            home: home.path().to_path_buf(),
            joignable: true,
            fournisseur: Arc::clone(&fournisseur),
            connecteur: connecteur_vide(),
        };
        let cancel_hors_tour = lymaille::CancelHandle::new();

        let mut premiere = open(&env, &demande(Resume::New), RecordingSink::new())
            .await
            .expect("la session neuve doit s'ouvrir");
        for index in 0..16 {
            let question = format!("question {index} {}", "x".repeat(1_000));
            let tour = premiere.runner.run_turn(&question, &cancel_hors_tour).await;
            assert!(
                matches!(&tour, Ok(sortie) if sortie.outcome() == Outcome::Valid),
                "le tour {index} doit réussir sous le profil de test, obtenu {tour:?}"
            );
        }
        let identifiant = premiere.runner.state().id().clone();
        drop(premiere);

        let mut reprise = open(
            &env,
            &SessionRequest {
                profile: Some("petit".to_owned()),
                ..demande(Resume::Id(identifiant))
            },
            RecordingSink::new(),
        )
        .await
        .expect("la session doit se rouvrir sous le profil à petit contexte");
        let tour = reprise
            .runner
            .run_turn("dernière question", &cancel_hors_tour)
            .await;

        assert!(
            matches!(&tour, Ok(sortie) if sortie.outcome() == Outcome::Valid),
            "le tour après compaction doit réussir, obtenu {tour:?}"
        );
        let requetes = fournisseur.requests();
        assert_eq!(
            requetes.len(),
            18,
            "16 tours, puis une requête de résumé et la requête du tour"
        );
        let resume = &requetes[16];
        assert_eq!(
            resume.system_prompt(),
            DEFAULT_SUMMARY_PROMPT,
            "la requête de résumé porte le prompt de lymaille"
        );
        assert!(
            matches!(resume.messages().first(), Some(Message::User { content, .. }) if content.contains("question 0")),
            "le résumé lit le transcript de la session"
        );
        let tour_apres = &requetes[17];
        assert!(
            matches!(tour_apres.messages().first(), Some(Message::User { content, .. }) if content.contains("résumé du passé")),
            "le tour après compaction ouvre sur le résumé obtenu du fournisseur"
        );
    }

    /// L'outil MCP `read_file` de la sandbox simulée, schéma d'entrée `path` requis.
    fn outil_lis_fichier() -> McpTool {
        McpTool::new(
            "read_file",
            "Lit un fichier de la sandbox",
            json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"]
            }),
        )
    }

    /// Réponse qui demande au modèle d'appeler `rhai_pad` avec `script`.
    fn reponse_appel(script: &str) -> InferenceResponse {
        InferenceResponse::new(
            Message::assistant(
                "",
                None,
                vec![ToolCall::new(
                    "appel-1",
                    RHAI_PAD_TOOL,
                    json!({"script": script}),
                )],
            ),
            None,
        )
    }

    /// Scenario: la session agit sur la sandbox par le toolset
    /// Runtime multi-thread : le module MCP de lymaille exige un runtime multi-thread, comme la production
    /// (`#[tokio::main]`).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn la_session_agit_sur_la_sandbox_par_le_toolset() {
        let home = tempfile::tempdir().expect("répertoire personnel temporaire");
        catalogue_de_test(home.path());
        let connecteur = Arc::new(ScriptedConnector::new(vec![outil_lis_fichier()]));
        let fournisseur = Arc::new(ScriptedProvider::new(vec![
            Ok(reponse_appel("sandbox::read_file(#{path: \"a\"})")),
            Ok(reponse("terminé")),
        ]));
        let env = FakeEnv {
            home: home.path().to_path_buf(),
            joignable: true,
            fournisseur: Arc::clone(&fournisseur),
            connecteur: Arc::clone(&connecteur),
        };
        let mut requete = demande(Resume::New);
        requete.sandbox = Some("dev".to_owned());

        let mut ouverte = open(&env, &requete, RecordingSink::new())
            .await
            .expect("une session sur une sandbox Running doit s'ouvrir");
        let annulation = lymaille::CancelHandle::new();
        let tour = ouverte.runner.run_turn("lis le fichier", &annulation).await;

        assert!(
            matches!(&tour, Ok(sortie) if sortie.outcome() == Outcome::Valid),
            "le tour doit réussir, obtenu {tour:?}"
        );
        assert_eq!(
            connecteur.calls(),
            1,
            "le connecteur reçoit exactement un appel : la sandbox doit être atteinte"
        );
        assert_eq!(
            connecteur
                .received()
                .first()
                .and_then(|valeur| valeur.get("path")),
            Some(&json!("a")),
            "le connecteur reçoit `read_file` avec ce chemin"
        );
    }

    /// Scenario: sans sandbox, aucun accès
    #[tokio::test]
    async fn sans_sandbox_aucun_acces() {
        let home = tempfile::tempdir().expect("répertoire personnel temporaire");
        catalogue_de_test(home.path());
        let connecteur = Arc::new(ScriptedConnector::new(vec![outil_lis_fichier()]));
        let fournisseur = Arc::new(ScriptedProvider::new(vec![
            Ok(reponse_appel("sandbox::read_file(#{path: \"a\"})")),
            Ok(reponse("rien")),
        ]));
        let env = FakeEnv {
            home: home.path().to_path_buf(),
            joignable: true,
            fournisseur: Arc::clone(&fournisseur),
            connecteur: Arc::clone(&connecteur),
        };

        let mut ouverte = open(&env, &demande(Resume::New), RecordingSink::new())
            .await
            .expect("une session doit s'ouvrir");
        let annulation = lymaille::CancelHandle::new();
        let tour = ouverte.runner.run_turn("lis le fichier", &annulation).await;

        assert!(
            matches!(&tour, Ok(sortie) if sortie.outcome() == Outcome::Valid),
            "le tour doit réussir après l'erreur du script, obtenu {tour:?}"
        );
        assert_eq!(
            connecteur.calls(),
            0,
            "sans sandbox, aucun appel MCP : rien n'expose la sandbox"
        );
        let requetes = fournisseur.requests();
        let seconde = requetes
            .get(1)
            .expect("la boucle doit envoyer une seconde requête portant le résultat de l'outil");
        let resultat = seconde
            .messages()
            .iter()
            .find_map(|message| match message {
                Message::ToolResult { tool, content, .. } if tool == RHAI_PAD_TOOL => Some(content),
                _ => None,
            })
            .expect("la seconde requête porte le résultat de rhai_pad");
        assert!(
            resultat.contains("sandbox") && resultat.contains("not found"),
            "`sandbox` n'existe pas : le script échoue, obtenu {resultat:?}"
        );
    }

    /// Scenario (`session_open.sdd`, Handles) : un toolset nommé par le contexte et introuvable fait
    /// échouer l'ouverture — `OpenError::Sandbox` (VNL-CLI-SES-003) qui nomme le toolset : une
    /// session sans l'outil demandé ne démarre pas.
    #[tokio::test]
    async fn un_toolset_nommé_par_le_contexte_et_introuvable_fait_échouer_l_ouverture() {
        let home = tempfile::tempdir().expect("répertoire personnel temporaire");
        let env = FakeEnv {
            home: home.path().to_path_buf(),
            joignable: true,
            fournisseur: Arc::new(ScriptedProvider::new(Vec::new())),
            connecteur: connecteur_vide(),
        };
        let cluster = FauxCluster {
            sandboxes: HashMap::new(),
        };
        let contexte = ToolsetContext::new("fantome".to_owned(), ContextLevel::Session)
            .expect("un contexte valide se construit")
            .with_toolset("fantome-toolset".to_owned())
            .expect("le toolset se nomme au contexte");
        let derive = DerivedContext {
            context: contexte,
            context_type: cli_context_type().expect("le type livré se construit"),
            mcp_url: None,
        };
        let stock = FileToolsets::new(
            &couches(home.path()),
            crate::toolset_cmd::PLAFOND_RENDU_TOOLSET,
        );
        let puits: Arc<dyn EventSink> = Arc::new(RecordingSink::new());
        let horloge: Arc<dyn Clock> = Arc::new(SystemClock::new());
        let id = SessionId::new("session-fantome").expect("identifiant non vide");

        let refus = accorder(
            &env, &cluster, &derive, "alice", &stock, &puits, &horloge, &id,
        )
        .await;

        match refus {
            Err(OpenError::Sandbox { cause }) => {
                assert!(cause.contains("VNL-CLI-SES-003"), "le marqueur : {cause}");
                assert!(
                    cause.contains("fantome-toolset"),
                    "la raison nomme le toolset introuvable : {cause}"
                );
            }
            autre => {
                panic!("OpenError::Sandbox attendu pour un toolset introuvable, obtenu {autre:?}")
            }
        }
    }
}
