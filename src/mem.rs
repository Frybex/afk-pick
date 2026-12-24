//! Rend à Windows la mémoire et les connexions qui ne servent plus, active le mode
//! basse consommation (EcoQoS), et expose la compression LZMS de Windows (`cabinet.dll`,
//! zéro dépendance embarquée).

use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};

static SOILED: AtomicBool = AtomicBool::new(false);

/// Active Windows EcoQoS (PROCESS_POWER_THROTTLING_EXECUTION_SPEED) : le processus en tâche de
/// fond privilégie les cœurs efficaces et les fréquences basse tension.
pub fn enable_eco_qos() {
    use windows_sys::Win32::System::Threading::*;
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
    };
    // SAFETY: structure complète avec version ; poignée du processus courant.
    unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            (&raw const state).cast(),
            size_of_val(&state) as u32,
        );
    }
}

/// Un gros travail vient de finir (liste de champions, parties, mise à jour) : ménage au prochain passage.
pub fn soil() {
    SOILED.store(true, Ordering::Relaxed);
}

/// Appelé par le robot entre deux tours.
pub fn tidy() {
    crate::http::close_idle();
    if !crate::app::is_open() {
        crate::images::clear_cache();
    }
    if SOILED.swap(false, Ordering::Relaxed) {
        use windows_sys::Win32::System::Memory::*;
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        // HEAP_OPTIMIZE_RESOURCES_INFORMATION : version 1, aucune option.
        let info = [1u32, 0];
        // SAFETY: structure complète ; poignée nulle = tous les tas du programme, puis celui par défaut.
        unsafe {
            HeapSetInformation(
                std::ptr::null_mut(),
                HeapOptimizeResources,
                (&raw const info).cast(),
                size_of_val(&info),
            );
            HeapCompact(GetProcessHeap(), 0);
            // Fenêtre fermée : rend aussi les pages froides (démarrage, parseurs…) à Windows.
            if !crate::app::is_open() {
                SetProcessWorkingSetSizeEx(GetCurrentProcess(), usize::MAX, usize::MAX, 0);
            }
        }
    }
}

/// Charge une fonction d'une DLL Windows dans System32 uniquement (sécurité DLL hijacking).
pub fn system_fn(dll: &str, name: &std::ffi::CStr) -> Option<unsafe extern "system" fn() -> isize> {
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
    let dll = crate::http::wide(dll);
    // SAFETY: chaînes terminées par zéro ; uniquement les bibliothèques système de Windows.
    unsafe {
        let h = LoadLibraryExW(dll.as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if h.is_null() { None } else { GetProcAddress(h, name.as_ptr().cast()) }
    }
}

/// Compresse `data` en LZMS (API native de Windows `cabinet.dll`), préfixé de la taille brute (u32 LE).
pub fn compress_lzms(data: &[u8]) -> Option<Vec<u8>> {
    const LZMS: u32 = 5;
    type Create = unsafe extern "system" fn(u32, *const c_void, *mut *mut c_void) -> i32;
    type Compress = unsafe extern "system" fn(*mut c_void, *const u8, usize, *mut u8, usize, *mut usize) -> i32;
    type Close = unsafe extern "system" fn(*mut c_void) -> i32;
    let raw_len = u32::try_from(data.len()).ok()?;
    // SAFETY: signatures compressapi.h ; tampons valides pendant l'appel.
    unsafe {
        let create: Create = std::mem::transmute(system_fn("cabinet.dll", c"CreateCompressor")?);
        let compress: Compress = std::mem::transmute(system_fn("cabinet.dll", c"Compress")?);
        let close: Close = std::mem::transmute(system_fn("cabinet.dll", c"CloseCompressor")?);
        let mut h = null_mut();
        if create(LZMS, null(), &mut h) == 0 {
            return None;
        }
        let mut out = vec![0u8; 4 + data.len() + 4096];
        out[..4].copy_from_slice(&raw_len.to_le_bytes());
        let mut written = 0usize;
        let ok = compress(h, data.as_ptr(), data.len(), out[4..].as_mut_ptr(), out.len() - 4, &mut written);
        close(h);
        if ok == 0 {
            return None;
        }
        out.truncate(4 + written);
        Some(out)
    }
}

/// Décompresse un bloc LZMS brut dont on connaît la taille décompressée.
pub fn decompress_lzms_raw(data: &[u8], size: usize) -> Option<Vec<u8>> {
    const LZMS: u32 = 5;
    type Create = unsafe extern "system" fn(u32, *const c_void, *mut *mut c_void) -> i32;
    type Decompress = unsafe extern "system" fn(*mut c_void, *const u8, usize, *mut u8, usize, *mut usize) -> i32;
    type Close = unsafe extern "system" fn(*mut c_void) -> i32;
    // SAFETY: signatures compressapi.h ; Windows n'écrit pas au-delà de `size`.
    unsafe {
        let create: Create = std::mem::transmute(system_fn("cabinet.dll", c"CreateDecompressor")?);
        let decompress: Decompress = std::mem::transmute(system_fn("cabinet.dll", c"Decompress")?);
        let close: Close = std::mem::transmute(system_fn("cabinet.dll", c"CloseDecompressor")?);
        let mut h = null_mut();
        if create(LZMS, null(), &mut h) == 0 {
            return None;
        }
        let (mut out, mut written) = (vec![0u8; size], 0);
        let ok = decompress(h, data.as_ptr(), data.len(), out.as_mut_ptr(), size, &mut written);
        close(h);
        (ok != 0 && written == size).then_some(out)
    }
}

/// Décompresse un bloc écrit par `compress_lzms` (taille bornée à `max_bytes`).
pub fn decompress_lzms(framed: &[u8], max_bytes: usize) -> Option<Vec<u8>> {
    if framed.len() < 5 {
        return None;
    }
    let size = u32::from_le_bytes(framed[..4].try_into().ok()?) as usize;
    if size > max_bytes {
        return None;
    }
    decompress_lzms_raw(&framed[4..], size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lzms_aller_retour() {
        let src = r#"{"games":[{"id":1,"champ":64,"k":10,"d":2,"a":8}]}"#.repeat(20);
        let packed = compress_lzms(src.as_bytes()).unwrap();
        assert!(packed.len() * 4 < src.len(), "packed={} vs raw={}", packed.len(), src.len());
        assert_eq!(decompress_lzms(&packed, 1024 * 1024).unwrap(), src.as_bytes());
        assert!(decompress_lzms(&packed, 10).is_none());
    }
}
