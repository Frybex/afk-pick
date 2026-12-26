//! Le client League prévient AFK Pick quand quelque chose change (WebSocket local, protocole WAMP),
//! au lieu d'être interrogé chaque seconde. On garde ici la dernière valeur de chaque adresse suivie :
//! le robot la relit sans rien demander au client.
//!
//! Sécurité : une valeur trop vieille est relue dans le client (un événement perdu ne bloque jamais le
//! robot), et si le WebSocket ne marche pas, le robot interroge le client chaque seconde comme avant.

use crate::http::Client;
use serde_json::Value;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const PHASE: usize = 0;
/// Adresses suivies, et âge au-delà duquel on relit quand même la valeur dans le client (une alerte peut se perdre).
const FOLLOWED: [(&str, Duration); 5] = [
    ("/lol-gameflow/v1/gameflow-phase", Duration::from_millis(3500)),
    ("/lol-gameflow/v1/session", Duration::from_secs(120)),
    ("/lol-lobby/v2/lobby", Duration::from_secs(120)),
    ("/lol-matchmaking/v1/ready-check", Duration::from_millis(1500)),
    ("/lol-champ-select/v1/session", Duration::from_millis(3500)),
];
/// Les sons que le client demande à sa fenêtre de jouer (voir `alert`).
const SOUNDS: &str = "/lol-champ-select/v1/sfx-notifications";
/// On veut seulement savoir que ça a changé (250 Ko : relu à ce moment-là).
const OWNED: &str = "/lol-champions/v1/owned-champions-minimal";

#[derive(Default)]
struct Slot {
    /// Lue ou reçue quand, et sa valeur (`None` : le client répond 404).
    seen: Option<(Instant, Option<Value>)>,
    /// Augmente à chaque événement : une réponse partie avant lui ne l'écrase pas.
    seq: u64,
}

#[derive(Default)]
pub struct Live {
    on: AtomicBool,
    owned: AtomicBool,
    /// Amis, dossiers ou invitations : quelque chose a changé.
    social: AtomicBool,
    /// Un message est arrivé, parti ou lu.
    chat: AtomicBool,
    slots: Mutex<[Slot; FOLLOWED.len()]>,
}

impl Live {
    fn slots(&self) -> MutexGuard<'_, [Slot; FOLLOWED.len()]> {
        self.slots.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Le client nous prévient-il en ce moment ?
    pub fn on(&self) -> bool {
        self.on.load(Ordering::Relaxed)
    }

    /// Les champions possédés ont-ils changé depuis le dernier appel ?
    pub fn owned_changed(&self) -> bool {
        self.owned.swap(false, Ordering::Relaxed)
    }

    /// Les amis, leurs dossiers ou les invitations ont-ils changé depuis le dernier appel ?
    pub fn social_changed(&self) -> bool {
        self.social.swap(false, Ordering::Relaxed)
    }

    /// Les conversations ont-elles changé depuis le dernier appel ?
    pub fn chat_changed(&self) -> bool {
        self.chat.swap(false, Ordering::Relaxed)
    }

    /// Valeur suivie encore bonne ; sinon va la chercher avec `fetch` et la garde.
    pub fn get<E>(&self, path: &str, fetch: impl FnOnce() -> Result<Option<Value>, E>) -> Result<Option<Value>, E> {
        let Some(i) = FOLLOWED.iter().position(|f| f.0 == path).filter(|_| self.on()) else { return fetch() };
        let seq = {
            let s = &self.slots()[i];
            if let Some((at, v)) = &s.seen
                && at.elapsed() < FOLLOWED[i].1
            {
                return Ok(v.clone());
            }
            s.seq
        };
        let v = fetch()?;
        let s = &mut self.slots()[i];
        if s.seq == seq {
            s.seen = Some((Instant::now(), v.clone()));
        }
        Ok(v)
    }

    /// AFK Pick vient de changer quelque chose dans le client : on oublie seulement l'adresse concernée
    /// (évite de relire 30 Ko de `/lol-gameflow/v1/session` à chaque PATCH de sélection).
    pub fn forget_for(&self, path: &str) {
        // Un message ne change rien à ce qu'on suit.
        if path.starts_with(crate::chat::TOPIC) {
            return;
        }
        let mut slots = self.slots();
        let target = if path.starts_with("/lol-champ-select/") {
            Some(4)
        } else if path.starts_with("/lol-matchmaking/v1/ready-check") {
            Some(3)
        } else if path.starts_with("/lol-lobby/") {
            Some(2)
        } else {
            None
        };
        match target {
            Some(i) => {
                slots[i].seen = None;
                slots[i].seq += 1;
            }
            None => {
                for s in slots.iter_mut() {
                    s.seen = None;
                    s.seq += 1;
                }
            }
        }
    }

    /// Oublie tout (reconnexion WebSocket).
    pub fn forget(&self) {
        for s in self.slots().iter_mut() {
            s.seen = None;
            s.seq += 1;
        }
    }

    /// Un message du client : `[8, "OnJsonApiEvent_…", {"data": …, "eventType": "Update", "uri": "…"}]`.
    /// Vrai si le robot doit regarder.
    fn event(&self, msg: &[u8]) -> bool {
        // Les champions possédés pèsent 250 Ko : on ne les lit pas ici.
        if msg.starts_with(format!("[8,\"{}\"", topic(OWNED)).as_bytes()) {
            self.owned.store(true, Ordering::Relaxed);
            return true;
        }
        // Les amis non plus : la page les relira si elle est ouverte. Un seul réveil tant que le robot n'a pas vu.
        if crate::social::TOPICS.iter().any(|t| msg.starts_with(format!("[8,\"{}\"", topic(t)).as_bytes())) {
            return !self.social.swap(true, Ordering::Relaxed);
        }
        if msg.starts_with(format!("[8,\"{}\"", topic(crate::chat::TOPIC)).as_bytes()) {
            return !self.chat.swap(true, Ordering::Relaxed);
        }
        // Parse léger : pour les gros événements WAMP (session 30 Ko, lobby 12 Ko, champ-select),
        // ne garde que les champs utiles + l'enveloppe WAMP (`data`, `eventType`, `uri`).
        let parsed = if msg.starts_with(b"[8,\"OnJsonApiEvent_lol-gameflow_v1_session\"") {
            crate::slim::only(msg, &["data", "eventType", "uri", "gameData", "gameId", "queue", "id", "description", "shortName", "map", "name"])
        } else if msg.starts_with(b"[8,\"OnJsonApiEvent_lol-lobby_v2_lobby\"") {
            crate::slim::only(msg, &["data", "eventType", "uri", "gameConfig", "queueId", "showPositionSelector", "maxLobbySize", "localMember", "isLeader", "allowedInviteOthers", "firstPositionPreference", "secondPositionPreference", "puuid", "members", "isBot", "summonerName", "summonerIconId", "summonerId", "invitations", "toPuuid", "state"])
        } else if msg.starts_with(b"[8,\"OnJsonApiEvent_lol-champ-select_v1_session\"") {
            crate::slim::only(msg, &["data", "eventType", "uri", "id", "gameId", "localPlayerCellId", "myTeam", "theirTeam", "cellId", "championId", "championPickIntent", "assignedPosition", "gameName", "nameVisibilityType", "puuid", "obfuscatedPuuid", "spell1Id", "spell2Id", "selectedSkinId", "bans", "myTeamBans", "theirTeamBans", "actions", "actorCellId", "completed", "isAllyAction", "isInProgress", "type", "timer", "phase", "adjustedTimeLeftInPhase", "internalNowInEpochMs", "trades", "pickOrderSwaps", "positionSwaps", "state", "benchEnabled", "benchChampions", "allowRerolling", "rerollsRemaining"])
        } else {
            serde_json::from_slice(msg).ok()
        };
        let Some(Value::Array(mut m)) = parsed else { return false };
        let Some(e) = m.get_mut(2) else { return false };
        if e["uri"] == SOUNDS {
            crate::alert::notified(&e["data"]);
            return false;
        }
        // Une adresse suivie reçoit aussi les changements de ses sous-adresses : on les ignore.
        let Some(i) = FOLLOWED.iter().position(|f| e["uri"] == f.0) else { return false };
        let v = if e["eventType"] == "Delete" { None } else { Some(e["data"].take()).filter(|v| !v.is_null()) };
        let mut slots = self.slots();
        if i == PHASE {
            if slots[i].seen.as_ref().is_some_and(|(_, old)| *old == v) {
                return false;
            }
            // Autre phase : ce qu'on savait du reste date de la phase d'avant.
            for s in slots.iter_mut() {
                s.seen = None;
                s.seq += 1;
            }
        }
        slots[i].seq += 1;
        slots[i].seen = Some((Instant::now(), v));
        true
    }

    /// S'abonne et suit le client, sur son propre fil, jusqu'à ce que League se ferme.
    pub fn follow(self: &Arc<Self>, client: &Arc<Client>) {
        let (live, client) = (self.clone(), Arc::downgrade(client));
        let _ = std::thread::Builder::new().stack_size(256 * 1024).spawn(move || {
            // Le client qui démarre refuse parfois les premières connexions ; s'il refuse toujours, on
            // réessaie de moins en moins souvent.
            let mut retry = 5;
            while let Some(c) = client.upgrade() {
                let socket = c.websocket("/");
                drop(c);
                if let Some(ws) = socket
                    && FOLLOWED.iter().map(|f| f.0).chain([OWNED, SOUNDS, crate::chat::TOPIC]).chain(crate::social::TOPICS).all(|p| ws.send(&format!("[5,\"{}\"]", topic(p))))
                {
                    retry = 5;
                    live.forget();
                    // Des messages ont pu arriver pendant la coupure.
                    live.chat.store(true, Ordering::Relaxed);
                    live.on.store(true, Ordering::Relaxed);
                    wake();
                    let mut buf = Vec::new();
                    while ws.receive(&mut buf) {
                        if live.event(&buf) {
                            wake();
                        }
                        // Un très gros message ne garde pas sa place en mémoire.
                        buf.clear();
                        buf.shrink_to(16 * 1024);
                    }
                    live.on.store(false, Ordering::Relaxed);
                    wake();
                }
                std::thread::sleep(Duration::from_secs(retry));
                retry = (retry * 2).min(60);
            }
        });
    }
}

/// Nom de l'abonnement d'une adresse (« /lol-lobby/v2/lobby » → « OnJsonApiEvent_lol-lobby_v2_lobby »).
fn topic(path: &str) -> String {
    format!("OnJsonApiEvent{}", path.replace('/', "_"))
}

// ---------- Réveil du robot ----------

/// Événement Windows : le robot dort dessus au lieu de se lever chaque seconde.
fn bell() -> windows_sys::Win32::Foundation::HANDLE {
    static BELL: AtomicPtr<std::ffi::c_void> = AtomicPtr::new(std::ptr::null_mut());
    let h = BELL.load(Ordering::Acquire);
    if !h.is_null() {
        return h;
    }
    // SAFETY: événement anonyme, gardé jusqu'à la fin du programme (fermé seulement si un autre fil l'a déjà créé).
    unsafe {
        let new = windows_sys::Win32::System::Threading::CreateEventW(std::ptr::null(), 0, 0, std::ptr::null());
        match BELL.compare_exchange(std::ptr::null_mut(), new, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => new,
            Err(first) => {
                windows_sys::Win32::Foundation::CloseHandle(new);
                first
            }
        }
    }
}

/// Fait passer le robot tout de suite (événement du client, réglage changé).
pub fn wake() {
    // SAFETY: poignée valide pour toute la vie du programme.
    unsafe { windows_sys::Win32::System::Threading::SetEvent(bell()) };
}

/// Dort au plus `ms`. Vrai si le processus surveillé (la fenêtre de League) s'est arrêté.
pub fn sleep(process: Option<&crate::lcu::Process>, ms: u64) -> bool {
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    let handles = [bell(), process.map_or(std::ptr::null_mut(), |p| p.0)];
    // SAFETY: une ou deux poignées valides pendant l'attente.
    let r = unsafe {
        windows_sys::Win32::System::Threading::WaitForMultipleObjects(1 + process.is_some() as u32, handles.as_ptr(), 0, ms as u32)
    };
    if r == WAIT_OBJECT_0 {
        // Les événements arrivent par rafales : un seul passage pour toute la rafale.
        std::thread::sleep(Duration::from_millis(20));
        return process.is_some_and(|p| p.closed_within(0));
    }
    r == WAIT_OBJECT_0 + 1
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const LOBBY: &str = "/lol-lobby/v2/lobby";
    type R = Result<Option<Value>, ()>;

    fn msg(uri: &str, kind: &str, data: Value) -> Vec<u8> {
        json!([8, topic(uri), { "data": data, "eventType": kind, "uri": uri }]).to_string().into_bytes()
    }

    fn live() -> Live {
        let l = Live::default();
        l.on.store(true, Ordering::Relaxed);
        l
    }

    #[test]
    fn lit_le_client_une_fois_puis_suit_les_evenements() {
        let l = live();
        assert_eq!(l.get(LOBBY, || R::Ok(Some(json!(1)))), Ok(Some(json!(1))));
        assert_eq!(l.get(LOBBY, || panic!("déjà connu") as R), Ok(Some(json!(1))));
        assert!(l.event(&msg(LOBBY, "Update", json!(2))));
        assert_eq!(l.get(LOBBY, || panic!("reçu") as R), Ok(Some(json!(2))));
        // Effacé dans le client : comme un 404.
        assert!(l.event(&msg(LOBBY, "Delete", Value::Null)));
        assert_eq!(l.get(LOBBY, || panic!("effacé") as R), Ok(None));
        // Sous-adresse, adresse inconnue, message abîmé : rien.
        assert!(!l.event(&msg("/lol-lobby/v2/lobby/members", "Update", json!([]))));
        assert!(!l.event(b"[0,\"abc\",1,\"x\"]"));
        assert!(!l.event(b""));
    }

    #[test]
    fn un_son_annonce_ne_reveille_pas_le_robot() {
        assert!(!live().event(&msg(SOUNDS, "Update", json!([{ "eventType": "my-turn-to-ban", "delayMillis": 0, "path": "" }]))));
    }

    #[test]
    fn nouvelle_phase_tout_est_relu() {
        let l = live();
        let phase = FOLLOWED[PHASE].0;
        assert_eq!(l.get(LOBBY, || R::Ok(Some(json!("avant")))), Ok(Some(json!("avant"))));
        assert!(l.event(&msg(phase, "Update", json!("InProgress"))));
        assert_eq!(l.get(phase, || panic!("reçue") as R), Ok(Some(json!("InProgress"))));
        assert_eq!(l.get(LOBBY, || R::Ok(Some(json!("après")))), Ok(Some(json!("après"))));
        // La même phase redite ne réveille pas le robot.
        assert!(!l.event(&msg(phase, "Update", json!("InProgress"))));
    }

    #[test]
    fn un_evenement_recu_pendant_la_lecture_gagne() {
        let l = live();
        let read = l.get(LOBBY, || {
            l.event(&msg(LOBBY, "Update", json!("nouveau")));
            R::Ok(Some(json!("vieux")))
        });
        assert_eq!(read, Ok(Some(json!("vieux"))));
        assert_eq!(l.get(LOBBY, || panic!("reçu") as R), Ok(Some(json!("nouveau"))));
    }

    #[test]
    fn sans_websocket_toujours_le_client() {
        let l = Live::default();
        assert_eq!(l.get(LOBBY, || R::Ok(Some(json!(1)))), Ok(Some(json!(1))));
        assert_eq!(l.get(LOBBY, || R::Ok(Some(json!(2)))), Ok(Some(json!(2))));
    }

    #[test]
    fn champions_possedes_signales_sans_etre_lus() {
        let l = live();
        assert!(!l.owned_changed());
        assert!(l.event(&msg(OWNED, "Update", json!([{ "id": 1 }]))));
        assert!(l.owned_changed());
        assert!(!l.owned_changed());
    }
}
