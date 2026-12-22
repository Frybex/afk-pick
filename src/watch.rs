//! « Ouvrir AFK Pick quand League se lance » : League lui-même, pas le Riot Client.
//!
//! AFK Pick ouvert (près de l'horloge) : il montre sa fenêtre quand League arrive. AFK Pick fermé : un
//! guetteur, le même programme sans fenêtre ni icône, attend League puis lance AFK Pick et s'arrête.
//! Windows le démarre avec le PC, et AFK Pick le laisse derrière lui quand on le quitte.

use crate::http::wide;
use crate::lcu::{Process, league_alive, league_running};
use crate::state::Shared;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError};
use windows_sys::Win32::System::Threading::{CreateMutexW, OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE};

/// Lance le programme en guetteur.
pub const ARG: &str = "--wait-league";
/// Avec `ARG` : on vient de quitter AFK Pick, un League déjà ouvert ne le rouvre pas.
const AFTER_QUIT: &str = "--after-quit";
const TICK: Duration = Duration::from_secs(2);
const APP: &str = "Local\\AFK Pick ouvert";
const WAITER: &str = "Local\\AFK Pick guette League";

/// Le réglage est-il allumé ? (Lu en quittant, là où les réglages ne sont pas à portée.)
static WANTED: AtomicBool = AtomicBool::new(false);

/// Prend un nom pour toute la vie du programme ; faux s'il est déjà pris.
fn claim(name: &str) -> bool {
    let name = wide(name);
    // SAFETY: chaîne terminée par un zéro ; la poignée est gardée exprès jusqu'à la fin du programme.
    unsafe { !CreateMutexW(std::ptr::null(), 0, name.as_ptr()).is_null() && GetLastError() != ERROR_ALREADY_EXISTS }
}

fn taken(name: &str) -> bool {
    let name = wide(name);
    // SAFETY: poignée vérifiée puis fermée.
    unsafe {
        let h = OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, 0, name.as_ptr());
        if !h.is_null() {
            CloseHandle(h);
        }
        !h.is_null()
    }
}

/// League vient-il de s'ouvrir ?
struct Opening {
    open: bool,
}

impl Opening {
    fn seen(&mut self, open: bool) -> bool {
        !std::mem::replace(&mut self.open, open) && open
    }
}

/// League vu d'ici : ouvert dès que sa fenêtre existe, fermé quand son client s'arrête. Entre les deux
/// (League peut fermer sa fenêtre pendant une partie), on attend la fin du client sans rien chercher.
pub struct League {
    opening: Opening,
    client: Option<Process>,
}

impl League {
    fn new(open: bool) -> League {
        League { opening: Opening { open }, client: None }
    }

    /// League vient-il de s'ouvrir ?
    fn opened(&mut self) -> bool {
        if self.client.as_ref().is_some_and(|c| c.closed_within(0)) {
            self.client = None;
        }
        let window = league_running();
        if window && self.client.is_none() {
            self.client = Process::league_client();
        }
        self.opening.seen(window || self.client.is_some())
    }

    /// Dans AFK Pick, à chaque tour du robot : montre la fenêtre quand League s'ouvre.
    pub fn tick(&mut self, sh: &Shared) {
        let on = sh.lock().config.with_league;
        WANTED.store(on, Ordering::Relaxed);
        if self.opened() && on && !crate::app::is_open() {
            crate::app::show();
        }
    }
}

/// Dans AFK Pick : prend la place du guetteur. Le robot fait ensuite le guet (`League::tick`).
pub fn start() -> League {
    claim(APP);
    League::new(league_alive())
}

/// On quitte AFK Pick : le guetteur prend la suite si le réglage est allumé.
pub fn leave_waiter() {
    if WANTED.load(Ordering::Relaxed)
        && let Ok(exe) = std::env::current_exe()
    {
        let _ = std::process::Command::new(exe).args([ARG, AFTER_QUIT]).spawn();
    }
}

/// Le guetteur : attend League, lance AFK Pick, puis s'arrête.
pub fn wait(args: &[String]) {
    // Le temps que l'AFK Pick qu'on vient de quitter disparaisse.
    std::thread::sleep(TICK);
    if !claim(WAITER) {
        return;
    }
    let mut league = League::new(args.iter().any(|a| a == AFTER_QUIT) && league_alive());
    // AFK Pick ouvert entre-temps : c'est lui qui guette.
    while !taken(APP) {
        if league.opened() {
            if let Ok(exe) = std::env::current_exe() {
                let _ = std::process::Command::new(exe).spawn();
            }
            return;
        }
        std::thread::sleep(TICK);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn league_deja_ouvert_ne_compte_pas() {
        let mut quit = Opening { open: true };
        assert!(!quit.seen(true));
        assert!(!quit.seen(false));
        assert!(quit.seen(true));
        assert!(!quit.seen(true));
        // Au démarrage du PC, un League déjà là compte.
        assert!(Opening { open: false }.seen(true));
    }

    #[test]
    fn un_seul_guetteur() {
        let name = format!("Local\\AFK Pick test {}", std::process::id());
        assert!(!taken(&name));
        assert!(claim(&name));
        assert!(taken(&name));
        assert!(!claim(&name));
    }
}
