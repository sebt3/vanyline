//! Sessions navigateur de VS Code : le navigateur ne peut pas poser
//! d'en-tête `Authorization` sur une navigation et un ticket ne sert qu'une
//! fois ; ce module tient les sessions en mémoire, fabrique leur cookie
//! `__Host-` et le reconnaît dans les requêtes (spec : `./session.sdd`). La
//! politique d'accès vit dans `./mod.sdd`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, HeaderValue, header::COOKIE};

/// Nom du cookie de session. Le préfixe `__Host-` empêche une sandbox
/// voisine (même site `<nom>.sandboxes.<hôte>`) de poser un cookie pour
/// celle-ci (`dsd/sandbox/vscode.md`, CON-3).
pub(crate) const SESSION_COOKIE: &str = "__Host-vnl-vscode";

/// Expiration d'inactivité : une session meurt à la première de ces deux
/// échéances sans `touch` (spec `./session.sdd`, `Must`).
pub(crate) const SESSION_IDLE_TTL: Duration = Duration::from_hours(12);

/// Durée de vie absolue depuis l'ouverture, quelle que soit l'activité
/// (décision du 2026-12-10, `dsd/sandbox/vscode.md` FR-8).
pub(crate) const SESSION_MAX_AGE: Duration = Duration::from_hours(168); // 7 j

/// Entrée du magasin : ouverture et dernière consultation, sur l'horloge
/// monotone.
struct SessionEntry {
    created: Instant,
    last_seen: Instant,
}

/// Magasin de sessions en mémoire, clonable : l'état partagé vit derrière
/// `Arc`, jamais sur disque (spec `./session.sdd`, `Must not`).
#[derive(Clone)]
pub(crate) struct SessionStore {
    sessions: Arc<Mutex<HashMap<String, SessionEntry>>>,
    now: Arc<dyn Fn() -> Instant + Send + Sync>,
}

impl Default for SessionStore {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionStore {
    fn from_clock(now: Arc<dyn Fn() -> Instant + Send + Sync>) -> Self {
        Self {
            sessions: Arc::new(Mutex::new(HashMap::new())),
            now,
        }
    }

    /// Magasin vide, horloge monotone réelle.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::from_clock(Arc::new(Instant::now))
    }

    /// Magasin avec horloge injectée — uniquement pour les tests (scénarios
    /// d'expiration de `./session.sdd`).
    #[cfg(test)]
    pub(crate) fn with_clock(now: Arc<dyn Fn() -> Instant + Send + Sync>) -> Self {
        Self::from_clock(now)
    }

    /// Garde d'accès au magasin : une lock empoisonnée garde une map intacte
    /// (les sections critiques n'insertent/retirent que) — on récupère
    /// l'intérieur plutôt que de paniquer (`PoisonError::into_inner`, spec
    /// `./session.sdd`, `Must`).
    fn lock(&self) -> MutexGuard<'_, HashMap<String, SessionEntry>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Ouvre une session et rend sa valeur : 43 caractères alphanumériques
    /// tirés d'une source cryptographique. Les sessions expirées sont
    /// purgées à chaque `open` (spec `./session.sdd`, `Must`).
    #[must_use]
    pub(crate) fn open(&self) -> String {
        use rand::{Rng, distributions::Alphanumeric};

        let now = (self.now)();
        let value: String = rand::thread_rng()
            .sample_iter(&Alphanumeric)
            .take(43)
            .map(|c| c as char)
            .collect();
        let mut sessions = self.lock();
        sessions.retain(|_, entry| !is_expired(entry, now));
        sessions.insert(
            value.clone(),
            SessionEntry {
                created: now,
                last_seen: now,
            },
        );
        value
    }

    /// Vrai si la session existe et n'a pas expiré ; repousse alors son
    /// expiration d'inactivité de [`SESSION_IDLE_TTL`]. Une session expirée
    /// est supprimée à la première consultation.
    pub(crate) fn touch(&self, value: &str) -> bool {
        let now = (self.now)();
        let mut sessions = self.lock();
        match sessions.get_mut(value) {
            Some(entry) if !is_expired(entry, now) => {
                entry.last_seen = now;
                true
            }
            Some(_) => {
                sessions.remove(value);
                false
            }
            None => false,
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.lock().len()
    }
}

/// Expirée à la première de ces deux échéances (spec `./session.sdd`,
/// `Must`) : [`SESSION_IDLE_TTL`] sans `touch`, ou [`SESSION_MAX_AGE`]
/// depuis l'ouverture.
fn is_expired(entry: &SessionEntry, now: Instant) -> bool {
    now.saturating_duration_since(entry.last_seen) >= SESSION_IDLE_TTL
        || now.saturating_duration_since(entry.created) >= SESSION_MAX_AGE
}

/// Valeur de l'en-tête `Set-Cookie` d'une session : exactement
/// `__Host-vnl-vscode=<valeur>; Path=/; Secure; HttpOnly; SameSite=Lax` —
/// ni `Domain`, ni `Max-Age`, ni `Expires` (spec `./session.sdd`, `Must` /
/// `Must not`).
#[must_use]
pub(crate) fn set_cookie_value(value: &str) -> String {
    format!("{SESSION_COOKIE}={value}; Path=/; Secure; HttpOnly; SameSite=Lax")
}

/// Valeur du cookie de session dans les en-têtes `Cookie` d'une requête :
/// nom exact, tous les en-têtes `Cookie`, paires séparées par `;`, espaces
/// autour de la paire ignorés, première occurrence gagne (spec
/// `./session.sdd`, `Must`).
#[must_use]
pub(crate) fn session_from_headers(headers: &HeaderMap) -> Option<&str> {
    for value in headers.get_all(COOKIE) {
        let Ok(value) = value.to_str() else {
            continue;
        };
        for pair in value.split(';') {
            let pair = pair.trim();
            let Some((name, val)) = pair.split_once('=') else {
                continue;
            };
            if name.trim() == SESSION_COOKIE {
                return Some(val.trim());
            }
        }
    }
    None
}

/// Retire le cookie de session des en-têtes `Cookie` : les autres cookies
/// sont conservés dans leur ordre, et l'en-tête `Cookie` est supprimé s'il
/// ne reste rien (spec `./session.sdd`, `Must`).
pub(crate) fn strip_session_cookie(headers: &mut HeaderMap) {
    if !headers.contains_key(COOKIE) {
        return;
    }
    let mut kept: Vec<String> = Vec::new();
    for value in headers.get_all(COOKIE) {
        let Ok(value) = value.to_str() else {
            continue;
        };
        for pair in value.split(';') {
            let pair = pair.trim();
            if pair.is_empty() {
                continue;
            }
            let name = pair.split('=').next().unwrap_or(pair).trim();
            if name != SESSION_COOKIE {
                kept.push(pair.to_string());
            }
        }
    }
    headers.remove(COOKIE);
    if !kept.is_empty()
        && let Ok(value) = HeaderValue::from_str(&kept.join("; "))
    {
        headers.append(COOKIE, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderValue, header::COOKIE};
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Horloge de test : base monotone + décalage réglable.
    struct FakeClock {
        base: Instant,
        offset_ns: AtomicU64,
    }

    impl FakeClock {
        fn advance(&self, delta: Duration) {
            self.offset_ns
                .fetch_add(u64::try_from(delta.as_nanos()).unwrap(), Ordering::SeqCst);
        }
    }

    fn fake_clock() -> (Arc<dyn Fn() -> Instant + Send + Sync>, Arc<FakeClock>) {
        let clock = Arc::new(FakeClock {
            base: Instant::now(),
            offset_ns: AtomicU64::new(0),
        });
        let handle = Arc::clone(&clock);
        // Harnais de test de ./session.sdd : le faux horloge ajoute un offset
        // arbitraire ; un dépassement de `base + offset` exigerait un uptime
        // hors contrat (cf. precedent ws/ticket.rs).
        #[allow(clippy::arithmetic_side_effects)]
        let now: Arc<dyn Fn() -> Instant + Send + Sync> = Arc::new(move || {
            handle.base + Duration::from_nanos(handle.offset_ns.load(Ordering::SeqCst))
        });
        (now, clock)
    }

    // Scenario: session_ouverte_reconnue
    #[test]
    fn session_ouverte_reconnue() {
        let store = SessionStore::new();
        let value = store.open();
        assert!(store.touch(&value));
        assert!(!store.touch("inconnue"));
    }

    // Scenario: valeurs_distinctes_et_opaques
    #[test]
    fn valeurs_distinctes_et_opaques() {
        let store = SessionStore::new();
        let a = store.open();
        let b = store.open();
        assert_ne!(a, b);
        for v in [&a, &b] {
            assert_eq!(v.len(), 43, "valeur de 43 caractères : {v}");
            assert!(v.chars().all(|c| c.is_ascii_alphanumeric()), "{v}");
        }
    }

    // Scenario: session_inactive_expire
    #[test]
    fn session_inactive_expire() {
        let (now, clock) = fake_clock();
        let store = SessionStore::with_clock(now);
        let value = store.open();
        assert_eq!(store.len(), 1);
        clock.advance(SESSION_IDLE_TTL.saturating_add(Duration::from_secs(1)));
        assert!(!store.touch(&value));
        assert_eq!(
            store.len(),
            0,
            "la session expirée est supprimée du magasin"
        );
    }

    // Scenario: activite_repousse_l_expiration
    #[test]
    fn activite_repousse_l_expiration() {
        let (now, clock) = fake_clock();
        let store = SessionStore::with_clock(now);
        let value = store.open();
        clock.advance(Duration::from_hours(11));
        assert!(store.touch(&value));
        // 11 h après le touch : inactivité 11 h < 12 h, âge 22 h < 7 j.
        clock.advance(Duration::from_hours(11));
        assert!(store.touch(&value));
    }

    // Scenario: duree_de_vie_absolue
    #[test]
    fn duree_de_vie_absolue() {
        let (now, clock) = fake_clock();
        let store = SessionStore::with_clock(now);
        let value = store.open();
        // Touchée toutes les 6 h depuis son ouverture.
        for _ in 0..27 {
            clock.advance(Duration::from_hours(6));
            assert!(store.touch(&value));
        }
        // t = 162 h ; juste avant 7 jours (604 800 s) : encore valide.
        clock.advance(Duration::from_secs(21_599));
        assert!(store.touch(&value));
        // Juste après 7 jours : expirée quelle que soit l'activité.
        clock.advance(Duration::from_secs(2));
        assert!(!store.touch(&value));
    }

    // Scenario: cookie_exact
    #[test]
    fn cookie_exact() {
        assert_eq!(
            set_cookie_value("abc"),
            "__Host-vnl-vscode=abc; Path=/; Secure; HttpOnly; SameSite=Lax"
        );
    }

    // Scenario: cookie_retire_sans_toucher_aux_autres
    #[test]
    fn cookie_retire_sans_toucher_aux_autres() {
        let mut headers = HeaderMap::new();
        headers.append(
            COOKIE,
            HeaderValue::from_static("a=1; __Host-vnl-vscode=secret; b=2"),
        );
        strip_session_cookie(&mut headers);
        assert_eq!(
            headers.get(COOKIE),
            Some(&HeaderValue::from_static("a=1; b=2"))
        );

        let mut headers = HeaderMap::new();
        headers.append(COOKIE, HeaderValue::from_static("__Host-vnl-vscode=secret"));
        strip_session_cookie(&mut headers);
        assert!(
            headers.get(COOKIE).is_none(),
            "aucun en-tête Cookie ne reste"
        );
    }
}
