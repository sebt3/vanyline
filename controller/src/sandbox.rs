use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use k8s_openapi::api::batch::v1::{Job, JobSpec};
use k8s_openapi::api::core::v1::{
    Container, ContainerPort, EnvVar, HTTPGetAction, PersistentVolumeClaimVolumeSource, Pod,
    PodSpec, Probe, Service, Volume, VolumeMount,
};
use k8s_openapi::api::networking::v1::{
    HTTPIngressPath, HTTPIngressRuleValue, IPBlock, Ingress, IngressBackend, IngressRule,
    IngressServiceBackend, IngressSpec, IngressTLS, NetworkPolicy, NetworkPolicyEgressRule,
    NetworkPolicyIngressRule, NetworkPolicyPeer, NetworkPolicyPort, NetworkPolicySpec,
    ServiceBackendPort,
};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{
    Condition, LabelSelector, LabelSelectorRequirement,
};
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use kube::api::{Api, DeleteParams, ObjectMeta, Patch, PatchParams, PostParams};
use kube::runtime::controller::{Action, Controller};
use kube::runtime::finalizer::{Event, finalizer};
use kube::{Client, Resource, ResourceExt};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;

use crate::application::APP_LABEL;
use crate::error::ControllerError;
use crate::namespace;
use crate::owner;
use crate::owner::HOME_MOUNT_PATH;
use crate::project::{self, ProjectJobContext};
use crate::project::{
    WORKSPACE_MOUNT_PATH, cache_dir_name, effective_caches, effective_pvc_name, worktree_path,
};
use vanyline_crds::{
    Application, EgressPort, EgressRule, LspSpec, MCP_PORT, OPS_PORT, Owner, Project, Sandbox,
    SandboxSpec, SandboxStatus, Toolchain, service_name,
};

/// Fin de `PATH` commune à tous les pods sandbox (PATH standard Debian), reprise
/// telle quelle de `deploy/sandbox-test.yaml` (recette validée).
const BASE_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

pub fn pod_name(sandbox_name: &str) -> String {
    format!("sandbox-{sandbox_name}")
}

/// Point de montage d'un volume toolchain — `/toolchains/<name>`.
pub fn toolchain_root(name: &str) -> String {
    format!("/toolchains/{name}")
}

/// Preset d'environnement pour une toolchain connue (`"rust"`, `"node"`,
/// `"docker"`, `"python"`) — valeurs recopiées de la recette validée
/// `deploy/sandbox-test.yaml`. Les clés
/// `PATH`/`LD_LIBRARY_PATH` sont concaténées entre toolchains par
/// `aggregate_toolchain_env` ; les autres clés (ex. `RUSTUP_HOME`) sont posées
/// telles quelles.
fn toolchain_preset(name: &str) -> Option<BTreeMap<String, String>> {
    match name {
        "rust" => Some(BTreeMap::from([
            (
                "PATH".to_string(),
                "{root}/usr/local/cargo/bin:{root}/usr/bin".to_string(),
            ),
            (
                "LD_LIBRARY_PATH".to_string(),
                "{root}/usr/lib/x86_64-linux-gnu:{root}/usr/lib/aarch64-linux-gnu:{root}/usr/local/lib".to_string(),
            ),
            (
                "RUSTUP_HOME".to_string(),
                "{root}/usr/local/rustup".to_string(),
            ),
        ])),
        // Node et docker partagent LE même preset (sandbox.sdd : « docker = preset
        // runtime node »). Pas d'env spécifique (décision design docker-lsp) : le
        // runtime node de l'image (bâtie sur `node:trixie-slim`) pour
        // `docker-langserver` exige le `LD_LIBRARY_PATH` standard des presets
        // d'images à runtime, cf. AGENTS.md ; `hadolint` est statique, le wrapper
        // `vnl-hadolint-lsp` est lié sur le base du pod — rien de plus.
        "node" | "docker" => Some(BTreeMap::from([
            ("PATH".to_string(), "{root}/usr/local/bin".to_string()),
            (
                "LD_LIBRARY_PATH".to_string(),
                "{root}/usr/lib/x86_64-linux-gnu:{root}/usr/lib/aarch64-linux-gnu:{root}/usr/local/lib".to_string(),
            ),
        ])),
        // Python (feature python-support). `PYTHONUSERBASE`/`PIP_USER` : le fallback
        // « pip install sans venv » va dans le user-site du PVC Owner
        // (`/home/vanyline/.local` = miroir littéral de `owner::HOME_MOUNT_PATH`
        // + /.local — pas de substitution `{root}`, qui vise le volume toolchain
        // read-only ; writable, partagé entre les sandboxes d'un même Owner —
        // tradeoff documenté design python-support §périmètre). PIP_USER=1 : un
        // `pip install` nu écrit dans ce user-site sans `--user`. Le segment
        // `/home/vanyline/.local/bin` est littéral dans la string PATH (le
        // `aggregate_toolchain_env` concatène les segments PATH entre toolchains).
        "python" => Some(BTreeMap::from([
            (
                "PATH".to_string(),
                "{root}/usr/local/bin:/home/vanyline/.local/bin".to_string(),
            ),
            (
                "LD_LIBRARY_PATH".to_string(),
                "{root}/usr/lib/x86_64-linux-gnu:{root}/usr/lib/aarch64-linux-gnu:{root}/usr/local/lib".to_string(),
            ),
            (
                "PYTHONUSERBASE".to_string(),
                "/home/vanyline/.local".to_string(),
            ),
            ("PIP_USER".to_string(), "1".to_string()),
        ])),
        _ => None,
    }
}

/// Résout l'environnement d'une toolchain : `toolchain.env` s'il est non vide
/// (le contrat de `SandboxSpec.toolchains[].env`, cf. `crds.rs`), sinon le
/// preset s'il existe pour `toolchain.name`, sinon aucune variable. Substitue
/// `{root}` par `toolchain_root(&toolchain.name)` dans chaque valeur.
fn resolve_toolchain_env(toolchain: &Toolchain) -> BTreeMap<String, String> {
    let root = toolchain_root(&toolchain.name);
    let raw = if toolchain.env.is_empty() {
        toolchain_preset(&toolchain.name).unwrap_or_default()
    } else {
        toolchain.env.clone()
    };
    raw.into_iter()
        .map(|(k, v)| (k, v.replace("{root}", &root)))
        .collect()
}

/// Résout la spec LSP d'une toolchain : `toolchain.lsp` s'il est `Some` (utilisé
/// tel quel — LSP custom), sinon preset par `toolchain.name` ("rust" → image
/// `ctx.lsp_image_rust`, bin `/toolchains/rust-lsp/usr/local/bin/rust-analyzer`, args
/// vide ; "node" → image `ctx.lsp_image_node`, bin
/// `/toolchains/node-lsp/usr/local/bin/typescript-language-server`, args
/// `["--stdio"]` ; "docker" → image `ctx.lsp_image_docker`, bin
/// `/toolchains/docker-lsp/usr/local/bin/docker-langserver`, args
/// `["--stdio"]` ; "python" → image `ctx.lsp_image_python`, bin
/// `/toolchains/python-lsp/usr/local/bin/pyright-langserver`, args
/// `["--stdio"]`), sinon `None` (aucun LSP — pas de route `/ws/lsp` montée pour
/// cette toolchain). S'applique uniformément que `spec.toolchains` soit explicite
/// ou dérivé. Pour le `node` DÉRIVÉ en projet vue, la variante composite Volar
/// (`node_lsp_composite`) remplace ce preset dans `build_sandbox_pod` ; pour le
/// `docker` DÉRIVÉ en projet dockerfile, la variante composite hadolint
/// (`docker_lsp_composite`) fait de même ; pour le `python` DÉRIVÉ en projet
/// python, la variante composite pyright+ruff (`python_lsp_composite`) fait de
/// même.
///
/// `ctx.lsp_image_rust`/`ctx.lsp_image_node`/`ctx.lsp_image_docker` valent par défaut la même image que
/// `ctx.toolchain_image_rust`/`ctx.toolchain_image_node`/`ctx.toolchain_image_docker` (`toolchains/rust/`,
/// `toolchains/node/`, `toolchains/docker/` — le LSP y est déjà baké) — d'où deux montages
/// (`/toolchains/<name>` et `/toolchains/<name>-lsp`) de la même image par
/// défaut. Redondant mais inoffensif (contenu en cache côté kubelet, un seul
/// `ImageVolumeSource` de plus dans le pod spec) ; pas simplifié en un montage
/// unique pour rester sur le mécanisme déjà testé plutôt que de rouvrir
/// `LspSpec`/le montage pour un gain marginal.
fn resolve_toolchain_lsp(toolchain: &Toolchain, ctx: &SandboxPodContext) -> Option<LspSpec> {
    if let Some(lsp) = &toolchain.lsp {
        return Some(lsp.clone());
    }
    match toolchain.name.as_str() {
        "rust" => Some(LspSpec {
            image: ctx.lsp_image_rust.clone(),
            bin: "/toolchains/rust-lsp/usr/local/bin/rust-analyzer".to_string(),
            args: Vec::new(),
        }),
        "node" => Some(LspSpec {
            image: ctx.lsp_image_node.clone(),
            bin: "/toolchains/node-lsp/usr/local/bin/typescript-language-server".to_string(),
            args: vec!["--stdio".to_string()],
        }),
        "docker" => Some(LspSpec {
            image: ctx.lsp_image_docker.clone(),
            bin: "/toolchains/docker-lsp/usr/local/bin/docker-langserver".to_string(),
            args: vec!["--stdio".to_string()],
        }),
        "python" => Some(LspSpec {
            image: ctx.lsp_image_python.clone(),
            bin: "/toolchains/python-lsp/usr/local/bin/pyright-langserver".to_string(),
            args: vec!["--stdio".to_string()],
        }),
        _ => None,
    }
}

/// Variante composite Volar du preset `node` (feature vue-lsp) : primaire
/// `vue-language-server`, enfant auxiliaire `tsserver-forward`
/// (`typescript-language-server`) auquel le multiplexeur sandbox relaye les
/// `tsserver/request` et injecte les `initOptions` (cf. `LspAux` dans
/// `sandbox/src/lsp.rs`). Preset-only (décision 2026-09-06) : `aux` n'existe
/// que dans ce JSON interne, la CRD `LspSpec` ne l'expose pas — jamais
/// d'`aux` pour une spec explicite ou un `lsp` custom.
///
/// Les deux bins vivent dans la même image (`ctx.lsp_image_node`) montée sur
/// `/toolchains/node-lsp` : pas de montage supplémentaire vs le preset
/// mono-process.
///
/// Pas de `--tsdk` : le plugin ne sert qu'en mode hybride (primaire Volar), le
/// flag n'est requis qu'en mode takeover — supprimé. (README
/// `@vue/language-server` lu dans l'image task-02, config nvim de référence
/// identique sans ce flag.)
///
/// `location` = chemin du paquet `@vue/language-server` DANS LE POD :
/// `/toolchains/node-lsp` (montage de l'image) + `usr/local/lib/node_modules`
/// (préfixe `npm -g` sur `node:trixie-slim` — même préfixe que les `bin` ci-dessus
/// en `usr/local/bin`, vérification empirique task-02). Le chemin niché
/// `node_modules/@vue/typescript-plugin` à l'intérieur du paquet est requis
/// par la résolution tsserver `<location>/node_modules/<name>`.
fn node_lsp_composite(ctx: &SandboxPodContext) -> (LspSpec, Vec<serde_json::Value>) {
    let aux = vec![serde_json::json!({
        "role": "tsserver-forward",
        "bin": "/toolchains/node-lsp/usr/local/bin/typescript-language-server",
        "args": ["--stdio"],
        "initOptions": {
            "plugins": [{
                "name": "@vue/typescript-plugin",
                "location": "/toolchains/node-lsp/usr/local/lib/node_modules/@vue/language-server"
            }]
        }
    })];
    let spec = LspSpec {
        image: ctx.lsp_image_node.clone(),
        bin: "/toolchains/node-lsp/usr/local/bin/vue-language-server".to_string(),
        args: vec!["--stdio".to_string()],
    };
    (spec, aux)
}

/// Variante composite hadolint du preset `docker` (feature docker-lsp) :
/// primaire `docker-langserver --stdio`, aux `diagnostics-merge`
/// `vnl-hadolint-lsp` (ne répond à aucune requête — fan-out doc-sync +
/// publication de diagnostics fusionnée par la session, cf. lsp.rs tâche 02
/// de docker-lsp). Preset-only : `aux` n'existe que dans ce JSON interne.
///
/// Les deux bins vivent dans la même image (`ctx.lsp_image_docker`) montée sur
/// `/toolchains/docker-lsp` : pas de montage supplémentaire vs le preset
/// mono-process (patron du composite node). Pas de clé `initOptions` sur l'aux
/// (le wrapper ne prend aucun argument ; le parseur sandbox a un `default`
/// Null). Les valeurs sont des constantes de code — aucun argv construit à
/// partir des CR (contrainte de validation du design).
fn docker_lsp_composite(ctx: &SandboxPodContext) -> (LspSpec, Vec<serde_json::Value>) {
    let aux = vec![serde_json::json!({
        "role": "diagnostics-merge",
        "bin": "/toolchains/docker-lsp/usr/local/bin/vnl-hadolint-lsp",
        "args": []
    })];
    let spec = LspSpec {
        image: ctx.lsp_image_docker.clone(),
        bin: "/toolchains/docker-lsp/usr/local/bin/docker-langserver".to_string(),
        args: vec!["--stdio".to_string()],
    };
    (spec, aux)
}

/// Variante composite pyright du preset `python` (feature python-support) :
/// primaire `pyright-langserver --stdio`, aux `diagnostics-merge`
/// `vnl-ruff-lsp` (wrapper tâche 02 — diagnostics ruff fusionnés par la session
/// sandbox, rôle déjà établi par la tâche docker-lsp). Preset-only : `aux`
/// n'existe que dans ce JSON interne.
///
/// Le primaire auto-découvre `<workspace>/.venv` s'il existe, sinon `python3`
/// du PATH toolchain + le user-site via `PYTHONUSERBASE` hérité — PAS d'
/// `initializationOptions` sur le primaire, l'auto-découverte suffit (design
/// python-support, question ouverte tranchée : non).
///
/// Les deux bins vivent dans la même image (`ctx.lsp_image_python`) montée sur
/// `/toolchains/python-lsp` : pas de montage supplémentaire vs le preset
/// mono-process (patron des composites node/docker). Pas de clé `initOptions`
/// sur l'aux. Les valeurs sont des constantes de code — aucun argv construit à
/// partir des CR (contrainte de validation du design).
fn python_lsp_composite(ctx: &SandboxPodContext) -> (LspSpec, Vec<serde_json::Value>) {
    let aux = vec![serde_json::json!({
        "role": "diagnostics-merge",
        "bin": "/toolchains/python-lsp/usr/local/bin/vnl-ruff-lsp",
        "args": []
    })];
    let spec = LspSpec {
        image: ctx.lsp_image_python.clone(),
        bin: "/toolchains/python-lsp/usr/local/bin/pyright-langserver".to_string(),
        args: vec!["--stdio".to_string()],
    };
    (spec, aux)
}

/// Agrège l'environnement de toutes les toolchains d'une Sandbox, dans l'ordre
/// de `spec.toolchains` : les segments `PATH` de chaque toolchain sont
/// concaténés (`:`) puis suivis de `BASE_PATH` ; les segments
/// `LD_LIBRARY_PATH` sont concaténés (sans suffixe) ; toute autre clé
/// (`RUSTUP_HOME`, etc.) est posée telle quelle — en cas de collision entre
/// deux toolchains sur une même clé non `PATH`/`LD_LIBRARY_PATH`, la dernière
/// toolchain de la liste gagne.
pub fn aggregate_toolchain_env(toolchains: &[Toolchain]) -> Vec<EnvVar> {
    let mut path_segments = Vec::new();
    let mut ld_segments = Vec::new();
    let mut others: BTreeMap<String, String> = BTreeMap::new();

    for toolchain in toolchains {
        for (k, v) in resolve_toolchain_env(toolchain) {
            match k.as_str() {
                "PATH" => path_segments.push(v),
                "LD_LIBRARY_PATH" => ld_segments.push(v),
                _ => {
                    others.insert(k, v);
                }
            }
        }
    }

    let mut env = Vec::new();
    path_segments.push(BASE_PATH.to_string());
    env.push(EnvVar {
        name: "PATH".to_string(),
        value: Some(path_segments.join(":")),
        ..Default::default()
    });
    if !ld_segments.is_empty() {
        env.push(EnvVar {
            name: "LD_LIBRARY_PATH".to_string(),
            value: Some(ld_segments.join(":")),
            ..Default::default()
        });
    }
    for (k, v) in others {
        env.push(EnvVar {
            name: k,
            value: Some(v),
            ..Default::default()
        });
    }
    env
}

/// Toolchains effectives d'une Sandbox : `spec.toolchains` s'il est non vide
/// (priorité explicite — jamais fusionnée avec la dérivation), sinon dérivées
/// de `project.status.languages` : `"rust"` → toolchain `rust` avec
/// `ctx.toolchain_image_rust` ; `"js-ts"` **ou `"vue"`** → toolchain `node`
/// avec `ctx.toolchain_image_node` (le marqueur `vue` implique `node`
/// indépendamment de `js-ts` — un seul `node` même si les deux marqueurs sont
/// présents, invariant 5 de la feature vue-lsp) ; `"python"` → toolchain
/// `python` avec `ctx.toolchain_image_python` (feature python-support) ;
/// `"dockerfile"` → toolchain `docker` avec `ctx.toolchain_image_docker` (feature
/// docker-lsp). Env vide
/// => preset connu (`toolchain_preset`) appliqué par `resolve_toolchain_env`.
/// Ordre fixe : rust puis node puis python puis docker.
pub fn effective_toolchains(
    sandbox: &Sandbox,
    project: &Project,
    ctx: &SandboxPodContext,
) -> Vec<Toolchain> {
    if !sandbox.spec.toolchains.is_empty() {
        return sandbox.spec.toolchains.clone();
    }
    let languages = project
        .status
        .as_ref()
        .map(|s| s.languages.clone())
        .unwrap_or_default();
    let mut toolchains = Vec::new();
    if languages.iter().any(|l| l == "rust") {
        toolchains.push(Toolchain {
            name: "rust".to_string(),
            image: ctx.toolchain_image_rust.clone(),
            env: BTreeMap::default(),
            lsp: None,
        });
    }
    if languages.iter().any(|l| l == "js-ts" || l == "vue") {
        toolchains.push(Toolchain {
            name: "node".to_string(),
            image: ctx.toolchain_image_node.clone(),
            env: BTreeMap::default(),
            lsp: None,
        });
    }
    if languages.iter().any(|l| l == "python") {
        toolchains.push(Toolchain {
            name: "python".to_string(),
            image: ctx.toolchain_image_python.clone(),
            env: BTreeMap::default(),
            lsp: None,
        });
    }
    if languages.iter().any(|l| l == "dockerfile") {
        toolchains.push(Toolchain {
            name: "docker".to_string(),
            image: ctx.toolchain_image_docker.clone(),
            env: BTreeMap::default(),
            lsp: None,
        });
    }
    toolchains
}

/// Variable d'env pour un cache donné, `None` si le cache n'a pas de convention
/// connue (seuls `"cargo"`, `"pnpm"` et `"pip"` en ont une en v1).
fn cache_env_var(cache: &str) -> Option<(&'static str, String)> {
    let path = format!("/project-cache/{}", crate::project::cache_dir_name(cache));
    match cache {
        "cargo" => Some(("CARGO_HOME", path)),
        "pnpm" => Some(("npm_config_store_dir", path)),
        "pip" => Some(("PIP_CACHE_DIR", path)),
        _ => None,
    }
}

/// Context résolu par l'appelant (le reconciler Sandbox ira chercher l'Owner du
/// Project référencé — cette fonction reste pure, aucun appel réseau).
pub struct SandboxPodContext {
    pub owner_name: String,
    pub owner_pvc_name: String,
    pub owner_service_account: String,
    /// Issuer des jetons de `ServiceAccount` (`VNL_TOKEN_ISSUER` du pod) : valeur
    /// de `--sa-issuer` ou déduite de la découverte de l'apiserver (main.rs).
    pub token_issuer: String,
    /// Image sandbox par défaut (env `SANDBOX_IMAGE` du controller), utilisée
    /// quand `sandbox.spec.image` est `None`.
    pub default_image: String,
    /// Image toolchain par défaut pour le langage "rust" (env
    /// `TOOLCHAIN_IMAGE_RUST` du controller). Utilisée par
    /// `effective_toolchains` quand `spec.toolchains` est vide.
    pub toolchain_image_rust: String,
    /// Idem pour "js-ts" (env `TOOLCHAIN_IMAGE_NODE`).
    pub toolchain_image_node: String,
    /// Idem pour "dockerfile" (env `TOOLCHAIN_IMAGE_DOCKER`).
    pub toolchain_image_docker: String,
    /// Idem pour "python" (env `TOOLCHAIN_IMAGE_PYTHON`).
    pub toolchain_image_python: String,
    /// Image LSP par défaut pour "rust" (env `LSP_IMAGE_RUST`). Utilisée par
    /// `resolve_toolchain_lsp` quand `toolchain.lsp` est absent.
    pub lsp_image_rust: String,
    /// Idem pour "js-ts" (env `LSP_IMAGE_NODE`).
    pub lsp_image_node: String,
    /// Idem pour "dockerfile" (env `LSP_IMAGE_DOCKER`).
    pub lsp_image_docker: String,
    /// Idem pour "python" (env `LSP_IMAGE_PYTHON`).
    pub lsp_image_python: String,
    /// Image vscode montée sur `/toolchains/vscode` quand `spec.vscode` est
    /// `true` (flag `--vscode-image` / env `VSCODE_IMAGE` du controller,
    /// `controller/src/main.sdd`) ; `/dsd/sandbox/vscode.md#FR-2`.
    pub vscode_image: String,
}

/// Issuer obligatoire pour réconcilier une Sandbox : sans lui, aucune Sandbox
/// n'est réconciliée (erreur utilisateur VNL-CTL-011, aucun Pod créé).
fn require_token_issuer(issuer: Option<&str>) -> Result<&str, ControllerError> {
    match issuer {
        Some(issuer) if !issuer.is_empty() => Ok(issuer),
        _ => Err(ControllerError::SandboxIssuerUnavailable {
            reason: "--sa-issuer absent et découverte OIDC de l'apiserver non aboutie".to_string(),
        }),
    }
}

/// Namespace de la Sandbox, requis pour l'identité de l'Owner (`VNL_OWNER_SUBJECT`).
/// Absence ⇒ VNL-CTL-012, aucun repli (sandbox.sdd, Scenario `sandbox_sans_namespace_est_une_erreur`).
fn require_namespace(sandbox: &Sandbox) -> Result<String, ControllerError> {
    sandbox
        .namespace()
        .ok_or_else(|| ControllerError::SandboxNamespaceMissing {
            sandbox: sandbox.name_any(),
        })
}

/// Construit le Pod sandbox : home Owner + worktree + caches + toolchains,
/// identité `VNL_OWNER_SUBJECT`/`VNL_TOKEN_ISSUER` (sans argument d'auth), ports
/// `mcp`/`ops`, sondes `/health` sur `ops`, labels
/// `vanyline.solidite.fr/{owner,project,sandbox}`, `ownerReference` vers la
/// Sandbox (GC en cascade).
// tooling.sdd D4 — sandbox.sdd §"Construire le Pod" : @build_sandbox_pod déroule le
// Pod contracté — home Owner + worktree + caches + toolchains, presets env agrégés,
// probes /health, labels et ownerReference ; la taille suit la table des volumes/env
// de la spec, la scinder diluerait le motif unique du builder.
#[allow(clippy::too_many_lines)]
#[allow(clippy::expect_used)] // garanti par #[derive(CustomResource)] : apiVersion/kind toujours renseignes
pub fn build_sandbox_pod(
    sandbox: &Sandbox,
    project: &Project,
    ctx: &SandboxPodContext,
    restate_ingress_url: Option<&str>,
) -> Pod {
    let workspace_pvc = effective_pvc_name(project);
    let mut volumes = vec![
        Volume {
            name: "home".to_string(),
            persistent_volume_claim: Some(PersistentVolumeClaimVolumeSource {
                claim_name: ctx.owner_pvc_name.clone(),
                ..Default::default()
            }),
            ..Default::default()
        },
        Volume {
            name: "workspace".to_string(),
            persistent_volume_claim: Some(PersistentVolumeClaimVolumeSource {
                claim_name: workspace_pvc,
                ..Default::default()
            }),
            ..Default::default()
        },
    ];
    let mut mounts = vec![
        VolumeMount {
            name: "home".to_string(),
            mount_path: HOME_MOUNT_PATH.to_string(),
            ..Default::default()
        },
        VolumeMount {
            name: "workspace".to_string(),
            mount_path: format!("{HOME_MOUNT_PATH}/workspace"),
            sub_path: Some(worktree_path(&sandbox.name_any())),
            ..Default::default()
        },
    ];

    // Monté le clone bare du repo pour que le pointeur .git du worktree
    // (gitdir absolu écrit par `git worktree add`) pointe vers un chemin
    // visible dans le pod sandbox. Lecture-écriture : git doit pouvoir
    // écrire HEAD/index (sous worktrees/<sandbox>/) et de nouveaux objets.
    mounts.push(VolumeMount {
        name: "workspace".to_string(),
        mount_path: format!("{WORKSPACE_MOUNT_PATH}/{}", project::bare_repo_path()),
        sub_path: Some(project::bare_repo_path().to_string()),
        ..Default::default()
    });

    let mut env = vec![EnvVar {
        name: "VNL_SANDBOX_ROOT".to_string(),
        value: Some(format!("{HOME_MOUNT_PATH}/workspace")),
        ..Default::default()
    }];

    // Base initiale de la vue « code neuf » de la sandbox (task sandbox.sdd) :
    // la branche par défaut du Project, même règle de vacuité que le
    // `--default-branch` du Job checkout — `None` ou vide ⇒ env absente.
    if let Some(db) = &project.spec.default_branch
        && !db.is_empty()
    {
        env.push(EnvVar {
            name: "VNL_HEALTH_BASE_REF".to_string(),
            value: Some(db.clone()),
            ..Default::default()
        });
    }

    // URL interne du Service Restate (sandbox.sdd « UN OWNER = UN NAMESPACE ») :
    // posée seulement quand l'appelant l'a résolue — Application de l'Owner
    // portant `spec.restate` ; la résolution appartient au reconciler, le
    // builder reste pur. Absente sinon. Position contractée : après
    // `VNL_HEALTH_BASE_REF`, avant les env de caches.
    if let Some(url) = restate_ingress_url {
        env.push(EnvVar {
            name: "VNL_RESTATE_INGRESS_URL".to_string(),
            value: Some(url.to_string()),
            ..Default::default()
        });
    }

    for cache in effective_caches(project) {
        mounts.push(VolumeMount {
            name: "workspace".to_string(),
            mount_path: format!("/project-cache/{}", cache_dir_name(&cache)),
            sub_path: Some(crate::project::cache_path(&cache)),
            ..Default::default()
        });
        if let Some((key, value)) = cache_env_var(&cache) {
            env.push(EnvVar {
                name: key.to_string(),
                value: Some(value),
                ..Default::default()
            });
        }
    }

    let toolchains = effective_toolchains(sandbox, project, ctx);
    for toolchain in &toolchains {
        volumes.push(Volume {
            name: format!("toolchain-{}", toolchain.name),
            image: Some(k8s_openapi::api::core::v1::ImageVolumeSource {
                reference: Some(toolchain.image.clone()),
                pull_policy: Some("IfNotPresent".to_string()),
            }),
            ..Default::default()
        });
        mounts.push(VolumeMount {
            name: format!("toolchain-{}", toolchain.name),
            mount_path: toolchain_root(&toolchain.name),
            ..Default::default()
        });
    }
    env.extend(aggregate_toolchain_env(&toolchains));

    // Variante composite Volar (preset-only, feature vue-lsp) : uniquement sur
    // le toolchain `node` DÉRIVÉ (`spec.toolchains` vide) quand `languages`
    // contient "vue" — invariant 1 : un `spec.toolchains` explicite pose son
    // propre `toolchain.lsp` et ne reçoit jamais la variante.
    let volar = sandbox.spec.toolchains.is_empty()
        && project
            .status
            .as_ref()
            .is_some_and(|s| s.languages.iter().any(|l| l == "vue"));

    // Variante composite hadolint (preset-only, feature docker-lsp) : même
    // patron que volar sur son propre gate — uniquement sur le toolchain
    // `docker` DÉRIVÉ quand `languages` contient "dockerfile".
    let hadolint = sandbox.spec.toolchains.is_empty()
        && project
            .status
            .as_ref()
            .is_some_and(|s| s.languages.iter().any(|l| l == "dockerfile"));

    // Variante composite pyright (preset-only, feature python-support) : même
    // patron que volar/hadolint sur son propre gate — uniquement sur le toolchain
    // `python` DÉRIVÉ quand `languages` contient "python".
    let pyright = sandbox.spec.toolchains.is_empty()
        && project
            .status
            .as_ref()
            .is_some_and(|s| s.languages.iter().any(|l| l == "python"));

    // Pour chaque toolchain effective, résoudre le LSP et monter le volume dédié
    let mut lsp_entries: Vec<serde_json::Value> = Vec::new();
    for toolchain in &toolchains {
        // Invariant 2 : un `lsp` custom est utilisé tel quel, jamais d'`aux`
        // additionnée (le garde `lsp.is_none()` est redondant avec `volar`/
        // `hadolint`/`pyright` — les toolchains dérivées n'ont jamais de `lsp` —
        // mais explicite la règle).
        let resolved = if volar && toolchain.name == "node" && toolchain.lsp.is_none() {
            Some(node_lsp_composite(ctx))
        } else if hadolint && toolchain.name == "docker" && toolchain.lsp.is_none() {
            Some(docker_lsp_composite(ctx))
        } else if pyright && toolchain.name == "python" && toolchain.lsp.is_none() {
            Some(python_lsp_composite(ctx))
        } else {
            resolve_toolchain_lsp(toolchain, ctx).map(|lsp| (lsp, Vec::new()))
        };
        if let Some((lsp, aux)) = resolved {
            volumes.push(Volume {
                name: format!("toolchain-{}-lsp", toolchain.name),
                image: Some(k8s_openapi::api::core::v1::ImageVolumeSource {
                    reference: Some(lsp.image.clone()),
                    pull_policy: Some("IfNotPresent".to_string()),
                }),
                ..Default::default()
            });
            mounts.push(VolumeMount {
                name: format!("toolchain-{}-lsp", toolchain.name),
                mount_path: format!("/toolchains/{}-lsp", toolchain.name),
                ..Default::default()
            });
            let mut entry = serde_json::json!({
                "name": toolchain.name,
                "bin": lsp.bin,
                "args": lsp.args,
            });
            // Clé `aux` OMISE quand vide (pas `"aux":[]`) : bytes de
            // `VNL_LSP_TOOLCHAINS` identiques à avant pour tous les pods hors
            // composite — garde de non-régression stricte.
            //
            // Compatibilité de déploiement :
            // - nouveau controller + vieille sandbox : l'ancienne structure
            //   `LspToolchain` ignore les champs inconnus (serde) ⟹ elle
            //   démarre le primaire `vue-language-server` sans aux (`.vue`
            //   dégradés, rien d'autre) ;
            // - nouveau sandbox + vieux controller : pas de clé `aux` ⟹
            //   `#[serde(default)]` ⟹ `aux: []` ⟹ mono-process (chemin
            //   task-03).
            if !aux.is_empty() {
                entry["aux"] = serde_json::Value::Array(aux);
            }
            lsp_entries.push(entry);
        }
    }
    if !lsp_entries.is_empty() {
        match serde_json::to_string(&lsp_entries) {
            Ok(json) => env.push(EnvVar {
                name: "VNL_LSP_TOOLCHAINS".to_string(),
                value: Some(json),
                ..Default::default()
            }),
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "échec sérialisation VNL_LSP_TOOLCHAINS — env LSP absente (best-effort v1)"
                );
            }
        }
    }

    // Identité : le SEUL jeton accepté par la sandbox est celui du SA de l'Owner.
    // Sans namespace, `reconcile` refuse en amont (`require_namespace`, VNL-CTL-012) : le
    // sujet n'est alors jamais inventé ; l'env est omise et la sandbox refuse de démarrer
    // (`sandbox/src/config.rs`, `--owner-subject` requis) — fail-closed.
    if let Some(namespace) = sandbox.namespace() {
        env.push(EnvVar {
            name: "VNL_OWNER_SUBJECT".to_string(),
            value: Some(format!(
                "system:serviceaccount:{namespace}:{}",
                ctx.owner_service_account
            )),
            ..Default::default()
        });
    }
    env.push(EnvVar {
        name: "VNL_TOKEN_ISSUER".to_string(),
        value: Some(ctx.token_issuer.clone()),
        ..Default::default()
    });

    // VS Code par sandbox (`/dsd/sandbox/vscode.md#FR-1/#FR-2/#FR-10`) : monté
    // seulement quand `spec.vscode` est `true`, APRÈS tout le reste — dernier
    // volume, dernier montage, deux dernières variables d'env. La présence de
    // `VNL_VSCODE_BIN` active VS Code côté serveur de la sandbox ; le controller
    // ne crée aucun répertoire et ne nettoie pas l'état d'une sandbox supprimée.
    // Quand `false`, le Pod est strictement identique à celui d'une spec sans ce
    // champ (garde : `pod_sans_vscode_inchange`).
    if sandbox.spec.vscode {
        volumes.push(Volume {
            name: "vscode".to_string(),
            image: Some(k8s_openapi::api::core::v1::ImageVolumeSource {
                reference: Some(ctx.vscode_image.clone()),
                pull_policy: Some("IfNotPresent".to_string()),
            }),
            ..Default::default()
        });
        mounts.push(VolumeMount {
            name: "vscode".to_string(),
            mount_path: "/toolchains/vscode".to_string(),
            ..Default::default()
        });
        env.push(EnvVar {
            name: "VNL_VSCODE_BIN".to_string(),
            value: Some("/toolchains/vscode/usr/local/lib/code-server/bin/code-server".to_string()),
            ..Default::default()
        });
        env.push(EnvVar {
            name: "VNL_VSCODE_STATE_DIR".to_string(),
            value: Some(format!(
                "{HOME_MOUNT_PATH}/.local/share/vanyline-vscode/sandboxes/{}",
                sandbox.name_any()
            )),
            ..Default::default()
        });
    }

    let mut labels = BTreeMap::new();
    labels.insert(
        "vanyline.solidite.fr/owner".to_string(),
        ctx.owner_name.clone(),
    );
    labels.insert(
        "vanyline.solidite.fr/project".to_string(),
        sandbox.spec.project.clone(),
    );
    labels.insert(
        "vanyline.solidite.fr/sandbox".to_string(),
        sandbox.name_any(),
    );

    let probe = Probe {
        http_get: Some(HTTPGetAction {
            path: Some("/health".to_string()),
            port: IntOrString::Int(OPS_PORT),
            ..Default::default()
        }),
        initial_delay_seconds: Some(5),
        period_seconds: Some(10),
        ..Default::default()
    };

    Pod {
        metadata: ObjectMeta {
            name: Some(pod_name(&sandbox.name_any())),
            namespace: sandbox.namespace(),
            labels: Some(labels),
            annotations: Some(BTreeMap::from([(
                SPEC_HASH_ANNOTATION.to_string(),
                spec_hash(&sandbox.spec),
            )])),
            owner_references: Some(vec![
                sandbox
                    .controller_owner_ref(&())
                    .expect("Sandbox a apiVersion/kind"),
            ]),
            ..Default::default()
        },
        spec: Some(PodSpec {
            service_account_name: Some(ctx.owner_service_account.clone()),
            containers: vec![Container {
                name: "sandbox".to_string(),
                image: Some(
                    sandbox
                        .spec
                        .image
                        .clone()
                        .unwrap_or_else(|| ctx.default_image.clone()),
                ),
                ports: Some(vec![
                    ContainerPort {
                        container_port: MCP_PORT,
                        name: Some("mcp".to_string()),
                        ..Default::default()
                    },
                    ContainerPort {
                        container_port: OPS_PORT,
                        name: Some("ops".to_string()),
                        ..Default::default()
                    },
                ]),
                env: Some(env),
                volume_mounts: Some(mounts),
                resources: sandbox.spec.resources.clone(),
                readiness_probe: Some(probe.clone()),
                liveness_probe: Some(probe),
                ..Default::default()
            }],
            volumes: Some(volumes),
            security_context: Some(project::sandbox_security_context()),
            ..Default::default()
        }),
        status: None,
    }
}

const FINALIZER: &str = "vanyline.solidite.fr/sandbox-cleanup";
const SERVICE_PORT_NAME: &str = "mcp";
/// Annotation du Pod portant l'empreinte de la spec utile (sandbox.sdd, Must « Détecter la dérive de spec »).
pub const SPEC_HASH_ANNOTATION: &str = "vanyline.solidite.fr/spec-hash";

/// Empreinte SHA-256 (hex) de la « spec utile » (sandbox.sdd, Must « Détecter la dérive de spec ») :
/// sérialisation JSON canonique (clés triées, récursivement) de `{toolchains, resources, image, branch}`,
/// plus la clé `vscode: true` quand `spec.vscode` est `true` — clé ABSENTE quand `false`, pour que
/// l'empreinte des sandboxes existantes ne change pas à la mise à jour du controller.
/// `env` n'est pas un champ de premier niveau de `SandboxSpec` : il vit dans `toolchains[].env`,
/// donc déjà couvert. `egress`, `suspended`, labels et annotations n'en font pas partie.
pub fn spec_hash(spec: &SandboxSpec) -> String {
    let mut useful = serde_json::Map::new();
    useful.insert("toolchains".to_string(), json_or_null(&spec.toolchains));
    useful.insert("resources".to_string(), json_or_null(&spec.resources));
    useful.insert("image".to_string(), json_or_null(&spec.image));
    useful.insert("branch".to_string(), json_or_null(&spec.branch));
    if spec.vscode {
        useful.insert("vscode".to_string(), serde_json::Value::Bool(true));
    }
    let canonical = canonical_json(&serde_json::Value::Object(useful));
    // Un `Value` se sérialise sans échec (clés textuelles uniquement).
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    Sha256::digest(&bytes)
        .iter()
        .fold(String::with_capacity(64), |mut hex, b| {
            // Écriture dans un `String` : infaillible.
            let _ = write!(hex, "{b:02x}");
            hex
        })
}

/// Sérialise une valeur de la spec utile ; `null` si la sérialisation échoue (jamais pour ces types).
fn json_or_null<T: serde::Serialize>(value: &T) -> serde_json::Value {
    serde_json::to_value(value).unwrap_or(serde_json::Value::Null)
}

/// Recopie un `Value` avec les clés d'objet triées à chaque niveau, indépendamment de la feature
/// `preserve_order` de `serde_json` (sans elle, `Map` est déjà un `BTreeMap`).
fn canonical_json(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let sorted: BTreeMap<&String, &serde_json::Value> = map.iter().collect();
            serde_json::Value::Object(
                sorted
                    .into_iter()
                    .map(|(k, v)| (k.clone(), canonical_json(v)))
                    .collect(),
            )
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(canonical_json).collect())
        }
        other => other.clone(),
    }
}

pub struct Context {
    pub client: Client,
    /// Issuer des jetons de `ServiceAccount` (`--sa-issuer` ou découverte au
    /// démarrage). `None` ⇒ aucune Sandbox ne se réconcilie (erreur explicite).
    pub token_issuer: Option<String>,
    /// Namespaces autorisés à joindre le port d'exploitation (vide ⇒ sans restriction).
    pub ops_allowed_namespaces: Vec<String>,
    pub default_image: String,
    /// Image toolchain par défaut pour "rust" (env `TOOLCHAIN_IMAGE_RUST`).
    pub toolchain_image_rust: String,
    /// Image toolchain par défaut pour "js-ts" (env `TOOLCHAIN_IMAGE_NODE`).
    pub toolchain_image_node: String,
    /// Image toolchain par défaut pour "dockerfile" (env
    /// `TOOLCHAIN_IMAGE_DOCKER`).
    pub toolchain_image_docker: String,
    /// Idem pour "python" (env `TOOLCHAIN_IMAGE_PYTHON`).
    pub toolchain_image_python: String,
    /// Image LSP par défaut pour "rust" (env `LSP_IMAGE_RUST`).
    pub lsp_image_rust: String,
    /// Image LSP par défaut pour "js-ts" (env `LSP_IMAGE_NODE`).
    pub lsp_image_node: String,
    /// Image LSP par défaut pour "dockerfile" (env `LSP_IMAGE_DOCKER`).
    pub lsp_image_docker: String,
    /// Idem pour "python" (env `LSP_IMAGE_PYTHON`).
    pub lsp_image_python: String,
    /// Image vscode (flag `--vscode-image` / env `VSCODE_IMAGE` du controller) —
    /// montée sur `/toolchains/vscode` dans les pods à `spec.vscode: true`
    /// (`/dsd/sandbox/vscode.md#FR-2`).
    pub vscode_image: String,
}

pub fn checkout_job_name(sandbox_name: &str) -> String {
    format!("sandbox-{sandbox_name}-checkout")
}

pub fn worktree_remove_job_name(sandbox_name: &str) -> String {
    format!("sandbox-{sandbox_name}-remove")
}

pub fn netpol_name(sandbox_name: &str) -> String {
    format!("sandbox-{sandbox_name}")
}

/// Nom de l'Ingress d'une Sandbox — `sandbox-<name>`, même convention que
/// le Pod/Service/NetworkPolicy.
pub fn ingress_name(sandbox_name: &str) -> String {
    format!("sandbox-{sandbox_name}")
}

/// Nom de la `NetworkPolicy` egress — objet distinct de la netpol ingress
/// (`netpol_name`), car elle est conditionnelle (absente si aucun niveau ne
/// déclare d'egress) alors que l'ingress est toujours produite.
pub fn netpol_egress_name(sandbox_name: &str) -> String {
    format!("sandbox-{sandbox_name}-egress")
}

/// Port d'ingress du Service Restate — `application.sdd` « Moteur de workflow » :
/// le Service `<application>-restate` expose l'ingress (8080), l'admin (9070) et
/// le port de nœud (5122). Seule l'ingress est une destination egress des pods
/// sandbox (callbacks d'awakeable des jobs, ../../sandbox/src/jobs.sdd).
pub const RESTATE_INGRESS_PORT: i32 = 8080;

/// Label de l'Application sur ses pods Restate (selector et pod template posés par
/// `build_restate_statefulset`) — cible egress `./sandbox.sdd` et netpol d'application.
pub const RESTATE_LABEL: &str = "vanyline.solidite.fr/restate";

/// Nom du Service Restate d'une Application : `<application>-restate`
/// (`application.sdd` « Moteur de workflow » ; précédent opérationnel :
/// `vanyline-restate` dans `deploy/web/configmap.yaml`).
pub fn restate_service_name(application_name: &str) -> String {
    format!("{application_name}-restate")
}

/// URL interne du Service Restate de l'Application, pour l'env
/// `VNL_RESTATE_INGRESS_URL` des pods sandbox. Le FQDN avec le namespace
/// d'application est obligatoire : le pod sandbox vit dans le namespace de
/// l'Owner (`<app-ns>-<owner>`), le Service dans le namespace d'application —
/// le nom court ne résoudrait pas. Même forme que le précèdent opérationnel de
/// `deploy/web/configmap.yaml` (`http://vanyline-restate.media-station.svc:8080`).
pub fn restate_ingress_url(application_name: &str, app_namespace: &str) -> String {
    format!(
        "http://{}.{}.svc:{RESTATE_INGRESS_PORT}",
        restate_service_name(application_name),
        app_namespace
    )
}

/// Job une fois : crée le worktree de la branche (le crée depuis
/// `default_branch` si fourni, sinon `vanyline-maint` le résolve par
/// `symbolic-ref --short HEAD`).
#[allow(clippy::expect_used)] // garanti par #[derive(CustomResource)] : apiVersion/kind toujours renseignes
pub fn build_checkout_job(
    sandbox: &Sandbox,
    project: &Project,
    job_ctx: &ProjectJobContext,
) -> Job {
    let mut command = vec![
        "vanyline-maint".to_string(),
        "checkout".to_string(),
        "--workspace".to_string(),
        WORKSPACE_MOUNT_PATH.to_string(),
        "--sandbox".to_string(),
        sandbox.name_any(),
        "--branch".to_string(),
        sandbox.spec.branch.clone(),
    ];
    if let Some(db) = &project.spec.default_branch
        && !db.is_empty()
    {
        command.push("--default-branch".to_string());
        command.push(db.clone());
    }

    Job {
        metadata: k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta {
            name: Some(checkout_job_name(&sandbox.name_any())),
            namespace: sandbox.namespace(),
            owner_references: Some(vec![
                sandbox
                    .controller_owner_ref(&())
                    .expect("Sandbox a apiVersion/kind"),
            ]),
            ..Default::default()
        },
        spec: Some(JobSpec {
            backoff_limit: Some(3),
            ttl_seconds_after_finished: Some(3600),
            template: project::git_pod_template(
                project, job_ctx, None, // no init container for checkout
                command, None, // no service account for checkout
            ),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Job de retrait du worktree — invoqué par le finalizer. `worktree remove
/// --force` gère l'état non commité ; repli sur `rm -rf` + `worktree prune` si
/// les métadonnées git sont dans un état incohérent. La résolution est faite
/// par `vanyline-maint`.
#[allow(clippy::expect_used)] // garanti par #[derive(CustomResource)] : apiVersion/kind toujours renseignes
pub fn build_worktree_remove_job(
    sandbox: &Sandbox,
    project: &Project,
    job_ctx: &ProjectJobContext,
) -> Job {
    let command = vec![
        "vanyline-maint".to_string(),
        "remove".to_string(),
        "--workspace".to_string(),
        WORKSPACE_MOUNT_PATH.to_string(),
        "--sandbox".to_string(),
        sandbox.name_any(),
    ];

    Job {
        metadata: k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta {
            name: Some(worktree_remove_job_name(&sandbox.name_any())),
            namespace: sandbox.namespace(),
            owner_references: Some(vec![
                sandbox
                    .controller_owner_ref(&())
                    .expect("Sandbox a apiVersion/kind"),
            ]),
            ..Default::default()
        },
        spec: Some(JobSpec {
            backoff_limit: Some(3),
            ttl_seconds_after_finished: Some(3600),
            template: project::git_pod_template(
                project, job_ctx, None, // no init container for worktree remove
                command, None, // no service account for worktree remove
            ),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Service `ClusterIP` exposant le port MCP du Pod sandbox (sélecteur =
/// `vanyline.solidite.fr/sandbox: <sandbox>`, seul label garanti unique à ce
/// pod parmi ceux posés par `build_sandbox_pod`).
#[allow(clippy::expect_used)] // garanti par #[derive(CustomResource)] : apiVersion/kind toujours renseignes
pub fn build_sandbox_service(sandbox: &Sandbox) -> Service {
    let mut selector = BTreeMap::new();
    selector.insert(
        "vanyline.solidite.fr/sandbox".to_string(),
        sandbox.name_any(),
    );

    Service {
        metadata: k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta {
            name: Some(service_name(&sandbox.name_any())),
            namespace: sandbox.namespace(),
            owner_references: Some(vec![
                sandbox
                    .controller_owner_ref(&())
                    .expect("Sandbox a apiVersion/kind"),
            ]),
            ..Default::default()
        },
        spec: Some(k8s_openapi::api::core::v1::ServiceSpec {
            selector: Some(selector),
            ports: Some(vec![k8s_openapi::api::core::v1::ServicePort {
                name: Some(SERVICE_PORT_NAME.to_string()),
                port: MCP_PORT,
                target_port: Some(IntOrString::Int(MCP_PORT)),
                ..Default::default()
            }]),
            ..Default::default()
        }),
        status: None,
    }
}

/// Ingress de Sandbox : host `{sandbox}.sandboxes.{application.spec.host}`,
/// `ingressClassName`/`ingress_annotations` repris de `application.spec`, TLS
/// posé inconditionnellement — même mécanisme que `build_application_ingress`
/// (annotation cert-manager dérivée de `tls_issuer_name`/`tls_issuer_kind` +
/// bloc `spec.tls`, secret `<ingress-name>-cert`) : un Ingress = un
/// Certificate, cert-manager (ingress-shim) l'émet lui-même. Backend = Service
/// `sandbox-<name>` (`vanyline_crds::service_name`) port `MCP_PORT`, path `/`
/// Prefix. `ownerReference` vers la Sandbox (GC en cascade), même patron que
/// les autres builders de ce fichier.
#[allow(clippy::expect_used)] // garanti par #[derive(CustomResource)] : apiVersion/kind toujours renseignes
pub fn build_sandbox_ingress(sandbox: &Sandbox, application: &Application) -> Ingress {
    let host = format!("{}.sandboxes.{}", sandbox.name_any(), application.spec.host);
    let name = ingress_name(&sandbox.name_any());

    let mut annotations = application.spec.ingress_annotations.clone();
    annotations.insert(
        crate::application::cert_manager_annotation_key(
            application.spec.tls_issuer_kind.as_deref(),
        )
        .to_string(),
        application.spec.tls_issuer_name.clone(),
    );
    let tls_secret = crate::application::tls_secret_name(&name);

    Ingress {
        metadata: ObjectMeta {
            name: Some(name),
            namespace: sandbox.namespace(),
            annotations: Some(annotations),
            owner_references: Some(vec![
                sandbox
                    .controller_owner_ref(&())
                    .expect("Sandbox a apiVersion/kind"),
            ]),
            ..Default::default()
        },
        spec: Some(IngressSpec {
            ingress_class_name: Some(application.spec.ingress_class_name.clone()),
            tls: Some(vec![IngressTLS {
                hosts: Some(vec![host.clone()]),
                secret_name: Some(tls_secret),
            }]),
            rules: Some(vec![IngressRule {
                host: Some(host),
                http: Some(HTTPIngressRuleValue {
                    paths: vec![HTTPIngressPath {
                        path: Some("/".to_string()),
                        path_type: "Prefix".to_string(),
                        backend: IngressBackend {
                            service: Some(IngressServiceBackend {
                                name: service_name(&sandbox.name_any()),
                                port: Some(ServiceBackendPort {
                                    name: None,
                                    number: Some(MCP_PORT),
                                }),
                            }),
                            ..Default::default()
                        },
                    }],
                }),
            }]),
            ..Default::default()
        }),
        status: None,
    }
}

/// Convertit une `EgressRule` en `NetworkPolicyPeer`. `cidr` et
/// `pod_selector`/`namespace_selector` sont exclusifs au niveau du type
/// CRD (non validé à la construction, cf. `vanyline-crds`) — ici la
/// précédence est explicite : si `cidr` est renseigné, il gagne (ipBlock),
/// `pod_selector`/`namespace_selector` sont ignorés même si présents.
fn egress_rule_to_peer(rule: &EgressRule) -> NetworkPolicyPeer {
    if let Some(cidr) = &rule.cidr {
        NetworkPolicyPeer {
            ip_block: Some(IPBlock {
                cidr: cidr.clone(),
                except: None,
            }),
            pod_selector: None,
            namespace_selector: None,
        }
    } else {
        NetworkPolicyPeer {
            ip_block: None,
            pod_selector: rule.pod_selector.clone(),
            namespace_selector: rule.namespace_selector.clone(),
        }
    }
}

/// Convertit les `EgressPort` d'une `EgressRule` en `NetworkPolicyPort`.
/// Liste vide => `None` (pas de restriction de port, sémantique K8s :
/// "If this field is empty or missing, this rule matches all ports").
/// `protocol: None` sur un `EgressPort` => `"TCP"` (défaut K8s explicite,
/// documenté dans `EgressPort::protocol`).
fn egress_ports_to_netpol_ports(ports: &[EgressPort]) -> Option<Vec<NetworkPolicyPort>> {
    if ports.is_empty() {
        return None;
    }
    Some(
        ports
            .iter()
            .map(|p| NetworkPolicyPort {
                port: Some(IntOrString::Int(p.port)),
                protocol: Some(p.protocol.clone().unwrap_or_else(|| "TCP".to_string())),
                end_port: None,
            })
            .collect(),
    )
}

/// Règle egress DNS toujours présente dès qu'au moins une netpol egress est
/// produite — sans restriction de destination (décision 2026-08-01, cf.
/// contexte de cette tâche), seulement le port 53 UDP+TCP.
fn dns_egress_rule() -> NetworkPolicyEgressRule {
    NetworkPolicyEgressRule {
        to: None,
        ports: Some(vec![
            NetworkPolicyPort {
                port: Some(IntOrString::Int(53)),
                protocol: Some("UDP".to_string()),
                end_port: None,
            },
            NetworkPolicyPort {
                port: Some(IntOrString::Int(53)),
                protocol: Some("TCP".to_string()),
                end_port: None,
            },
        ]),
    }
}

/// Règle egress ciblant CE SEUL Service Restate de l'Application (sandbox.sdd
/// « UN OWNER = UN NAMESPACE ») : peer unique combinant `namespaceSelector`
/// `kubernetes.io/metadata.name` (le Service vit dans le namespace
/// d'application, pas dans celui de la sandbox) et `pod_selector`
/// `RESTATE_LABEL` sur le même objet — motif d'appairage identique au peer
/// ingress controller de `build_sandbox_netpol`. Ports restreints à l'ingress
/// (8080/TCP, `application.sdd` « Moteur de workflow ») : seule destination
/// utile aux pods sandbox, les callbacks d'awakeable des jobs
/// (../../sandbox/src/jobs.sdd) ; l'admin (9070) et le port de nœud (5122) ne
/// les concernent pas.
fn restate_egress_rule(application_name: &str, app_namespace: &str) -> NetworkPolicyEgressRule {
    NetworkPolicyEgressRule {
        to: Some(vec![NetworkPolicyPeer {
            namespace_selector: Some(LabelSelector {
                match_labels: Some(BTreeMap::from([(
                    "kubernetes.io/metadata.name".to_string(),
                    app_namespace.to_string(),
                )])),
                ..Default::default()
            }),
            pod_selector: Some(LabelSelector {
                match_labels: Some(BTreeMap::from([(
                    RESTATE_LABEL.to_string(),
                    application_name.to_string(),
                )])),
                ..Default::default()
            }),
            ip_block: None,
        }]),
        ports: Some(vec![NetworkPolicyPort {
            port: Some(IntOrString::Int(RESTATE_INGRESS_PORT)),
            protocol: Some("TCP".to_string()),
            end_port: None,
        }]),
    }
}

/// Règle ingress du port d'exploitation `OPS_PORT` seul. Sans `from` si aucun
/// namespace n'est configuré (toute source interne au cluster) ; sinon un peer
/// par namespace autorisé (`kubernetes.io/metadata.name`).
fn ops_ingress_rule(ops_allowed_namespaces: &[String]) -> NetworkPolicyIngressRule {
    let from = if ops_allowed_namespaces.is_empty() {
        None
    } else {
        Some(
            ops_allowed_namespaces
                .iter()
                .map(|ns| NetworkPolicyPeer {
                    namespace_selector: Some(LabelSelector {
                        match_labels: Some(BTreeMap::from([(
                            "kubernetes.io/metadata.name".to_string(),
                            ns.clone(),
                        )])),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .collect(),
        )
    };
    NetworkPolicyIngressRule {
        from,
        ports: Some(vec![NetworkPolicyPort {
            port: Some(IntOrString::Int(OPS_PORT)),
            protocol: Some("TCP".to_string()),
            ..Default::default()
        }]),
    }
}

/// `NetworkPolicy` : cible le Pod de cette Sandbox, autorise l'ingress
/// uniquement depuis (1) les pods du même namespace portant
/// `vanyline.solidite.fr/owner: <owner_name>` (même Owner — code-server,
/// autres sandboxes du même utilisateur), (2) le(s) pod(s) `app` portant
/// `APP_LABEL` (minage du ticket `POST /ws/ticket` — matchExpressions
/// `Exists` sur la clé, valeur inconnue ici), (3) si
/// `application.spec.ingress_controller` est `Some`, le(s) pod(s) du
/// controller d'Ingress dans le namespace donné (trafic navigateur transitant
/// par l'Ingress — peer `namespace_selector` + `pod_selector`).
#[allow(clippy::expect_used)] // garanti par #[derive(CustomResource)] : apiVersion/kind toujours renseignes
pub fn build_sandbox_netpol(
    sandbox: &Sandbox,
    owner_name: &str,
    application: Option<&Application>,
    app_namespace: &str,
    ops_allowed_namespaces: &[String],
) -> NetworkPolicy {
    let mut pod_selector_labels = BTreeMap::new();
    pod_selector_labels.insert(
        "vanyline.solidite.fr/sandbox".to_string(),
        sandbox.name_any(),
    );

    // from : peer 1 = même Owner (inchangé), peer 2 = pod(s) app (toujours
    // posé), peer 3 = ingress controller (si application.spec.ingress_controller Some)
    let mut owner_peer_labels = BTreeMap::new();
    owner_peer_labels.insert(
        "vanyline.solidite.fr/owner".to_string(),
        owner_name.to_string(),
    );
    let mut from = vec![
        NetworkPolicyPeer {
            pod_selector: Some(LabelSelector {
                match_labels: Some(owner_peer_labels),
                ..Default::default()
            }),
            ..Default::default()
        },
        // Peer app : le pod `app` vit dans le namespace d'application, pas dans
        // celui de l'Owner — le namespaceSelector est sur le MÊME objet peer
        // (sinon AND implicite impossible : le peer ne viserait que le namespace
        // de l'Owner). Cf. sandbox.sdd, Scenario netpol_ingress_cible_owner_app_et_port_mcp.
        NetworkPolicyPeer {
            namespace_selector: Some(LabelSelector {
                match_labels: Some(BTreeMap::from([(
                    "kubernetes.io/metadata.name".to_string(),
                    app_namespace.to_string(),
                )])),
                ..Default::default()
            }),
            pod_selector: Some(LabelSelector {
                match_labels: None,
                match_expressions: Some(vec![LabelSelectorRequirement {
                    key: APP_LABEL.to_string(),
                    operator: "Exists".to_string(),
                    values: None,
                }]),
            }),
            ..Default::default()
        },
    ];
    if let Some(ic) = application.and_then(|a| a.spec.ingress_controller.as_ref()) {
        from.push(NetworkPolicyPeer {
            namespace_selector: Some(LabelSelector {
                match_labels: Some(BTreeMap::from([(
                    "kubernetes.io/metadata.name".to_string(),
                    ic.namespace.clone(),
                )])),
                ..Default::default()
            }),
            pod_selector: Some(LabelSelector {
                match_labels: Some(ic.pod_labels.clone()),
                ..Default::default()
            }),
            ..Default::default()
        });
    }

    NetworkPolicy {
        metadata: k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta {
            name: Some(netpol_name(&sandbox.name_any())),
            namespace: sandbox.namespace(),
            owner_references: Some(vec![
                sandbox
                    .controller_owner_ref(&())
                    .expect("Sandbox a apiVersion/kind"),
            ]),
            ..Default::default()
        },
        spec: Some(NetworkPolicySpec {
            pod_selector: Some(LabelSelector {
                match_labels: Some(pod_selector_labels),
                ..Default::default()
            }),
            policy_types: Some(vec!["Ingress".to_string()]),
            ingress: Some(vec![
                NetworkPolicyIngressRule {
                    from: Some(from),
                    ports: Some(vec![NetworkPolicyPort {
                        port: Some(IntOrString::Int(MCP_PORT)),
                        protocol: Some("TCP".to_string()),
                        ..Default::default()
                    }]),
                },
                // Port d'exploitation : seule règle qui l'ouvre (sondes kubelet).
                // Sans `from` par défaut ; restreinte aux namespaces configurés sinon.
                ops_ingress_rule(ops_allowed_namespaces),
            ]),
            ..Default::default()
        }),
    }
}

/// Construit la `NetworkPolicy` egress d'une Sandbox à partir de l'union des
/// règles `owner_egress` + `project_egress` + `sandbox.spec.egress` (dans
/// cet ordre). `None` si les trois sont vides — pas de netpol egress
/// produite (l'egress du pod reste libre, cf. design section 2), y compris
/// quand `restate` est `Some` : une netpol posée avec la seule règle Restate
/// fermerait tout le reste de l'egress ; egress libre ⇒ Restate déjà
/// joignable. Sinon, une règle par `EgressRule` de l'union, plus toujours
/// `dns_egress_rule()` en tête, et — quand `restate` est `Some((application,
/// namespace d'application))` — la règle `restate_egress_rule` en position
/// terminale, autorisant le seul Service Restate. `ownerReference` vers la
/// Sandbox (GC en cascade), même `pod_selector` ciblant
/// `vanyline.solidite.fr/sandbox` que la netpol ingress
/// (`build_sandbox_netpol`).
#[allow(clippy::expect_used)] // garanti par #[derive(CustomResource)] : apiVersion/kind toujours renseignes
pub fn build_sandbox_egress_netpol(
    sandbox: &Sandbox,
    owner_egress: &[EgressRule],
    project_egress: &[EgressRule],
    restate: Option<(&str, &str)>,
) -> Option<NetworkPolicy> {
    let all_rules: Vec<&EgressRule> = owner_egress
        .iter()
        .chain(project_egress.iter())
        .chain(sandbox.spec.egress.iter())
        .collect();

    if all_rules.is_empty() {
        return None;
    }

    let mut egress_rules = vec![dns_egress_rule()];
    egress_rules.extend(all_rules.iter().map(|rule| NetworkPolicyEgressRule {
        to: Some(vec![egress_rule_to_peer(rule)]),
        ports: egress_ports_to_netpol_ports(&rule.ports),
    }));
    if let Some((application_name, app_namespace)) = restate {
        egress_rules.push(restate_egress_rule(application_name, app_namespace));
    }

    let mut pod_selector_labels = BTreeMap::new();
    pod_selector_labels.insert(
        "vanyline.solidite.fr/sandbox".to_string(),
        sandbox.name_any(),
    );

    Some(NetworkPolicy {
        metadata: k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta {
            name: Some(netpol_egress_name(&sandbox.name_any())),
            namespace: sandbox.namespace(),
            owner_references: Some(vec![
                sandbox
                    .controller_owner_ref(&())
                    .expect("Sandbox a apiVersion/kind"),
            ]),
            ..Default::default()
        },
        spec: Some(NetworkPolicySpec {
            pod_selector: Some(LabelSelector {
                match_labels: Some(pod_selector_labels),
                ..Default::default()
            }),
            policy_types: Some(vec!["Egress".to_string()]),
            egress: Some(egress_rules),
            ..Default::default()
        }),
    })
}

/// Status attendu : `service`, condition `Ready` reflétant `phase == "Running"`, puis condition
/// `RestartPending` (sandbox.sdd, Must « Détecter la dérive de spec ») : `True`/`SpecDrift` quand
/// `pod` existe et que son annotation d'empreinte diffère de `spec_hash(spec)` ou est absente ;
/// `False`/`UpToDate` sinon. `pod` = Pod existant de la sandbox, `None` s'il est absent ou supprimé
/// (suspension). La phase ne dépend jamais de `RestartPending`.
pub fn compute_status(sandbox: &Sandbox, phase: &str, pod: Option<&Pod>) -> SandboxStatus {
    let (status, reason) = match phase {
        "Running" => ("True", "PodRunning"),
        "Suspended" => ("False", "Suspended"),
        _ => ("False", "NotRunning"),
    };
    let current = spec_hash(&sandbox.spec);
    let drift = pod.is_some_and(|p| {
        p.metadata
            .annotations
            .as_ref()
            .and_then(|a| a.get(SPEC_HASH_ANNOTATION))
            != Some(&current)
    });
    let (restart_status, restart_reason, restart_message) = if drift {
        (
            "True",
            "SpecDrift",
            "spec modifiée depuis le démarrage du Pod",
        )
    } else {
        ("False", "UpToDate", "pod à jour avec la spec courante")
    };
    SandboxStatus {
        phase: Some(phase.to_string()),
        service: Some(service_name(&sandbox.name_any())),
        conditions: vec![
            Condition {
                type_: "Ready".to_string(),
                status: status.to_string(),
                reason: reason.to_string(),
                message: format!("phase={phase}"),
                last_transition_time: k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
                    k8s_openapi::jiff::Timestamp::now(),
                ),
                observed_generation: sandbox.meta().generation,
            },
            Condition {
                type_: "RestartPending".to_string(),
                status: restart_status.to_string(),
                reason: restart_reason.to_string(),
                message: restart_message.to_string(),
                last_transition_time: k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
                    k8s_openapi::jiff::Timestamp::now(),
                ),
                observed_generation: sandbox.meta().generation,
            },
        ],
    }
}

async fn fetch_project(
    sandbox: &Sandbox,
    ctx: &Context,
    ns: &str,
) -> Result<Project, ControllerError> {
    let projects: Api<Project> = Api::namespaced(ctx.client.clone(), ns);
    Ok(projects.get(&sandbox.spec.project).await?)
}

async fn fetch_owner(project: &Project, ctx: &Context, ns: &str) -> Result<Owner, ControllerError> {
    // L'Owner vit dans le namespace d'application (UN OWNER = UN NAMESPACE,
    // `namespace.sdd`) : le namespace de la Sandbox (et de son Project) est
    // celui de l'Owner, on résout le namespace d'application par le label du
    // Namespace.
    let app_ns = namespace::app_namespace_of(&ctx.client, ns).await?;
    let owners: Api<Owner> = Api::namespaced(ctx.client.clone(), &app_ns);
    Ok(owners.get(&project.spec.owner).await?)
}

async fn fetch_application(
    owner: &Owner,
    ctx: &Context,
    ns: &str,
) -> Result<Option<Application>, ControllerError> {
    let Some(name) = owner.spec.application_ref.as_deref() else {
        return Ok(None);
    };
    // L'Application vit aussi dans le namespace d'application, résolu par le
    // label du Namespace de la Sandbox.
    let app_ns = namespace::app_namespace_of(&ctx.client, ns).await?;
    let applications: Api<Application> = Api::namespaced(ctx.client.clone(), &app_ns);
    Ok(Some(applications.get(name).await?))
}

// tooling.sdd D4 — sandbox.sdd §"Gate d'@apply" et règles de réconciliation :
// @apply déroule séquentiellement le gate cloned, le Job checkout, la suspension,
// le Pod, le Service, la netpol egress et l'Ingress (miroir application_ref) —
// chaque bloc est un Scenario de la spec ; la scinder diluerait l'ordre contracté
// (status figé en dernier, server-side apply).
#[allow(clippy::too_many_lines)]
async fn apply(sandbox: &Sandbox, ctx: &Context, ns: &str) -> Result<Action, ControllerError> {
    // Sans issuer, aucune ressource n'est créée (sandbox_non_reconciliable_sans_issuer).
    let token_issuer = require_token_issuer(ctx.token_issuer.as_deref())?.to_string();
    let project = fetch_project(sandbox, ctx, ns).await?;
    if !project.status.as_ref().is_some_and(|s| s.cloned) {
        return Err(ControllerError::ProjectNotReady {
            project: sandbox.spec.project.clone(),
            sandbox: sandbox.name_any(),
        });
    }
    let owner = fetch_owner(&project, ctx, ns).await?;
    let owner_pvc_name = owner
        .status
        .as_ref()
        .and_then(|s| s.pvc_name.clone())
        .ok_or_else(|| ControllerError::OwnerNotReady {
            owner: project.spec.owner.clone(),
            project: sandbox.spec.project.clone(),
        })?;
    let owner_service_account = owner
        .status
        .as_ref()
        .and_then(|s| s.service_account.clone())
        .ok_or_else(|| ControllerError::OwnerNotReady {
            owner: project.spec.owner.clone(),
            project: sandbox.spec.project.clone(),
        })?;

    let job_ctx = ProjectJobContext {
        sandbox_image: ctx.default_image.clone(),
        owner_pvc_name: owner_pvc_name.clone(),
    };

    let jobs: Api<Job> = Api::namespaced(ctx.client.clone(), ns);
    let checked_out = if let Some(job) = jobs
        .get_opt(&checkout_job_name(&sandbox.name_any()))
        .await?
    {
        job.status.and_then(|s| s.succeeded).unwrap_or(0) > 0
    } else {
        let job = build_checkout_job(sandbox, &project, &job_ctx);
        jobs.create(&PostParams::default(), &job).await?;
        false
    };

    // S6b/S6c — URL interne du Service Restate pour le Pod et la netpol egress
    // (sandbox.sdd « UN OWNER = UN NAMESPACE ») : résolue par l'appelant, les
    // builders restent purs. L'Application (et son `spec.restate`, champ livré
    // par la tâche S6c de /crds/src/lib.sdd) vit dans le namespace
    // d'application, résolu cross-namespace par le label du Namespace — motif
    // `fetch_application` / Ingress.
    let restate: Option<(String, String)> = match owner.spec.application_ref.as_deref() {
        Some(name) => {
            let app_ns = namespace::app_namespace_of(&ctx.client, ns).await?;
            let apps: Api<Application> = Api::namespaced(ctx.client.clone(), &app_ns);
            apps.get(name)
                .await?
                .spec
                .restate
                .as_ref()
                .map(|_| (name.to_string(), app_ns))
        }
        None => None,
    };
    let restate_url = restate
        .as_ref()
        .map(|(app, app_ns)| restate_ingress_url(app, app_ns));

    let pp = PatchParams::apply(owner::FIELD_MANAGER).force();
    let pods: Api<k8s_openapi::api::core::v1::Pod> = Api::namespaced(ctx.client.clone(), ns);
    // Pod existant, lu une fois : phase et condition `RestartPending` (sandbox.sdd, « Détecter la dérive de spec »).
    let existing_pod = pods.get_opt(&pod_name(&sandbox.name_any())).await?;
    let phase = if sandbox.spec.suspended {
        if existing_pod.is_some() {
            pods.delete(&pod_name(&sandbox.name_any()), &DeleteParams::default())
                .await?;
        }
        "Suspended".to_string()
    } else if !checked_out {
        "Provisioning".to_string()
    } else {
        let pod_ctx = SandboxPodContext {
            owner_name: project.spec.owner.clone(),
            owner_pvc_name,
            owner_service_account,
            token_issuer: token_issuer.clone(),
            default_image: ctx.default_image.clone(),
            toolchain_image_rust: ctx.toolchain_image_rust.clone(),
            toolchain_image_node: ctx.toolchain_image_node.clone(),
            toolchain_image_docker: ctx.toolchain_image_docker.clone(),
            toolchain_image_python: ctx.toolchain_image_python.clone(),
            lsp_image_rust: ctx.lsp_image_rust.clone(),
            lsp_image_node: ctx.lsp_image_node.clone(),
            lsp_image_docker: ctx.lsp_image_docker.clone(),
            lsp_image_python: ctx.lsp_image_python.clone(),
            vscode_image: ctx.vscode_image.clone(),
        };
        if let Some(pod) = &existing_pod {
            match pod.status.as_ref().and_then(|s| s.phase.as_deref()) {
                Some("Running") => "Running".to_string(),
                Some("Failed") => "Failed".to_string(),
                _ => "Provisioning".to_string(),
            }
        } else {
            let pod = build_sandbox_pod(sandbox, &project, &pod_ctx, restate_url.as_deref());
            pods.create(&PostParams::default(), &pod).await?;
            "Provisioning".to_string()
        }
    };

    let app_opt = fetch_application(&owner, ctx, ns).await?;

    let services: Api<Service> = Api::namespaced(ctx.client.clone(), ns);
    let service = build_sandbox_service(sandbox);
    services
        .patch(
            &service_name(&sandbox.name_any()),
            &pp,
            &Patch::Apply(&service),
        )
        .await?;

    let netpols: Api<NetworkPolicy> = Api::namespaced(ctx.client.clone(), ns);
    let app_ns = namespace::app_namespace_of(&ctx.client, ns).await?;
    let netpol = build_sandbox_netpol(
        sandbox,
        &project.spec.owner,
        app_opt.as_ref(),
        &app_ns,
        &ctx.ops_allowed_namespaces,
    );
    netpols
        .patch(
            &netpol_name(&sandbox.name_any()),
            &pp,
            &Patch::Apply(&netpol),
        )
        .await?;

    if let Some(egress_netpol) = build_sandbox_egress_netpol(
        sandbox,
        &owner.spec.egress,
        &project.spec.egress,
        restate
            .as_ref()
            .map(|(app, app_ns)| (app.as_str(), app_ns.as_str())),
    ) {
        netpols
            .patch(
                &netpol_egress_name(&sandbox.name_any()),
                &pp,
                &Patch::Apply(&egress_netpol),
            )
            .await?;
    } else {
        let name = netpol_egress_name(&sandbox.name_any());
        if netpols.get_opt(&name).await?.is_some() {
            netpols.delete(&name, &DeleteParams::default()).await?;
        }
    }

    let ingresses: Api<Ingress> = Api::namespaced(ctx.client.clone(), ns);
    if let Some(application) = app_opt {
        let ingress = build_sandbox_ingress(sandbox, &application);
        ingresses
            .patch(
                &ingress_name(&sandbox.name_any()),
                &pp,
                &Patch::Apply(&ingress),
            )
            .await?;
    } else {
        // `application_ref` absent ou retiré après coup : pas d'Ingress à
        // maintenir. Miroir du traitement de la netpol egress ci-dessus —
        // sans ce nettoyage, un Ingress déjà créé resterait orphelin
        // indéfiniment si l'Owner perd son `application_ref`.
        let name = ingress_name(&sandbox.name_any());
        if ingresses.get_opt(&name).await?.is_some() {
            ingresses.delete(&name, &DeleteParams::default()).await?;
        }
    }

    let sandboxes: Api<Sandbox> = Api::namespaced(ctx.client.clone(), ns);
    // Suspendu : le Pod vient d'être supprimé, il ne porte plus d'empreinte à comparer.
    let status_pod = if sandbox.spec.suspended {
        None
    } else {
        existing_pod.as_ref()
    };
    let status = compute_status(sandbox, &phase, status_pod);
    let patch = serde_json::json!({ "status": status });
    sandboxes
        .patch_status(
            &sandbox.name_any(),
            &PatchParams::default(),
            &Patch::Merge(&patch),
        )
        .await?;

    Ok(Action::requeue(Duration::from_secs(
        if phase == "Running" || phase == "Suspended" {
            300
        } else {
            15
        },
    )))
}

async fn cleanup(sandbox: &Sandbox, ctx: &Context, ns: &str) -> Result<Action, ControllerError> {
    let Ok(project) = fetch_project(sandbox, ctx, ns).await else {
        tracing::warn!(
            sandbox = %sandbox.name_any(),
            "project introuvable pendant le cleanup — retrait de worktree ignoré (best-effort v1)"
        );
        return Ok(Action::await_change());
    };
    let owner_pvc_name = match fetch_owner(&project, ctx, ns).await {
        Ok(o) => o.status.and_then(|s| s.pvc_name),
        Err(_) => None,
    };
    let Some(owner_pvc_name) = owner_pvc_name else {
        tracing::warn!(
            sandbox = %sandbox.name_any(),
            "owner introuvable pendant le cleanup — retrait de worktree ignoré (best-effort v1)"
        );
        return Ok(Action::await_change());
    };

    let job_ctx = ProjectJobContext {
        sandbox_image: ctx.default_image.clone(),
        owner_pvc_name,
    };
    let jobs: Api<Job> = Api::namespaced(ctx.client.clone(), ns);
    let name = worktree_remove_job_name(&sandbox.name_any());
    let job = jobs.get_opt(&name).await?;
    match job {
        Some(job) if job.status.clone().and_then(|s| s.succeeded).unwrap_or(0) > 0 => {
            Ok(Action::await_change())
        }
        Some(_) | None => {
            jobs.create(
                &PostParams::default(),
                &build_worktree_remove_job(sandbox, &project, &job_ctx),
            )
            .await?;
            Err(ControllerError::WorktreeRemovalPending {
                sandbox: sandbox.name_any(),
            })
        }
    }
}

pub async fn reconcile(
    sandbox: Arc<Sandbox>,
    ctx: Arc<Context>,
) -> Result<Action, ControllerError> {
    // Namespace requis avant toute construction (VNL-CTL-012, sans repli « default »).
    let ns = require_namespace(&sandbox)?;
    let api: Api<Sandbox> = Api::namespaced(ctx.client.clone(), &ns);
    finalizer(&api, FINALIZER, sandbox, |event| async {
        match event {
            Event::Apply(s) => apply(&s, &ctx, &ns).await,
            Event::Cleanup(s) => cleanup(&s, &ctx, &ns).await,
        }
    })
    .await
    .map_err(|e| ControllerError::Finalizer(e.to_string()))
}

pub fn error_policy(_sandbox: Arc<Sandbox>, error: &ControllerError, _ctx: Arc<Context>) -> Action {
    match error {
        ControllerError::WorktreeRemovalPending { .. } => {
            tracing::info!(%error, "worktree removal pending, requeue in 10s");
            Action::requeue(Duration::from_secs(10))
        }
        ControllerError::ProjectNotReady { .. } => {
            tracing::info!(%error, "project not cloned yet, requeue in 15s");
            Action::requeue(Duration::from_secs(15))
        }
        _ => {
            tracing::warn!(%error, "sandbox reconcile error, requeue in 30s");
            Action::requeue(Duration::from_secs(30))
        }
    }
}

pub fn build_controller(client: Client) -> Controller<Sandbox> {
    let sandboxes: Api<Sandbox> = Api::all(client);
    Controller::new(sandboxes, kube::runtime::watcher::Config::default())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use vanyline_crds::{
        ApplicationSpec, IngressControllerRef, ProjectSpec, ProjectStatus, SandboxSpec,
    };

    fn make_ctx() -> SandboxPodContext {
        SandboxPodContext {
            owner_name: "alice".to_string(),
            owner_pvc_name: "owner-alice-home".to_string(),
            owner_service_account: "owner-alice".to_string(),
            token_issuer: "https://k8s.example".to_string(),
            default_image: "registry.example/vanyline-sandbox:latest".to_string(),
            toolchain_image_rust: "docker.io/library/rust:slim-trixie".to_string(),
            toolchain_image_node: "docker.io/library/node:trixie-slim".to_string(),
            toolchain_image_docker: "IMG-DOCKER".to_string(),
            toolchain_image_python: "IMG-PYTHON".to_string(),
            lsp_image_rust: "docker.io/library/rust:slim-trixie".to_string(),
            lsp_image_node: "docker.io/library/node:trixie-slim".to_string(),
            lsp_image_docker: "IMG-DOCKER-LSP".to_string(),
            lsp_image_python: "IMG-PYTHON-LSP".to_string(),
            vscode_image: VSCODE_IMAGE_TEST.to_string(),
        }
    }

    fn make_sandbox(name: &str, toolchains: Vec<Toolchain>, image: Option<String>) -> Sandbox {
        let mut sandbox = Sandbox::new(
            name,
            SandboxSpec {
                project: "demo".to_string(),
                branch: "main".to_string(),
                toolchains,
                image,
                resources: None,
                egress: Vec::new(),
                suspended: false,
                vscode: false,
            },
        );
        sandbox.meta_mut().namespace = Some("ns".into());
        sandbox.meta_mut().uid = Some(format!("test-uid-{name}"));
        sandbox
    }

    fn make_rust_tc(env: std::collections::BTreeMap<String, String>) -> Toolchain {
        Toolchain {
            name: "rust".to_string(),
            image: "rust:slim-trixie".to_string(),
            env,
            lsp: None,
        }
    }

    fn make_node_tc(env: std::collections::BTreeMap<String, String>) -> Toolchain {
        Toolchain {
            name: "node".to_string(),
            image: "node:trixie-slim".to_string(),
            env,
            lsp: None,
        }
    }

    fn make_docker_tc(env: std::collections::BTreeMap<String, String>) -> Toolchain {
        Toolchain {
            name: "docker".to_string(),
            image: "toolchains-docker:test".to_string(),
            env,
            lsp: None,
        }
    }

    fn make_project(caches: Option<Vec<String>>) -> Project {
        let mut project = Project::new(
            "demo",
            ProjectSpec {
                owner: "alice".to_string(),
                repo_url: "https://github.com/owner/repo".to_string(),
                default_branch: None,
                storage_size: None,
                storage_class: None,
                storage_access_mode: None,
                git_secret: None,
                caches,
                fetch_interval: None,
                egress: Vec::new(),
            },
        );
        project.meta_mut().namespace = Some("ns".into());
        project
    }

    fn make_job_ctx() -> ProjectJobContext {
        ProjectJobContext {
            sandbox_image: "registry.example/vanyline-sandbox:latest".to_string(),
            owner_pvc_name: "owner-alice-home".to_string(),
        }
    }

    fn make_project_with_languages(languages: &[&str]) -> Project {
        let mut project = make_project(None);
        project.status = Some(ProjectStatus {
            languages: languages
                .iter()
                .map(std::string::ToString::to_string)
                .collect(),
            ..Default::default()
        });
        project
    }

    // ===== aggregate_toolchain_env =====

    #[test]
    fn rust_preset() {
        let toolchain = make_rust_tc(BTreeMap::default());
        let env = aggregate_toolchain_env(&[toolchain]);

        // PATH must contain resolved paths
        let path = env
            .iter()
            .find(|e| e.name == "PATH")
            .expect("must have PATH");
        let path_val = path.value.as_ref().expect("PATH must have value");
        assert!(path_val.contains("/toolchains/rust/usr/local/cargo/bin"));
        assert!(path_val.contains("/toolchains/rust/usr/bin"));
        assert!(path_val.ends_with(BASE_PATH));

        // LD_LIBRARY_PATH
        let ld = env
            .iter()
            .find(|e| e.name == "LD_LIBRARY_PATH")
            .expect("must have LD_LIBRARY_PATH");
        let ld_val = ld.value.as_ref().expect("LD_LIBRARY_PATH must have value");
        assert!(ld_val.contains("/toolchains/rust/usr/lib/x86_64-linux-gnu"));
        assert!(ld_val.contains("/toolchains/rust/usr/lib/aarch64-linux-gnu"));

        // RUSTUP_HOME
        let rustup = env
            .iter()
            .find(|e| e.name == "RUSTUP_HOME")
            .expect("must have RUSTUP_HOME");
        let rustup_val = rustup.value.as_ref().expect("RUSTUP_HOME must have value");
        assert_eq!(rustup_val, "/toolchains/rust/usr/local/rustup");
    }

    #[test]
    fn node_preset() {
        let toolchain = make_node_tc(BTreeMap::default());
        let env = aggregate_toolchain_env(&[toolchain]);

        let path = env
            .iter()
            .find(|e| e.name == "PATH")
            .expect("must have PATH");
        let path_val = path.value.as_ref().expect("PATH must have value");
        assert!(path_val.contains("/toolchains/node/usr/local/bin"));

        let ld = env
            .iter()
            .find(|e| e.name == "LD_LIBRARY_PATH")
            .expect("must have LD_LIBRARY_PATH");
        let ld_val = ld.value.as_ref().expect("LD_LIBRARY_PATH must have value");
        assert!(ld_val.contains("/toolchains/node/usr/lib/x86_64-linux-gnu"));
        assert!(ld_val.contains("/toolchains/node/usr/lib/aarch64-linux-gnu"));

        // No RUSTUP_HOME for node
        assert!(!env.iter().any(|e| e.name == "RUSTUP_HOME"));
    }

    #[test]
    fn multiple_toolchains_order_preserved() {
        let rust = make_rust_tc(BTreeMap::default());
        let node = make_node_tc(BTreeMap::default());
        let env = aggregate_toolchain_env(&[rust, node]);

        let path = env
            .iter()
            .find(|e| e.name == "PATH")
            .expect("must have PATH");
        let path_val = path.value.as_ref().expect("PATH must have value");
        // rust first, then node, then BASE_PATH
        let rust_bin = "/toolchains/rust/usr/local/cargo/bin";
        let rust_bin2 = "/toolchains/rust/usr/bin";
        let node_bin = "/toolchains/node/usr/local/bin";
        // rust paths must appear before node path
        assert!(path_val.find(rust_bin) < path_val.find(node_bin));
        assert!(path_val.find(rust_bin2) < path_val.find(node_bin));
        assert!(path_val.ends_with(BASE_PATH));

        let ld = env
            .iter()
            .find(|e| e.name == "LD_LIBRARY_PATH")
            .expect("must have LD_LIBRARY_PATH");
        let ld_val = ld.value.as_ref().expect("LD_LIBRARY_PATH must have value");
        assert!(ld_val.find("/toolchains/rust") < ld_val.find("/toolchains/node"));
    }

    #[test]
    fn toolchain_preset_docker_standard_only() {
        // Preset docker (feature docker-lsp) : PATH + LD_LIBRARY_PATH standard
        // des images à runtime (l'image est bâtie sur node:trixie-slim,
        // docker-langserver s'exécute sur le runtime node du volume) — aucune
        // env « particulière » type RUSTUP_HOME (décision design).
        let toolchain = make_docker_tc(BTreeMap::default());
        let env = resolve_toolchain_env(&toolchain);
        assert_eq!(
            env.get("PATH").expect("must have PATH"),
            "/toolchains/docker/usr/local/bin"
        );
        assert_eq!(
            env.get("LD_LIBRARY_PATH")
                .expect("must have LD_LIBRARY_PATH"),
            "/toolchains/docker/usr/lib/x86_64-linux-gnu:/toolchains/docker/usr/lib/aarch64-linux-gnu:/toolchains/docker/usr/local/lib"
        );
        // Aucune autre clé (pas d'env spécifique).
        assert_eq!(env.len(), 2);

        // Agrégat rust+node+docker : PATH concaténé dans l'ordre figé de
        // `effective_toolchains`, docker en dernier avant BASE_PATH.
        let env = aggregate_toolchain_env(&[
            make_rust_tc(BTreeMap::default()),
            make_node_tc(BTreeMap::default()),
            toolchain,
        ]);
        let path = env
            .iter()
            .find(|e| e.name == "PATH")
            .expect("must have PATH");
        let path_val = path.value.as_ref().expect("PATH must have value");
        let node_bin = "/toolchains/node/usr/local/bin";
        let docker_bin = "/toolchains/docker/usr/local/bin";
        assert!(path_val.find(node_bin) < path_val.find(docker_bin));
        assert!(path_val.ends_with(BASE_PATH));

        let ld = env
            .iter()
            .find(|e| e.name == "LD_LIBRARY_PATH")
            .expect("must have LD_LIBRARY_PATH");
        let ld_val = ld.value.as_ref().expect("LD_LIBRARY_PATH must have value");
        assert!(ld_val.find("/toolchains/node") < ld_val.find("/toolchains/docker"));
    }

    #[test]
    fn explicit_env_overrides_preset() {
        let mut env = BTreeMap::new();
        env.insert("PATH".to_string(), "{root}/bin".to_string());
        let toolchain = Toolchain {
            name: "custom".to_string(),
            image: "x".to_string(),
            env,
            lsp: None,
        };
        let env_result = aggregate_toolchain_env(&[toolchain]);

        let path = env_result
            .iter()
            .find(|e| e.name == "PATH")
            .expect("must have PATH");
        let path_val = path.value.as_ref().expect("PATH must have value");
        assert!(path_val.contains("/toolchains/custom/bin"));
        assert!(path_val.ends_with(BASE_PATH));

        // No LD_LIBRARY_PATH because custom has none
        assert!(!env_result.iter().any(|e| e.name == "LD_LIBRARY_PATH"));
    }

    #[test]
    fn unknown_toolchain_no_preset_no_env() {
        let toolchain = Toolchain {
            name: "unknown".to_string(),
            image: "x".to_string(),
            env: BTreeMap::default(),
            lsp: None,
        };
        let env_result = aggregate_toolchain_env(&[toolchain]);

        // PATH == BASE_PATH exactly (no segments added)
        let path = env_result
            .iter()
            .find(|e| e.name == "PATH")
            .expect("must have PATH");
        let path_val = path.value.as_ref().expect("PATH must have value");
        assert_eq!(path_val, BASE_PATH);

        // No LD_LIBRARY_PATH
        assert!(!env_result.iter().any(|e| e.name == "LD_LIBRARY_PATH"));
    }

    // ===== effective_toolchains =====

    #[test]
    fn effective_toolchains_explicit_spec_priority() {
        let rust = make_rust_tc(BTreeMap::default());
        let sandbox = make_sandbox("sb", vec![rust], None);
        let project = make_project_with_languages(&["rust"]);
        let ctx = make_ctx();

        let result = effective_toolchains(&sandbox, &project, &ctx);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].name, "rust");
        assert_eq!(result[0].image, "rust:slim-trixie");
        assert!(result[0].env.is_empty());
    }

    #[test]
    fn effective_toolchains_derives_rust() {
        let sandbox = make_sandbox("sb", vec![], None);
        let project = make_project_with_languages(&["rust"]);
        let ctx = make_ctx();

        let result = effective_toolchains(&sandbox, &project, &ctx);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].name, "rust");
        assert_eq!(result[0].image, ctx.toolchain_image_rust);
        assert!(result[0].env.is_empty());
    }

    #[test]
    fn effective_toolchains_derives_js_ts() {
        let sandbox = make_sandbox("sb", vec![], None);
        let project = make_project_with_languages(&["js-ts"]);
        let ctx = make_ctx();

        let result = effective_toolchains(&sandbox, &project, &ctx);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].name, "node");
        assert_eq!(result[0].image, ctx.toolchain_image_node);
        assert!(result[0].env.is_empty());
    }

    #[test]
    fn effective_toolchains_derives_both() {
        let sandbox = make_sandbox("sb", vec![], None);
        let project = make_project_with_languages(&["rust", "js-ts"]);
        let ctx = make_ctx();

        let result = effective_toolchains(&sandbox, &project, &ctx);
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].name, "rust");
        assert_eq!(result[0].image, ctx.toolchain_image_rust);
        assert_eq!(result[1].name, "node");
        assert_eq!(result[1].image, ctx.toolchain_image_node);
    }

    #[test]
    fn effective_toolchains_empty_when_no_languages() {
        let sandbox = make_sandbox("sb", vec![], None);
        let project = make_project(None); // no status
        let ctx = make_ctx();

        let result = effective_toolchains(&sandbox, &project, &ctx);
        assert!(result.is_empty());
    }

    #[test]
    fn effective_toolchains_derives_node_from_vue_alone() {
        // Le marqueur `vue` implique `node` indépendamment de `js-ts` (invariant 5).
        let sandbox = make_sandbox("sb", vec![], None);
        let project = make_project_with_languages(&["vue"]);
        let ctx = make_ctx();

        let result = effective_toolchains(&sandbox, &project, &ctx);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].name, "node");
        assert_eq!(result[0].image, ctx.toolchain_image_node);
        assert!(result[0].env.is_empty());
    }

    #[test]
    fn effective_toolchains_vue_js_ts_no_duplicate() {
        let sandbox = make_sandbox("sb", vec![], None);
        let ctx = make_ctx();

        let result = effective_toolchains(
            &sandbox,
            &make_project_with_languages(&["js-ts", "vue"]),
            &ctx,
        );
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].name, "node");

        let result = effective_toolchains(
            &sandbox,
            &make_project_with_languages(&["rust", "vue"]),
            &ctx,
        );
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].name, "rust");
        assert_eq!(result[1].name, "node");
    }

    #[test]
    fn effective_toolchains_derives_dockerfile() {
        // Le marqueur `dockerfile` (détection tâche 01) implique le toolchain
        // `docker` (feature docker-lsp).
        let sandbox = make_sandbox("sb", vec![], None);
        let project = make_project_with_languages(&["dockerfile"]);
        let ctx = make_ctx();

        let result = effective_toolchains(&sandbox, &project, &ctx);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].name, "docker");
        assert_eq!(result[0].image, ctx.toolchain_image_docker);
        assert!(result[0].env.is_empty());
        assert!(result[0].lsp.is_none());
    }

    #[test]
    fn effective_toolchains_derives_docker_alone_after_rust_and_node() {
        // Ordre figé complet de la dérivation : rust, node, docker (push
        // séquentiel sur l'axe des `languages`, pas l'ordre des marqueurs).
        let sandbox = make_sandbox("sb", vec![], None);
        let project = make_project_with_languages(&["rust", "vue", "dockerfile"]);
        let ctx = make_ctx();

        let result = effective_toolchains(&sandbox, &project, &ctx);
        let names: Vec<_> = result.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["rust", "node", "docker"]);
        assert_eq!(result[0].image, ctx.toolchain_image_rust);
        assert_eq!(result[1].image, ctx.toolchain_image_node);
        assert_eq!(result[2].image, ctx.toolchain_image_docker);
    }

    #[test]
    fn build_sandbox_pod_derived_toolchain_volumes() {
        let sandbox = make_sandbox("sb", vec![], None);
        let project = make_project_with_languages(&["rust"]);
        let ctx = make_ctx();

        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);

        let volumes = pod
            .spec
            .as_ref()
            .unwrap()
            .volumes
            .as_ref()
            .expect("should have volumes");

        let names: Vec<_> = volumes.iter().map(|v| v.name.as_str()).collect();
        assert!(names.contains(&"toolchain-rust"));

        let rust_vol = volumes
            .iter()
            .find(|v| v.name == "toolchain-rust")
            .expect("should have toolchain-rust volume");
        let src = rust_vol
            .image
            .as_ref()
            .expect("toolchain-rust should have image source");
        assert_eq!(src.reference, Some(ctx.toolchain_image_rust.clone()));
        assert_eq!(src.pull_policy, Some("IfNotPresent".to_string()));

        // The PATH env must contain the rust preset path
        let container = pod.spec.as_ref().unwrap().containers[0].clone();
        let env = container.env.as_ref().expect("should have env");
        let path = env
            .iter()
            .find(|e| e.name == "PATH")
            .expect("must have PATH");
        let path_val = path.value.as_ref().expect("PATH must have value");
        assert!(path_val.contains("/toolchains/rust/usr/local/cargo/bin"));
    }

    // ===== build_sandbox_pod =====

    #[test]
    fn pod_name_and_namespace() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let project = make_project(None);
        let ctx = make_ctx();
        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);

        assert_eq!(pod.metadata.name, Some("sandbox-demo-branch".to_string()));
        assert_eq!(pod.metadata.namespace, Some("ns".to_string()));
    }

    #[test]
    fn pod_runs_as_non_root() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let project = make_project(None);
        let ctx = make_ctx();
        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);

        let sc = pod
            .spec
            .as_ref()
            .unwrap()
            .security_context
            .as_ref()
            .unwrap();
        assert_eq!(sc.run_as_user, Some(project::SANDBOX_UID));
        assert_eq!(sc.run_as_group, Some(project::SANDBOX_UID));
        assert_eq!(sc.run_as_non_root, Some(true));
        assert_eq!(sc.fs_group, Some(project::SANDBOX_UID));
    }

    #[test]
    fn owner_reference_and_labels() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let project = make_project(None);
        let ctx = make_ctx();
        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);

        let refs = pod
            .metadata
            .owner_references
            .as_ref()
            .expect("should have ownerReferences");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].name, "demo-branch");
        assert_eq!(refs[0].kind, "Sandbox".to_string());

        let labels = pod.metadata.labels.as_ref().expect("should have labels");
        assert_eq!(
            labels.get("vanyline.solidite.fr/owner").map(String::as_str),
            Some("alice")
        );
        assert_eq!(
            labels
                .get("vanyline.solidite.fr/project")
                .map(String::as_str),
            Some("demo")
        );
        assert_eq!(
            labels
                .get("vanyline.solidite.fr/sandbox")
                .map(String::as_str),
            Some("demo-branch")
        );
    }

    #[test]
    fn service_account_from_context() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let project = make_project(None);
        let ctx = make_ctx();
        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);

        let spec = pod.spec.as_ref().expect("should have spec");
        assert_eq!(spec.service_account_name, Some("owner-alice".to_string()));
    }

    #[test]
    fn image_default_vs_spec() {
        // No image -> use default
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let project = make_project(None);
        let ctx = make_ctx();
        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);
        let container = pod.spec.as_ref().unwrap().containers[0].clone();
        assert_eq!(container.image, Some(ctx.default_image.clone()));

        // With image -> use spec
        let sandbox_with_image =
            make_sandbox("demo-branch", vec![], Some("custom:tag".to_string()));
        let pod2 = build_sandbox_pod(&sandbox_with_image, &project, &ctx, None);
        let container2 = pod2.spec.as_ref().unwrap().containers[0].clone();
        assert_eq!(container2.image, Some("custom:tag".to_string()));
    }

    /// Valeur d'une variable d'env du container, `None` si absente.
    fn env_of(container: &Container, key: &str) -> Option<String> {
        container
            .env
            .as_ref()?
            .iter()
            .find(|e| e.name == key)
            .and_then(|e| e.value.clone())
    }

    // Scenario: pod_sans_aucun_contournement_d_auth
    #[test]
    fn pod_sans_aucun_contournement_d_auth() {
        let project = make_project(None);
        let ctx = make_ctx();
        let app = make_application("main");
        // Deux Sandboxes : l'Owner de la première référence une Application (Ingress et
        // NetworkPolicy construits avec elle), celui de la seconde n'en référence aucune.
        for (name, application) in [("demo-branch", Some(&app)), ("autre-branche", None)] {
            let sandbox = make_sandbox(name, vec![], None);
            let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);
            let container = pod.spec.as_ref().unwrap().containers[0].clone();
            let args = container.args.clone().unwrap_or_default();
            assert!(
                !args.iter().any(|a| a.contains("auth")),
                "aucun drapeau d'authentification dans args : {args:?}"
            );
            assert!(container.command.is_none(), "jamais de command");
            assert_eq!(
                env_of(&container, "VNL_OWNER_SUBJECT"),
                Some("system:serviceaccount:ns:owner-alice".to_string())
            );
            assert_eq!(
                env_of(&container, "VNL_TOKEN_ISSUER"),
                Some("https://k8s.example".to_string())
            );

            // L'Application (quand elle existe) ne réintroduit aucun contournement d'auth :
            // aucune annotation d'Ingress ne porte de clé d'authentification.
            if let Some(app) = application {
                let ingress = build_sandbox_ingress(&sandbox, app);
                let annotations = ingress.metadata.annotations.clone().unwrap_or_default();
                assert!(
                    annotations
                        .keys()
                        .all(|k| !k.to_lowercase().contains("auth")),
                    "annotations d'Ingress sans contournement d'auth : {annotations:?}"
                );
            }
        }
    }

    // Scenario: pod_identite_de_l_owner_dans_l_env
    #[test]
    fn pod_identite_de_l_owner_dans_l_env() {
        let mut sandbox = make_sandbox("demo-branch", vec![], None);
        sandbox.meta_mut().namespace = Some("ns-1".into());
        let project = make_project(None);
        let ctx = make_ctx();
        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);
        let spec = pod.spec.as_ref().unwrap();
        let container = spec.containers[0].clone();
        assert_eq!(
            env_of(&container, "VNL_OWNER_SUBJECT"),
            Some("system:serviceaccount:ns-1:owner-alice".to_string())
        );
        assert_eq!(
            env_of(&container, "VNL_TOKEN_ISSUER"),
            Some("https://k8s.example".to_string())
        );
        assert_eq!(spec.service_account_name, Some("owner-alice".to_string()));
    }

    // Scenario: sandbox_sans_namespace_est_une_erreur
    #[test]
    fn sandbox_sans_namespace_est_une_erreur() {
        let mut sandbox = make_sandbox("demo-branch", vec![], None);
        sandbox.meta_mut().namespace = None;
        let err =
            require_namespace(&sandbox).expect_err("sans namespace ⇒ erreur, jamais de repli");
        assert!(
            matches!(&err, ControllerError::SandboxNamespaceMissing { sandbox } if sandbox == "demo-branch"),
            "variante SandboxNamespaceMissing attendue, reçu : {err:?}"
        );
        assert_eq!(
            err.to_string(),
            "VNL-CTL-012: sandbox 'demo-branch' has no namespace — cannot build the Owner identity"
        );

        // Le Pod construit sans namespace n'invente jamais un sujet d'Owner.
        let project = make_project(None);
        let pod = build_sandbox_pod(&sandbox, &project, &make_ctx(), None);
        let container = pod.spec.as_ref().unwrap().containers[0].clone();
        assert_eq!(
            env_of(&container, "VNL_OWNER_SUBJECT"),
            None,
            "aucun sujet inventé (ni « default », ni namespace vide)"
        );

        // Avec namespace : le namespace de la CR est retenu tel quel.
        sandbox.meta_mut().namespace = Some("ns-1".into());
        assert_eq!(require_namespace(&sandbox).ok(), Some("ns-1".to_string()));
    }

    // Scenario: sandbox_non_reconciliable_sans_issuer
    #[test]
    fn sandbox_non_reconciliable_sans_issuer() {
        let err = require_token_issuer(None).expect_err("sans issuer, pas de réconciliation");
        assert!(
            matches!(err, ControllerError::SandboxIssuerUnavailable { .. }),
            "erreur utilisateur dédiée attendue, reçu : {err}"
        );
        assert_eq!(
            require_token_issuer(Some("https://k8s.example")).ok(),
            Some("https://k8s.example")
        );
    }

    // Scenario: pod_ports_mcp_et_ops_et_sondes_sur_ops
    #[test]
    fn pod_ports_mcp_et_ops_et_sondes_sur_ops() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let project = make_project(None);
        let ctx = make_ctx();
        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);

        let container = pod.spec.as_ref().unwrap().containers[0].clone();

        // Ports : mcp et ops
        let ports = container.ports.as_ref().expect("should have ports");
        assert_eq!(ports.len(), 2);
        assert_eq!(ports[0].container_port, MCP_PORT);
        assert_eq!(ports[0].name, Some("mcp".to_string()));
        assert_eq!(ports[1].container_port, OPS_PORT);
        assert_eq!(ports[1].name, Some("ops".to_string()));

        // Probes readiness ET liveness : GET /health sur le port ops
        let rp = container
            .readiness_probe
            .as_ref()
            .expect("should have readiness probe");
        let lg = container
            .liveness_probe
            .as_ref()
            .expect("should have liveness probe");
        for probe in [rp, lg] {
            let http = probe.http_get.as_ref().unwrap();
            assert_eq!(http.path, Some("/health".to_string()));
            assert_eq!(http.port, IntOrString::Int(OPS_PORT));
            assert_eq!(probe.initial_delay_seconds, Some(5));
            assert_eq!(probe.period_seconds, Some(10));
        }
    }

    #[test]
    fn vnl_sandbox_root_env() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let project = make_project(None);
        let ctx = make_ctx();
        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);

        let container = pod.spec.as_ref().unwrap().containers[0].clone();
        let env = container.env.as_ref().expect("should have env");
        let vnl = env
            .iter()
            .find(|e| e.name == "VNL_SANDBOX_ROOT")
            .expect("should have VNL_SANDBOX_ROOT");
        let val = vnl
            .value
            .as_ref()
            .expect("VNL_SANDBOX_ROOT should have value");
        assert_eq!(val, &format!("{HOME_MOUNT_PATH}/workspace"));
    }

    /// Task sandbox.sdd « Passer la branche par défaut du Project au pod » :
    /// `default_branch = Some("develop")` ⇒ env `VNL_HEALTH_BASE_REF=develop`.
    #[test]
    fn vnl_health_base_ref_env_with_default_branch() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let mut project = make_project(None);
        project.spec.default_branch = Some("develop".to_string());
        let ctx = make_ctx();
        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);

        let container = pod.spec.as_ref().unwrap().containers[0].clone();
        let env = container.env.as_ref().expect("should have env");
        let vnl = env
            .iter()
            .find(|e| e.name == "VNL_HEALTH_BASE_REF")
            .expect("should have VNL_HEALTH_BASE_REF");
        let val = vnl
            .value
            .as_ref()
            .expect("VNL_HEALTH_BASE_REF should have value");
        assert_eq!(val, "develop");
    }

    /// Même task : `default_branch = None` ⇒ env absente (pas de valeur vide).
    #[test]
    fn vnl_health_base_ref_env_absent_without_default_branch() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let project = make_project(None);
        let ctx = make_ctx();
        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);

        let container = pod.spec.as_ref().unwrap().containers[0].clone();
        let env = container.env.as_ref().expect("should have env");
        assert!(
            !env.iter().any(|e| e.name == "VNL_HEALTH_BASE_REF"),
            "VNL_HEALTH_BASE_REF must be absent when default_branch is None"
        );
    }

    /// Même task : `default_branch = Some("")` ⇒ traité comme absent
    /// (même règle de vacuité que le `--default-branch` du Job checkout).
    #[test]
    fn vnl_health_base_ref_env_absent_when_default_branch_empty() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let mut project = make_project(None);
        project.spec.default_branch = Some(String::new());
        let ctx = make_ctx();
        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);

        let container = pod.spec.as_ref().unwrap().containers[0].clone();
        let env = container.env.as_ref().expect("should have env");
        assert!(
            !env.iter().any(|e| e.name == "VNL_HEALTH_BASE_REF"),
            "VNL_HEALTH_BASE_REF must be absent when default_branch is empty"
        );
    }

    // ===== VNL_RESTATE_INGRESS_URL (S6b) =====

    /// Forme de l'URL interne du Service Restate — `application.sdd` « Moteur de
    /// workflow » : Service `<application>-restate`, ingress 8080. FQDN avec
    /// namespace car le pod sandbox vit dans le namespace de l'Owner, pas dans
    /// celui de l'Application (précédent : `deploy/web/configmap.yaml`,
    /// `http://vanyline-restate.media-station.svc:8080`).
    #[test]
    fn restate_ingress_url_forme_service_interne() {
        assert_eq!(restate_service_name("main"), "main-restate");
        assert_eq!(
            restate_ingress_url("main", "vanyline-app"),
            "http://main-restate.vanyline-app.svc:8080"
        );
    }

    /// `Some(url)` ⇒ env `VNL_RESTATE_INGRESS_URL` posée APRÈS
    /// `VNL_HEALTH_BASE_REF` et AVANT les env de caches (ordre contracté de
    /// sandbox.sdd « Poser l'env du Pod dans cet ordre »).
    #[test]
    fn pod_env_restate_ingress_url_presente_apres_base_ref() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let mut project = make_project(None);
        project.spec.default_branch = Some("develop".to_string());
        let ctx = make_ctx();
        let pod = build_sandbox_pod(
            &sandbox,
            &project,
            &ctx,
            Some("http://main-restate.vanyline-app.svc:8080"),
        );

        let container = pod.spec.as_ref().unwrap().containers[0].clone();
        let env = container.env.as_ref().expect("should have env");
        let names: Vec<&str> = env.iter().map(|e| e.name.as_str()).collect();
        let pos_restate = names
            .iter()
            .position(|n| *n == "VNL_RESTATE_INGRESS_URL")
            .expect("should have VNL_RESTATE_INGRESS_URL");
        let pos_base = names
            .iter()
            .position(|n| *n == "VNL_HEALTH_BASE_REF")
            .expect("should have VNL_HEALTH_BASE_REF");
        let pos_cargo = names
            .iter()
            .position(|n| *n == "CARGO_HOME")
            .expect("should have CARGO_HOME (default caches)");
        assert!(
            pos_base < pos_restate && pos_restate < pos_cargo,
            "VNL_RESTATE_INGRESS_URL must sit between VNL_HEALTH_BASE_REF and caches: {names:?}"
        );
        assert_eq!(
            env[pos_restate]
                .value
                .as_ref()
                .expect("VNL_RESTATE_INGRESS_URL should have value"),
            "http://main-restate.vanyline-app.svc:8080"
        );
    }

    /// `None` (Owner sans Application, ou Application sans `spec.restate`) ⇒ env
    /// absente.
    #[test]
    fn pod_env_restate_ingress_url_absente_quand_none() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let mut project = make_project(None);
        project.spec.default_branch = Some("develop".to_string());
        let ctx = make_ctx();
        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);

        let container = pod.spec.as_ref().unwrap().containers[0].clone();
        let env = container.env.as_ref().expect("should have env");
        assert!(
            !env.iter().any(|e| e.name == "VNL_RESTATE_INGRESS_URL"),
            "VNL_RESTATE_INGRESS_URL must be absent when restate_ingress_url is None"
        );
    }

    #[test]
    fn volumes_home_workspace_and_toolchains() {
        let rust = make_rust_tc(BTreeMap::default());
        let node = make_node_tc(BTreeMap::default());
        let sandbox = make_sandbox("demo-branch", vec![rust, node], None);
        let project = make_project(None);
        let ctx = make_ctx();
        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);

        let volumes = pod
            .spec
            .as_ref()
            .unwrap()
            .volumes
            .as_ref()
            .expect("should have volumes");

        // Should have: home, workspace, toolchain-rust, toolchain-node, toolchain-rust-lsp, toolchain-node-lsp
        assert_eq!(volumes.len(), 6);

        let names: Vec<_> = volumes.iter().map(|v| v.name.as_str()).collect();
        assert!(names.contains(&"home"));
        assert!(names.contains(&"workspace"));
        assert!(names.contains(&"toolchain-rust"));
        assert!(names.contains(&"toolchain-node"));
        assert!(names.contains(&"toolchain-rust-lsp"));
        assert!(names.contains(&"toolchain-node-lsp"));

        // Check toolchain volumes have image reference and pull policy
        for vol in volumes {
            if vol.name.starts_with("toolchain-") {
                let src = vol
                    .image
                    .as_ref()
                    .expect("toolchain volume should have image source");
                assert!(src.reference.is_some());
                assert_eq!(src.pull_policy, Some("IfNotPresent".to_string()));
            }
        }
    }

    #[test]
    fn worktree_mount_no_existing_pvc() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let project = make_project(None);
        let ctx = make_ctx();
        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);

        let container = pod.spec.as_ref().unwrap().containers[0].clone();
        let mounts = container
            .volume_mounts
            .as_ref()
            .expect("should have volume_mounts");
        let ws_mount = mounts
            .iter()
            .find(|m| m.name == "workspace")
            .expect("should have workspace mount");

        assert_eq!(
            ws_mount.mount_path.as_str(),
            &(format!("{HOME_MOUNT_PATH}/workspace"))
        );
        assert_eq!(ws_mount.sub_path, Some("worktrees/demo-branch".to_string()));
    }

    #[test]
    fn worktree_mount_with_subpath() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let project = make_project(None);
        let ctx = make_ctx();
        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);

        let container = pod.spec.as_ref().unwrap().containers[0].clone();
        let mounts = container
            .volume_mounts
            .as_ref()
            .expect("should have volume_mounts");
        let ws_mount = mounts
            .iter()
            .find(|m| m.name == "workspace")
            .expect("should have workspace mount");

        assert_eq!(
            ws_mount.mount_path.as_str(),
            &(format!("{HOME_MOUNT_PATH}/workspace"))
        );
        assert_eq!(ws_mount.sub_path, Some("worktrees/demo-branch".to_string()));
    }

    #[test]
    fn cache_mounts_and_env() {
        // No caches specified -> default ["cargo", "pnpm", "pip"] (effective_caches)
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let project = make_project(None); // caches: None -> defaults
        let ctx = make_ctx();
        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);

        let container = pod.spec.as_ref().unwrap().containers[0].clone();
        let mounts = container
            .volume_mounts
            .as_ref()
            .expect("should have volume_mounts");

        // Should have: workspace, cargo cache, pnpm cache + toolchain mounts
        let cargo_mount = mounts
            .iter()
            .find(|m| m.mount_path == "/project-cache/cargo")
            .expect("should have cargo mount");
        assert_eq!(cargo_mount.sub_path, Some("cache/cargo".to_string()));

        let pnpm_mount = mounts
            .iter()
            .find(|m| m.mount_path == "/project-cache/pnpm-store")
            .expect("should have pnpm-store mount");
        assert_eq!(pnpm_mount.sub_path, Some("cache/pnpm-store".to_string()));

        // pip (défaut 3e cache, scénario pod_caches_defaut_cargo_pnpm_pip)
        let pip_mount = mounts
            .iter()
            .find(|m| m.mount_path == "/project-cache/pip")
            .expect("should have pip mount");
        assert_eq!(pip_mount.sub_path, Some("cache/pip".to_string()));

        // Env vars
        let env = container.env.as_ref().expect("should have env");
        let cargo_home = env
            .iter()
            .find(|e| e.name == "CARGO_HOME")
            .expect("should have CARGO_HOME");
        assert_eq!(cargo_home.value, Some("/project-cache/cargo".to_string()));

        let pnpm_dir = env
            .iter()
            .find(|e| e.name == "npm_config_store_dir")
            .expect("should have npm_config_store_dir");
        assert_eq!(
            pnpm_dir.value,
            Some("/project-cache/pnpm-store".to_string())
        );
        let pip_dir = env
            .iter()
            .find(|e| e.name == "PIP_CACHE_DIR")
            .expect("should have PIP_CACHE_DIR");
        assert_eq!(pip_dir.value, Some("/project-cache/pip".to_string()));
    }

    #[test]
    fn resources_passthrough() {
        use k8s_openapi::api::core::v1::ResourceRequirements;
        use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
        use std::collections::BTreeMap;

        // With resources
        let mut requests = BTreeMap::new();
        requests.insert("cpu".to_string(), Quantity("100m".into()));
        let rr = ResourceRequirements {
            limits: None,
            requests: Some(requests),
            claims: None,
        };

        let sandbox = make_sandbox("demo-branch", vec![], None);
        let mut sandbox = sandbox;
        sandbox.spec.resources = Some(rr);

        let project = make_project(None);
        let ctx = make_ctx();
        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);

        let container = pod.spec.as_ref().unwrap().containers[0].clone();
        assert!(container.resources.is_some());
        let res = container.resources.as_ref().unwrap();
        assert_eq!(
            res.requests.as_ref().unwrap().get("cpu"),
            Some(&Quantity("100m".into()))
        );

        // Without resources
        let sandbox_no_res = make_sandbox("demo-branch", vec![], None);
        let pod_no_res = build_sandbox_pod(&sandbox_no_res, &project, &ctx, None);
        assert!(
            pod_no_res.spec.as_ref().unwrap().containers[0]
                .resources
                .is_none()
        );
    }

    // ===== Job name helpers =====

    #[test]
    fn checkout_job_name_and_worktree_remove_job_name() {
        assert_eq!(
            checkout_job_name("demo-branch"),
            "sandbox-demo-branch-checkout"
        );
        assert_eq!(
            worktree_remove_job_name("demo-branch"),
            "sandbox-demo-branch-remove"
        );
    }

    // ===== build_checkout_job =====

    #[test]
    fn build_checkout_job_argv_no_default_branch() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let project = make_project(None);
        let job_ctx = make_job_ctx();
        let job = build_checkout_job(&sandbox, &project, &job_ctx);

        let pod_spec = job.spec.as_ref().unwrap().template.spec.as_ref().unwrap();
        let command = pod_spec.containers[0].command.as_ref().unwrap();
        assert_eq!(
            command,
            &vec![
                "vanyline-maint".to_string(),
                "checkout".to_string(),
                "--workspace".to_string(),
                "/workspace".to_string(),
                "--sandbox".to_string(),
                "demo-branch".to_string(),
                "--branch".to_string(),
                "main".to_string(),
            ]
        );
    }

    #[test]
    fn build_checkout_job_argv_with_default_branch() {
        let mut project = make_project(None);
        project.spec.default_branch = Some("develop".to_string());
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let job_ctx = make_job_ctx();
        let job = build_checkout_job(&sandbox, &project, &job_ctx);

        let pod_spec = job.spec.as_ref().unwrap().template.spec.as_ref().unwrap();
        let command = pod_spec.containers[0].command.as_ref().unwrap();
        assert_eq!(
            command,
            &vec![
                "vanyline-maint".to_string(),
                "checkout".to_string(),
                "--workspace".to_string(),
                "/workspace".to_string(),
                "--sandbox".to_string(),
                "demo-branch".to_string(),
                "--branch".to_string(),
                "main".to_string(),
                "--default-branch".to_string(),
                "develop".to_string(),
            ]
        );
    }

    #[test]
    fn build_checkout_job_owner_reference() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let project = make_project(None);
        let job_ctx = make_job_ctx();
        let job = build_checkout_job(&sandbox, &project, &job_ctx);

        let refs = job
            .metadata
            .owner_references
            .as_ref()
            .expect("should have ownerReferences");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].name, "demo-branch");
        assert_eq!(refs[0].kind, "Sandbox");

        // backoff et TTL du Job checkout (Scenario build_checkout_job_owner_reference)
        let spec = job.spec.as_ref().expect("should have spec");
        assert_eq!(spec.backoff_limit, Some(3));
        assert_eq!(spec.ttl_seconds_after_finished, Some(3600));
    }

    // ===== build_worktree_remove_job =====

    #[test]
    fn build_worktree_remove_job_argv() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let project = make_project(None);
        let job_ctx = make_job_ctx();
        let job = build_worktree_remove_job(&sandbox, &project, &job_ctx);

        let pod_spec = job.spec.as_ref().unwrap().template.spec.as_ref().unwrap();
        let command = pod_spec.containers[0].command.as_ref().unwrap();
        assert_eq!(
            command,
            &vec![
                "vanyline-maint".to_string(),
                "remove".to_string(),
                "--workspace".to_string(),
                "/workspace".to_string(),
                "--sandbox".to_string(),
                "demo-branch".to_string(),
            ]
        );
    }

    // ===== build_sandbox_service =====

    #[test]
    fn build_sandbox_service_shape() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let service = build_sandbox_service(&sandbox);

        assert_eq!(
            service.metadata.name,
            Some("sandbox-demo-branch".to_string())
        );

        let spec = service.spec.as_ref().expect("should have spec");
        let selector = spec.selector.as_ref().expect("should have selector");
        assert_eq!(
            selector
                .get("vanyline.solidite.fr/sandbox")
                .map(String::as_str),
            Some("demo-branch")
        );

        let ports = spec.ports.as_ref().expect("should have ports");
        assert_eq!(ports.len(), 1);
        assert_eq!(ports[0].port, MCP_PORT);
        assert_eq!(ports[0].name, Some("mcp".to_string()));

        // ownerReference Sandbox unique (Scenario build_sandbox_service_shape)
        let refs = service
            .metadata
            .owner_references
            .as_ref()
            .expect("should have ownerReferences");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].kind, "Sandbox");
        assert_eq!(refs[0].name, "demo-branch");
    }

    // ===== build_sandbox_netpol =====

    // Scenario: netpol_ingress_cible_owner_app_et_port_mcp
    #[test]
    fn netpol_ingress_cible_owner_app_et_port_mcp() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let netpol = build_sandbox_netpol(&sandbox, "alice", None, "vanyline-app", &[]);
        let spec = netpol.spec.as_ref().expect("spec");
        assert_eq!(spec.policy_types, Some(vec!["Ingress".to_string()]));
        let rules = spec.ingress.as_ref().expect("ingress");

        // Règle MCP unique, au port MCP/TCP.
        let mcp_ports = rules[0].ports.as_ref().expect("ports MCP");
        assert_eq!(mcp_ports.len(), 1);
        assert_eq!(mcp_ports[0].port, Some(IntOrString::Int(MCP_PORT)));
        assert_eq!(mcp_ports[0].protocol.as_deref(), Some("TCP"));

        let from = rules[0].from.as_ref().expect("from");
        assert_eq!(from.len(), 2);

        // Peer owner : pas de namespaceSelector.
        assert!(from[0].namespace_selector.is_none());
        let owner_labels = from[0]
            .pod_selector
            .as_ref()
            .and_then(|s| s.match_labels.as_ref())
            .expect("owner match_labels");
        assert_eq!(
            owner_labels.get("vanyline.solidite.fr/owner"),
            Some(&"alice".to_string())
        );

        // Peer app : Exists sur APP_LABEL ET namespaceSelector app-ns, sur le même objet.
        let app_pod = from[1].pod_selector.as_ref().expect("app pod_selector");
        let exprs = app_pod.match_expressions.as_ref().expect("app exprs");
        assert_eq!(exprs.len(), 1);
        assert_eq!(exprs[0].key, APP_LABEL);
        assert_eq!(exprs[0].operator, "Exists");
        let app_ns_labels = from[1]
            .namespace_selector
            .as_ref()
            .and_then(|s| s.match_labels.as_ref())
            .expect("app namespace_selector");
        assert_eq!(app_ns_labels.len(), 1);
        assert_eq!(
            app_ns_labels.get("kubernetes.io/metadata.name"),
            Some(&"vanyline-app".to_string())
        );
    }

    #[test]
    fn build_sandbox_netpol_shape() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let app: Option<Application> = None;
        let netpol = build_sandbox_netpol(&sandbox, "alice", app.as_ref(), "vanyline-app", &[]);

        let spec = netpol.spec.as_ref().expect("should have spec");
        let pod_sel = spec
            .pod_selector
            .as_ref()
            .expect("should have pod_selector");
        let labels = pod_sel
            .match_labels
            .as_ref()
            .expect("should have match_labels");
        assert_eq!(
            labels
                .get("vanyline.solidite.fr/sandbox")
                .map(String::as_str),
            Some("demo-branch")
        );

        let ingress = spec.ingress.as_ref().expect("should have ingress");
        // Règle 0 : port MCP (inchangée) ; règle 1 : port ops seul (netpol_port_ops_*).
        assert_eq!(ingress.len(), 2);
        assert_eq!(
            ingress[1].ports.as_ref().unwrap()[0].port,
            Some(IntOrString::Int(OPS_PORT))
        );

        let from = ingress[0].from.as_ref().expect("should have from");
        assert_eq!(from.len(), 2);

        // Peer 0: owner peer (inchangé)
        let peer0_pod_sel = from[0]
            .pod_selector
            .as_ref()
            .expect("should have pod_selector in peer 0");
        let peer0_labels = peer0_pod_sel
            .match_labels
            .as_ref()
            .expect("should have match_labels");
        assert_eq!(
            peer0_labels
                .get("vanyline.solidite.fr/owner")
                .map(String::as_str),
            Some("alice")
        );
        assert!(from[0].namespace_selector.is_none());

        // Peer 1: app peer (Exists sur APP_LABEL)
        let peer1_pod_sel = from[1]
            .pod_selector
            .as_ref()
            .expect("should have pod_selector in peer 1");
        assert!(peer1_pod_sel.match_labels.is_none());
        let match_exprs = peer1_pod_sel
            .match_expressions
            .as_ref()
            .expect("should have match_expressions");
        assert_eq!(match_exprs.len(), 1);
        assert_eq!(match_exprs[0].key, APP_LABEL);
        assert_eq!(match_exprs[0].operator, "Exists");
        assert!(match_exprs[0].values.is_none());
        assert_eq!(
            from[1]
                .namespace_selector
                .as_ref()
                .and_then(|s| s.match_labels.as_ref())
                .and_then(|l| l.get("kubernetes.io/metadata.name"))
                .map(String::as_str),
            Some("vanyline-app")
        );

        let ports = ingress[0].ports.as_ref().expect("should have ports");
        assert_eq!(ports.len(), 1);
        assert_eq!(ports[0].port, Some(IntOrString::Int(MCP_PORT)));

        assert_eq!(spec.policy_types, Some(vec!["Ingress".to_string()]));
    }

    #[test]
    fn build_sandbox_netpol_ingress_controller_peer() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let mut app = make_application("main");
        app.spec.ingress_controller = Some(IngressControllerRef {
            namespace: "kydah-core".to_string(),
            pod_labels: BTreeMap::from([
                ("app.kubernetes.io/name".to_string(), "traefik".to_string()),
                (
                    "app.kubernetes.io/component".to_string(),
                    "controller".to_string(),
                ),
            ]),
        });
        let netpol = build_sandbox_netpol(&sandbox, "alice", Some(&app), "vanyline-app", &[]);

        let spec = netpol.spec.as_ref().expect("should have spec");
        let ingress = spec.ingress.as_ref().expect("should have ingress");
        let from = ingress[0].from.as_ref().expect("should have from");
        assert_eq!(from.len(), 3);

        // Peer 2: ingress controller peer
        let peer2_ns_sel = from[2]
            .namespace_selector
            .as_ref()
            .expect("peer 2 must have namespace_selector");
        let ns_labels = peer2_ns_sel
            .match_labels
            .as_ref()
            .expect("namespace_selector must have match_labels");
        assert_eq!(
            ns_labels.get("kubernetes.io/metadata.name"),
            Some(&"kydah-core".to_string())
        );

        let peer2_pod_sel = from[2]
            .pod_selector
            .as_ref()
            .expect("peer 2 must have pod_selector");
        let pod_labels = peer2_pod_sel
            .match_labels
            .as_ref()
            .expect("pod_selector must have match_labels");
        assert_eq!(
            pod_labels.get("app.kubernetes.io/name"),
            Some(&"traefik".to_string())
        );
        assert_eq!(
            pod_labels.get("app.kubernetes.io/component"),
            Some(&"controller".to_string())
        );
        assert!(from[2].ip_block.is_none());
    }

    // ===== compute_status =====

    #[test]
    fn compute_status_running() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let status = compute_status(&sandbox, "Running", None);

        assert_eq!(status.phase, Some("Running".to_string()));
        assert_eq!(status.service, Some("sandbox-demo-branch".to_string()));
        assert_eq!(status.conditions.len(), 2);
        let cond = &status.conditions[0];
        assert_eq!(cond.status, "True");
        assert_eq!(cond.reason, "PodRunning");
    }

    #[test]
    fn compute_status_provisioning() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let status = compute_status(&sandbox, "Provisioning", None);

        assert_eq!(status.phase, Some("Provisioning".to_string()));
        assert_eq!(status.service, Some("sandbox-demo-branch".to_string()));
        assert_eq!(status.conditions.len(), 2);
        let cond = &status.conditions[0];
        assert_eq!(cond.status, "False");
        assert_eq!(cond.reason, "NotRunning");
    }

    #[test]
    fn compute_status_suspended() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let status = compute_status(&sandbox, "Suspended", None);

        assert_eq!(status.phase, Some("Suspended".to_string()));
        assert_eq!(status.service, Some("sandbox-demo-branch".to_string()));
        assert_eq!(status.conditions.len(), 2);
        let cond = &status.conditions[0];
        assert_eq!(cond.status, "False");
        assert_eq!(cond.reason, "Suspended");
    }

    // ===== spec_hash / annotation / RestartPending (sandbox.sdd, Must « Détecter la dérive de spec ») =====

    fn pod_annotated(hash: Option<&str>) -> Pod {
        let annotations =
            hash.map(|h| BTreeMap::from([(SPEC_HASH_ANNOTATION.to_string(), h.to_string())]));
        Pod {
            metadata: ObjectMeta {
                annotations,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn condition<'a>(status: &'a SandboxStatus, type_: &str) -> &'a Condition {
        status
            .conditions
            .iter()
            .find(|c| c.type_ == type_)
            .expect("condition présente")
    }

    #[test]
    fn spec_hash_stable_et_sensible_aux_champs_utiles() {
        let base = make_sandbox("demo-branch", vec![], None);
        let same = make_sandbox("demo-branch", vec![], None);
        let toolchains_changed =
            make_sandbox("demo-branch", vec![make_rust_tc(BTreeMap::new())], None);
        let mut egress_changed = make_sandbox("demo-branch", vec![], None);
        egress_changed.spec.egress = vec![EgressRule {
            description: "api".to_string(),
            cidr: Some("10.0.0.0/8".to_string()),
            pod_selector: None,
            namespace_selector: None,
            ports: vec![],
        }];

        let h = spec_hash(&base.spec);
        assert_eq!(h.len(), 64, "SHA-256 hex attendu : {h}");
        assert!(h.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(h, spec_hash(&same.spec));
        assert_ne!(h, spec_hash(&toolchains_changed.spec));
        assert_eq!(h, spec_hash(&egress_changed.spec));
    }

    #[test]
    fn pod_porte_l_empreinte_de_la_spec() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let project = make_project(None);
        let pod = build_sandbox_pod(&sandbox, &project, &make_ctx(), None);
        let annotations = pod
            .metadata
            .annotations
            .as_ref()
            .expect("should have annotations");
        assert_eq!(
            annotations.get(SPEC_HASH_ANNOTATION),
            Some(&spec_hash(&sandbox.spec))
        );
    }

    #[test]
    fn restart_pending_vrai_sur_derive() {
        let old = make_sandbox("demo-branch", vec![], None);
        let pod = pod_annotated(Some(&spec_hash(&old.spec)));
        let new = make_sandbox("demo-branch", vec![make_rust_tc(BTreeMap::new())], None);
        let status = compute_status(&new, "Running", Some(&pod));
        assert_eq!(status.phase.as_deref(), Some("Running"));
        let rp = condition(&status, "RestartPending");
        assert_eq!(rp.status, "True");
        assert_eq!(rp.reason, "SpecDrift");
        assert_eq!(rp.message, "spec modifiée depuis le démarrage du Pod");
    }

    #[test]
    fn restart_pending_faux_apres_redemarrage() {
        let sandbox = make_sandbox("demo-branch", vec![make_rust_tc(BTreeMap::new())], None);
        let pod = pod_annotated(Some(&spec_hash(&sandbox.spec)));
        let running = compute_status(&sandbox, "Running", Some(&pod));
        let rp = condition(&running, "RestartPending");
        assert_eq!(rp.status, "False");
        assert_eq!(rp.reason, "UpToDate");

        let suspended = compute_status(&sandbox, "Suspended", None);
        let rp = condition(&suspended, "RestartPending");
        assert_eq!(rp.status, "False");
        assert_eq!(rp.reason, "UpToDate");
    }

    #[test]
    fn restart_pending_pod_sans_annotation() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let pod = pod_annotated(None);
        let status = compute_status(&sandbox, "Running", Some(&pod));
        let rp = condition(&status, "RestartPending");
        assert_eq!(rp.status, "True");
        assert_eq!(rp.reason, "SpecDrift");
    }

    // ===== VS Code par sandbox (sandbox.sdd, tâche « VS Code par sandbox », /dsd/sandbox/vscode.md) =====

    /// Image vscode du contexte de test — même littéral que `make_ctx`.
    const VSCODE_IMAGE_TEST: &str = "IMG-VSCODE-TEST";

    // Scenario: pod_vscode_monte_l_image_et_pose_l_env
    #[test]
    fn pod_vscode_monte_l_image_et_pose_l_env() {
        let mut sandbox = make_sandbox("demo", vec![make_rust_tc(BTreeMap::new())], None);
        sandbox.spec.vscode = true;
        let project = make_project(None);
        let pod = build_sandbox_pod(&sandbox, &project, &make_ctx(), None);

        let spec = pod.spec.as_ref().expect("pod spec");
        let volumes = spec.volumes.as_ref().expect("volumes");
        let last_volume = volumes.last().expect("au moins un volume");
        assert_eq!(
            last_volume.name, "vscode",
            "le volume vscode est le dernier"
        );
        let image = last_volume
            .image
            .as_ref()
            .expect("volume vscode de source image");
        assert_eq!(
            image.reference.as_deref(),
            Some(VSCODE_IMAGE_TEST),
            "reference = vscode_image du contexte"
        );
        assert_eq!(
            image.pull_policy.as_deref(),
            Some("IfNotPresent"),
            "pull_policy IfNotPresent"
        );

        let container = &spec.containers[0];
        let mounts = container.volume_mounts.as_ref().expect("volume_mounts");
        let last_mount = mounts.last().expect("au moins un montage");
        assert_eq!(
            last_mount.name, "vscode",
            "le montage vscode est le dernier"
        );
        assert_eq!(last_mount.mount_path, "/toolchains/vscode");

        let env = container.env.as_ref().expect("env");
        let n = env.len();
        assert_eq!(env[n - 2].name, "VNL_VSCODE_BIN", "avant-dernière variable");
        assert_eq!(
            env[n - 2].value.as_deref(),
            Some("/toolchains/vscode/usr/local/lib/code-server/bin/code-server")
        );
        assert_eq!(env[n - 1].name, "VNL_VSCODE_STATE_DIR", "dernière variable");
        assert_eq!(
            env[n - 1].value.as_deref(),
            Some("/home/vanyline/.local/share/vanyline-vscode/sandboxes/demo"),
            "état propre à cette sandbox, sur le home de l'Owner"
        );
    }

    // Scenario: pod_sans_vscode_inchange
    // Non-régression : passe d'emblée (c'est son rôle) — fige le Pod d'une spec
    // `vscode: false` contre tout volume/montage/env VS Code parasite.
    #[test]
    fn pod_sans_vscode_inchange() {
        let sandbox = make_sandbox("demo", vec![make_rust_tc(BTreeMap::new())], None);
        assert!(
            !sandbox.spec.vscode,
            "précondition : la spec de référence est à vscode false"
        );
        let project = make_project(None);
        let pod = build_sandbox_pod(&sandbox, &project, &make_ctx(), None);
        let spec = pod.spec.as_ref().expect("pod spec");
        let volumes = spec.volumes.as_ref().expect("volumes");
        assert!(
            !volumes.iter().any(|v| v.name == "vscode"),
            "aucun volume vscode quand l'option est false"
        );
        let container = &spec.containers[0];
        let mounts = container.volume_mounts.as_ref().expect("volume_mounts");
        assert!(
            !mounts.iter().any(|m| m.name == "vscode"),
            "aucun montage vscode quand l'option est false"
        );
        let env = container.env.as_ref().expect("env");
        assert!(
            !env.iter().any(|e| e.name.starts_with("VNL_VSCODE_")),
            "aucune variable VNL_VSCODE_* quand l'option est false"
        );
    }

    // Scenario: spec_hash_vscode_absent_quand_desactive
    #[test]
    fn spec_hash_vscode_absent_quand_desactive() {
        let desactive = make_sandbox("demo-branch", vec![], None);
        let mut active = desactive.clone();
        active.spec.vscode = true;

        let h_false = spec_hash(&desactive.spec);
        let h_true = spec_hash(&active.spec);
        assert_ne!(
            h_false, h_true,
            "l'empreinte doit différer quand vscode passe à true"
        );
        // Valeur relevée AVANT la modification de spec_hash (exécution du code
        // d'avant la feature VS Code sur la spec de référence
        // make_sandbox("demo-branch", [], None)) : la clé `vscode` est ABSENTE
        // de la spec utile quand false, l'empreinte des sandboxes existantes ne
        // change donc pas à la mise à jour du controller.
        assert_eq!(
            h_false,
            "4b46ef7d507b373ab28131db90f1427485ec62292864533a2b1ec1aa95250c9a"
        );
    }

    // ===== bare_repo mount (tâche 00) =====

    #[test]
    fn bare_repo_mount_present_no_existing_pvc() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let project = make_project(None);
        let ctx = make_ctx();
        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);

        let container = pod.spec.as_ref().unwrap().containers[0].clone();
        let mounts = container
            .volume_mounts
            .as_ref()
            .expect("should have volume_mounts");

        // Find the mount by exact mount_path (unique for this bare_repo mount)
        let bare_repo_mount = mounts
            .iter()
            .find(|m| m.mount_path == "/workspace/repo.git")
            .expect("should have bare repo mount at /workspace/repo.git");

        assert_eq!(bare_repo_mount.sub_path, Some("repo.git".to_string()));
    }

    #[test]
    fn bare_repo_mount_present_without_subpath_prefix() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let project = make_project(None);
        let ctx = make_ctx();
        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);

        let container = pod.spec.as_ref().unwrap().containers[0].clone();
        let mounts = container
            .volume_mounts
            .as_ref()
            .expect("should have volume_mounts");

        let bare_repo_mount = mounts
            .iter()
            .find(|m| m.mount_path == "/workspace/repo.git")
            .expect("should have bare repo mount at /workspace/repo.git");

        assert_eq!(bare_repo_mount.sub_path, Some("repo.git".to_string()));
    }

    #[test]
    fn bare_repo_mount_is_writable() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let project = make_project(None);
        let ctx = make_ctx();
        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);

        let container = pod.spec.as_ref().unwrap().containers[0].clone();
        let mounts = container
            .volume_mounts
            .as_ref()
            .expect("should have volume_mounts");

        let bare_repo_mount = mounts
            .iter()
            .find(|m| m.mount_path == "/workspace/repo.git")
            .expect("should have bare repo mount at /workspace/repo.git");

        // read_only must NOT be Some(true)
        assert_ne!(bare_repo_mount.read_only, Some(true));
    }

    // Scenario: netpol_port_ops_ouvert_au_cluster_par_defaut
    #[test]
    fn netpol_port_ops_ouvert_au_cluster_par_defaut() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let netpol = build_sandbox_netpol(&sandbox, "alice", None, "vanyline-app", &[]);
        let rules = netpol
            .spec
            .as_ref()
            .unwrap()
            .ingress
            .clone()
            .expect("ingress");
        assert_eq!(rules.len(), 2, "règle MCP inchangée + règle ops");
        let mcp_ports = rules[0].ports.as_ref().unwrap();
        assert_eq!(mcp_ports[0].port, Some(IntOrString::Int(MCP_PORT)));
        let ops = &rules[1];
        assert!(ops.from.is_none(), "ops sans from par défaut");
        let ops_ports = ops.ports.as_ref().expect("ports ops");
        assert_eq!(ops_ports.len(), 1);
        assert_eq!(ops_ports[0].port, Some(IntOrString::Int(OPS_PORT)));
        assert_eq!(ops_ports[0].protocol.as_deref(), Some("TCP"));
    }

    // Scenario: netpol_port_ops_restreinte_par_env
    #[test]
    fn netpol_port_ops_restreinte_par_env() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let allowed = vec!["monitoring".to_string(), "kydah-core".to_string()];
        let netpol = build_sandbox_netpol(&sandbox, "alice", None, "vanyline-app", &allowed);
        let rules = netpol
            .spec
            .as_ref()
            .unwrap()
            .ingress
            .clone()
            .expect("ingress");
        let from = rules[1].from.as_ref().expect("ops restreint");
        let names: Vec<String> = from
            .iter()
            .filter_map(|p| {
                p.namespace_selector
                    .as_ref()?
                    .match_labels
                    .as_ref()?
                    .get("kubernetes.io/metadata.name")
                    .cloned()
            })
            .collect();
        assert_eq!(names, allowed);
        assert_eq!(from.len(), 2, "uniquement les deux namespaces autorisés");
        assert_eq!(
            rules[1].ports.as_ref().unwrap()[0].port,
            Some(IntOrString::Int(OPS_PORT))
        );
    }

    // Scenario: port_ops_jamais_publie
    #[test]
    fn port_ops_jamais_publie() {
        // Owner référençant une Application : Service, Ingress et NetworkPolicy construits.
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let app = make_application("main");
        let service = build_sandbox_service(&sandbox);
        let ingress = build_sandbox_ingress(&sandbox, &app);
        let netpol = build_sandbox_netpol(&sandbox, "alice", Some(&app), "vanyline-app", &[]);

        // Service : chaque port (numéro et cible) est MCP_PORT, jamais OPS_PORT.
        let svc_ports = service.spec.as_ref().unwrap().ports.clone().unwrap();
        assert!(!svc_ports.is_empty(), "le Service publie au moins mcp");
        for p in &svc_ports {
            assert_ne!(p.port, OPS_PORT, "Service.port ne doit pas être OPS_PORT");
            assert_eq!(
                p.target_port,
                Some(IntOrString::Int(MCP_PORT)),
                "Service.targetPort doit être MCP_PORT, jamais OPS_PORT"
            );
        }

        // Ingress : le backend pointe sur MCP_PORT, aucune référence à OPS_PORT.
        let ing_json = serde_json::to_value(&ingress).unwrap();
        let backend_port = ing_json["spec"]["rules"][0]["http"]["paths"][0]["backend"]["service"]
            ["port"]["number"]
            .clone();
        assert_eq!(backend_port, serde_json::json!(MCP_PORT));
        assert!(
            !serde_json::to_string(&ingress)
                .unwrap()
                .contains(&OPS_PORT.to_string()),
            "Ingress ne doit pas publier ops"
        );

        // Contre-épreuve : la règle ops existe bien, et elle n'est que dans la NetworkPolicy.
        let ops_dans_netpol = netpol
            .spec
            .as_ref()
            .and_then(|s| s.ingress.as_ref())
            .is_some_and(|rules| {
                rules.iter().any(|r| {
                    r.ports.as_ref().is_some_and(|ps| {
                        ps.iter()
                            .any(|p| p.port == Some(IntOrString::Int(OPS_PORT)))
                    })
                })
            });
        assert!(ops_dans_netpol, "la NetworkPolicy porte la règle OPS_PORT");
    }

    // ===== netpol_egress_name =====

    #[test]
    fn netpol_egress_name_format() {
        assert_eq!(
            netpol_egress_name("demo-branch"),
            "sandbox-demo-branch-egress"
        );
    }

    // ===== build_sandbox_egress_netpol =====

    #[test]
    fn build_sandbox_egress_netpol_none_when_all_empty() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let owner_egress: &[EgressRule] = &[];
        let project_egress: &[EgressRule] = &[];

        let result = build_sandbox_egress_netpol(&sandbox, owner_egress, project_egress, None);
        assert!(result.is_none());
    }

    #[test]
    fn build_sandbox_egress_netpol_dns_always_present() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let owner_egress = vec![EgressRule {
            description: "test".into(),
            cidr: Some("10.0.0.0/24".into()),
            pod_selector: None,
            namespace_selector: None,
            ports: vec![],
        }];
        let project_egress: &[EgressRule] = &[];

        let netpol = build_sandbox_egress_netpol(&sandbox, &owner_egress, project_egress, None)
            .expect("should return Some");

        let spec = netpol.spec.as_ref().expect("should have spec");
        let egress = spec.egress.as_ref().expect("should have egress");
        assert!(egress.len() >= 2, "should have at least DNS + owner rule");

        // First rule is DNS: to = None, ports must include 53 UDP and 53 TCP
        let dns_rule = &egress[0];
        assert!(
            dns_rule.to.is_none(),
            "DNS rule must have no destination restriction"
        );
        let dns_ports = dns_rule.ports.as_ref().expect("DNS rule must have ports");
        assert!(dns_ports.len() >= 2, "DNS rule must have UDP and TCP");

        let has_udp = dns_ports
            .iter()
            .any(|p| p.port == Some(IntOrString::Int(53)) && p.protocol.as_deref() == Some("UDP"));
        let has_tcp = dns_ports
            .iter()
            .any(|p| p.port == Some(IntOrString::Int(53)) && p.protocol.as_deref() == Some("TCP"));
        assert!(has_udp, "DNS rule must have 53/UDP");
        assert!(has_tcp, "DNS rule must have 53/TCP");
    }

    #[test]
    fn build_sandbox_egress_netpol_union_three_levels() {
        let mut sandbox = make_sandbox("demo-branch", vec![], None);
        sandbox.spec.egress = vec![EgressRule {
            description: "sandbox rule".into(),
            cidr: Some("10.0.2.0/24".into()),
            pod_selector: None,
            namespace_selector: None,
            ports: vec![],
        }];

        let owner_egress = vec![EgressRule {
            description: "owner rule".into(),
            cidr: Some("10.0.0.0/24".into()),
            pod_selector: None,
            namespace_selector: None,
            ports: vec![],
        }];
        let project_egress = vec![EgressRule {
            description: "project rule".into(),
            cidr: Some("10.0.1.0/24".into()),
            pod_selector: None,
            namespace_selector: None,
            ports: vec![],
        }];

        let netpol = build_sandbox_egress_netpol(&sandbox, &owner_egress, &project_egress, None)
            .expect("should return Some");

        let spec = netpol.spec.as_ref().expect("should have spec");
        let egress = spec.egress.as_ref().expect("should have egress");
        // DNS + 3 rules = 4
        assert_eq!(egress.len(), 4);

        // Collect all CIDRs from the non-DNS rules (egress[1..4])
        let mut found_cidrs: Vec<String> = egress[1..]
            .iter()
            .filter_map(|rule| {
                rule.to
                    .as_ref()
                    .and_then(|peers| peers.first())
                    .and_then(|peer| peer.ip_block.as_ref())
                    .map(|ip| ip.cidr.clone())
            })
            .collect();
        found_cidrs.sort();

        assert!(found_cidrs.contains(&"10.0.0.0/24".to_string()));
        assert!(found_cidrs.contains(&"10.0.1.0/24".to_string()));
        assert!(found_cidrs.contains(&"10.0.2.0/24".to_string()));
        assert_eq!(found_cidrs.len(), 3);
    }

    #[test]
    fn build_sandbox_egress_netpol_cidr_rule() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let owner_egress = vec![EgressRule {
            description: "cidr rule".into(),
            cidr: Some("10.42.7.0/24".into()),
            pod_selector: None,
            namespace_selector: None,
            ports: vec![],
        }];

        let netpol = build_sandbox_egress_netpol(&sandbox, &owner_egress, &[], None)
            .expect("should return Some");

        let spec = netpol.spec.as_ref().expect("should have spec");
        let egress = spec.egress.as_ref().expect("should have egress");

        // The CIDR rule is egress[1] (second after DNS)
        let cidr_rule = &egress[1];
        let peer = cidr_rule
            .to
            .as_ref()
            .expect("rule must have to")
            .first()
            .expect("must have one peer");
        let ip_block = peer.ip_block.as_ref().expect("peer must have ip_block");
        assert_eq!(ip_block.cidr, "10.42.7.0/24");
        assert!(peer.pod_selector.is_none());
    }

    #[test]
    fn build_sandbox_egress_netpol_selector_rule() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let owner_egress = vec![EgressRule {
            description: "selector rule".into(),
            cidr: None,
            pod_selector: Some(LabelSelector {
                match_labels: Some(BTreeMap::from([("app".into(), "registry".into())])),
                ..Default::default()
            }),
            namespace_selector: Some(LabelSelector {
                match_labels: Some(BTreeMap::from([(
                    "kubernetes.io/metadata.name".into(),
                    "tools".into(),
                )])),
                ..Default::default()
            }),
            ports: vec![],
        }];

        let netpol = build_sandbox_egress_netpol(&sandbox, &owner_egress, &[], None)
            .expect("should return Some");

        let spec = netpol.spec.as_ref().expect("should have spec");
        let egress = spec.egress.as_ref().expect("should have egress");

        let selector_rule = &egress[1];
        let peer = selector_rule
            .to
            .as_ref()
            .expect("rule must have to")
            .first()
            .expect("must have one peer");
        assert!(peer.ip_block.is_none());

        let pod_sel = peer
            .pod_selector
            .as_ref()
            .expect("pod_selector must be set");
        let pod_labels = pod_sel
            .match_labels
            .as_ref()
            .expect("pod_selector match_labels");
        assert_eq!(pod_labels.get("app"), Some(&"registry".to_string()));

        let ns_sel = peer
            .namespace_selector
            .as_ref()
            .expect("namespace_selector must be set");
        let ns_labels = ns_sel
            .match_labels
            .as_ref()
            .expect("namespace_selector match_labels");
        assert_eq!(
            ns_labels.get("kubernetes.io/metadata.name"),
            Some(&"tools".to_string())
        );
    }

    #[test]
    fn build_sandbox_egress_netpol_cidr_precedence_over_selector() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let owner_egress = vec![EgressRule {
            description: "both cidr and selector".into(),
            cidr: Some("10.0.0.0/24".into()),
            pod_selector: Some(LabelSelector {
                match_labels: Some(BTreeMap::from([("app".into(), "registry".into())])),
                ..Default::default()
            }),
            namespace_selector: None,
            ports: vec![],
        }];

        let netpol = build_sandbox_egress_netpol(&sandbox, &owner_egress, &[], None)
            .expect("should return Some");

        let spec = netpol.spec.as_ref().expect("should have spec");
        let egress = spec.egress.as_ref().expect("should have egress");

        let rule = &egress[1];
        let peer = rule
            .to
            .as_ref()
            .expect("rule must have to")
            .first()
            .expect("must have one peer");
        let ip_block = peer
            .ip_block
            .as_ref()
            .expect("cidr wins, ip_block must be set");
        assert_eq!(ip_block.cidr, "10.0.0.0/24");
        assert!(
            peer.pod_selector.is_none(),
            "pod_selector must be None when cidr wins"
        );
    }

    #[test]
    fn build_sandbox_egress_netpol_ports_restriction() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let owner_egress = vec![EgressRule {
            description: "port rule".into(),
            cidr: Some("10.0.0.0/24".into()),
            pod_selector: None,
            namespace_selector: None,
            ports: vec![EgressPort {
                port: 443,
                protocol: Some("TCP".into()),
            }],
        }];

        let netpol = build_sandbox_egress_netpol(&sandbox, &owner_egress, &[], None)
            .expect("should return Some");

        let spec = netpol.spec.as_ref().expect("should have spec");
        let egress = spec.egress.as_ref().expect("should have egress");
        let rule = &egress[1];

        let ports = rule.ports.as_ref().expect("rule must have ports");
        assert_eq!(ports.len(), 1);
        assert_eq!(
            *ports,
            vec![NetworkPolicyPort {
                port: Some(IntOrString::Int(443)),
                protocol: Some("TCP".to_string()),
                end_port: None,
            }]
        );
    }

    #[test]
    fn build_sandbox_egress_netpol_empty_ports_means_all_ports() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let owner_egress = vec![EgressRule {
            description: "no ports".into(),
            cidr: Some("10.0.0.0/24".into()),
            pod_selector: None,
            namespace_selector: None,
            ports: vec![],
        }];

        let netpol = build_sandbox_egress_netpol(&sandbox, &owner_egress, &[], None)
            .expect("should return Some");

        let spec = netpol.spec.as_ref().expect("should have spec");
        let egress = spec.egress.as_ref().expect("should have egress");

        // Rule at index 1 (second after DNS) has no port restriction
        let rule = &egress[1];
        assert!(
            rule.ports.is_none(),
            "empty ports => None (all ports allowed)"
        );
    }

    #[test]
    fn build_sandbox_egress_netpol_protocol_defaults_to_tcp() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let owner_egress = vec![EgressRule {
            description: "tcp default".into(),
            cidr: Some("10.0.0.0/24".into()),
            pod_selector: None,
            namespace_selector: None,
            ports: vec![EgressPort {
                port: 8080,
                protocol: None,
            }],
        }];

        let netpol = build_sandbox_egress_netpol(&sandbox, &owner_egress, &[], None)
            .expect("should return Some");

        let spec = netpol.spec.as_ref().expect("should have spec");
        let egress = spec.egress.as_ref().expect("should have egress");

        let rule = &egress[1];
        let ports = rule.ports.as_ref().expect("rule must have ports");
        assert_eq!(
            ports[0].protocol,
            Some("TCP".to_string()),
            "protocol should default to TCP"
        );
    }

    #[test]
    fn build_sandbox_egress_netpol_shape() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let owner_egress = vec![EgressRule {
            description: "simple rule".into(),
            cidr: Some("10.0.0.0/24".into()),
            pod_selector: None,
            namespace_selector: None,
            ports: vec![],
        }];

        let netpol = build_sandbox_egress_netpol(&sandbox, &owner_egress, &[], None)
            .expect("should return Some");

        assert_eq!(
            netpol.metadata.name,
            Some(netpol_egress_name("demo-branch"))
        );

        // Verify pod_selector matches sandbox
        let spec = netpol.spec.as_ref().expect("should have spec");
        let pod_sel = spec
            .pod_selector
            .as_ref()
            .expect("should have pod_selector");
        let labels = pod_sel
            .match_labels
            .as_ref()
            .expect("should have match_labels");
        assert_eq!(
            labels
                .get("vanyline.solidite.fr/sandbox")
                .map(String::as_str),
            Some("demo-branch")
        );

        assert_eq!(spec.policy_types, Some(vec!["Egress".to_string()]));

        // Verify owner_references
        let refs = netpol
            .metadata
            .owner_references
            .as_ref()
            .expect("should have ownerReferences");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].kind, "Sandbox");
        assert_eq!(refs[0].name, "demo-branch");
    }

    // ===== restate egress (S6b) =====

    /// `Some((application, app-ns))` ⇒ règle egress terminale ciblant CE SEUL
    /// Service : peer unique combinant `namespaceSelector`
    /// `kubernetes.io/metadata.name: <app-ns>` ET `podSelector`
    /// `RESTATE_LABEL: <application>`, ports `[{8080, TCP}]` seul (l'egress de la
    /// sandbox ne sert qu'aux callbacks d'awakeable — port ingress).
    #[test]
    fn netpol_egress_restate_regle_combinee_namespace_et_label() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let owner_egress = vec![EgressRule {
            description: "owner rule".into(),
            cidr: Some("10.0.0.0/24".into()),
            pod_selector: None,
            namespace_selector: None,
            ports: vec![],
        }];

        let netpol = build_sandbox_egress_netpol(
            &sandbox,
            &owner_egress,
            &[],
            Some(("main", "vanyline-app")),
        )
        .expect("should return Some");

        let spec = netpol.spec.as_ref().expect("should have spec");
        let egress = spec.egress.as_ref().expect("should have egress");
        // DNS + owner + restate = 3
        assert_eq!(egress.len(), 3);

        let rule = egress.last().expect("restate rule is last");
        let peers = rule
            .to
            .as_ref()
            .expect("restate rule must restrict destination");
        assert_eq!(peers.len(), 1, "this Service only — one peer");
        let peer = &peers[0];
        assert!(peer.ip_block.is_none());
        let ns_labels = peer
            .namespace_selector
            .as_ref()
            .expect("restate peer combines namespaceSelector")
            .match_labels
            .as_ref()
            .expect("namespaceSelector match_labels");
        assert_eq!(
            ns_labels
                .get("kubernetes.io/metadata.name")
                .map(String::as_str),
            Some("vanyline-app"),
            "restate Service lives in the application namespace"
        );
        let pod_labels = peer
            .pod_selector
            .as_ref()
            .expect("restate peer combines podSelector on the same object")
            .match_labels
            .as_ref()
            .expect("podSelector match_labels");
        assert_eq!(
            pod_labels.get(RESTATE_LABEL).map(String::as_str),
            Some("main")
        );

        let ports = rule.ports.as_ref().expect("restate rule restricts ports");
        assert_eq!(ports.len(), 1, "ingress port only");
        assert_eq!(ports[0].port, Some(IntOrString::Int(8080)));
        assert_eq!(ports[0].protocol.as_deref(), Some("TCP"));
    }

    /// `None` ⇒ aucune règle ne référence `RESTATE_LABEL`.
    #[test]
    fn netpol_egress_restate_absente_quand_none() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let owner_egress = vec![EgressRule {
            description: "owner rule".into(),
            cidr: Some("10.0.0.0/24".into()),
            pod_selector: None,
            namespace_selector: None,
            ports: vec![],
        }];

        let netpol = build_sandbox_egress_netpol(&sandbox, &owner_egress, &[], None)
            .expect("should return Some");

        let spec = netpol.spec.as_ref().expect("should have spec");
        let egress = spec.egress.as_ref().expect("should have egress");
        assert_eq!(egress.len(), 2, "DNS + owner only");
        for rule in egress {
            if let Some(peers) = &rule.to {
                for peer in peers {
                    let has_restate_label = peer
                        .pod_selector
                        .as_ref()
                        .and_then(|s| s.match_labels.as_ref())
                        .is_some_and(|m| m.contains_key(RESTATE_LABEL));
                    assert!(
                        !has_restate_label,
                        "no restate rule expected when restate is None"
                    );
                }
            }
        }
    }

    /// Les trois niveaux d'egress vides ⇒ `None` MÊME avec restate : la netpol
    /// egress reste absente, l'egress du pod reste libre (créer une netpol avec
    /// la seule règle restate fermerait tout le reste de l'egress — contrat
    /// « les trois vides ⇒ None » de sandbox.sdd).
    #[test]
    fn netpol_egress_none_quand_union_vide_malgre_restate() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let owner_egress: &[EgressRule] = &[];
        let project_egress: &[EgressRule] = &[];

        let result = build_sandbox_egress_netpol(
            &sandbox,
            owner_egress,
            project_egress,
            Some(("main", "vanyline-app")),
        );
        assert!(
            result.is_none(),
            "three empty levels ⇒ egress netpol absent (egress libre), even with restate"
        );
    }

    // ===== ingress_name =====

    #[test]
    fn ingress_name_format() {
        assert_eq!(ingress_name("demo-branch"), "sandbox-demo-branch");
    }

    fn make_application(name: &str) -> Application {
        let mut app = Application::new(
            name,
            ApplicationSpec {
                image: None,
                replicas: None,
                oidc_secret_ref: "oidc-secret".to_string(),
                database_secret_ref: "db-secret".to_string(),
                cookie_secret_ref: None,
                host: "app.example.com".to_string(),
                ingress_class_name: "nginx".to_string(),
                tls_issuer_name: "self-sign".to_string(),
                tls_issuer_kind: None,
                ingress_annotations: BTreeMap::new(),
                ingress_controller: None,
                storage_defaults: None,
                restate: None,
            },
        );
        app.meta_mut().namespace = Some("ns".into());
        app.meta_mut().uid = Some(format!("test-uid-{name}"));
        app
    }

    // ===== build_sandbox_ingress =====

    #[test]
    fn build_sandbox_ingress_shape() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let app = make_application("main");
        let ingress = build_sandbox_ingress(&sandbox, &app);

        // metadata
        assert_eq!(
            ingress.metadata.name,
            Some("sandbox-demo-branch".to_string())
        );
        assert_eq!(ingress.metadata.namespace, Some("ns".to_string()));

        // ownerReferences
        let refs = ingress
            .metadata
            .owner_references
            .as_ref()
            .expect("should have ownerReferences");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].name, "demo-branch");
        assert_eq!(refs[0].kind, "Sandbox");

        // spec.ingress_class_name
        let spec = ingress.spec.as_ref().expect("should have spec");
        assert_eq!(spec.ingress_class_name, Some("nginx".to_string()));

        // rules
        let rules = spec.rules.as_ref().expect("should have rules");
        assert_eq!(rules.len(), 1);
        assert_eq!(
            rules[0].host,
            Some("demo-branch.sandboxes.app.example.com".to_string())
        );

        // paths
        let http = rules[0].http.as_ref().expect("should have http");
        let paths = &http.paths;
        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0].path, Some("/".to_string()));
        assert_eq!(paths[0].path_type, "Prefix".to_string());

        // backend
        assert_eq!(
            paths[0].backend.service.as_ref().unwrap().name,
            "sandbox-demo-branch"
        );
        assert_eq!(
            paths[0]
                .backend
                .service
                .as_ref()
                .unwrap()
                .port
                .as_ref()
                .unwrap()
                .number,
            Some(MCP_PORT)
        );
        assert!(
            paths[0]
                .backend
                .service
                .as_ref()
                .unwrap()
                .port
                .as_ref()
                .unwrap()
                .name
                .is_none()
        );

        // TLS : un Ingress = un Certificate, comme build_application_ingress
        let tls = spec.tls.as_ref().expect("should have tls");
        assert_eq!(tls.len(), 1);
        assert_eq!(
            tls[0].hosts,
            Some(vec!["demo-branch.sandboxes.app.example.com".to_string()])
        );
        assert_eq!(
            tls[0].secret_name,
            Some("sandbox-demo-branch-cert".to_string())
        );

        // annotation cert-manager dérivée de tls_issuer_name/tls_issuer_kind
        let annotations = ingress
            .metadata
            .annotations
            .as_ref()
            .expect("should have annotations");
        assert_eq!(
            annotations.get("cert-manager.io/cluster-issuer"),
            Some(&"self-sign".to_string())
        );
    }

    #[test]
    fn build_sandbox_ingress_tls_issuer_kind_issuer() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let mut app = make_application("main");
        app.spec.tls_issuer_kind = Some("Issuer".to_string());
        let ingress = build_sandbox_ingress(&sandbox, &app);

        let annotations = ingress
            .metadata
            .annotations
            .as_ref()
            .expect("should have annotations");
        assert_eq!(
            annotations.get("cert-manager.io/issuer"),
            Some(&"self-sign".to_string())
        );
        assert!(annotations.get("cert-manager.io/cluster-issuer").is_none());
    }

    #[test]
    fn build_sandbox_ingress_annotations_passthrough() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let mut app = make_application("main");
        app.spec.ingress_annotations =
            BTreeMap::from([("custom.example.com/foo".to_string(), "bar".to_string())]);

        let ingress = build_sandbox_ingress(&sandbox, &app);

        let annotations = ingress
            .metadata
            .annotations
            .as_ref()
            .expect("should have annotations");
        assert_eq!(
            annotations.get("custom.example.com/foo"),
            Some(&"bar".to_string())
        );
        assert_eq!(
            annotations.get("cert-manager.io/cluster-issuer"),
            Some(&"self-sign".to_string())
        );
    }

    // ===== resolve_toolchain_lsp =====

    #[test]
    fn resolve_toolchain_lsp_explicit_wins() {
        let lsp = LspSpec {
            image: "custom-lsp:1".to_string(),
            bin: "/toolchains/rust-lsp/custom/bin".to_string(),
            args: vec!["--x".to_string()],
        };
        let toolchain = Toolchain {
            name: "rust".to_string(),
            image: "rust:slim-trixie".to_string(),
            env: BTreeMap::default(),
            lsp: Some(lsp.clone()),
        };
        let ctx = make_ctx();
        let result = resolve_toolchain_lsp(&toolchain, &ctx);
        assert!(result.is_some());
        let resolved = result.unwrap();
        assert_eq!(resolved.image, "custom-lsp:1");
        assert_eq!(resolved.bin, "/toolchains/rust-lsp/custom/bin");
        assert_eq!(resolved.args, vec!["--x".to_string()]);
    }

    #[test]
    fn resolve_toolchain_lsp_preset_rust() {
        let toolchain = make_rust_tc(BTreeMap::default());
        let ctx = make_ctx();
        let result = resolve_toolchain_lsp(&toolchain, &ctx);
        assert!(result.is_some());
        let resolved = result.unwrap();
        assert_eq!(resolved.image, ctx.lsp_image_rust);
        assert_eq!(
            resolved.bin,
            "/toolchains/rust-lsp/usr/local/bin/rust-analyzer"
        );
        assert!(resolved.args.is_empty());
    }

    #[test]
    fn resolve_toolchain_lsp_preset_node() {
        let toolchain = make_node_tc(BTreeMap::default());
        let ctx = make_ctx();
        let result = resolve_toolchain_lsp(&toolchain, &ctx);
        assert!(result.is_some());
        let resolved = result.unwrap();
        assert_eq!(resolved.image, ctx.lsp_image_node);
        assert_eq!(
            resolved.bin,
            "/toolchains/node-lsp/usr/local/bin/typescript-language-server"
        );
        assert_eq!(resolved.args, vec!["--stdio".to_string()]);
    }

    #[test]
    fn resolve_toolchain_lsp_preset_docker() {
        let toolchain = make_docker_tc(BTreeMap::default());
        let ctx = make_ctx();
        let result = resolve_toolchain_lsp(&toolchain, &ctx);
        assert!(result.is_some());
        let resolved = result.unwrap();
        assert_eq!(resolved.image, ctx.lsp_image_docker);
        assert_eq!(
            resolved.bin,
            "/toolchains/docker-lsp/usr/local/bin/docker-langserver"
        );
        assert_eq!(resolved.args, vec!["--stdio".to_string()]);

        // `lsp` custom explicite : verbatim (patron des tests rust/node).
        let lsp = LspSpec {
            image: "custom-lsp:1".to_string(),
            bin: "/toolchains/docker-lsp/custom/bin".to_string(),
            args: vec!["--z".to_string()],
        };
        let toolchain = Toolchain {
            name: "docker".to_string(),
            image: "toolchains-docker:test".to_string(),
            env: BTreeMap::default(),
            lsp: Some(lsp.clone()),
        };
        let resolved = resolve_toolchain_lsp(&toolchain, &ctx).expect("custom lsp wins");
        assert_eq!(resolved.image, lsp.image);
        assert_eq!(resolved.bin, lsp.bin);
        assert_eq!(resolved.args, lsp.args);
    }

    #[test]
    fn resolve_toolchain_lsp_unknown_is_none() {
        let toolchain = Toolchain {
            name: "custom".to_string(),
            image: "x".to_string(),
            env: BTreeMap::default(),
            lsp: None,
        };
        let ctx = make_ctx();
        let result = resolve_toolchain_lsp(&toolchain, &ctx);
        assert!(result.is_none());
    }

    // ===== build_sandbox_pod LSP =====

    #[test]
    fn build_sandbox_pod_derived_lsp_volume_and_env() {
        let sandbox = make_sandbox("sb", vec![], None);
        let project = make_project_with_languages(&["rust"]);
        let ctx = make_ctx();

        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);

        let volumes = pod
            .spec
            .as_ref()
            .unwrap()
            .volumes
            .as_ref()
            .expect("should have volumes");

        let names: Vec<_> = volumes.iter().map(|v| v.name.as_str()).collect();
        assert!(names.contains(&"toolchain-rust-lsp"));

        let lsp_vol = volumes
            .iter()
            .find(|v| v.name == "toolchain-rust-lsp")
            .expect("should have toolchain-rust-lsp volume");
        let src = lsp_vol
            .image
            .as_ref()
            .expect("toolchain-rust-lsp should have image source");
        assert_eq!(src.reference, Some(ctx.lsp_image_rust.clone()));
        assert_eq!(src.pull_policy, Some("IfNotPresent".to_string()));

        let container = pod.spec.as_ref().unwrap().containers[0].clone();
        let mounts = container
            .volume_mounts
            .as_ref()
            .expect("should have volume_mounts");
        let lsp_mount = mounts
            .iter()
            .find(|m| m.name == "toolchain-rust-lsp")
            .expect("should have toolchain-rust-lsp mount");
        assert_eq!(lsp_mount.mount_path, "/toolchains/rust-lsp");

        let env = container.env.as_ref().expect("should have env");
        let lsp_env = env
            .iter()
            .find(|e| e.name == "VNL_LSP_TOOLCHAINS")
            .expect("should have VNL_LSP_TOOLCHAINS");
        let val = lsp_env
            .value
            .as_ref()
            .expect("VNL_LSP_TOOLCHAINS must have value");
        let entries: Vec<serde_json::Value> =
            serde_json::from_str(val).expect("VNL_LSP_TOOLCHAINS must be valid JSON");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["name"], "rust");
        assert_eq!(
            entries[0]["bin"],
            "/toolchains/rust-lsp/usr/local/bin/rust-analyzer"
        );
        assert!(entries[0]["args"].is_array());
    }

    #[test]
    fn build_sandbox_pod_explicit_lsp_volume_and_env() {
        let lsp = LspSpec {
            image: "custom-lsp:1".to_string(),
            bin: "/toolchains/rust-lsp/custom/bin".to_string(),
            args: vec!["--x".to_string()],
        };
        let rust_tc = Toolchain {
            name: "rust".to_string(),
            image: "rust:slim-trixie".to_string(),
            env: BTreeMap::default(),
            lsp: Some(lsp),
        };
        let sandbox = make_sandbox("sb", vec![rust_tc], None);
        let project = make_project(None);
        let ctx = make_ctx();

        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);

        let volumes = pod
            .spec
            .as_ref()
            .unwrap()
            .volumes
            .as_ref()
            .expect("should have volumes");

        let names: Vec<_> = volumes.iter().map(|v| v.name.as_str()).collect();
        assert!(names.contains(&"toolchain-rust-lsp"));

        let lsp_vol = volumes
            .iter()
            .find(|v| v.name == "toolchain-rust-lsp")
            .expect("should have toolchain-rust-lsp volume");
        let src = lsp_vol
            .image
            .as_ref()
            .expect("toolchain-rust-lsp should have image source");
        assert_eq!(src.reference, Some("custom-lsp:1".to_string()));

        let container = pod.spec.as_ref().unwrap().containers[0].clone();
        let env = container.env.as_ref().expect("should have env");
        let lsp_env = env
            .iter()
            .find(|e| e.name == "VNL_LSP_TOOLCHAINS")
            .expect("should have VNL_LSP_TOOLCHAINS");
        let val = lsp_env
            .value
            .as_ref()
            .expect("VNL_LSP_TOOLCHAINS must have value");
        let entries: Vec<serde_json::Value> =
            serde_json::from_str(val).expect("VNL_LSP_TOOLCHAINS must be valid JSON");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["name"], "rust");
        assert_eq!(entries[0]["bin"], "/toolchains/rust-lsp/custom/bin");
        assert_eq!(entries[0]["args"], serde_json::json!(["--x"]));
        // custom lsp : jamais d'`aux` additionnée (invariant 2, tâche 10 vue-lsp)
        assert!(entries[0].get("aux").is_none());
    }

    #[test]
    fn build_sandbox_pod_no_lsp_when_unknown() {
        let toolchain = Toolchain {
            name: "custom".to_string(),
            image: "x".to_string(),
            env: BTreeMap::default(),
            lsp: None,
        };
        let sandbox = make_sandbox("sb", vec![toolchain], None);
        let project = make_project(None);
        let ctx = make_ctx();

        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);

        let volumes = pod
            .spec
            .as_ref()
            .unwrap()
            .volumes
            .as_ref()
            .expect("should have volumes");

        let names: Vec<_> = volumes.iter().map(|v| v.name.as_str()).collect();
        assert!(!names.contains(&"toolchain-custom-lsp"));

        let container = pod.spec.as_ref().unwrap().containers[0].clone();
        let env = container.env.as_ref().expect("should have env");
        assert!(!env.iter().any(|e| e.name == "VNL_LSP_TOOLCHAINS"));
    }

    #[test]
    fn build_sandbox_pod_lsp_env_order_rust_then_node() {
        let sandbox = make_sandbox("sb", vec![], None);
        let project = make_project_with_languages(&["rust", "js-ts"]);
        let ctx = make_ctx();

        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);

        let container = pod.spec.as_ref().unwrap().containers[0].clone();
        let env = container.env.as_ref().expect("should have env");
        let lsp_env = env
            .iter()
            .find(|e| e.name == "VNL_LSP_TOOLCHAINS")
            .expect("should have VNL_LSP_TOOLCHAINS");
        let val = lsp_env
            .value
            .as_ref()
            .expect("VNL_LSP_TOOLCHAINS must have value");
        let entries: Vec<serde_json::Value> =
            serde_json::from_str(val).expect("VNL_LSP_TOOLCHAINS must be valid JSON");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["name"], "rust");
        assert_eq!(entries[1]["name"], "node");
    }

    /// Parse `VNL_LSP_TOOLCHAINS` du pod construit (mêmes helpers que
    /// `build_sandbox_pod_lsp_env_order_rust_then_node`).
    fn lsp_env_entries(pod: &Pod) -> Vec<serde_json::Value> {
        let container = pod.spec.as_ref().unwrap().containers[0].clone();
        let env = container.env.as_ref().expect("should have env");
        let lsp_env = env
            .iter()
            .find(|e| e.name == "VNL_LSP_TOOLCHAINS")
            .expect("should have VNL_LSP_TOOLCHAINS");
        let val = lsp_env
            .value
            .as_ref()
            .expect("VNL_LSP_TOOLCHAINS must have value");
        serde_json::from_str(val).expect("VNL_LSP_TOOLCHAINS must be valid JSON")
    }

    #[test]
    fn build_sandbox_pod_node_vue_composite_entry_exact() {
        let sandbox = make_sandbox("sb", vec![], None);
        let project = make_project_with_languages(&["js-ts", "vue"]);
        let ctx = make_ctx();

        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);
        let entries = lsp_env_entries(&pod);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["name"], "node");
        assert_eq!(
            entries[0]["bin"],
            "/toolchains/node-lsp/usr/local/bin/vue-language-server"
        );
        assert_eq!(entries[0]["args"], serde_json::json!(["--stdio"]));
        assert_eq!(entries[0]["aux"][0]["role"], "tsserver-forward");
        assert_eq!(
            entries[0]["aux"][0]["bin"],
            "/toolchains/node-lsp/usr/local/bin/typescript-language-server"
        );
        assert_eq!(entries[0]["aux"][0]["args"], serde_json::json!(["--stdio"]));
        assert_eq!(
            entries[0]["aux"][0]["initOptions"]["plugins"][0]["name"],
            "@vue/typescript-plugin"
        );
        assert_eq!(
            entries[0]["aux"][0]["initOptions"]["plugins"][0]["location"],
            "/toolchains/node-lsp/usr/local/lib/node_modules/@vue/language-server"
        );
        // Entrée EXACTEMENT le JSON contrat (aucune clé superflue).
        assert_eq!(
            entries[0],
            serde_json::json!({
                "name": "node",
                "bin": "/toolchains/node-lsp/usr/local/bin/vue-language-server",
                "args": ["--stdio"],
                "aux": [{
                    "role": "tsserver-forward",
                    "bin": "/toolchains/node-lsp/usr/local/bin/typescript-language-server",
                    "args": ["--stdio"],
                    "initOptions": {
                        "plugins": [{
                            "name": "@vue/typescript-plugin",
                            "location": "/toolchains/node-lsp/usr/local/lib/node_modules/@vue/language-server"
                        }]
                    }
                }]
            })
        );

        // Montage `toolchain-node-lsp` toujours là, image ctx.lsp_image_node
        // (inchangé — primaire et aux vivent dans la même image).
        let volumes = pod
            .spec
            .as_ref()
            .unwrap()
            .volumes
            .as_ref()
            .expect("should have volumes");
        let lsp_vol = volumes
            .iter()
            .find(|v| v.name == "toolchain-node-lsp")
            .expect("should have toolchain-node-lsp volume");
        let src = lsp_vol
            .image
            .as_ref()
            .expect("toolchain-node-lsp should have image source");
        assert_eq!(src.reference, Some(ctx.lsp_image_node.clone()));

        let container = pod.spec.as_ref().unwrap().containers[0].clone();
        let mounts = container
            .volume_mounts
            .as_ref()
            .expect("should have volume_mounts");
        let lsp_mount = mounts
            .iter()
            .find(|m| m.name == "toolchain-node-lsp")
            .expect("should have toolchain-node-lsp mount");
        assert_eq!(lsp_mount.mount_path, "/toolchains/node-lsp");
    }

    #[test]
    fn build_sandbox_pod_node_no_vue_no_aux_key() {
        // Garde de non-régression stricte : node sans vue = JSON identique à
        // avant (clé `aux` OMISE, pas `"aux":[]`).
        let sandbox = make_sandbox("sb", vec![], None);
        let project = make_project_with_languages(&["js-ts"]);
        let ctx = make_ctx();

        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);
        let entries = lsp_env_entries(&pod);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["name"], "node");
        assert!(entries[0].get("aux").is_none());
        assert_eq!(
            entries[0]["bin"],
            "/toolchains/node-lsp/usr/local/bin/typescript-language-server"
        );
        assert_eq!(entries[0]["args"], serde_json::json!(["--stdio"]));
    }

    #[test]
    fn build_sandbox_pod_explicit_toolchains_never_volar() {
        // spec.toolchains explicite court-circuite la dérivation : même un
        // `node` nommé explicitement + languages ["vue"] ne reçoit jamais la
        // variante composite (invariant 1).
        let sandbox = make_sandbox("sb", vec![make_node_tc(BTreeMap::default())], None);
        let project = make_project_with_languages(&["vue"]);
        let ctx = make_ctx();

        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);
        let entries = lsp_env_entries(&pod);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["name"], "node");
        assert!(entries[0].get("aux").is_none());
        assert_eq!(
            entries[0]["bin"],
            "/toolchains/node-lsp/usr/local/bin/typescript-language-server"
        );
        assert_eq!(entries[0]["args"], serde_json::json!(["--stdio"]));
    }

    #[test]
    fn build_sandbox_pod_custom_lsp_no_aux() {
        // `toolchain.lsp = Some(...)` : utilisé tel quel, jamais d'`aux`
        // additionnée même en présence de vue (invariant 2).
        let lsp = LspSpec {
            image: "custom-lsp:1".to_string(),
            bin: "/toolchains/node-lsp/custom/bin".to_string(),
            args: vec!["--y".to_string()],
        };
        let node_tc = Toolchain {
            name: "node".to_string(),
            image: "node:trixie-slim".to_string(),
            env: BTreeMap::default(),
            lsp: Some(lsp),
        };
        let sandbox = make_sandbox("sb", vec![node_tc], None);
        let project = make_project_with_languages(&["vue"]);
        let ctx = make_ctx();

        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);
        let entries = lsp_env_entries(&pod);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["name"], "node");
        assert_eq!(entries[0]["bin"], "/toolchains/node-lsp/custom/bin");
        assert_eq!(entries[0]["args"], serde_json::json!(["--y"]));
        assert!(entries[0].get("aux").is_none());
    }

    #[test]
    fn build_sandbox_pod_vue_rust_entry_order() {
        // Ordre de `effective_toolchains` (rust puis node), pas celui de
        // `languages` (["vue", "rust"]).
        let sandbox = make_sandbox("sb", vec![], None);
        let project = make_project_with_languages(&["vue", "rust"]);
        let ctx = make_ctx();

        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);
        let entries = lsp_env_entries(&pod);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["name"], "rust");
        assert_eq!(
            entries[0]["bin"],
            "/toolchains/rust-lsp/usr/local/bin/rust-analyzer"
        );
        assert!(entries[0].get("aux").is_none());
        assert_eq!(entries[1]["name"], "node");
        assert_eq!(
            entries[1]["bin"],
            "/toolchains/node-lsp/usr/local/bin/vue-language-server"
        );
        assert_eq!(entries[1]["aux"][0]["role"], "tsserver-forward");
    }

    // ===== composite docker (feature docker-lsp) =====

    #[test]
    fn build_pod_docker_composite_json() {
        let sandbox = make_sandbox("sb", vec![], None);
        let project = make_project_with_languages(&["dockerfile"]);
        let ctx = make_ctx();

        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);
        let entries = lsp_env_entries(&pod);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["name"], "docker");
        assert_eq!(
            entries[0]["bin"],
            "/toolchains/docker-lsp/usr/local/bin/docker-langserver"
        );
        assert_eq!(entries[0]["args"], serde_json::json!(["--stdio"]));
        assert_eq!(entries[0]["aux"].as_array().expect("aux array").len(), 1);
        assert_eq!(entries[0]["aux"][0]["role"], "diagnostics-merge");
        assert_eq!(
            entries[0]["aux"][0]["bin"],
            "/toolchains/docker-lsp/usr/local/bin/vnl-hadolint-lsp"
        );
        // Le wrapper ne prend aucun argument.
        assert_eq!(entries[0]["aux"][0]["args"], serde_json::json!([]));
        // Pas de clé `initOptions` sur CET aux (défaut Null côté parseur
        // sandbox `LspAux` — contrairement au composite node qui en a une).
        assert!(entries[0]["aux"][0].get("initOptions").is_none());

        // Entrée EXACTEMENT le JSON contrat (aucune clé superflue).
        assert_eq!(
            entries[0],
            serde_json::json!({
                "name": "docker",
                "bin": "/toolchains/docker-lsp/usr/local/bin/docker-langserver",
                "args": ["--stdio"],
                "aux": [{
                    "role": "diagnostics-merge",
                    "bin": "/toolchains/docker-lsp/usr/local/bin/vnl-hadolint-lsp",
                    "args": []
                }]
            })
        );

        // Volumes/mounts : toolchain + LSP dédiés (patron rust/node) — le
        // primaire ET l'aux vivent dans l'image `ctx.lsp_image_docker` montée
        // sur `/toolchains/docker-lsp`.
        let volumes = pod
            .spec
            .as_ref()
            .unwrap()
            .volumes
            .as_ref()
            .expect("should have volumes");

        let tc_vol = volumes
            .iter()
            .find(|v| v.name == "toolchain-docker")
            .expect("should have toolchain-docker volume");
        let src = tc_vol
            .image
            .as_ref()
            .expect("toolchain-docker should have image source");
        assert_eq!(src.reference, Some(ctx.toolchain_image_docker.clone()));

        let lsp_vol = volumes
            .iter()
            .find(|v| v.name == "toolchain-docker-lsp")
            .expect("should have toolchain-docker-lsp volume");
        let src = lsp_vol
            .image
            .as_ref()
            .expect("toolchain-docker-lsp should have image source");
        assert_eq!(src.reference, Some(ctx.lsp_image_docker.clone()));

        let container = pod.spec.as_ref().unwrap().containers[0].clone();
        let mounts = container
            .volume_mounts
            .as_ref()
            .expect("should have volume_mounts");
        let tc_mount = mounts
            .iter()
            .find(|m| m.name == "toolchain-docker")
            .expect("should have toolchain-docker mount");
        assert_eq!(tc_mount.mount_path, "/toolchains/docker");
        let lsp_mount = mounts
            .iter()
            .find(|m| m.name == "toolchain-docker-lsp")
            .expect("should have toolchain-docker-lsp mount");
        assert_eq!(lsp_mount.mount_path, "/toolchains/docker-lsp");
    }

    #[test]
    fn build_pod_vue_and_dockerfile_both_composites() {
        // Les gates volar et hadolint coexistent : chaque aux sur SON toolchain
        // (node ⟹ tsserver-forward, docker ⟹ diagnostics-merge), ordre figé
        // node puis docker.
        let sandbox = make_sandbox("sb", vec![], None);
        let project = make_project_with_languages(&["vue", "dockerfile"]);
        let ctx = make_ctx();

        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);
        let entries = lsp_env_entries(&pod);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["name"], "node");
        assert_eq!(
            entries[0]["bin"],
            "/toolchains/node-lsp/usr/local/bin/vue-language-server"
        );
        assert_eq!(entries[0]["aux"].as_array().expect("node aux").len(), 1);
        assert_eq!(entries[0]["aux"][0]["role"], "tsserver-forward");
        assert_eq!(entries[1]["name"], "docker");
        assert_eq!(
            entries[1]["bin"],
            "/toolchains/docker-lsp/usr/local/bin/docker-langserver"
        );
        assert_eq!(entries[1]["aux"].as_array().expect("docker aux").len(), 1);
        assert_eq!(entries[1]["aux"][0]["role"], "diagnostics-merge");
    }

    #[test]
    fn build_pod_explicit_toolchains_never_composite() {
        // spec.toolchains explicite court-circuite la dérivation : un `docker`
        // nommé explicitement + languages ["dockerfile"] ne reçoit jamais le
        // composite (invariant 1 du patron volar, côté docker) — mono preset.
        let sandbox = make_sandbox("sb", vec![make_docker_tc(BTreeMap::default())], None);
        let project = make_project_with_languages(&["dockerfile"]);
        let ctx = make_ctx();

        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);
        let entries = lsp_env_entries(&pod);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["name"], "docker");
        assert!(entries[0].get("aux").is_none());
        assert_eq!(
            entries[0]["bin"],
            "/toolchains/docker-lsp/usr/local/bin/docker-langserver"
        );
        assert_eq!(entries[0]["args"], serde_json::json!(["--stdio"]));

        // `lsp` custom explicite : jamais d'`aux` non plus (invariant 2 — le
        // garde `lsp.is_none()` de la boucle est redondant avec le gate
        // `hadolint` mais explicite la règle, cf. build_sandbox_pod_custom_lsp_no_aux).
        let lsp = LspSpec {
            image: "custom-lsp:1".to_string(),
            bin: "/toolchains/docker-lsp/custom/bin".to_string(),
            args: vec!["--z".to_string()],
        };
        let docker_tc = Toolchain {
            name: "docker".to_string(),
            image: "toolchains-docker:test".to_string(),
            env: BTreeMap::default(),
            lsp: Some(lsp),
        };
        let sandbox = make_sandbox("sb", vec![docker_tc], None);
        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);
        let entries = lsp_env_entries(&pod);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["name"], "docker");
        assert_eq!(entries[0]["bin"], "/toolchains/docker-lsp/custom/bin");
        assert_eq!(entries[0]["args"], serde_json::json!(["--z"]));
        assert!(entries[0].get("aux").is_none());
    }

    // ===== python-support (toolchain python, composite pyright/ruff, cache pip) =====

    #[test]
    fn toolchain_preset_python_env() {
        // Preset python (feature python-support) : PATH {root}/usr/local/bin +
        // /home/vanyline/.local/bin (user-site du PVC Owner — littéral, pas de
        // {root} qui viserait le volume toolchain read-only), LD_LIBRARY_PATH
        // standard des images à runtime, PYTHONUSERBASE/PIP_USER pour le
        // fallback « pip install sans venv ». Exactement 4 clés ; substitutions
        // {root} faites, literals intacts.
        let toolchain = Toolchain {
            name: "python".to_string(),
            image: "toolchains-python:test".to_string(),
            env: BTreeMap::default(),
            lsp: None,
        };
        let env = resolve_toolchain_env(&toolchain);
        assert_eq!(
            env.get("PATH").expect("must have PATH"),
            "/toolchains/python/usr/local/bin:/home/vanyline/.local/bin"
        );
        assert_eq!(
            env.get("LD_LIBRARY_PATH")
                .expect("must have LD_LIBRARY_PATH"),
            "/toolchains/python/usr/lib/x86_64-linux-gnu:/toolchains/python/usr/lib/aarch64-linux-gnu:/toolchains/python/usr/local/lib"
        );
        assert_eq!(
            env.get("PYTHONUSERBASE").expect("must have PYTHONUSERBASE"),
            "/home/vanyline/.local"
        );
        assert_eq!(env.get("PIP_USER").expect("must have PIP_USER"), "1");
        // Aucune autre clé.
        assert_eq!(env.len(), 4);
    }

    #[test]
    fn effective_toolchains_derives_python() {
        // Le marqueur `python` (détection tâche 01) implique le toolchain
        // `python` (feature python-support).
        let sandbox = make_sandbox("sb", vec![], None);
        let project = make_project_with_languages(&["python"]);
        let ctx = make_ctx();

        let result = effective_toolchains(&sandbox, &project, &ctx);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].name, "python");
        assert_eq!(result[0].image, ctx.toolchain_image_python);
        assert!(result[0].env.is_empty());
        assert!(result[0].lsp.is_none());
    }

    #[test]
    fn effective_toolchains_python_full_order() {
        // Ordre figé complet de la dérivation (rust, node, python, docker) —
        // push séquentiel sur l'axe des `languages`, pas l'ordre des marqueurs
        // d'entrée (volontairement non conforme ici).
        let sandbox = make_sandbox("sb", vec![], None);
        let project =
            make_project_with_languages(&["dockerfile", "python", "vue", "js-ts", "rust"]);
        let ctx = make_ctx();

        let result = effective_toolchains(&sandbox, &project, &ctx);
        let names: Vec<_> = result.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["rust", "node", "python", "docker"]);
    }

    #[test]
    fn resolve_toolchain_lsp_preset_python() {
        let toolchain = Toolchain {
            name: "python".to_string(),
            image: "toolchains-python:test".to_string(),
            env: BTreeMap::default(),
            lsp: None,
        };
        let ctx = make_ctx();
        let result = resolve_toolchain_lsp(&toolchain, &ctx);
        assert!(result.is_some());
        let resolved = result.unwrap();
        assert_eq!(resolved.image, ctx.lsp_image_python);
        assert_eq!(
            resolved.bin,
            "/toolchains/python-lsp/usr/local/bin/pyright-langserver"
        );
        assert_eq!(resolved.args, vec!["--stdio".to_string()]);

        // `lsp` custom explicite : verbatim (patron des tests rust/node/docker).
        let lsp = LspSpec {
            image: "custom-lsp:1".to_string(),
            bin: "/toolchains/python-lsp/custom/bin".to_string(),
            args: vec!["--w".to_string()],
        };
        let toolchain = Toolchain {
            name: "python".to_string(),
            image: "toolchains-python:test".to_string(),
            env: BTreeMap::default(),
            lsp: Some(lsp.clone()),
        };
        let resolved = resolve_toolchain_lsp(&toolchain, &ctx).expect("custom lsp wins");
        assert_eq!(resolved.image, lsp.image);
        assert_eq!(resolved.bin, lsp.bin);
        assert_eq!(resolved.args, lsp.args);
    }

    #[test]
    fn build_pod_python_composite_json() {
        let sandbox = make_sandbox("sb", vec![], None);
        let project = make_project_with_languages(&["python"]);
        let ctx = make_ctx();

        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);
        let entries = lsp_env_entries(&pod);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["name"], "python");
        assert_eq!(
            entries[0]["bin"],
            "/toolchains/python-lsp/usr/local/bin/pyright-langserver"
        );
        assert_eq!(entries[0]["args"], serde_json::json!(["--stdio"]));
        assert_eq!(entries[0]["aux"].as_array().expect("aux array").len(), 1);
        assert_eq!(entries[0]["aux"][0]["role"], "diagnostics-merge");
        assert_eq!(
            entries[0]["aux"][0]["bin"],
            "/toolchains/python-lsp/usr/local/bin/vnl-ruff-lsp"
        );
        // Le wrapper ne prend aucun argument.
        assert_eq!(entries[0]["aux"][0]["args"], serde_json::json!([]));
        // Pas de clé `initOptions` sur CET aux (contrat JSON interne, mêmes
        // clés role/bin/args que l'aux hadolint — l'auto-découverte .venv /
        // python3+user-site du primaire suffit).
        assert!(entries[0]["aux"][0].get("initOptions").is_none());

        // Entrée EXACTEMENT le JSON contrat (aucune clé superflue).
        assert_eq!(
            entries[0],
            serde_json::json!({
                "name": "python",
                "bin": "/toolchains/python-lsp/usr/local/bin/pyright-langserver",
                "args": ["--stdio"],
                "aux": [{
                    "role": "diagnostics-merge",
                    "bin": "/toolchains/python-lsp/usr/local/bin/vnl-ruff-lsp",
                    "args": []
                }]
            })
        );

        // Volumes/mounts : toolchain + LSP dédiés (patron rust/node/docker) —
        // le primaire ET l'aux vivent dans l'image `ctx.lsp_image_python`
        // montée sur `/toolchains/python-lsp`.
        let volumes = pod
            .spec
            .as_ref()
            .unwrap()
            .volumes
            .as_ref()
            .expect("should have volumes");

        let tc_vol = volumes
            .iter()
            .find(|v| v.name == "toolchain-python")
            .expect("should have toolchain-python volume");
        let src = tc_vol
            .image
            .as_ref()
            .expect("toolchain-python should have image source");
        assert_eq!(src.reference, Some(ctx.toolchain_image_python.clone()));

        let lsp_vol = volumes
            .iter()
            .find(|v| v.name == "toolchain-python-lsp")
            .expect("should have toolchain-python-lsp volume");
        let src = lsp_vol
            .image
            .as_ref()
            .expect("toolchain-python-lsp should have image source");
        assert_eq!(src.reference, Some(ctx.lsp_image_python.clone()));

        let container = pod.spec.as_ref().unwrap().containers[0].clone();
        let mounts = container
            .volume_mounts
            .as_ref()
            .expect("should have volume_mounts");
        let tc_mount = mounts
            .iter()
            .find(|m| m.name == "toolchain-python")
            .expect("should have toolchain-python mount");
        assert_eq!(tc_mount.mount_path, "/toolchains/python");
        let lsp_mount = mounts
            .iter()
            .find(|m| m.name == "toolchain-python-lsp")
            .expect("should have toolchain-python-lsp mount");
        assert_eq!(lsp_mount.mount_path, "/toolchains/python-lsp");
    }

    #[test]
    fn build_sandbox_pod_python_explicit_never_ruff_aux() {
        // spec.toolchains explicite court-circuite la dérivation : un `python`
        // nommé explicitement + languages ["python"] ne reçoit jamais le
        // composite (invariant 1 du patron volar/hadolint, côté python) — mono
        // preset pyright, pas d'`aux`.
        let python_tc = Toolchain {
            name: "python".to_string(),
            image: "IMG-PYTHON-EXPLICIT".to_string(),
            env: BTreeMap::default(),
            lsp: None,
        };
        let sandbox = make_sandbox("sb", vec![python_tc], None);
        let project = make_project_with_languages(&["python"]);
        let ctx = make_ctx();

        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);
        let entries = lsp_env_entries(&pod);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["name"], "python");
        assert!(entries[0].get("aux").is_none());
        assert_eq!(
            entries[0]["bin"],
            "/toolchains/python-lsp/usr/local/bin/pyright-langserver"
        );
        assert_eq!(entries[0]["args"], serde_json::json!(["--stdio"]));
    }

    #[test]
    fn build_sandbox_pod_python_custom_lsp_no_aux() {
        // `toolchain.lsp = Some(...)` : utilisé tel quel, jamais d'`aux`
        // additionnée même en présence de python (invariant 2).
        let lsp = LspSpec {
            image: "custom-lsp:1".to_string(),
            bin: "/toolchains/python-lsp/custom/bin".to_string(),
            args: vec!["--y".to_string()],
        };
        let python_tc = Toolchain {
            name: "python".to_string(),
            image: "IMG-PYTHON-EXPLICIT".to_string(),
            env: BTreeMap::default(),
            lsp: Some(lsp),
        };
        let sandbox = make_sandbox("sb", vec![python_tc], None);
        let project = make_project_with_languages(&["python"]);
        let ctx = make_ctx();

        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);
        let entries = lsp_env_entries(&pod);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["name"], "python");
        assert_eq!(entries[0]["bin"], "/toolchains/python-lsp/custom/bin");
        assert_eq!(entries[0]["args"], serde_json::json!(["--y"]));
        assert!(entries[0].get("aux").is_none());
    }

    #[test]
    fn build_sandbox_pod_python_rust_entry_order() {
        // Ordre de `effective_toolchains` (rust puis python), pas celui de
        // `languages` (["python", "rust"]).
        let sandbox = make_sandbox("sb", vec![], None);
        let project = make_project_with_languages(&["python", "rust"]);
        let ctx = make_ctx();

        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);
        let entries = lsp_env_entries(&pod);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["name"], "rust");
        assert_eq!(
            entries[0]["bin"],
            "/toolchains/rust-lsp/usr/local/bin/rust-analyzer"
        );
        assert!(entries[0].get("aux").is_none());
        assert_eq!(entries[1]["name"], "python");
        assert_eq!(
            entries[1]["bin"],
            "/toolchains/python-lsp/usr/local/bin/pyright-langserver"
        );
        assert_eq!(entries[1]["aux"][0]["role"], "diagnostics-merge");
    }

    #[test]
    fn build_sandbox_pod_python_path_env_aggregation() {
        // Fige l'ordre d'`aggregate_toolchain_env` : segment rust, puis segment
        // python COMPLET (avec son /home/vanyline/.local/bin), puis BASE_PATH ;
        // PYTHONUSERBASE/PIP_USER posés tels quels dans l'env.
        let sandbox = make_sandbox("sb", vec![], None);
        let project = make_project_with_languages(&["rust", "python"]);
        let ctx = make_ctx();

        let pod = build_sandbox_pod(&sandbox, &project, &ctx, None);
        let container = pod.spec.as_ref().unwrap().containers[0].clone();
        let env = container.env.as_ref().expect("should have env");

        let path = env
            .iter()
            .find(|e| e.name == "PATH")
            .expect("must have PATH");
        assert_eq!(
            path.value.as_deref(),
            Some(
                "/toolchains/rust/usr/local/cargo/bin:/toolchains/rust/usr/bin:/toolchains/python/usr/local/bin:/home/vanyline/.local/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
            )
        );

        let userbase = env
            .iter()
            .find(|e| e.name == "PYTHONUSERBASE")
            .expect("must have PYTHONUSERBASE");
        assert_eq!(userbase.value, Some("/home/vanyline/.local".to_string()));
        let pip_user = env
            .iter()
            .find(|e| e.name == "PIP_USER")
            .expect("must have PIP_USER");
        assert_eq!(pip_user.value, Some("1".to_string()));
    }

    #[test]
    fn cache_env_var_pip() {
        assert_eq!(
            cache_env_var("pip"),
            Some(("PIP_CACHE_DIR", "/project-cache/pip".to_string()))
        );
        assert_eq!(cache_env_var("inconnu"), None);
        // Inchangés (pas de test dédié préexistant pour `cache_env_var` seul —
        // asserts repris ici) : cargo/pnpm.
        assert_eq!(
            cache_env_var("cargo"),
            Some(("CARGO_HOME", "/project-cache/cargo".to_string()))
        );
        assert_eq!(
            cache_env_var("pnpm"),
            Some((
                "npm_config_store_dir",
                "/project-cache/pnpm-store".to_string()
            ))
        );
    }

    // Scenarios de sandbox.sdd sans test existant (tâche « Convertir en tests unitaires … »).

    fn offline_client() -> Client {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let config = kube::Config::new(
            "http://127.0.0.1:9"
                .parse()
                .expect("URI morte syntaxiquement valide"),
        );
        Client::try_from(config).expect("client hors connexion")
    }

    fn offline_ctx() -> Arc<Context> {
        Arc::new(Context {
            client: offline_client(),
            token_issuer: None,
            ops_allowed_namespaces: Vec::new(),
            default_image: "img:tag".to_string(),
            toolchain_image_rust: String::new(),
            toolchain_image_node: String::new(),
            toolchain_image_docker: String::new(),
            toolchain_image_python: String::new(),
            lsp_image_rust: String::new(),
            lsp_image_node: String::new(),
            lsp_image_docker: String::new(),
            lsp_image_python: String::new(),
            vscode_image: String::new(),
        })
    }

    #[test]
    fn agregat_collision_non_path_derniere_gagne() {
        let a = make_rust_tc(std::collections::BTreeMap::from([(
            "FOO".to_string(),
            "from-a".to_string(),
        )]));
        let b = make_node_tc(std::collections::BTreeMap::from([(
            "FOO".to_string(),
            "from-b".to_string(),
        )]));
        let env = aggregate_toolchain_env(&[a, b]);
        let foo: Vec<&EnvVar> = env.iter().filter(|e| e.name == "FOO").collect();
        assert_eq!(foo.len(), 1, "une seule entrée FOO agrégée");
        assert_eq!(
            foo[0].value.as_deref(),
            Some("from-b"),
            "dernière toolchain gagnante"
        );
        let foo_idx = env.iter().position(|e| e.name == "FOO").expect("FOO");
        let path_idx = env.iter().position(|e| e.name == "PATH").expect("PATH");
        assert!(foo_idx > path_idx, "FOO posée après PATH");
    }

    #[test]
    fn job_checkout_default_branch_vide_non_passe() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let mut project = make_project(None);
        project.spec.default_branch = Some(String::new());
        let job = build_checkout_job(&sandbox, &project, &make_job_ctx());
        let pod_spec = job.spec.as_ref().unwrap().template.spec.as_ref().unwrap();
        let command = pod_spec.containers[0].command.as_ref().unwrap();
        assert!(
            !command.iter().any(|a| a == "--default-branch"),
            "le vide est traité comme absent"
        );
    }

    #[test]
    fn status_failed_ready_false_not_running() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let status = compute_status(&sandbox, "Failed", None);
        assert_eq!(status.phase.as_deref(), Some("Failed"));
        let ready = &status.conditions[0];
        assert_eq!(ready.type_, "Ready");
        assert_eq!(ready.status, "False");
        assert_eq!(ready.reason, "NotRunning");
    }

    #[test]
    fn status_service_toujours_pose_et_generation_suivie() {
        let mut sandbox = make_sandbox("demo-branch", vec![], None);
        sandbox.meta_mut().generation = Some(3);
        for phase in ["Provisioning", "Running", "Suspended", "Failed"] {
            let status = compute_status(&sandbox, phase, None);
            assert_eq!(
                status.service.as_deref(),
                Some("sandbox-demo-branch"),
                "{phase}"
            );
            assert_eq!(status.conditions[0].observed_generation, Some(3), "{phase}");
        }
    }

    #[tokio::test]
    async fn error_policy_worktree_pending_requeue_dix_secondes() {
        let err = ControllerError::WorktreeRemovalPending {
            sandbox: "demo-branch".to_string(),
        };
        let action = error_policy(
            Arc::new(make_sandbox("demo-branch", vec![], None)),
            &err,
            offline_ctx(),
        );
        assert_eq!(action, Action::requeue(Duration::from_secs(10)));
    }

    #[tokio::test]
    async fn error_policy_project_not_ready_requeue_quinze_secondes() {
        let err = ControllerError::ProjectNotReady {
            project: "demo".to_string(),
            sandbox: "demo-branch".to_string(),
        };
        let action = error_policy(
            Arc::new(make_sandbox("demo-branch", vec![], None)),
            &err,
            offline_ctx(),
        );
        assert_eq!(action, Action::requeue(Duration::from_secs(15)));
    }

    #[tokio::test]
    async fn error_policy_erreur_courante_requeue_trente_secondes() {
        let sb = || Arc::new(make_sandbox("demo-branch", vec![], None));
        let errors = [
            ControllerError::OwnerNotReady {
                owner: "alice".to_string(),
                project: "demo".to_string(),
            },
            ControllerError::Finalizer("boom".to_string()),
        ];
        for err in &errors {
            assert_eq!(
                error_policy(sb(), err, offline_ctx()),
                Action::requeue(Duration::from_secs(30))
            );
        }
    }

    #[test]
    fn ingress_annotation_certmanager_ecrase_celle_de_l_application() {
        let sandbox = make_sandbox("demo-branch", vec![], None);
        let mut app = make_application("main");
        app.spec.ingress_annotations = BTreeMap::from([(
            "cert-manager.io/cluster-issuer".to_string(),
            "app-issuer-custom".to_string(),
        )]);
        let ingress = build_sandbox_ingress(&sandbox, &app);
        let annotations = ingress
            .metadata
            .annotations
            .expect("should have annotations");
        assert_eq!(
            annotations
                .get("cert-manager.io/cluster-issuer")
                .map(String::as_str),
            Some(app.spec.tls_issuer_name.as_str()),
            "la valeur dérivée de tls_issuer_name écrase l'annotation de l'Application"
        );
    }
}
