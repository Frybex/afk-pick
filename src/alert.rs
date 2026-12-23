//! Le son qui rappelle de revenir quand la partie se charge (pour la partie trouvée, League a déjà le sien).
//! Seulement si personne ne touche au PC ; bouger la souris ou appuyer sur une touche l'arrête.
//! Le son est celui du client League. Il n'est pas dans AFK Pick : la page le télécharge une fois, comme les
//! images du jeu, et le range à côté des réglages (`rappel.wav`). Sans lui, pas de rappel sonore.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
use windows_sys::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_FILENAME, SND_NODEFAULT};
use windows_sys::Win32::System::SystemInformation::GetTickCount;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

/// Le fichier du rappel.
pub const FILE: &str = "rappel.wav";
/// Sa source : la copie publique des fichiers du jeu.
pub const SOURCE: &str =
    "https://raw.communitydragon.org/latest/plugins/rcp-fe-lol-champ-select/global/default/sounds/sfx-cs-draft-notif-yourpick.ogg";

/// Sans souris ni clavier depuis ce temps (ms), la personne n'est plus devant le PC.
const AWAY: u32 = 15_000;
/// La partie se charge : on rappelle plusieurs fois, sans insister pendant toute la partie.
const REPEATS: u32 = 5;
const EVERY: Duration = Duration::from_secs(8);

/// Change à chaque nouvelle alerte (ou arrêt) : celle d'avant se tait.
static CURRENT: AtomicU32 = AtomicU32::new(0);

/// Instant du dernier geste (ms depuis l'allumage du PC).
fn last_input() -> Option<u32> {
    let mut info = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    // SAFETY: `info` est à nous et porte sa taille.
    (unsafe { GetLastInputInfo(&mut info) } != 0).then_some(info.dwTime)
}

fn away() -> bool {
    // SAFETY: sans paramètre. La soustraction tient quand le compteur repart de zéro (49 jours).
    last_input().is_some_and(|t| unsafe { GetTickCount() }.wrapping_sub(t) >= AWAY)
}

fn play(wav: &Path) {
    let path = crate::http::wide(&wav.to_string_lossy());
    // SAFETY: chemin terminé par un zéro. Fichier absent : Windows ne joue rien.
    unsafe { PlaySoundW(path.as_ptr(), std::ptr::null_mut(), SND_FILENAME | SND_ASYNC | SND_NODEFAULT) };
}

fn silence() {
    // SAFETY: un son vide arrête celui en cours.
    unsafe { PlaySoundW(std::ptr::null(), std::ptr::null_mut(), 0) };
}

/// La partie se charge : plusieurs fois, jusqu'au premier geste.
pub fn loading(wav: PathBuf) {
    if cfg!(test) || !away() {
        return;
    }
    let (me, before) = (CURRENT.fetch_add(1, Ordering::Relaxed) + 1, last_input());
    std::thread::spawn(move || {
        for _ in 0..REPEATS {
            play(&wav);
            for _ in 0..EVERY.as_millis() / 200 {
                std::thread::sleep(Duration::from_millis(200));
                if CURRENT.load(Ordering::Relaxed) != me {
                    return;
                }
                if last_input() != before {
                    return silence();
                }
            }
        }
    });
}

/// Partie finie ou annulée, ou réglage éteint : on se tait.
pub fn stop() {
    CURRENT.fetch_add(1, Ordering::Relaxed);
    if !cfg!(test) {
        silence();
    }
}

/// Réglage allumé : on fait entendre le son une fois.
pub fn preview(wav: &Path) {
    if !cfg!(test) {
        play(wav);
    }
}
