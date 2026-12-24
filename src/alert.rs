//! Les sons de League, joués par AFK Pick quand le launcher est caché : c'est sa fenêtre qui les joue, et
//! elle est alors fermée. Partie trouvée, puis chaque étape de la sélection : le client annonce lui-même le
//! son à jouer (`/lol-champ-select/v1/sfx-notifications`, voir `live`), sa fenêtre ne fait que suivre. Les
//! quelques sons que la fenêtre décide seule sont retrouvés en comparant deux états de la sélection.
//!
//! En plus, un rappel quand la partie se charge, seulement si personne ne touche au PC ; bouger la souris
//! ou appuyer sur une touche l'arrête.
//!
//! Aucun son n'est dans AFK Pick : ils sont téléchargés une fois, comme les images du jeu, et rangés à côté
//! des réglages (dossier `sons`). Les voix et les bruitages des champions viennent du client.

use crate::lcu::Lcu;
use crate::state::Shared;
use serde_json::Value;
use std::sync::atomic::{AtomicU8, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use windows_sys::Win32::Media::Audio::*;
use windows_sys::Win32::System::SystemInformation::GetTickCount;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

/// Les trois sortes de sons : chacune s'arrête à part.
pub const FOUND: usize = 0;
pub const SELECT: usize = 1;
pub const LOADING: usize = 2;

/// La copie publique des fichiers du jeu.
const PLUGINS: &str = "https://raw.communitydragon.org/latest/plugins";
const READY: &str = "sfx-readycheck-intro";
const YOUR_PICK: &str = "sfx-cs-draft-notif-yourpick";
const YOUR_BAN: &str = "sfx-cs-draft-notif-yourban";
const BANS_START: &str = "sfx-cs-draft-10ban-intro";
const BANS_DONE: &str = "sfx-cs-draft-10ban-team-bans-locked";
const PICKS_START: &str = "sfx-cs-draft-pick-intro";
const SWAP: &str = "sfx-cs-notif-swaprequest-rcvd";
const ROLE_SWAP: &str = "sfx-cs-notif-roleswaprequest-rcvd";

/// Annonce du client → son, comme dans le launcher (`soundOptionsByEventType`).
const EVENTS: [(&str, &str); 17] = [
    ("my-turn-to-ban", YOUR_BAN),
    ("my-turn-to-pick", YOUR_PICK),
    ("ten-bans-my-ban-completed", "sfx-cs-draft-10ban-your-ban"),
    ("ten-bans-ally-ban-completed", "sfx-cs-draft-10ban-ally-ban"),
    ("serial-bans-ally-ban-completed", "sfx-cs-draft-ban-your-team"),
    ("serial-bans-enemy-ban-completed", "sfx-cs-draft-ban-enemy-team"),
    ("draft-my-pick-sniped", "sfx-cs-draft-10ban-your-pick-denied"),
    ("draft-my-team-first-pick-notif", "sfx-cs-draft-left-first-pick"),
    ("draft-their-team-first-pick-notif", "sfx-cs-draft-right-first-pick"),
    ("draft-pick-locked-in-my-team-single", "sfx-cs-draft-left-pick-single"),
    ("draft-pick-locked-in-their-team-single", "sfx-cs-draft-right-pick-single"),
    ("pin-drop-local-player", "sfx-cs-draft-posassign-player"),
    ("pin-drop-ally-0", "sfx-cs-draft-posassign-ally-0"),
    ("pin-drop-ally-1", "sfx-cs-draft-posassign-ally-1"),
    ("pin-drop-ally-2", "sfx-cs-draft-posassign-ally-2"),
    ("pin-drop-ally-3", "sfx-cs-draft-posassign-ally-3"),
    ("pin-drop-ally-4", "sfx-cs-draft-posassign-ally-4"),
];
/// Les sons que la fenêtre du launcher décide seule.
const OTHERS: [&str; 6] = [READY, BANS_START, BANS_DONE, PICKS_START, SWAP, ROLE_SWAP];

/// Sans souris ni clavier depuis ce temps (ms), la personne n'est plus devant le PC.
const AWAY: u32 = 15_000;
/// La partie se charge : on rappelle plusieurs fois, sans insister pendant toute la partie.
const REPEATS: u32 = 5;
const EVERY: Duration = Duration::from_secs(8);

static CTX: OnceLock<(Arc<Shared>, Arc<Lcu>)> = OnceLock::new();
/// Le même volume pour tous : League les a déjà équilibrés entre eux.
static VOLUME: AtomicU8 = AtomicU8::new(0);
/// Change à chaque arrêt : les sons commencés avant se taisent.
static CURRENT: [AtomicU32; 3] = [const { AtomicU32::new(0) }; 3];
/// Combien de sons jouent en ce moment.
static PLAYING: AtomicU32 = AtomicU32::new(0);
/// Une seule voix de champion à la fois : la nouvelle coupe l'ancienne, comme dans le launcher.
static VOICE: AtomicU32 = AtomicU32::new(0);

/// Sans cet appel (tests), aucun son ne sort.
pub fn init(sh: Arc<Shared>, lcu: Arc<Lcu>) {
    let c = sh.config().0;
    set_volume(c.volume);
    let _ = CTX.set((sh, lcu));
    if c.sound {
        prepare();
    }
}

pub fn set_volume(volume: u8) {
    VOLUME.store(volume.min(100), Relaxed);
}

/// Télécharge d'avance les sons qui manquent : en pleine sélection, ils arriveraient en retard.
/// Launcher affiché : seul le son de rappel (`YOUR_PICK`, ~100 Ko) sert ; les 22 autres ne sont
/// téléchargés que si « Cacher le launcher LoL » est activé (économie de 1,25 Mo et 22 requêtes).
pub fn prepare() {
    let _ = std::thread::Builder::new().stack_size(128 * 1024).spawn(|| {
        let Some((sh, _)) = CTX.get() else { return };
        // Le rappel d'avant la 1.2 : un seul son, converti par la page.
        let _ = std::fs::remove_file(sh.file("rappel.wav"));
        let all = sh.lock().config.hide_league;
        if all {
            EVENTS.iter().map(|e| e.1).chain(OTHERS).for_each(|name| drop(game_sound(sh, name)));
        } else {
            let _ = game_sound(sh, YOUR_PICK);
        }
    });
}

// ---------- Quand jouer ----------

/// Le launcher est-il caché, et les sons allumés ? (Affiché, il les joue lui-même.)
fn instead() -> bool {
    crate::hide::on() && CTX.get().is_some_and(|(sh, _)| sh.lock().config.sound)
}

/// Partie trouvée.
pub fn found() {
    if instead() {
        start(FOUND, Source::Game(READY), Duration::ZERO, false);
    }
}

/// Le client annonce des sons : `[{ "eventType": "my-turn-to-ban", "delayMillis": 0, "path": "" }]`.
pub fn notified(list: &Value) {
    if !instead() {
        return;
    }
    for (source, delay, voice) in list.as_array().into_iter().flatten().filter_map(announced) {
        start(SELECT, source, delay, voice);
    }
}

fn announced(n: &Value) -> Option<(Source, Duration, bool)> {
    let event = n["eventType"].as_str()?;
    let delay = Duration::from_millis(n["delayMillis"].as_u64().unwrap_or(0).min(30_000));
    let source = match event {
        "champion-ban-vo" | "champion-pick-vo" | "champion-stinger-sfx" => {
            Source::Client(n["path"].as_str().filter(|p| p.starts_with("/lol-game-data/assets/"))?.to_string())
        }
        _ => Source::Game(EVENTS.iter().find(|e| e.0 == event)?.1),
    };
    Some((source, delay, event.ends_with("-vo")))
}

/// La sélection vient de changer.
pub fn selection(before: &Value, now: &Value) {
    if instead() {
        steps(before, now).into_iter().for_each(|name| start(SELECT, Source::Game(name), Duration::ZERO, false));
    }
}

/// Début des bans, bans révélés, début des choix, échange proposé (deux états de `bot::cs_view`).
fn steps(before: &Value, now: &Value) -> Vec<&'static str> {
    let list = |v: &'_ Value, key: &str| v[key].as_array().cloned().unwrap_or_default();
    let mut out = Vec::new();
    if before["step"] != now["step"] {
        // Les modes sans bans n'ont pas ces annonces.
        let draft = now["bans"]["slots"][0].as_u64().unwrap_or(0) > 0;
        let mine = list(now, "ally").iter().any(|p| p["me"] == true && p["acting"] == true);
        match now["step"].as_str() {
            // À toi de bannir : le client l'annonce déjà.
            Some("ban") if !mine => out.push(BANS_START),
            Some("ten_bans_reveal") => out.push(BANS_DONE),
            Some("pick") if draft => out.push(PICKS_START),
            _ => {}
        }
    }
    let had = list(before, "swaps");
    let received = |x: &Value| x["state"] == "RECEIVED";
    for x in list(now, "swaps").iter().filter(|x| received(x)) {
        if !had.iter().any(|o| received(o) && o["kind"] == x["kind"] && o["id"] == x["id"]) {
            out.push(if x["kind"] == "position" { ROLE_SWAP } else { SWAP });
        }
    }
    out
}

/// La partie se charge : plusieurs fois, jusqu'au premier geste.
pub fn loading() {
    if CTX.get().is_none() || !away() {
        return;
    }
    stop(LOADING);
    let (me, before) = (CURRENT[LOADING].load(Relaxed), last_input());
    std::thread::spawn(move || {
        for _ in 0..REPEATS {
            start(LOADING, Source::Game(YOUR_PICK), Duration::ZERO, false);
            for _ in 0..EVERY.as_millis() / 200 {
                std::thread::sleep(Duration::from_millis(200));
                if CURRENT[LOADING].load(Relaxed) != me {
                    return;
                }
                if last_input() != before {
                    return stop(LOADING);
                }
            }
        }
    });
}

/// Fait taire une sorte de sons.
pub fn stop(kind: usize) {
    CURRENT[kind].fetch_add(1, Relaxed);
}

/// Les réglages : le son de la partie trouvée à ce volume. Déjà en train de jouer, il change de volume sans recommencer,
/// sauf si on le demande (`again`).
pub fn test(volume: u8, again: bool) {
    set_volume(volume);
    if again {
        stop(FOUND);
    } else if PLAYING.load(Relaxed) > 0 {
        return;
    }
    start(FOUND, Source::Game(READY), Duration::ZERO, false);
}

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

// ---------- Les fichiers ----------

#[derive(Debug, PartialEq)]
enum Source {
    /// Un son du launcher, par son nom.
    Game(&'static str),
    /// Un fichier du client (voix et bruitage d'un champion), par son adresse.
    Client(String),
}

/// Un son du launcher : celui gardé sur ce PC, sinon téléchargé.
fn game_sound(sh: &Shared, name: &str) -> Option<Vec<u8>> {
    let dir = sh.file("sons");
    let file = dir.join(format!("{name}.ogg"));
    if let Some(ogg) = std::fs::read(&file).ok().filter(|b| b.starts_with(b"OggS")) {
        return Some(ogg);
    }
    let plugin = if name == READY { "rcp-fe-lol-static-assets" } else { "rcp-fe-lol-champ-select" };
    let ogg = crate::http::get_url(&format!("{PLUGINS}/{plugin}/global/default/sounds/{name}.ogg"), "audio/ogg", 1024 * 1024)
        .filter(|b| b.starts_with(b"OggS"))?;
    // Écrit à côté puis renommé : un fichier coupé en route ne reste jamais. Un nom par fil : deux peuvent
    // télécharger le même son.
    let _ = std::fs::create_dir_all(&dir);
    let tmp = dir.join(format!("{name}.{:?}.tmp", std::thread::current().id()).replace(['(', ')'], ""));
    if std::fs::write(&tmp, &ogg).and_then(|_| std::fs::rename(&tmp, &file)).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    Some(ogg)
}

struct Pcm {
    channels: u16,
    rate: u32,
    samples: Vec<i16>,
}

fn decode(ogg: &[u8]) -> Option<Pcm> {
    let mut r = lewton::inside_ogg::OggStreamReader::new(std::io::Cursor::new(ogg)).ok()?;
    let (channels, rate) = (r.ident_hdr.audio_channels as u16, r.ident_hdr.audio_sample_rate);
    let mut samples = Vec::new();
    while let Ok(Some(packet)) = r.read_dec_packet_itl() {
        samples.extend(packet);
    }
    ((1..=2).contains(&channels) && (8_000..=192_000).contains(&rate) && !samples.is_empty()).then_some(Pcm { channels, rate, samples })
}

// ---------- Jouer ----------

/// Les sons de League sont très bas : on les remonte, sans jamais saturer. Le même réglage pour tous, pour
/// garder leurs différences.
fn boost(samples: &[i16]) -> f32 {
    let peak = samples.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0).max(1) as f32 / 32768.0;
    (0.95 / peak).min(1.6)
}

/// L'oreille n'entend pas la moitié du signal comme moitié moins fort : au carré, la jauge semble régulière.
fn gain(volume: u8) -> f32 {
    (volume as f32 / 100.0).powi(2)
}

/// Compte un son qui joue, jusqu'à sa fin (même imprévue).
struct Playing;
impl Drop for Playing {
    fn drop(&mut self) {
        PLAYING.fetch_sub(1, Relaxed);
    }
}

fn start(kind: usize, source: Source, delay: Duration, voice: bool) {
    let Some((sh, lcu)) = CTX.get() else { return };
    let me = CURRENT[kind].load(Relaxed);
    PLAYING.fetch_add(1, Relaxed);
    let playing = Playing;
    let _ = std::thread::Builder::new().stack_size(512 * 1024).spawn(move || {
        let _playing = playing;
        std::thread::sleep(delay);
        let turn = if voice { VOICE.fetch_add(1, Relaxed) + 1 } else { 0 };
        let level = || {
            let on = CURRENT[kind].load(Relaxed) == me && (!voice || VOICE.load(Relaxed) == turn);
            on.then(|| gain(VOLUME.load(Relaxed)))
        };
        // Arrêté pendant l'attente : inutile de le lire.
        if level().is_none() {
            return;
        }
        let ogg = match &source {
            Source::Game(name) => game_sound(sh, name),
            Source::Client(path) => lcu.raw(path),
        };
        if let Some(pcm) = ogg.and_then(|o| decode(&o)) {
            play(&pcm, level);
        }
    });
}

/// Joue par petits morceaux, chacun au volume du moment. `level` : le volume voulu, `None` pour arrêter.
fn play(pcm: &Pcm, level: impl Fn() -> Option<f32>) {
    const PARTS: usize = 4;
    let align = pcm.channels * 2;
    let format = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: pcm.channels,
        nSamplesPerSec: pcm.rate,
        nAvgBytesPerSec: pcm.rate * align as u32,
        nBlockAlign: align,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    let mut out: HWAVEOUT = std::ptr::null_mut();
    // SAFETY: `out` et `format` sont à nous le temps de l'appel. Pas de carte son : on ne joue rien.
    if unsafe { waveOutOpen(&mut out, WAVE_MAPPER, &format, 0, 0, CALLBACK_NULL) } != 0 {
        return;
    }
    // 25 ms par morceau : la jauge répond en un dixième de seconde.
    let part = (pcm.rate as usize / 40) * pcm.channels as usize;
    let mut data = vec![0i16; part * PARTS];
    let base = data.as_mut_ptr();
    // SAFETY: tout à zéro est une en-tête valide.
    let mut heads: [WAVEHDR; PARTS] = unsafe { std::mem::zeroed() };
    let heads = heads.as_mut_ptr();
    let size = size_of::<WAVEHDR>() as u32;
    // SAFETY: Windows remplit ce champ de son côté ; `heads` vit jusqu'à la fin de la fonction.
    let flags = |i: usize| unsafe { std::ptr::addr_of!((*heads.add(i)).dwFlags).read_unaligned() };
    let boost = boost(&pcm.samples);
    let mut now = level().unwrap_or(0.0);
    let (mut at, mut ended) = (0, false);
    while !ended && at < pcm.samples.len() {
        for i in 0..PARTS {
            if ended || at >= pcm.samples.len() || (flags(i) != 0 && flags(i) & WHDR_DONE == 0) {
                continue;
            }
            // Le volume glisse d'un morceau à l'autre, jusqu'à zéro pour arrêter : jamais de claquement.
            let want = level();
            ended = want.is_none();
            let (from, to) = (now, want.unwrap_or(0.0));
            let src = &pcm.samples[at..(at + part).min(pcm.samples.len())];
            // SAFETY: ce morceau n'est plus lu par Windows (WHDR_DONE, ou jamais donné) ; il tient dans `data`.
            unsafe {
                let head = heads.add(i);
                if flags(i) != 0 {
                    waveOutUnprepareHeader(out, head, size);
                }
                let dst = base.add(i * part);
                for (n, s) in src.iter().enumerate() {
                    let level = from + (to - from) * n as f32 / src.len() as f32;
                    dst.add(n).write((*s as f32 * boost * level) as i16);
                }
                *head = std::mem::zeroed();
                (*head).lpData = dst.cast();
                (*head).dwBufferLength = (src.len() * 2) as u32;
                if waveOutPrepareHeader(out, head, size) != 0 || waveOutWrite(out, head, size) != 0 {
                    // Casque débranché : on s'arrête là.
                    ended = true;
                    waveOutReset(out);
                    waveOutUnprepareHeader(out, head, size);
                    *head = std::mem::zeroed();
                }
            }
            now = to;
            at += src.len();
        }
        std::thread::sleep(Duration::from_millis(8));
    }
    // On laisse finir ce qui est donné (un dixième de seconde), sans attendre une carte son disparue.
    for _ in 0..50 {
        if (0..PARTS).all(|i| flags(i) == 0 || flags(i) & WHDR_DONE != 0) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // SAFETY: `waveOutReset` rend tous les morceaux ; `data` et `heads` ne sont libérés qu'après.
    unsafe {
        waveOutReset(out);
        (0..PARTS).filter(|i| flags(*i) != 0).for_each(|i| {
            waveOutUnprepareHeader(out, heads.add(i), size);
        });
        waveOutClose(out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn annonces_du_client() {
        let a = |v: Value| announced(&v);
        assert_eq!(a(json!({ "eventType": "my-turn-to-ban", "delayMillis": 250, "path": "" })), Some((Source::Game(YOUR_BAN), Duration::from_millis(250), false)));
        let voice = "/lol-game-data/assets/v1/champion-choose-vo/64.ogg";
        assert_eq!(a(json!({ "eventType": "champion-pick-vo", "delayMillis": 0, "path": voice })), Some((Source::Client(voice.into()), Duration::ZERO, true)));
        assert!(!a(json!({ "eventType": "champion-stinger-sfx", "path": voice })).unwrap().2, "le bruitage ne coupe pas la voix");
        // Inconnue, sans fichier, ou abîmée : rien.
        assert_eq!(a(json!({ "eventType": "nouveau", "delayMillis": 0 })), None);
        assert_eq!(a(json!({ "eventType": "champion-pick-vo", "path": "" })), None);
        assert_eq!(a(json!(3)), None);
    }

    fn view(step: &str, acting: bool, swaps: Value) -> Value {
        json!({ "step": step, "ally": [{ "me": true, "acting": acting }], "bans": { "slots": [5, 5] }, "swaps": swaps })
    }

    #[test]
    fn etapes_que_le_client_n_annonce_pas() {
        let v = |s, a| view(s, a, json!([]));
        assert_eq!(steps(&v("", false), &v("ban", false)), [BANS_START]);
        assert!(steps(&v("", false), &v("ban", true)).is_empty(), "ton tour : déjà annoncé");
        assert_eq!(steps(&v("ban", true), &v("ten_bans_reveal", false)), [BANS_DONE]);
        assert_eq!(steps(&v("ten_bans_reveal", false), &v("pick", false)), [PICKS_START]);
        assert!(steps(&v("pick", false), &v("pick", true)).is_empty());
        let mut aram = v("pick", true);
        aram["bans"]["slots"] = json!([0, 0]);
        assert!(steps(&v("", false), &aram).is_empty(), "pas de bans, pas d'annonce");
    }

    #[test]
    fn un_echange_propose_sonne_une_fois() {
        let x = |state: &str, kind: &str| view("pick", false, json!([{ "kind": kind, "id": 7, "cell": 1, "state": state }]));
        assert_eq!(steps(&x("AVAILABLE", "order"), &x("RECEIVED", "order")), [SWAP]);
        assert_eq!(steps(&x("AVAILABLE", "position"), &x("RECEIVED", "position")), [ROLE_SWAP]);
        assert!(steps(&x("RECEIVED", "order"), &x("RECEIVED", "order")).is_empty());
        assert!(steps(&x("AVAILABLE", "order"), &x("SENT", "order")).is_empty());
    }

    #[test]
    fn volume_regulier_et_jamais_sature() {
        assert_eq!((gain(0), gain(100)), (0.0, 1.0));
        assert!(gain(50) < 0.5);
        assert_eq!(boost(&[1000, -1000]), 1.6);
        assert!(32768.0 * boost(&[i16::MIN]) <= 32767.0);
        assert!(decode(b"pas un son").is_none());
    }
}
