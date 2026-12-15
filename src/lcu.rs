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
            let parts: Vec<&str> = text.trim().split(':').collect();
            let (Some(port), Some(password)) = (parts.get(2), parts.get(3)) else { continue };
            let Ok(port) = port.parse::<u16>() else { continue };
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

/// Dossier d'installation de League, d'après le processus LeagueClientUx.exe en cours.
/// Aucun processus : League n'est pas lancé (on ne lit pas un vieux lockfile).
fn league_dir() -> Option<PathBuf> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
    use windows_sys::Win32::System::Threading::*;

    let target = wide("LeagueClientUx.exe");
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
        let pid = pid?;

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

trait EqIgnoreCaseUtf16 {
    fn eq_ignore_ascii_case_utf16(&self, other: &[u16]) -> bool;
}

impl EqIgnoreCaseUtf16 for [u16] {
    fn eq_ignore_ascii_case_utf16(&self, other: &[u16]) -> bool {
        let lower = |c: u16| if (b'A' as u16..=b'Z' as u16).contains(&c) { c + 32 } else { c };
        self.len() == other.len() && self.iter().zip(other).all(|(a, b)| lower(*a) == lower(*b))
    }
}
