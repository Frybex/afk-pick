//! « Masquer le client League » : on ne voit plus que AFK Pick. League tourne en deux morceaux, le client
//! (LeagueClient.exe, qui fait tout) et sa fenêtre (LeagueClientUx.exe, ~800 Mo). On ferme la fenêtre par
//! la commande du client, qui continue sans elle, même pour lancer la partie.
//!
//! Le client la rouvre à chaque sélection et après chaque partie. Windows nous prévient dès qu'elle est
//! créée, une demi-seconde avant qu'elle s'affiche : on la rend transparente, puis on la referme. Il ne
//! faut jamais l'arrêter de force : au deuxième arrêt pendant son démarrage, le client se ferme aussi.
//! Rien ne tourne entre-temps.

use crate::http::wide;
use crate::lcu::{Api, Lcu, is_league_window};
use crate::state::Shared;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

struct Ctx {
    sh: Arc<Shared>,
    lcu: Arc<Lcu>,
}

static CTX: OnceLock<Ctx> = OnceLock::new();
/// La fenêtre de League doit-elle rester cachée en ce moment ?
static ON: AtomicBool = AtomicBool::new(false);
/// « Ouvrir League » : visible jusqu'à la prochaine partie, ou jusqu'à ce que League se ferme.
static SHOWN: AtomicBool = AtomicBool::new(false);
/// Le fil des écoutes, pour lui parler.
static THREAD: AtomicU32 = AtomicU32::new(0);
/// Une fermeture est déjà en route.
static CLOSING: AtomicBool = AtomicBool::new(false);
/// Depuis quand une fenêtre est transparente sans que le client réponde.
static WAITING: Mutex<Option<Instant>> = Mutex::new(None);

/// Le client ne répond pas depuis ce temps-là : League a peut-être quelque chose à dire, on le montre.
const GIVE_UP: Duration = Duration::from_secs(60);
const APPLY: u32 = WM_APP + 1;
const STYLES: isize = (WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW) as isize;

/// League tourne-t-il sans fenêtre, exprès ? (Son absence ne veut alors pas dire qu'il est fermé.)
pub fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

fn in_game(phase: &str) -> bool {
    matches!(phase, "GameStart" | "InProgress")
}

/// Quand le jeu a planté, il faut voir League : c'est lui qui a le bouton « Se reconnecter ».
fn wanted(hide: bool, shown: bool, phase: &str) -> bool {
    hide && !shown && phase != "Reconnect"
}

/// À chaque tour du robot : suit le réglage et l'état de League.
pub fn tick(sh: &Shared) {
    static READY: AtomicBool = AtomicBool::new(false);
    let (hide, connected, phase) = {
        let s = sh.lock();
        (s.config.hide_league, s.connected, s.phase.clone())
    };
    let was_ready = READY.swap(connected, Ordering::Relaxed);
    // Fermé pour de bon : tant que son client s'arrête, on ne le reprend pas pour un League caché.
    if !hide || in_game(&phase) || (!connected && SHOWN.load(Ordering::Relaxed) && !crate::lcu::league_alive()) {
        SHOWN.store(false, Ordering::Relaxed);
    }
    let mut waiting = WAITING.lock().unwrap_or_else(|e| e.into_inner());
    if connected {
        *waiting = None;
    } else if waiting.is_some_and(|t| t.elapsed() > GIVE_UP) {
        *waiting = None;
        SHOWN.store(true, Ordering::Relaxed);
    }
    drop(waiting);
    let want = wanted(hide, SHOWN.load(Ordering::Relaxed), &phase);
    if ON.swap(want, Ordering::Relaxed) != want || (want && connected && !was_ready) {
        apply();
    }
}

fn apply() {
    // SAFETY: message sans pointeur ; zéro tant que le fil n'est pas prêt (il s'applique en démarrant).
    unsafe { PostThreadMessageW(THREAD.load(Ordering::Relaxed), APPLY, 0, 0) };
}

/// « Ouvrir League ». Faux s'il ne tourne pas : il faut le lancer.
pub fn show_league() -> bool {
    if !CTX.get().is_some_and(|c| c.sh.connected()) {
        return false;
    }
    SHOWN.store(true, Ordering::Relaxed);
    if ON.swap(false, Ordering::Relaxed) {
        apply();
    } else {
        std::thread::spawn(open);
    }
    true
}

/// On quitte AFK Pick : sans lui, plus rien ne rouvrirait League.
pub fn leave() {
    let hidden = ON.swap(false, Ordering::Relaxed);
    // Même si « Ouvrir League » vient d'être cliqué : son travail s'arrêterait avec nous.
    windows().into_iter().for_each(reveal);
    if (hidden || (SHOWN.load(Ordering::Relaxed) && !on_screen()))
        && let Some(c) = CTX.get()
        && c.sh.connected()
    {
        let _ = c.lcu.call("POST", "/riotclient/ux-show", None);
    }
}

/// Les fenêtres de League, cachées ou non.
fn windows() -> Vec<HWND> {
    let class = wide("RCLIENT");
    let (mut w, mut found) = (null_mut(), Vec::new());
    loop {
        // SAFETY: classe terminée par un zéro ; une fenêtre disparue arrête le parcours.
        w = unsafe { FindWindowExW(null_mut(), w, class.as_ptr(), std::ptr::null()) };
        if w.is_null() {
            return found;
        }
        if is_league_window(w) {
            found.push(w);
        }
    }
}

/// Une fenêtre de League est-elle affichée (même transparente) ?
fn on_screen() -> bool {
    // SAFETY: une fenêtre disparue répond non.
    windows().into_iter().any(|w| unsafe { IsWindowVisible(w) } != 0)
}

fn conceal(w: HWND) {
    // SAFETY: appels Win32 sans pointeur ; une fenêtre disparue les fait seulement échouer.
    unsafe {
        SetWindowLongPtrW(w, GWL_EXSTYLE, GetWindowLongPtrW(w, GWL_EXSTYLE) | STYLES);
        SetLayeredWindowAttributes(w, 0, 0, LWA_ALPHA);
    }
}

fn reveal(w: HWND) {
    // SAFETY: comme `conceal`.
    unsafe {
        let style = GetWindowLongPtrW(w, GWL_EXSTYLE);
        if style & STYLES != STYLES {
            return;
        }
        let visible = IsWindowVisible(w) != 0;
        // Cachée puis remontrée : sinon son bouton ne revient pas dans la barre des tâches.
        if visible {
            ShowWindow(w, SW_HIDE);
        }
        SetLayeredWindowAttributes(w, 0, 255, LWA_ALPHA);
        SetWindowLongPtrW(w, GWL_EXSTYLE, style & !STYLES);
        if visible {
            ShowWindow(w, SW_SHOW);
        }
    }
}

/// Demande au client de fermer sa fenêtre. Pas prêt : `tick` le refera quand il répondra.
fn close() {
    let Some(c) = CTX.get() else { return };
    if !c.sh.connected() {
        WAITING.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Instant::now);
        return;
    }
    if CLOSING.swap(true, Ordering::AcqRel) {
        return;
    }
    std::thread::spawn(move || {
        // Encore là après trois secondes (client pas prêt, fenêtre recréée) : on redemande, sans insister.
        for tries in 0.. {
            if !on() {
                break;
            }
            if tries == 4 {
                // Elle ne veut pas se fermer : on la rend tout de suite, plutôt que de la laisser transparente.
                SHOWN.store(true, Ordering::Relaxed);
                if ON.swap(false, Ordering::Relaxed) {
                    apply();
                }
                break;
            }
            let _ = c.lcu.call("POST", "/riotclient/kill-ux", None);
            for _ in 0..15 {
                std::thread::sleep(Duration::from_millis(200));
                if !on() || !on_screen() {
                    break;
                }
            }
            if !on_screen() {
                break;
            }
        }
        CLOSING.store(false, Ordering::Release);
        // « Ouvrir League » pendant la fermeture : c'est lui qui gagne.
        if !on() {
            open();
        } else if on_screen() && !SHOWN.load(Ordering::Relaxed) {
            close(); // rouverte à l'instant
        }
    });
}

/// Rend sa fenêtre à League (jamais pendant une partie : il la rouvrira lui-même à la fin).
fn open() {
    let Some(c) = CTX.get() else { return };
    let free = {
        let s = c.sh.lock();
        s.connected && !in_game(&s.phase)
    };
    if free {
        let _ = c.lcu.call("POST", "/riotclient/ux-show", None);
    }
}

unsafe extern "system" fn on_event(_: HWINEVENTHOOK, event: u32, w: HWND, object: i32, child: i32, _: u32, _: u32) {
    if object != OBJID_WINDOW || child != 0 || w.is_null() || !on() {
        return;
    }
    let mut class = [0u16; 9];
    // SAFETY: tampon de taille fixe ; une fenêtre disparue renvoie zéro.
    let n = unsafe { GetClassNameW(w, class.as_mut_ptr(), class.len() as i32) };
    if n != 7 || !class[..7].iter().copied().eq("RCLIENT".encode_utf16()) || !is_league_window(w) {
        return;
    }
    conceal(w);
    if event == EVENT_OBJECT_SHOW {
        close();
    }
}

/// Le fil des écoutes : ne se réveille que si Windows crée une fenêtre, et seulement si l'option sert.
pub fn run(sh: Arc<Shared>, lcu: Arc<Lcu>) {
    let _ = CTX.set(Ctx { sh, lcu });
    // SAFETY: le fil qui pose les écoutes lit ses messages jusqu'à la fin du programme.
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        // Crée la file de messages avant de donner l'adresse du fil.
        PeekMessageW(&mut msg, null_mut(), WM_USER, WM_USER, PM_NOREMOVE);
        THREAD.store(GetCurrentThreadId(), Ordering::Relaxed);
        let mut hook: HWINEVENTHOOK = null_mut();
        let mut first = true;
        loop {
            if std::mem::take(&mut first) || (msg.hwnd.is_null() && msg.message == APPLY) {
                if on() {
                    if hook.is_null() {
                        hook = SetWinEventHook(EVENT_OBJECT_CREATE, EVENT_OBJECT_SHOW, null_mut(), Some(on_event), 0, 0, WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS);
                    }
                    let open = windows();
                    open.iter().for_each(|w| conceal(*w));
                    if !open.is_empty() {
                        close();
                    }
                } else if !hook.is_null() {
                    UnhookWinEvent(hook);
                    hook = null_mut();
                    windows().into_iter().for_each(reveal);
                    std::thread::spawn(open);
                }
            } else {
                DispatchMessageW(&msg);
            }
            if GetMessageW(&mut msg, null_mut(), 0, 0) <= 0 {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_sauf_quand_il_faut_voir_league() {
        assert!(wanted(true, false, "ChampSelect") && wanted(true, false, ""));
        assert!(!wanted(false, false, "None"), "option éteinte");
        assert!(!wanted(true, true, "None"), "« Ouvrir League »");
        assert!(!wanted(true, false, "Reconnect"), "jeu planté : il faut « Se reconnecter »");
    }

    #[test]
    fn reste_ouvert_jusqu_a_la_partie() {
        assert!(in_game("InProgress"));
        assert!(!in_game("ChampSelect") && !in_game("Reconnect") && !in_game("EndOfGame"));
    }
}
