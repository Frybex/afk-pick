//! Connexion au client League (LCU) : trouve le port et le mot de passe, puis envoie les requêtes.

use crate::http::{Client, wide};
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
}

pub struct Lcu {
    client: RwLock<Option<Arc<Client>>>,
}

impl Lcu {
    pub fn new() -> Lcu {
        Lcu { client: RwLock::new(None) }
    }

    fn current(&self) -> Option<Arc<Client>> {
        self.client.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn is_connected(&self) -> bool {
        self.current().is_some()
    }

    pub fn disconnect(&self) {
        *self.client.write().unwrap_or_else(|e| e.into_inner()) = None;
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
                *self.client.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(c));
                return true;
            }
        }
        self.disconnect();
        false
    }

    /// Données brutes (icônes des champions).
    pub fn raw(&self, path: &str) -> Option<Vec<u8>> {
        let client = self.current()?;
        match client.request("GET", path, None, LCU_MAX) {
            Ok((200, body)) if !body.is_empty() => Some(body),
            _ => None,
        }
    }
}

impl Api for Lcu {
    fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Option<Value>, ApiError> {
        let client = self.current().ok_or(ApiError::Disconnected)?;
        let bytes = body.map(|b| b.to_string().into_bytes());
        match client.request(method, path, bytes.as_deref(), LCU_MAX) {
            Err(()) => {
                self.disconnect();
                Err(ApiError::Disconnected)
            }
            Ok((404, _)) => Ok(None),
            Ok((code, _)) if code >= 400 => Err(ApiError::Http(code)),
            Ok((_, body)) if body.is_empty() => Ok(None),
            Ok((code, body)) => serde_json::from_slice(&body).map(Some).map_err(|_| ApiError::Http(code)),
        }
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
fn league_dir() -> Option<PathBuf> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::*;

    let pid = find_process("LeagueClientUx.exe")?;
    // SAFETY: poignée du processus ouverte puis fermée ; tampon de taille fixe.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            // Processus trouvé mais illisible : on tente le dossier par défaut.
            return Some(PathBuf::from(r"C:\Riot Games\League of Legends"));
        }
        let mut buf = [0u16; 1024];
        let mut size = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut size);
        CloseHandle(process);
        if ok == 0 {
            return Some(PathBuf::from(r"C:\Riot Games\League of Legends"));
        }
        let exe = PathBuf::from(String::from_utf16_lossy(&buf[..size as usize]));
        exe.parent().map(PathBuf::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
