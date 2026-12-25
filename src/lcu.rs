//! Connexion au client League (LCU) : trouve le port et le mot de passe, puis envoie les requêtes.

use crate::http::{Client, wide};
use crate::live::Live;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

/// Plus grosse réponse acceptée du client League (la liste des champions fait ~100 Ko).
const LCU_MAX: usize = 16 * 1024 * 1024;

#[derive(Debug, PartialEq)]
pub enum ApiError {
    /// Le client est fermé ou ne répond plus.
    Disconnected,
    /// Le client a répondu par une erreur (autre que 404).
    Http(u32),
}

/// Ce dont le robot a besoin. Le vrai client et le faux client des tests l'implémentent.
pub trait Api {
    /// `Ok(None)` : 404 ou réponse vide.
    fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Option<Value>, ApiError>;

    fn get(&self, path: &str) -> Result<Option<Value>, ApiError> {
        self.call("GET", path, None)
    }

    /// Lecture qui peut prendre une demi-minute (des centaines de parties d'un coup). Un échec ne
    /// veut pas dire que League est fermé.
    fn get_patient(&self, path: &str) -> Result<Option<Value>, ApiError> {
        self.get(path)
    }

    /// Le client prévient-il quand quelque chose change ? (Sinon il faut l'interroger souvent.)
    fn live(&self) -> bool {
        false
    }

    /// Le client a-t-il signalé un changement des champions possédés depuis le dernier appel ?
    fn owned_changed(&self) -> bool {
        false
    }

    /// Pareil pour les amis, leurs dossiers et les invitations.
    fn social_changed(&self) -> bool {
        false
    }

    /// Pareil pour les messages.
    fn chat_changed(&self) -> bool {
        false
    }
}

#[derive(Clone)]
struct Conn {
    client: Arc<Client>,
    live: Arc<Live>,
}

pub struct Lcu {
    conn: RwLock<Option<Conn>>,
}

impl Lcu {
    pub fn new() -> Lcu {
        Lcu { conn: RwLock::new(None) }
    }

    fn current(&self) -> Option<Conn> {
        self.conn.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn is_connected(&self) -> bool {
        self.current().is_some()
    }

    pub fn disconnect(&self) {
        *self.conn.write().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Cherche le client League lancé et lit son fichier « lockfile ».
    pub fn connect(&self) -> bool {
        let Some(dir) = league_dir() else {
            self.disconnect();
            return false;
        };
        let mut candidates = vec![dir.join("lockfile")];
        candidates.push(PathBuf::from(r"C:\Riot Games\League of Legends\lockfile"));
        for path in candidates {
            let Ok(text) = std::fs::read_to_string(&path) else { continue };
            let Some((port, password)) = parse_lockfile(&text) else { continue };
            if let Some(c) = Client::lcu(port, password) {
                let conn = Conn { client: Arc::new(c), live: Arc::default() };
                *self.conn.write().unwrap_or_else(|e| e.into_inner()) = Some(conn);
                return true;
            }
        }
        self.disconnect();
        false
    }

    /// Demande au client de nous prévenir des changements (une fois qu'il répond).
    pub fn follow(&self) {
        if let Some(c) = self.current() {
            c.live.follow(&c.client);
        }
    }

    /// Données brutes (icônes des champions).
    pub fn raw(&self, path: &str) -> Option<Vec<u8>> {
        match self.current()?.client.request("GET", path, None, LCU_MAX) {
            Ok((200, body)) if !body.is_empty() => Some(body),
            _ => None,
        }
    }
}

impl Api for Lcu {
    fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Option<Value>, ApiError> {
        let conn = self.current().ok_or(ApiError::Disconnected)?;
        let ask = || {
            let bytes = body.map(|b| b.to_string().into_bytes());
            match conn.client.request(method, path, bytes.as_deref(), LCU_MAX) {
                Err(()) => {
                    self.disconnect();
                    Err(ApiError::Disconnected)
                }
                Ok((404, _)) => Ok(None),
                Ok((code, _)) if code >= 400 => Err(ApiError::Http(code)),
                Ok((_, body)) if body.is_empty() => Ok(None),
                Ok((code, body)) => crate::slim::parse(path, &body).map(Some).ok_or(ApiError::Http(code)),
            }
        };
        if method == "GET" {
            return conn.live.get(path, ask);
        }
        let done = ask();
        conn.live.forget_for(path);
        done
    }

    fn live(&self) -> bool {
        self.current().is_some_and(|c| c.live.on())
    }

    fn owned_changed(&self) -> bool {
        self.current().is_some_and(|c| c.live.owned_changed())
    }

    fn social_changed(&self) -> bool {
        self.current().is_some_and(|c| c.live.social_changed())
    }

    fn chat_changed(&self) -> bool {
        self.current().is_some_and(|c| c.live.chat_changed())
    }

    fn get_patient(&self, path: &str) -> Result<Option<Value>, ApiError> {
        let conn = self.current().ok_or(ApiError::Disconnected)?;
        match conn.client.get_patient(path, LCU_MAX, 60_000) {
            Ok((200, body)) => crate::slim::parse(path, &body).map(Some).ok_or(ApiError::Http(200)),
            Ok((code, _)) => Err(ApiError::Http(code)),
            Err(()) => Err(ApiError::Http(0)),
        }
    }
}

/// Un processus dont on attend la fin, sans rien relire : Windows nous réveille.
pub struct Process(pub windows_sys::Win32::Foundation::HANDLE);

// SAFETY: une poignée de processus sert depuis n'importe quel fil.
unsafe impl Send for Process {}

impl Process {
    /// La fenêtre de League (LeagueClientUx.exe). Quand on ferme League, elle disparaît tout de suite,
    /// alors que le client met encore une quinzaine de secondes à s'arrêter derrière.
    pub fn league_window() -> Option<Process> {
        Process::of(league_ux()?)
    }

    /// Le client derrière la fenêtre (LeagueClient.exe), ouvert un peu avant elle et fermé après.
    pub fn league_client() -> Option<Process> {
        Process::of(find_process("LeagueClient.exe")?)
    }

    fn of(pid: u32) -> Option<Process> {
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};
        // SAFETY: poignée vérifiée, fermée par Drop.
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        (!handle.is_null()).then_some(Process(handle))
    }

    /// Attend `ms` au plus ; vrai dès que le processus est arrêté.
    pub fn closed_within(&self, ms: u64) -> bool {
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        // SAFETY: poignée valide jusqu'à Drop.
        unsafe { windows_sys::Win32::System::Threading::WaitForSingleObject(self.0, ms as u32) == WAIT_OBJECT_0 }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // SAFETY: poignée ouverte par `of`, fermée une seule fois.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

/// Port et mot de passe d'un fichier « lockfile » (client League ou Riot Client) :
/// `nom:pid:port:mot de passe:https`.
pub fn parse_lockfile(text: &str) -> Option<(u16, &str)> {
    let mut parts = text.trim().split(':').skip(2);
    let port = parts.next()?.parse().ok()?;
    let password = parts.next().filter(|p| !p.is_empty())?;
    Some((port, password))
}

/// Une page de runes faite par le joueur (pas une page du jeu ni la page recommandée du moment).
pub fn is_user_page(p: &Value) -> bool {
    p["isDeletable"] == true && p["isTemporary"] != true
}

/// League est-il ouvert (client lancé) ?
pub fn league_running() -> bool {
    league_dir().is_some()
}

/// League est-il ouvert, en train de s'ouvrir ou de se fermer ?
pub fn league_alive() -> bool {
    league_ux().is_some() || process_running("LeagueClient.exe")
}

/// Processus de la fenêtre de League. Lister tous les processus du PC coûte 3 000 fois plus cher que de
/// demander à Windows une fenêtre par sa classe : c'est ce qu'on fait toutes les deux secondes. La liste
/// complète reste un filet de sécurité, deux fois par minute, si Riot change le nom de sa fenêtre.
fn league_ux() -> Option<u32> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowExW, GetWindowThreadProcessId};
    const UX: &str = "LeagueClientUx.exe";
    static SCANNED: std::sync::Mutex<Option<(std::time::Instant, Option<u32>)>> = std::sync::Mutex::new(None);
    let is_ux = |pid: u32| process_path(pid).as_ref().and_then(|p| p.file_name()).is_some_and(|n| n.eq_ignore_ascii_case(UX));

    let class = wide("RCLIENT");
    let (mut window, mut last) = (std::ptr::null_mut(), 0);
    loop {
        // SAFETY: classe terminée par un zéro ; on repart de la fenêtre trouvée juste avant (si elle a
        // disparu entre-temps, Windows renvoie zéro et on s'arrête).
        window = unsafe { FindWindowExW(std::ptr::null_mut(), window, class.as_ptr(), std::ptr::null()) };
        if window.is_null() {
            break;
        }
        let mut pid = 0;
        // SAFETY: `pid` reçoit l'identifiant du processus.
        unsafe { GetWindowThreadProcessId(window, &mut pid) };
        // Le Riot Client a déjà utilisé la même classe de fenêtre : on vérifie le programme.
        if pid != 0 && std::mem::replace(&mut last, pid) != pid && is_ux(pid) {
            return Some(pid);
        }
    }
    let mut scanned = SCANNED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, pid)) = *scanned
        && at.elapsed() < std::time::Duration::from_secs(30)
    {
        return pid.filter(|p| is_ux(*p));
    }
    let pid = find_process(UX);
    *scanned = Some((std::time::Instant::now(), pid));
    pid
}

/// Cette fenêtre est-elle celle de League (et pas du Riot Client, qui a déjà eu la même classe) ?
pub fn is_league_window(hwnd: windows_sys::Win32::Foundation::HWND) -> bool {
    let mut pid = 0;
    // SAFETY: `pid` reçoit l'identifiant du processus, zéro si la fenêtre a disparu.
    unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(hwnd, &mut pid) };
    pid != 0 && process_path(pid).as_ref().and_then(|p| p.file_name()).is_some_and(|n| n.eq_ignore_ascii_case("LeagueClientUx.exe"))
}

/// Le dossier de League quand il tourne sans fenêtre : son « lockfile » donne le processus du client.
fn hidden_league(dir: PathBuf) -> Option<PathBuf> {
    let text = std::fs::read_to_string(dir.join("lockfile")).ok()?;
    let pid = text.split(':').nth(1)?.parse().ok()?;
    process_path(pid)?.file_name()?.eq_ignore_ascii_case("LeagueClient.exe").then_some(dir)
}

/// Chemin du programme d'un processus.
fn process_path(pid: u32) -> Option<PathBuf> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::*;
    // SAFETY: poignée du processus ouverte puis fermée ; tampon de taille fixe.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let mut buf = [0u16; 1024];
        let mut size = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut size);
        CloseHandle(process);
        (ok != 0).then(|| PathBuf::from(String::from_utf16_lossy(&buf[..size as usize])))
    }
}

/// Un processus de ce nom (« LeagueClientUx.exe »…) tourne-t-il ?
pub fn process_running(name: &str) -> bool {
    find_process(name).is_some()
}

/// Identifiant du premier processus de ce nom (casse ignorée).
fn find_process(name: &str) -> Option<u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::*;

    let target = wide(name);
    let target = &target[..target.len() - 1];
    // SAFETY: instantané des processus parcouru puis fermé ; tampons de taille fixe.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE || snap.is_null() {
            return None;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut pid = None;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
                if entry.szExeFile[..len].eq_ignore_ascii_case_utf16(target) {
                    pid = Some(entry.th32ProcessID);
                    break;
                }
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
        pid
    }
}

/// Modes de jeu qu'on peut ouvrir maintenant, dans l'ordre de l'écran « Jouer » du client :
/// Faille de l'invocateur, ARAM, puis les autres ; dans chaque groupe, l'ordre du client.
/// Sans les parties personnalisées, les modes contre l'IA, TFT et ce qui est caché (Clash…).
pub fn modes(queues: &Value) -> Vec<Value> {
    const GROUPS: [&str; 2] = ["kSummonersRift", "kARAM"];
    let mut list: Vec<(usize, i64, i64, String)> = queues
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
        .iter()
        .filter(|q| {
            q["queueAvailability"] == "Available"
                && q["isVisible"] != false
                && q["isEnabled"] != false
                && q["isCustom"] != true
                && q["gameSelectCategory"] == "kPvP"
                && q["gameMode"] != "TFT"
        })
        .filter_map(|q| {
            let id = q["id"].as_i64()?;
            // « Normal » / « Mode Draft » ne disent pas grand-chose : on précise.
            let name = match id {
                400 => "Normale (draft)".to_string(),
                _ => [&q["description"], &q["name"], &q["shortName"]]
                    .into_iter()
                    .filter_map(Value::as_str)
                    .find(|s| !s.is_empty())?
                    .to_string(),
            };
            let group = q["gameSelectModeGroup"].as_str().and_then(|g| GROUPS.iter().position(|x| *x == g)).unwrap_or(GROUPS.len());
            Some((group, -q["gameSelectPriority"].as_i64().unwrap_or(0), id, name))
        })
        .collect();
    list.sort();
    list.into_iter().map(|(group, _, id, name)| serde_json::json!({ "id": id, "name": name, "group": group })).collect()
}

/// Dossier d'installation de League, d'après le processus LeagueClientUx.exe en cours.
/// Aucun processus : League n'est pas lancé (on ne lit pas un vieux lockfile).
pub fn league_dir() -> Option<PathBuf> {
    static SEEN: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);
    const DEFAULT: &str = r"C:\Riot Games\League of Legends";
    let Some(pid) = league_ux() else {
        if !crate::hide::on() {
            return None;
        }
        let seen = SEEN.lock().unwrap_or_else(|e| e.into_inner()).clone();
        return hidden_league(seen.unwrap_or_else(|| DEFAULT.into())).or_else(client_dir);
    };
    // Processus trouvé mais illisible : on tente le dossier par défaut.
    let dir = process_path(pid).and_then(|exe| exe.parent().map(PathBuf::from)).unwrap_or_else(|| DEFAULT.into());
    *SEEN.lock().unwrap_or_else(|e| e.into_inner()) = Some(dir.clone());
    Some(dir)
}

/// Client sans fenêtre, installé ailleurs, AFK Pick relancé entre-temps : on cherche son programme, deux
/// fois par minute au plus (lister les processus coûte cher).
fn client_dir() -> Option<PathBuf> {
    static SCANNED: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
    let mut at = SCANNED.lock().unwrap_or_else(|e| e.into_inner());
    if at.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(30)) {
        return None;
    }
    *at = Some(std::time::Instant::now());
    process_path(find_process("LeagueClient.exe")?)?.parent().map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn fermeture_vue_tout_de_suite() {
        let mut child = std::process::Command::new("ping").args(["-n", "30", "127.0.0.1"]).stdout(std::process::Stdio::null()).spawn().unwrap();
        let window = Process::of(child.id()).unwrap();
        assert!(!window.closed_within(50));
        child.kill().unwrap();
        let t = std::time::Instant::now();
        assert!(window.closed_within(5000));
        assert!(t.elapsed().as_millis() < 1000);
    }

    #[test]
    fn modes_dans_l_ordre_du_client() {
        let q = |id: i64, group: &str, prio: i64, name: &str| {
            json!({ "id": id, "description": name, "queueAvailability": "Available", "isVisible": true, "isEnabled": true,
                    "isCustom": false, "gameSelectCategory": "kPvP", "gameMode": "CLASSIC", "gameSelectModeGroup": group, "gameSelectPriority": prio })
        };
        let mut custom = q(3100, "kSummonersRift", 50, "Perso");
        custom["isCustom"] = json!(true);
        let mut clash = q(700, "kSummonersRift", 50, "Clash");
        clash["isVisible"] = json!(false);
        let mut tft = q(1090, "kTeamfightTactics", 50, "TFT");
        tft["gameMode"] = json!("TFT");
        let list = json!([
            q(1750, "kAlternativeLeagueGameModes", 0, "Arena"),
            q(450, "kARAM", 40, "ARAM"),
            q(420, "kSummonersRift", 20, "Classé en solo/duo"),
            q(400, "kSummonersRift", 30, "Mode Draft"),
            custom, clash, tft,
        ]);
        let names: Vec<String> = modes(&list).iter().map(|m| m["name"].as_str().unwrap().to_string()).collect();
        assert_eq!(names, ["Normale (draft)", "Classé en solo/duo", "ARAM", "Arena"]);
    }

    #[test]
    fn lockfile_league_et_riot_client() {
        assert_eq!(parse_lockfile("LeagueClient:1234:58012:abc-DEF_1:https"), Some((58012, "abc-DEF_1")));
        assert_eq!(parse_lockfile("Riot Client:30172:62788:pw:https\r\n"), Some((62788, "pw")));
        assert_eq!(parse_lockfile("Riot Client:30172:pas-un-port:pw:https"), None);
        assert_eq!(parse_lockfile("Riot Client:30172:62788::https"), None);
        assert_eq!(parse_lockfile(""), None);
    }
}

trait EqIgnoreCaseUtf16 {
    fn eq_ignore_ascii_case_utf16(&self, other: &[u16]) -> bool;
}

impl EqIgnoreCaseUtf16 for [u16] {
    fn eq_ignore_ascii_case_utf16(&self, other: &[u16]) -> bool {
        let lower = |c: u16| if (b'A' as u16..=b'Z' as u16).contains(&c) { c + 32 } else { c };
        self.len() == other.len() && self.iter().zip(other).all(|(a, b)| lower(*a) == lower(*b))
    }
}
