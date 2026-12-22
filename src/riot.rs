//! Riot Client : lance League comme son bouton « Jouer », puis ferme sa fenêtre une fois League ouvert.
//!
//! Riot a coupé le lancement automatique : `--launch-product` (le raccourci du bureau) n'ouvre plus
//! que la page de League dans le Riot Client, il faut encore cliquer sur « Jouer ». On passe donc
//! par l'API locale du Riot Client, celle qu'utilise sa propre fenêtre.

use crate::http::Client;
use crate::lcu::{league_alive, league_running, parse_lockfile, process_running};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const LEAGUE: &str = "/product-launcher/v1/products/league_of_legends/patchlines/live";
/// Le temps de se connecter dans le Riot Client ou d'y finir une mise à jour de League.
const PATIENCE: Duration = Duration::from_secs(15 * 60);
/// Le Riot Client se remontre parfois tout seul quelques secondes après le lancement : on veille un moment.
const CLOSE_FOR: Duration = Duration::from_secs(30);
const TICK: Duration = Duration::from_secs(2);
/// Un appui sur « Jouer » qui n'a rien ouvert au bout d'une minute est refait.
const RETRY: Duration = Duration::from_secs(60);
/// Les réponses attendues sont minuscules.
const MAX: usize = 1024 * 1024;

/// Un seul guetteur à la fois, même si on clique plusieurs fois sur « Lancer League of Legends ».
static WATCHING: AtomicBool = AtomicBool::new(false);

/// Ouvre League. Riot Client déjà ouvert et connecté : League part tout de suite, sans afficher le
/// Riot Client. Sinon on ouvre le Riot Client sur la page de League (connexion, mise à jour…) et un
/// fil appuie sur « Jouer » dès que c'est possible. Dans les deux cas, la fenêtre du Riot Client est
/// fermée (comme avec sa croix) une fois League ouvert.
pub fn launch_league() -> Result<(), String> {
    // League vient d'être fermé et finit de s'arrêter : il faudra appuyer sur « Jouer » juste après.
    let closing = league_alive() && !league_running();
    let launched = RiotClient::open().is_some_and(|rc| rc.play());
    if !launched {
        let exe = riot_client_exe().ok_or("Riot Client introuvable sur ce PC")?;
        std::process::Command::new(exe)
            .args(["--launch-product=league_of_legends", "--launch-patchline=live"])
            .spawn()
            .map_err(|_| "Impossible d'ouvrir le Riot Client".to_string())?;
    }
    if !WATCHING.swap(true, Ordering::SeqCst) {
        std::thread::spawn(move || {
            // Remis à zéro même si le fil s'arrête sur une erreur imprévue.
            struct Done;
            impl Drop for Done {
                fn drop(&mut self) {
                    WATCHING.store(false, Ordering::SeqCst);
                }
            }
            let _done = Done;
            watch(launched, closing);
        });
    }
    Ok(())
}

fn watch(launched: bool, mut closing: bool) {
    let start = Instant::now();
    // Dernier appui sur « Jouer » : on recommence s'il n'a rien donné.
    let mut pressed = launched.then(Instant::now);
    while !league_running() {
        if start.elapsed() > PATIENCE {
            return;
        }
        std::thread::sleep(TICK);
        if closing && !league_alive() {
            closing = false;
            pressed = None;
        }
        if pressed.is_none_or(|t| t.elapsed() > RETRY) && RiotClient::open().is_some_and(|rc| rc.play()) {
            pressed = Some(Instant::now());
        }
    }
    let opened = Instant::now();
    while opened.elapsed() < CLOSE_FOR && league_running() {
        if (process_running("Riot Client.exe") || process_running("RiotClientUx.exe"))
            && let Some(rc) = RiotClient::open()
        {
            rc.close_window();
        }
        std::thread::sleep(TICK);
    }
}

/// L'API locale du Riot Client (https://127.0.0.1:<port>, port et mot de passe dans son lockfile).
struct RiotClient(Client);

impl RiotClient {
    fn open() -> Option<RiotClient> {
        if !process_running("RiotClientServices.exe") {
            return None;
        }
        let dir = std::env::var_os("LOCALAPPDATA").map(PathBuf::from)?;
        let text = std::fs::read_to_string(dir.join(r"Riot Games\Riot Client\Config\lockfile")).ok()?;
        let (port, password) = parse_lockfile(&text)?;
        Client::lcu(port, password).map(RiotClient)
    }

    fn get(&self, path: &str) -> Option<Value> {
        match self.0.request("GET", path, None, MAX) {
            Ok((200, body)) => serde_json::from_slice(&body).ok(),
            _ => None,
        }
    }

    fn post(&self, path: &str) -> bool {
        matches!(self.0.request("POST", path, None, MAX), Ok((200..=299, _)))
    }

    /// Appuie sur « Jouer » si un compte est connecté et League prêt (pas de mise à jour en cours…).
    /// League déjà en route (lancé à la main, appui précédent) : rien à faire, jamais deux League.
    fn play(&self) -> bool {
        self.league_session()
            || (self.get("/rso-auth/v1/authorization").is_some()
                && self.get(&format!("{LEAGUE}/eligibility")) == Some(Value::Bool(true))
                && self.post(LEAGUE))
    }

    /// Le Riot Client a-t-il une session League en cours (en train de se lancer ou ouverte) ?
    fn league_session(&self) -> bool {
        self.get("/product-session/v1/external-sessions").as_ref().is_some_and(has_league_session)
    }

    /// Ferme la fenêtre du Riot Client, comme sa croix ; ses services restent là pour League.
    fn close_window(&self) {
        self.post("/riot-client-lifecycle/v1/hide");
    }
}

/// Une session League pas encore terminée (`exitReason` reste vide tant que League tourne).
fn has_league_session(sessions: &Value) -> bool {
    sessions
        .as_object()
        .is_some_and(|m| m.values().any(|s| s["productId"] == "league_of_legends" && s["exitReason"].is_null()))
}

/// Chemin du Riot Client, lu dans le fichier que Riot tient à jour, sinon l'emplacement par défaut.
fn riot_client_exe() -> Option<PathBuf> {
    let data = std::env::var_os("ProgramData").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    let installs: Value = std::fs::read(data.join(r"Riot Games\RiotClientInstalls.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let league = installs["associated_client"]
        .as_object()
        .and_then(|m| m.iter().find(|(k, _)| k.to_ascii_lowercase().contains("league of legends")))
        .and_then(|(_, v)| v.as_str());
    [league, installs["rc_default"].as_str(), installs["rc_live"].as_str()]
        .into_iter()
        .flatten()
        .map(PathBuf::from)
        .chain([PathBuf::from(r"C:\Riot Games\Riot Client\RiotClientServices.exe")])
        .find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn session_league_en_cours_seulement() {
        let rc = json!({ "productId": "riot_client", "exitReason": null, "phase": "None" });
        let lol = json!({ "productId": "league_of_legends", "exitReason": null, "phase": "None" });
        let ended = json!({ "productId": "league_of_legends", "exitReason": "ProcessExit", "phase": "None" });
        assert!(has_league_session(&json!({ "host_app": rc, "abc": lol })));
        assert!(!has_league_session(&json!({ "host_app": rc })));
        assert!(!has_league_session(&json!({ "host_app": rc, "abc": ended })));
        assert!(!has_league_session(&json!(null)));
    }
}
