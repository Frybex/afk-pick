//! Riot Client : lance League comme son bouton « Jouer », puis ferme sa fenêtre une fois League ouvert.
//!
//! Riot a coupé le lancement automatique : `--launch-product` (le raccourci du bureau) n'ouvre plus
//! que la page de League dans le Riot Client, il faut encore cliquer sur « Jouer ». On passe donc
//! par l'API locale du Riot Client, celle qu'utilise sa propre fenêtre. Elle sert aussi à changer de compte.

use crate::http::Client;
use crate::lcu::{league_alive, league_running, parse_lockfile, process_running};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const LEAGUE: &str = "/product-launcher/v1/products/league_of_legends/patchlines/live";
/// Le compte connecté dans le Riot Client.
const SESSION: &str = "/player-session-lifecycle/v1/session";
/// Le temps de se connecter dans le Riot Client ou d'y finir une mise à jour de League.
const PATIENCE: Duration = Duration::from_secs(15 * 60);
/// Le Riot Client se remontre parfois tout seul quelques secondes après le lancement : on veille un moment.
const CLOSE_FOR: Duration = Duration::from_secs(30);
const TICK: Duration = Duration::from_secs(2);
/// En changeant de compte, quelqu'un attend devant l'écran.
const STEP: Duration = Duration::from_millis(500);
const NOT_FOUND: &str = "Riot Client introuvable sur ce PC";
/// Un appui sur « Jouer » qui n'a rien ouvert au bout d'une minute est refait.
const RETRY: Duration = Duration::from_secs(60);
/// League met une quinzaine de secondes à s'arrêter, le Riot Client quelques-unes à démarrer.
const SWITCH_STEP: Duration = Duration::from_secs(40);
/// Les réponses attendues sont minuscules.
const MAX: usize = 1024 * 1024;

/// Un seul guetteur à la fois : chaque action prend le numéro suivant, et le guetteur d'avant s'arrête.
static TURN: AtomicU64 = AtomicU64::new(0);

fn next_turn() -> u64 {
    TURN.fetch_add(1, Ordering::SeqCst) + 1
}

/// Ouvre League. Riot Client déjà ouvert et connecté : League part tout de suite, sans afficher le
/// Riot Client. Sinon on ouvre le Riot Client sur la page de League (connexion, mise à jour…) et un
/// fil appuie sur « Jouer » dès que c'est possible. Dans les deux cas, la fenêtre du Riot Client est
/// fermée (comme avec sa croix) une fois League ouvert.
pub fn launch_league() -> Result<(), String> {
    // League vient d'être fermé et finit de s'arrêter : il faudra appuyer sur « Jouer » juste après.
    let closing = league_alive() && !league_running();
    let launched = RiotClient::open().is_some_and(|rc| rc.play());
    if !launched {
        open_riot_client()?;
    }
    let turn = next_turn();
    std::thread::spawn(move || watch(turn, launched, closing));
    Ok(())
}

/// Montre la fenêtre du Riot Client, sur la page de League.
pub fn show_riot_client() -> Result<(), String> {
    // League vient de s'ouvrir : le guetteur refermerait cette fenêtre aussitôt.
    if league_running() {
        next_turn();
    }
    open_riot_client()
}

/// Change de compte : ferme League (`quit_league` le lui demande), déconnecte le compte comme le fait
/// « Se déconnecter » dans le Riot Client, puis montre sa page de connexion. League s'ouvre tout seul
/// une fois l'autre compte connecté. Rend la main quand la page de connexion est là.
pub fn switch_account(quit_league: impl Fn()) -> Result<(), String> {
    riot_client_exe().ok_or(NOT_FOUND)?;
    // Le Riot Client refuse aussi de se déconnecter pendant qu'un de ses jeux est ouvert.
    if RiotClient::open().and_then(|rc| rc.sessions()).is_some_and(|s| has_other_game(&s)) {
        return Err("Un autre jeu Riot est ouvert : ferme-le d'abord".into());
    }
    let turn = next_turn();

    let start = Instant::now();
    let mut asked: Option<Instant> = None;
    while league_alive() || RiotClient::open().is_some_and(|rc| rc.league_session()) {
        if start.elapsed() > SWITCH_STEP {
            return Err("League ne s'est pas fermé : ferme-le puis réessaie".into());
        }
        // Redemandé de temps en temps : un League qui démarre ne répond pas encore.
        if asked.is_none_or(|t| t.elapsed() > Duration::from_secs(5)) {
            quit_league();
            asked = Some(Instant::now());
        }
        std::thread::sleep(STEP);
    }

    let start = Instant::now();
    let mut opened = false;
    loop {
        match RiotClient::open() {
            Some(rc) if rc.signed_in() => {
                if !rc.sign_out() {
                    return Err("Le Riot Client a refusé la déconnexion".into());
                }
                break;
            }
            // Personne n'était connecté : la page de connexion est déjà là.
            Some(rc) if rc.asks_to_sign_in() => break,
            Some(_) => {}
            None if !opened => {
                open_riot_client()?;
                opened = true;
            }
            None => {}
        }
        if start.elapsed() > SWITCH_STEP {
            return Err("Le Riot Client ne répond pas".into());
        }
        std::thread::sleep(STEP);
    }
    open_riot_client()?;
    std::thread::spawn(move || watch(turn, false, false));
    Ok(())
}

/// Ouvre le Riot Client sur la page de League, ou ramène sa fenêtre s'il tourne déjà.
fn open_riot_client() -> Result<(), String> {
    let exe = riot_client_exe().ok_or(NOT_FOUND)?;
    std::process::Command::new(exe)
        .args(["--launch-product=league_of_legends", "--launch-patchline=live"])
        .spawn()
        .map(|_| ())
        .map_err(|_| "Impossible d'ouvrir le Riot Client".to_string())
}

fn watch(turn: u64, launched: bool, mut closing: bool) {
    let replaced = || TURN.load(Ordering::SeqCst) != turn;
    let start = Instant::now();
    // Dernier appui sur « Jouer » : on recommence s'il n'a rien donné.
    let mut pressed = launched.then(Instant::now);
    while !league_running() {
        std::thread::sleep(TICK);
        if replaced() || start.elapsed() > PATIENCE {
            return;
        }
        if closing && !league_alive() {
            closing = false;
            pressed = None;
        }
        if pressed.is_none_or(|t| t.elapsed() > RETRY) && RiotClient::open().is_some_and(|rc| rc.play()) {
            pressed = Some(Instant::now());
        }
    }
    let opened = Instant::now();
    while opened.elapsed() < CLOSE_FOR && league_running() && !replaced() {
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

    fn send(&self, method: &str, path: &str) -> bool {
        matches!(self.0.request(method, path, None, MAX), Ok((200..=299, _)))
    }

    /// Appuie sur « Jouer » si un compte est connecté et League prêt (pas de mise à jour en cours…).
    /// League déjà en route (lancé à la main, appui précédent) : rien à faire, jamais deux League.
    fn play(&self) -> bool {
        self.league_session()
            || (self.signed_in()
                && self.get(&format!("{LEAGUE}/eligibility")) == Some(Value::Bool(true))
                && self.send("POST", LEAGUE))
    }

    /// Le Riot Client a-t-il une session League en cours (en train de se lancer ou ouverte) ?
    fn league_session(&self) -> bool {
        self.sessions().as_ref().is_some_and(has_league_session)
    }

    fn sessions(&self) -> Option<Value> {
        self.get("/product-session/v1/external-sessions")
    }

    /// Un compte est-il connecté ?
    fn signed_in(&self) -> bool {
        self.get("/rso-auth/v1/authorization").is_some()
    }

    /// La page de connexion attend-elle quelqu'un ? (Faux tant que le Riot Client démarre.)
    fn asks_to_sign_in(&self) -> bool {
        self.get(SESSION).is_some_and(|s| s["actionRequired"] == true)
    }

    /// Le même appel que « Se déconnecter » dans le Riot Client.
    fn sign_out(&self) -> bool {
        self.send("DELETE", SESSION) || !self.signed_in()
    }

    /// Ferme la fenêtre du Riot Client, comme sa croix ; ses services restent là pour League.
    fn close_window(&self) {
        self.send("POST", "/riot-client-lifecycle/v1/hide");
    }
}

/// Une session League pas encore terminée (`exitReason` reste vide tant que League tourne).
fn has_league_session(sessions: &Value) -> bool {
    sessions
        .as_object()
        .is_some_and(|m| m.values().any(|s| s["productId"] == "league_of_legends" && s["exitReason"].is_null()))
}

/// Un autre jeu Riot (Valorant…) est-il ouvert ? Le Riot Client se compte lui-même dans la liste.
fn has_other_game(sessions: &Value) -> bool {
    sessions.as_object().is_some_and(|m| {
        m.values().any(|s| !["league_of_legends", "riot_client"].iter().any(|p| s["productId"] == *p) && s["exitReason"].is_null())
    })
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

    #[test]
    fn autre_jeu_riot_ouvert() {
        let game = |id: &str, exit: Value| json!({ "productId": id, "exitReason": exit });
        let (rc, lol) = (game("riot_client", json!(null)), game("league_of_legends", json!(null)));
        assert!(!has_other_game(&json!({ "host_app": rc, "abc": lol })));
        assert!(has_other_game(&json!({ "host_app": rc, "abc": game("valorant", json!(null)) })));
        assert!(!has_other_game(&json!({ "host_app": rc, "abc": game("valorant", json!("ProcessExit")) })));
        assert!(!has_other_game(&json!(null)));
    }
}
