//! Lancer AFK Pick au démarrage de Windows : une ligne dans la clé « Run » de l'utilisateur
//! (sans droits administrateur), comme Discord ou Steam. Il démarre alors près de l'horloge, sans fenêtre.
//! Avec « Ouvrir AFK Pick quand League se lance » seul, la même ligne lance juste le guetteur (voir `watch`).

use crate::http::wide;
use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows_sys::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_BINARY, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
};

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// Où Windows note ce qu'on a désactivé dans le Gestionnaire des tâches (onglet « Applications de démarrage »).
const APPROVED: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
const NAME: &str = "AFK Pick";

/// La ligne présente dans le démarrage de Windows.
fn line() -> Option<String> {
    let (run, name) = (wide(RUN), wide(NAME));
    let mut buf = [0u16; 1024];
    let mut size = size_of_val(&buf) as u32;
    // SAFETY: tampon de `size` octets ; les chaînes finissent par un zéro.
    let read = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, run.as_ptr(), name.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut size)
    };
    (read == 0).then(|| String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(buf.len())]))
}

/// Pas désactivée dans le Gestionnaire des tâches ?
fn approved() -> bool {
    let (approved, name) = (wide(APPROVED), wide(NAME));
    // Premier octet pair (2) : activé ; impair (3) : désactivé par l'utilisateur. Absent : activé.
    let mut data = [0u8; 12];
    let mut size = data.len() as u32;
    // SAFETY: tampon de 12 octets, sa taille est passée à Windows.
    let read = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            approved.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_BINARY,
            std::ptr::null_mut(),
            data.as_mut_ptr().cast(),
            &mut size,
        )
    };
    read != 0 || size == 0 || data[0] % 2 == 0
}

/// AFK Pick se lance-t-il avec Windows ? (Désactivé dans le Gestionnaire des tâches = non.)
pub fn is_on() -> bool {
    line().is_some_and(|l| !l.contains(crate::watch::ARG)) && approved()
}

/// Ce que Windows doit lancer : AFK Pick, sinon juste le guetteur de League, sinon rien.
fn argument(on: bool, with_league: bool) -> Option<&'static str> {
    if on { Some("--no-browser") } else { with_league.then_some(crate::watch::ARG) }
}

/// Active ou coupe le lancement avec Windows (`on`) et l'ouverture avec League (`with_league`).
/// Renvoie false si Windows a refusé.
pub fn set(on: bool, with_league: bool) -> bool {
    let (run, approved, name) = (wide(RUN), wide(APPROVED), wide(NAME));
    // SAFETY: chaînes terminées par un zéro ; la donnée écrite est une chaîne UTF-16 avec son zéro.
    unsafe {
        // Une ancienne désactivation dans le Gestionnaire des tâches l'emporterait : on l'efface.
        RegDeleteKeyValueW(HKEY_CURRENT_USER, approved.as_ptr(), name.as_ptr());
        let Some(argument) = argument(on, with_league) else {
            let r = RegDeleteKeyValueW(HKEY_CURRENT_USER, run.as_ptr(), name.as_ptr());
            return r == 0 || r == ERROR_FILE_NOT_FOUND;
        };
        let Ok(exe) = std::env::current_exe() else { return false };
        let value = wide(&format!("\"{}\" {argument}", exe.display()));
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            run.as_ptr(),
            name.as_ptr(),
            REG_SZ,
            value.as_ptr().cast(),
            (value.len() * 2) as u32,
        ) == 0
    }
}

/// Au lancement : la ligne pointe vers ce programme-ci (au cas où il a été déplacé). Désactivée dans
/// le Gestionnaire des tâches, on n'y touche pas.
pub fn refresh(with_league: bool) {
    if line().is_some() && !approved() {
        return;
    }
    set(is_on(), with_league);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guetteur_seulement_si_afk_pick_ne_demarre_pas_deja() {
        assert_eq!(argument(true, true), Some("--no-browser"));
        assert_eq!(argument(true, false), Some("--no-browser"));
        assert_eq!(argument(false, true), Some(crate::watch::ARG));
        assert_eq!(argument(false, false), None);
    }
}
