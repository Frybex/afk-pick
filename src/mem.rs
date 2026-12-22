//! Rend à Windows la mémoire et les connexions qui ne servent plus.

use std::sync::atomic::{AtomicBool, Ordering};

static SOILED: AtomicBool = AtomicBool::new(false);

/// Un gros travail vient de finir (liste de champions, parties, mise à jour) : ménage au prochain passage.
pub fn soil() {
    SOILED.store(true, Ordering::Relaxed);
}

/// Appelé par le robot entre deux tours.
pub fn tidy() {
    crate::http::close_idle();
    if SOILED.swap(false, Ordering::Relaxed) {
        use windows_sys::Win32::System::Memory::*;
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
        }
    }
}
