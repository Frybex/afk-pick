//! Lancer AFK Pick au démarrage de Windows : une ligne dans la clé « Run » de l'utilisateur
//! (sans droits administrateur), comme Discord ou Steam. Il démarre alors près de l'horloge, sans fenêtre.

use crate::http::wide;
use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows_sys::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_BINARY, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
};

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// Où Windows note ce qu'on a désactivé dans le Gestionnaire des tâches (onglet « Applications de démarrage »).
const APPROVED: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
const NAME: &str = "AFK Pick";

/// AFK Pick se lance-t-il avec Windows ? (Désactivé dans le Gestionnaire des tâches = non.)
pub fn is_on() -> bool {
    let (run, approved, name) = (wide(RUN), wide(APPROVED), wide(NAME));
    let mut size = 0u32;
    // SAFETY: on demande seulement la taille de la valeur ; les chaînes finissent par un zéro.
    let present = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, run.as_ptr(), name.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), std::ptr::null_mut(), &mut size)
    } == 0;
    if !present {
        return false;
    }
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

/// Active ou coupe le lancement avec Windows. Renvoie false si Windows a refusé.
pub fn set(on: bool) -> bool {
    let (run, approved, name) = (wide(RUN), wide(APPROVED), wide(NAME));
    // SAFETY: chaînes terminées par un zéro ; la donnée écrite est une chaîne UTF-16 avec son zéro.
    unsafe {
        // Une ancienne désactivation dans le Gestionnaire des tâches l'emporterait : on l'efface.
        RegDeleteKeyValueW(HKEY_CURRENT_USER, approved.as_ptr(), name.as_ptr());
        if !on {
            let r = RegDeleteKeyValueW(HKEY_CURRENT_USER, run.as_ptr(), name.as_ptr());
            return r == 0 || r == ERROR_FILE_NOT_FOUND;
        }
        let Ok(exe) = std::env::current_exe() else { return false };
        let value = wide(&format!("\"{}\" --no-browser", exe.display()));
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

/// Au lancement : si c'est activé, la ligne pointe vers ce programme-ci (au cas où il a été déplacé).
pub fn refresh() {
    if is_on() {
        set(true);
    }
}
