//! Les toolsets de catalogue par lesquels les agents de `app` agissent — contrat :
//! `./toolsets.sdd`. Deux toolsets dans cette passe : `G_vanyline_resources`
//! (dépendance `resources`, tous les écrans) et `G_vanyline_sandbox` (dépendance
//! `sandbox`, écran sandbox seulement — source portée par `vanyline-lib`).

use lymaille::{RoleDecl, Toolset};
use miryad_core::lymaille::store::publish::{Provenance, ensure_toolset};
use sea_orm::DatabaseConnection;
use vanyline_lib::sandbox_toolset::{
    SANDBOX_DEPENDENCY, SANDBOX_TOOLSET_DESCRIPTION, SANDBOX_TOOLSET_SOURCE,
    SANDBOX_TOOLSET_VERSION,
};

/// Identifiant du toolset des ressources — nommé par tous les contextes d'écran
/// (`toolsets.sdd` `Exposes`, `dsd/app/sessions.md#DEC-12`).
pub(crate) const G_VANYLINE_RESOURCES: &str = "G_vanyline_resources";
/// Identifiant du toolset de la sandbox — nommé par le seul `H_sandbox_…`
/// (`toolsets.sdd` `Exposes`, `dsd/app/sessions.md#DEC-12`).
pub(crate) const G_VANYLINE_SANDBOX: &str = "G_vanyline_sandbox";
/// Version du contrat des fonctions du toolset des ressources (`toolsets.sdd` `Must`) :
/// les sept fonctions du module `resources`, mêmes noms et mêmes arités.
const VERSION_RESSOURCES: &str = "1.0.0";
/// Description du toolset des ressources — non blanche (une description blanche est
/// refusée à la construction d'un `Toolset` lymaille).
const DESCRIPTION_RESSOURCES: &str = "Ressources de l'application : décrire, lister, lire, créer, mettre à jour et supprimer les entités enregistrées.";

/// Publie les toolsets du catalogue, de façon idempotente, avec la provenance du
/// catalogue : mêmes règles que les agents (une ligne modifiée ou créée par un
/// administrateur reste intacte).
///
/// # Errors
///
/// [`crate::error::AppError::InternalError`] citant `VNL-APP-SES-108` quand une
/// publication est refusée (source qui ne passe pas `check_toolset`) ou que la base
/// panche — le démarrage échoue (`toolsets.sdd` `Must`).
pub(crate) async fn publier_toolsets(
    db: &DatabaseConnection,
    provenance: &Provenance,
) -> Result<(), crate::error::AppError> {
    let ressources = Toolset::new(
        G_VANYLINE_RESOURCES.to_string(),
        DESCRIPTION_RESSOURCES.to_string(),
        vynil_core::Semver::parse(VERSION_RESSOURCES).map_err(panne_crate)?,
        include_str!("./resources_toolset.rhai").to_string(),
    )
    .map_err(panne_crate)?
    .with_dependency("resources".to_string())
    .map_err(panne_crate)?;
    // Le rôle MCP `sandbox` est déclaré sur le toolset : miryad-core 0.5 ne monte un
    // rôle que s'il est déclaré (`role_requirements` ne lit que `toolset.roles()`) —
    // sans lui, la dépendance `sandbox` ne se résout jamais et le toolset est omis.
    // Optionnel : une sandbox injoignable ouvre la session avec un avis, pas d'échec.
    let sandbox = Toolset::new(
        G_VANYLINE_SANDBOX.to_string(),
        SANDBOX_TOOLSET_DESCRIPTION.to_string(),
        vynil_core::Semver::parse(SANDBOX_TOOLSET_VERSION).map_err(panne_crate)?,
        SANDBOX_TOOLSET_SOURCE.to_string(),
    )
    .map_err(panne_crate)?
    .with_dependency(SANDBOX_DEPENDENCY.to_string())
    .map_err(panne_crate)?
    .with_role(RoleDecl::new(SANDBOX_DEPENDENCY.to_string(), false))
    .map_err(panne_crate)?;
    ensure_toolset(db, provenance, &ressources)
        .await
        .map(|_| ())
        .map_err(panne_crate)?;
    ensure_toolset(db, provenance, &sandbox)
        .await
        .map(|_| ())
        .map_err(panne_crate)?;
    Ok(())
}

/// Panne de publication ou de construction d'une définition — implémentation interne à
/// l'app, jamais un refus d'appel utilisateur ; même identifiant que le catalogue
/// (`toolsets.sdd` `Must` : le démarrage échoue).
fn panne_crate(cause: impl std::fmt::Display) -> crate::error::AppError {
    crate::error::AppError::InternalError(format!(
        "VNL-APP-SES-108: toolsets — publication refusée: {cause}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::{Arc, Mutex};

    use crate::db::test_support::real_db;
    use lymaille::Toolset;
    use lymaille::{
        CancelHandle, Capabilities, ContextLevel, ManualClock, Redactor, RunEnv, RunStatus,
        Scratchpad, ScratchpadEngine, ScratchpadLimits, Timestamp, ToolsetContext, assemble,
    };
    use miryad_core::lymaille::definitions::toolset;
    use sea_orm::{ActiveValue::NotSet, ActiveValue::Set};
    use sea_orm::{ColumnTrait, ConnectionTrait as _, EntityTrait, QueryFilter, Statement};

    /// Provenance de test — la marque `vanyline` du catalogue.
    fn provenance(version: &str) -> Provenance {
        Provenance {
            source: "vanyline".to_string(),
            version: version.to_string(),
        }
    }

    /// Lecture brute de `managed_by` : la colonne ne vit pas dans le `Model` de
    /// l'entité (elle appartient à la publication de miryad-core, `publish.rs`) — même
    /// lecture brute que `publish.rs` (`Query` + `try_get`), ici via le précédent de
    /// l'app `Statement::from_sql_and_values` + `query_one_raw`.
    async fn managed_by(db: &DatabaseConnection, id: &str) -> Option<String> {
        let stmt = Statement::from_sql_and_values(
            db.get_database_backend(),
            "SELECT managed_by FROM miryad_lymaille_catalog_toolsets WHERE toolset_id = ?",
            [id.to_string().into()],
        );
        db.query_one_raw(stmt)
            .await
            .expect("la lecture brute réussit")
            .and_then(|ligne| {
                ligne
                    .try_get_by_index::<Option<String>>(0)
                    .expect("managed_by est une colonne texte nullable")
            })
    }

    /// La ligne du toolset `id` : `(version, active)` tels que stockés.
    async fn ligne(db: &DatabaseConnection, id: &str) -> Option<(String, serde_json::Value)> {
        toolset::Entity::find()
            .filter(toolset::Column::ToolsetId.eq(id))
            .one(db)
            .await
            .expect("la lecture réussit")
            .map(|ligne| {
                (
                    ligne.version,
                    ligne.active.expect("la version active est posée"),
                )
            })
    }

    /// Scenario « les toolsets sont publiés » (adapté à cette passe : deux toolsets —
    /// `G_vanyline_ui`, `G_vanyline_artifacts` et `G_vanyline_specdd` sont les passes
    /// suivantes de `toolsets.sdd` `Tasks`) : une base vide, deux exécutions, exactement
    /// les deux toolsets, gérés par `vanyline`, et la seconde exécution ne change rien.
    #[tokio::test]
    async fn les_toolsets_sont_publies() {
        let db = real_db().await;
        publier_toolsets(&db, &provenance(env!("CARGO_PKG_VERSION")))
            .await
            .expect("première publication");
        publier_toolsets(&db, &provenance(env!("CARGO_PKG_VERSION")))
            .await
            .expect("seconde publication — idempotente");

        let noms: Vec<String> = toolset::Entity::find()
            .all(&db)
            .await
            .expect("la lecture réussit")
            .into_iter()
            .map(|ligne| ligne.toolset_id)
            .collect();
        let mut expectes = vec![
            G_VANYLINE_RESOURCES.to_string(),
            G_VANYLINE_SANDBOX.to_string(),
        ];
        expectes.sort();
        let mut observes = noms.clone();
        observes.sort();
        assert_eq!(
            observes, expectes,
            "exactement les deux toolsets de cette passe, sans doublon"
        );
        for id in [&G_VANYLINE_RESOURCES, &G_VANYLINE_SANDBOX] {
            assert_eq!(
                managed_by(&db, id).await.as_deref(),
                Some("vanyline"),
                "{id} est géré par vanyline"
            );
        }

        // Le toolset des ressources dépend de `resources`, sans rôle ; celui de la
        // sandbox dépend de la capacité `sandbox` et déclare son rôle MCP optionnel
        // (miryad-core 0.5 ne monte un rôle que s'il est déclaré sur le toolset — sans
        // lui la dépendance ne se résout jamais).
        let (_, brut) = ligne(&db, G_VANYLINE_RESOURCES)
            .await
            .expect("le toolset des ressources est publié");
        let resources: Toolset =
            serde_json::from_value(brut).expect("la colonne active relit un Toolset");
        assert_eq!(
            resources.dependencies().iter().collect::<Vec<_>>(),
            vec![&"resources".to_string()],
            "dépendance `resources`"
        );
        assert!(
            resources.roles().is_empty(),
            "`resources` n'est pas un rôle MCP"
        );
        let (_, sandbox) = ligne(&db, G_VANYLINE_SANDBOX)
            .await
            .expect("le toolset sandbox est publié");
        let sandbox: Toolset =
            serde_json::from_value(sandbox).expect("la colonne active relit un Toolset");
        assert_eq!(
            sandbox.dependencies().iter().collect::<Vec<_>>(),
            vec![&SANDBOX_DEPENDENCY.to_string()],
            "dépendance `sandbox`"
        );
        let role = sandbox
            .roles()
            .get(SANDBOX_DEPENDENCY)
            .expect("le rôle MCP `sandbox` est déclaré");
        assert!(
            !role.required(),
            "le rôle est optionnel : une sandbox injoignable ouvre la session"
        );
        assert_eq!(
            sandbox.source(),
            SANDBOX_TOOLSET_SOURCE,
            "source, version et description portent celles de vanyline-lib"
        );
        assert_eq!(sandbox.version().to_string(), SANDBOX_TOOLSET_VERSION);
        assert_eq!(sandbox.description(), SANDBOX_TOOLSET_DESCRIPTION);
    }

    /// Scenario « le toolset d'un administrateur reste intact » : une ligne
    /// `G_vanyline_sandbox` posée hors gestion (administrateur) traverse une
    /// publication à version supérieure inchangée.
    #[tokio::test]
    async fn le_toolset_d_un_administrateur_reste_intact() {
        let db = real_db().await;
        let admin = Toolset::new(
            G_VANYLINE_SANDBOX.to_string(),
            "redéfinition de l'administrateur".to_string(),
            vynil_core::Semver::parse("0.1.0").expect("une version s'écrit"),
            "fn ping() { 1 }".to_string(),
        )
        .expect("la définition de l'administrateur se construit");
        toolset::Entity::insert(toolset::ActiveModel {
            id: NotSet,
            toolset_id: Set(G_VANYLINE_SANDBOX.to_string()),
            version: Set("0.1.0".to_string()),
            active: Set(Some(
                serde_json::to_value(&admin).expect("la définition se sérialise"),
            )),
            draft: NotSet,
            created_at: Set(chrono::Utc::now()),
        })
        .exec(&db)
        .await
        .expect("l'administrateur pose sa ligne avant la publication");
        let avant = ligne(&db, G_VANYLINE_SANDBOX)
            .await
            .expect("la ligne est là");

        publier_toolsets(&db, &provenance("99.0.0"))
            .await
            .expect("publication à version supérieure");

        let apres = ligne(&db, G_VANYLINE_SANDBOX)
            .await
            .expect("la ligne de l'administrateur est toujours là");
        assert_eq!(
            avant, apres,
            "la ligne non gérée reste inchangée, même à version supérieure"
        );
        assert_eq!(
            managed_by(&db, G_VANYLINE_SANDBOX).await,
            None,
            "la ligne n'est pas marquée gérée"
        );
        // L'autre toolset, lui, est publié.
        assert!(ligne(&db, G_VANYLINE_RESOURCES).await.is_some());
    }

    /// Le `Must` « une fonction par fonction du module `resources`, mêmes noms et
    /// mêmes arités » : le source déclare exactement `describe/0`, `list/2`,
    /// `list/4`, `get/2`, `create/2`, `update/3`, `delete/2` — `search` n'existe
    /// pas (feature `embedding` non activée).
    #[test]
    fn le_source_resources_declare_les_fonctions_du_module() {
        let source = include_str!("./resources_toolset.rhai");
        let mut declarees: Vec<(String, usize)> = source
            .lines()
            .filter_map(|ligne| {
                let declaration = ligne.trim().strip_prefix("fn ")?;
                let (nom, apres) = declaration.split_once('(')?;
                let params = apres.split(')').next().unwrap_or("");
                let arity = params
                    .split(',')
                    .filter(|param| !param.trim().is_empty())
                    .count();
                Some((nom.trim().to_string(), arity))
            })
            .collect();
        declarees.sort();
        let mut attendues = vec![
            ("create".to_string(), 2usize),
            ("delete".to_string(), 2),
            ("describe".to_string(), 0),
            ("get".to_string(), 2),
            ("list".to_string(), 2),
            ("list".to_string(), 4),
            ("update".to_string(), 3),
        ];
        attendues.sort();
        assert_eq!(declarees, attendues, "mêmes noms et mêmes arités");
        assert!(
            !source
                .lines()
                .any(|ligne| ligne.trim().starts_with("fn search")),
            "`search` n'est pas déclarée (feature `embedding` non activée)"
        );
    }

    // ── Tests d'assemblage du source de `vanyline-lib` (`lib/src/sandbox_toolset.sdd`,
    //    `Can modify` : les tests d'assemblage du source vivent dans `app`, qui dépend
    //    déjà de `lymaille`).

    /// Les 17 outils de la sandbox (`lib/src/sandbox_toolset.sdd` `Must`) : le module
    /// factice enrobe chacun sous son propre nom.
    const OUTILS_SANDBOX: [&str; 17] = [
        "read_file",
        "write_file",
        "edit_file",
        "delete_file",
        "list_directory",
        "find_files",
        "search",
        "execute_command",
        "lsp_diagnostics",
        "lsp_definition",
        "lsp_references",
        "lsp_rename",
        "lsp_document_symbols",
        "lsp_workspace_symbols",
        "inspect_symbol",
        "edit_and_check",
        "code_health",
    ];

    /// Le journal d'un module factice : le nom et l'argument (représentation Rhai) de
    /// chaque appel, dans l'ordre.
    type Journal = Arc<Mutex<Vec<(String, String)>>>;

    /// Le module factice enregistré sous `sandbox` : enregistre le nom et l'argument de
    /// chaque appel, et rend un marqueur qui nomme la fonction.
    fn module_factice_sandbox(journal: &Journal) -> rhai::Shared<rhai::Module> {
        let mut module = rhai::Module::new();
        for nom in OUTILS_SANDBOX {
            let journal = Arc::clone(journal);
            let _enregistrement = rhai::FuncRegistration::new(nom).set_into_module(
                &mut module,
                move |args: rhai::Dynamic| {
                    journal
                        .lock()
                        .expect("le journal se verrouille")
                        .push((nom.to_owned(), args.to_string()));
                    rhai::Dynamic::from(format!("valeur-factice-{nom}"))
                },
            );
        }
        rhai::Shared::new(module)
    }

    /// Le toolset réel `G_vanyline_sandbox`, assemblé par `lymaille::assemble` avec un
    /// module factice enregistré sous `sandbox`, puis le moteur de session construit
    /// sur la présentation rendue.
    fn moteur_du_toolset_assemble(journal: &Journal) -> ScratchpadEngine {
        let toolset = Toolset::new(
            G_VANYLINE_SANDBOX.to_string(),
            SANDBOX_TOOLSET_DESCRIPTION.to_string(),
            vynil_core::Semver::parse(SANDBOX_TOOLSET_VERSION).expect("la version s'écrit"),
            SANDBOX_TOOLSET_SOURCE.to_string(),
        )
        .expect("le toolset se construit")
        .with_dependency(SANDBOX_DEPENDENCY.to_string())
        .expect("la dépendance est distincte du nom du toolset");
        let capacites = Capabilities::compiled()
            .with_module(SANDBOX_DEPENDENCY, module_factice_sandbox(journal))
            .expect("un nom frais au registre");
        let contexte = ToolsetContext::new("ctx-test".to_owned(), ContextLevel::Session)
            .expect("un contexte valide se construit")
            .resolve(Vec::<(String, String, serde_json::Value)>::new())
            .expect("un contexte vide se résout");
        let assemble = assemble(&[toolset], &capacites, &contexte, &ScratchpadLimits::new());
        assert!(
            assemble.failures().is_empty(),
            "l'assemblage ne doit rien omettre : {:?}",
            assemble.failures()
        );
        ScratchpadEngine::builder(ScratchpadLimits::new(), assemble.into_presentation())
            .build()
            .expect("le moteur se construit sur la présentation")
    }

    /// Scenario « le source s'assemble sur la dépendance »
    /// (`lib/src/sandbox_toolset.sdd`) : le source réel est évalué avec un module
    /// factice enregistré sous `sandbox` ; chacune des 17 fonctions atteint la fonction
    /// de son propre nom avec la map inchangée, et sa valeur revient telle quelle.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn le_source_s_assemble_sur_la_dependance() {
        let journal: Journal = Arc::new(Mutex::new(Vec::new()));
        let pad = Scratchpad::new(Arc::new(moteur_du_toolset_assemble(&journal)));

        for nom in OUTILS_SANDBOX {
            let script = format!("{G_VANYLINE_SANDBOX}::{nom}(#{{path: \"a\"}})");
            let redaction = Redactor::new();
            let horloge = ManualClock::new(Timestamp::from_millis(0));
            let annulation = CancelHandle::new();
            let env = RunEnv::new("agent", &redaction, &horloge);
            let sortie = pad.run(&script, &annulation, &env).await;
            assert!(
                matches!(sortie.status(), RunStatus::Ok),
                "`{nom}` doit réussir : {}",
                sortie.text()
            );
            assert_eq!(
                sortie.text(),
                format!("valeur-factice-{nom}"),
                "la valeur du factice revient telle quelle"
            );
        }

        let appels = journal.lock().expect("le journal se verrouille");
        assert_eq!(
            appels.len(),
            OUTILS_SANDBOX.len(),
            "un appel par fonction, rien d'autre"
        );
        for (index, (nom, argument)) in appels.iter().enumerate() {
            assert_eq!(
                nom, OUTILS_SANDBOX[index],
                "chacune atteint la fonction de son propre nom, dans l'ordre des appels"
            );
            assert_eq!(
                argument, "#{\"path\": \"a\"}",
                "`{nom}` transmet la map inchangée"
            );
        }
    }

    /// Le `Must` de `lib/src/sandbox_toolset.sdd` (l'exemple sur une ligne commençant
    /// par `Usage: `) et la tâche `[?]` de la spec : l'introspection du toolset
    /// assemblé rend la documentation et l'usage de `read_file`.
    #[test]
    fn l_introspection_rend_la_documentation_et_l_usage_de_read_file() {
        let journal: Journal = Arc::new(Mutex::new(Vec::new()));
        let moteur = moteur_du_toolset_assemble(&journal);
        let entree = moteur
            .catalog()
            .functions()
            .iter()
            .find(|entree| entree.path() == "G_vanyline_sandbox::read_file")
            .expect("`read_file` est au catalogue du toolset assemblé");
        let doc = entree
            .doc()
            .expect("les commentaires `///` du source sont rendus par l'introspection");
        assert!(
            doc.contains("Usage: read_file(#{path: \"src/main.rs\"})"),
            "la ligne d'usage est dans la documentation : {doc}"
        );
        assert_eq!(
            entree.usage(),
            Some("read_file(#{path: \"src/main.rs\"})"),
            "l'usage est lu dans la documentation (première ligne `Usage: `)"
        );
    }
}
