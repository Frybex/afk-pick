//! Riot Client : lance League comme son bouton « Jouer », puis ferme sa fenêtre une fois League ouvert.
//!
//! Riot a coupé le lancement automatique : `--launch-product` (le raccourci du bureau) n'ouvre plus
//! que la page de League dans le Riot Client, il faut encore cliquer sur « Jouer ». On passe donc
//! par l'API locale du Riot Client, celle qu'utilise sa propre fenêtre. Elle sert aussi à changer de compte.

use crate::http::Client;
use crate::lcu::{league_alive, league_running, parse_lockfile, process_running};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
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
/// Un essai qui n'a rien ouvert au bout d'une minute est refait…
const RETRY: Duration = Duration::from_secs(60);
/// … et après ce nombre d'essais, on dit que ça ne marche pas.
const TRIES: u32 = 2;
/// League met une quinzaine de secondes à s'arrêter, le Riot Client quelques-unes à démarrer.
const SWITCH_STEP: Duration = Duration::from_secs(40);
/// Sa fenêtre n'est toujours pas là après ce temps : la demande s'est perdue, on la refait.
const REOPEN: Duration = Duration::from_secs(6);
/// Les réponses attendues sont minuscules.
const MAX: usize = 1024 * 1024;

/// Où en est le lancement de League, affiché tant que son client ne répond pas.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Step {
    Idle,
    Opening,
    SignIn,
    Preparing,
    Retrying,
    Failed,
}

/// Texte de l'échec ; la page le reconnaît pour proposer de réessayer (voir `ui.html`).
pub const FAILED: &str = "League ne s'ouvre pas";

impl Step {
    fn text(self) -> &'static str {
        match self {
            Step::Idle => "Jeu pas lancé",
            Step::Opening => "League s'ouvre…",
            Step::SignIn => "Connecte-toi dans le Riot Client",
            Step::Preparing => "Le Riot Client prépare League…",
            Step::Retrying => "Ça n'a pas marché, nouvel essai…",
            Step::Failed => FAILED,
        }
    }
}

/// Un seul guetteur à la fois : chaque action prend le numéro suivant, et le guetteur d'avant s'arrête
/// (il ne peut plus non plus changer l'étape affichée).
static TURN: Mutex<(u64, Step)> = Mutex::new((0, Step::Idle));

fn turn() -> MutexGuard<'static, (u64, Step)> {
    TURN.lock().unwrap_or_else(|e| e.into_inner())
}

fn next_turn(step: Step) -> u64 {
    let mut t = turn();
    *t = (t.0 + 1, step);
    t.0
}

fn set_step(mine: u64, step: Step) {
    let mut t = turn();
    if t.0 == mine && t.1 != step {
        t.1 = step;
        drop(t);
        crate::live::wake();
    }
}

/// Ce qu'on affiche tant que le client League ne répond pas.
pub fn status() -> &'static str {
    turn().1.text()
}

/// League a fini par s'ouvrir : l'échec d'avant ne doit pas revenir quand on le fermera.
pub fn forget_failure() {
    let mut t = turn();
    if t.1 == Step::Failed {
        t.1 = Step::Idle;
    }
}

/// Ouvre League. Riot Client déjà ouvert et connecté : League part tout de suite, sans afficher le
/// Riot Client. Sinon on ouvre le Riot Client sur la page de League (connexion, mise à jour…) et un
/// fil appuie sur « Jouer » dès que c'est possible. Dans les deux cas, la fenêtre du Riot Client est
/// fermée (comme avec sa croix) une fois League ouvert.
pub fn launch_league() -> Result<(), String> {
    let turn = next_turn(Step::Opening);
    // League vient d'être fermé et finit de s'arrêter : il faudra appuyer sur « Jouer » juste après.
    let closing = league_alive() && !league_running();
    let launched = RiotClient::open().is_some_and(|rc| rc.play());
    if !launched && let Err(e) = open_riot_client() {
        set_step(turn, Step::Failed);
        return Err(e);
    }
    std::thread::spawn(move || watch(turn, launched, closing));
    Ok(())
}

/// Montre la fenêtre du Riot Client, sur la page de League.
pub fn show_riot_client() -> Result<(), String> {
    // League vient de s'ouvrir : le guetteur refermerait cette fenêtre aussitôt.
    if league_running() {
        next_turn(Step::Idle);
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
    let turn = next_turn(Step::Idle);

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

    // League fermé, le Riot Client sans fenêtre s'arrête à moitié pour passer en arrière-plan : pendant deux
    // secondes, une déconnexion ou une ouverture se perd. Sa fenêtre affichée, il reste là : on l'attend
    // d'abord, et on ne finit qu'en voyant vraiment la page de connexion.
    let start = Instant::now();
    let mut opened: Option<Instant> = None;
    loop {
        let rc = if window_open() { RiotClient::open() } else { None };
        let signed_in = rc.as_ref().is_some_and(|rc| rc.signed_in());
        match rc {
            Some(rc) if signed_in => rc.sign_out(),
            Some(rc) if rc.asks_to_sign_in() => break,
            // Sa fenêtre est là, il finit de charger.
            Some(_) => {}
            None if opened.is_none_or(|t| t.elapsed() > REOPEN) => {
                open_riot_client()?;
                opened = Some(Instant::now());
            }
            None => {}
        }
        if start.elapsed() > SWITCH_STEP {
            return Err(if signed_in { "Le Riot Client a refusé la déconnexion" } else { "Le Riot Client ne répond pas" }.into());
        }
        std::thread::sleep(STEP);
    }
    // Déjà ouverte derrière une autre fenêtre : on la ramène devant.
    if opened.is_none() {
        open_riot_client()?;
    }
    set_step(turn, Step::SignIn);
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

/// La fenêtre du Riot Client est-elle ouverte ? (Son programme s'arrête quand on la ferme.)
fn window_open() -> bool {
    process_running("Riot Client.exe") || process_running("RiotClientUx.exe")
}

/// Vérifie que League s'ouvre vraiment, réessaie sinon, et tient à jour l'étape affichée.
fn watch(mine: u64, launched: bool, mut closing: bool) {
    let replaced = || turn().0 != mine;
    let start = Instant::now();
    // « Jouer » a-t-il été appuyé pour cet essai, commencé à `since` ?
    let (mut pressed, mut since, mut tries, mut failed) = (launched, Instant::now(), 1, false);
    while !league_running() {
        std::thread::sleep(TICK);
        if replaced() {
            return;
        }
        if start.elapsed() > PATIENCE {
            return set_step(mine, Step::Failed);
        }
        // Échec annoncé : on ne touche plus à rien, mais on ferme encore le Riot Client si League arrive.
        if failed {
            continue;
        }
        if closing && !league_alive() {
            (closing, pressed, since) = (false, false, Instant::now());
        }
        let late = since.elapsed() > RETRY;
        if late {
            if tries == TRIES {
                failed = true;
                set_step(mine, Step::Failed);
                continue;
            }
            (tries, pressed, since) = (tries + 1, false, Instant::now());
        }
        if pressed {
            continue;
        }
        let seen = RiotClient::open().map_or(Step::Idle, |rc| rc.advance());
        match seen {
            Step::Opening => (pressed, since) = (true, Instant::now()),
            // On attend quelqu'un ou une mise à jour : ce n'est pas un essai raté.
            Step::SignIn | Step::Preparing => since = Instant::now(),
            // Le Riot Client ne répond pas : on le rouvre à chaque nouvel essai.
            _ if late => drop(open_riot_client()),
            _ => {}
        }
        set_step(mine, match seen {
            Step::SignIn | Step::Preparing => seen,
            _ if tries > 1 => Step::Retrying,
            _ => Step::Opening,
        });
    }
    let opened = Instant::now();
    while opened.elapsed() < CLOSE_FOR && league_running() && !replaced() {
        if window_open()
            && let Some(rc) = RiotClient::open()
        {
            rc.close_window();
        }
        std::thread::sleep(TICK);
    }
    set_step(mine, Step::Idle);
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

    /// Appuie sur « Jouer » si c'est possible (`Opening`), sinon dit ce qui bloque (`Idle` : on ne sait pas).
    fn advance(&self) -> Step {
        if self.play() {
            Step::Opening
        } else if self.asks_to_sign_in() {
            Step::SignIn
        } else if self.signed_in() && self.get(&format!("{LEAGUE}/eligibility")) == Some(Value::Bool(false)) {
            Step::Preparing
        } else {
            Step::Idle
        }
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

    /// Le même appel que « Se déconnecter » dans le Riot Client. À vérifier ensuite : il peut se perdre.
    fn sign_out(&self) {
        self.send("DELETE", SESSION);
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
/// Tous les utilisateurs du PC peuvent modifier ce fichier : on ne lance qu'un programme signé par Riot.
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
        .find(|p| p.is_file() && signed_by_riot(p))
}

/// Ce programme porte-t-il une signature valide de Riot Games ? (Contrôle local, sans réseau.)
fn signed_by_riot(exe: &std::path::Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Security::Cryptography::{CERT_NAME_ATTR_TYPE, CertGetNameStringW, szOID_ORGANIZATION_NAME};
    use windows_sys::Win32::Security::WinTrust::*;
    let path: Vec<u16> = exe.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: structures C remplies ici et vivantes pendant les appels ; l'état ouvert par VERIFY est
    // lu avant d'être rendu par CLOSE, et chaque pointeur donné par Windows est vérifié.
    unsafe {
        let mut file: WINTRUST_FILE_INFO = std::mem::zeroed();
        file.cbStruct = size_of::<WINTRUST_FILE_INFO>() as u32;
        file.pcwszFilePath = path.as_ptr();
        let mut data: WINTRUST_DATA = std::mem::zeroed();
        data.cbStruct = size_of::<WINTRUST_DATA>() as u32;
        data.dwUIChoice = WTD_UI_NONE;
        data.fdwRevocationChecks = WTD_REVOKE_NONE;
        data.dwUnionChoice = WTD_CHOICE_FILE;
        data.Anonymous.pFile = &mut file;
        data.dwStateAction = WTD_STATEACTION_VERIFY;
        data.dwProvFlags = WTD_CACHE_ONLY_URL_RETRIEVAL;
        let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
        let valid = WinVerifyTrust(std::ptr::null_mut(), &mut action, (&raw mut data).cast()) == 0;
        let organization = || {
            let state = WTHelperProvDataFromStateData(data.hWVTStateData);
            if state.is_null() {
                return None;
            }
            let signer = WTHelperGetProvSignerFromChain(state, 0, 0, 0);
            if signer.is_null() || (*signer).csCertChain == 0 || (*signer).pasCertChain.is_null() {
                return None;
            }
            let mut name = [0u16; 128];
            let oid = szOID_ORGANIZATION_NAME;
            let n = CertGetNameStringW((*(*signer).pasCertChain).pCert, CERT_NAME_ATTR_TYPE, 0, oid.cast(), name.as_mut_ptr(), name.len() as u32);
            Some(String::from_utf16_lossy(&name[..(n as usize).saturating_sub(1)]))
        };
        let riot = valid && organization().is_some_and(|o| o == "Riot Games, Inc.");
        data.dwStateAction = WTD_STATEACTION_CLOSE;
        WinVerifyTrust(std::ptr::null_mut(), &mut action, (&raw mut data).cast());
        riot
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn seul_un_programme_signe_par_riot_est_lance() {
        use std::path::Path;
        // Sans signature (ce test), signé par un autre (Edge), absent.
        assert!(!signed_by_riot(&std::env::current_exe().unwrap()));
        assert!(!signed_by_riot(Path::new(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe")));
        assert!(!signed_by_riot(Path::new(r"C:\absent.exe")));
        // Le vrai, s'il est installé ici.
        let real = Path::new(r"C:\Riot Games\Riot Client\RiotClientServices.exe");
        if real.exists() {
            assert!(signed_by_riot(real));
            assert!(riot_client_exe().is_some());
        }
    }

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
    fn etape_du_lancement() {
        let old = next_turn(Step::Opening);
        assert_eq!(status(), "League s'ouvre…");
        let new = next_turn(Step::Opening);
        // Un guetteur remplacé ne change plus rien.
        set_step(old, Step::Failed);
        assert_eq!(status(), "League s'ouvre…");
        forget_failure();
        assert_eq!(status(), "League s'ouvre…");
        set_step(new, Step::Failed);
        assert_eq!(status(), FAILED);
        forget_failure();
        assert_eq!(status(), "Jeu pas lancé");
        // La page reconnaît l'échec à ce texte.
        assert!(include_str!("../ui.html").contains(&format!("\"{FAILED}\"")));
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
