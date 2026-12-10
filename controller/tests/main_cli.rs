//! Tests CLI SANS cluster du binaire `vanyline-controller` (spec :
//! `controller/src/main.sdd`). L'absence de cluster est l'entrée de ces tests :
//! `--help` et `--crds` retournent avant tout contact avec l'apiserver.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::assert_is_empty
    )
)]

use std::process::Command;

// Scenario: cli_aide_liste_les_dix_sept_drapeaux
#[test]
fn cli_aide_liste_les_dix_sept_drapeaux() {
    let out = Command::new(env!("CARGO_BIN_EXE_vanyline-controller"))
        .arg("--help")
        .output()
        .expect("lancement de vanyline-controller --help");
    assert_eq!(
        out.status.code(),
        Some(0),
        "code de sortie 0 attendu ; stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("vanyline-controller"),
        "le nom de commande figure dans l'aide : {stdout}"
    );
    for flag in [
        "--crds",
        "--sandbox-image-tag",
        "--sandbox-image-repo",
        "--toolchain-image-rust",
        "--toolchain-image-node",
        "--toolchain-image-docker",
        "--toolchain-image-python",
        "--lsp-image-rust",
        "--lsp-image-node",
        "--lsp-image-docker",
        "--lsp-image-python",
        "--vscode-image",
        "--app-image-tag",
        "--app-image-repo",
        "--restate-image",
        "--sa-issuer",
        "--ops-allowed-namespaces",
    ] {
        assert!(
            stdout.contains(flag),
            "le drapeau {flag} doit figurer dans l'aide : {stdout}"
        );
    }
}
