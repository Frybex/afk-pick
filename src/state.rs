//! Réglages et état partagé entre le robot, le serveur et l'icône.

use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

/// Les cinq rôles qu'on peut choisir.
pub const ROLES: [&str; 5] = ["TOP", "JUNGLE", "MIDDLE", "BOTTOM", "UTILITY"];

pub fn role_name(key: &str) -> Option<&'static str> {
    Some(match key {
        "TOP" => "Haut",
        "JUNGLE" => "Jungle",
        "MIDDLE" => "Milieu",
        "BOTTOM" => "Bas",
        "UTILITY" => "Support",
        "FILL" => "Autofill",
        _ => return None,
    })
}

/// Listes acceptées dans les réglages : les cinq rôles, l'autofill et les bans.
fn is_list_key(key: &str) -> bool {
    ROLES.contains(&key) || key == "FILL" || key == "BAN"
}

const MAX_PER_LIST: usize = 12;

/// Page de runes choisie pour un champion sur un compte.
#[derive(Clone, Debug, PartialEq)]
pub struct RunePage {
    /// 0 : les runes du jeu, choisies exprès sur ce compte.
    pub id: i64,
    /// Nom de la page : un autre compte qui a une page du même nom la prend aussi.
    pub name: String,
}

/// Les runes à mettre pour un champion sur le compte connecté.
#[derive(Debug, PartialEq)]
pub enum RuneChoice {
    /// Celles du jeu (le client les met tout seul).
    Game,
    /// Cette page du compte.
    Page(i64),
    /// La page choisie sur ce compte n'existe plus (son nom).
    Missing(String),
}

/// `{ "id": 2079585905, "name": "Lee Sin" }` (nom facultatif).
fn rune_page(v: &Value) -> Option<RunePage> {
    let id = v.get("id")?.as_i64().filter(|&id| id >= 0)?;
    let name = match v.get("name") {
        None | Some(Value::Null) => "",
        Some(Value::String(s)) => s,
        Some(_) => return None,
    };
    Some(RunePage { id, name: name.chars().take(64).collect() })
}

/// Deux noms de pages pareils, à la casse et aux espaces près.
fn same_name(a: &str, b: &str) -> bool {
    let a = a.trim().to_lowercase();
    !a.is_empty() && a == b.trim().to_lowercase()
}

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub enabled: bool,
    pub roles: [String; 2],
    pub champs: BTreeMap<String, Vec<i64>>,
    /// Pages de runes choisies, par compte puis par champion : chaque compte a ses propres pages.
    /// Compte "" : choix faits avant qu'AFK Pick distingue les comptes.
    /// Absent : les runes recommandées par le jeu (voir `rune_choice`).
    pub runes: BTreeMap<String, BTreeMap<i64, RunePage>>,
    /// AFK Pick s'occupe des runes (éteint si une autre appli le fait).
    pub runes_on: bool,
    /// Sorts d'invocateur choisis pour un champion dans une liste (« JUNGLE:254 » → [D, F]).
    /// Absent : ceux du client.
    pub spells: BTreeMap<String, [i64; 2]>,
    /// Touche de Saut éclair pour tous les champions : 0 = D, 1 = F. Absent : on n'y touche pas.
    pub flash: Option<usize>,
    /// Ouvre League quand AFK Pick se lance.
    pub launch_league: bool,
    /// Réduit la fenêtre d'AFK Pick pendant la partie (et la rouvre à la fin).
    pub hide_in_game: bool,
    /// AFK Pick désactivé : il met quand même tes runes et tes sorts sur le champion que tu choisis.
    pub runes_when_off: bool,
    /// Listes de champions où AFK Pick tire au hasard au lieu de suivre l'ordre (« JUNGLE »…).
    pub random: BTreeSet<String>,
}

impl Default for Config {
    fn default() -> Self {
        let mut champs: BTreeMap<String, Vec<i64>> = ["JUNGLE", "MIDDLE"]
            .iter()
            .map(|k| (k.to_string(), Vec::new()))
            .collect();
        // Ban par défaut tant que la personne n'a rien mis : Maître Yi (11).
        champs.insert("BAN".into(), vec![11]);
        Config { enabled: true, roles: ["JUNGLE".into(), "MIDDLE".into()], champs, runes: BTreeMap::new(), runes_on: true, spells: BTreeMap::new(), flash: None,
            launch_league: false, hide_in_game: true, runes_when_off: true, random: BTreeSet::new() }
    }
}

impl Config {
    pub fn list(&self, key: &str) -> &[i64] {
        self.champs.get(key).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Lit des réglages. `strict` (envoi depuis la page) refuse tout ce qui est invalide ;
    /// sinon (fichier sur le disque) on garde ce qui est bon et on complète par défaut.
    pub fn parse(v: &Value, strict: bool) -> Option<Config> {
        let default = Config::default();
        let enabled = match v.get("enabled") {
            None | Some(Value::Null) => true,
            Some(Value::Bool(b)) => *b,
            Some(_) if strict => return None,
            Some(_) => true,
        };

        let roles = v
            .get("roles")
            .and_then(Value::as_array)
            .filter(|a| a.len() == 2)
            .and_then(|a| Some([a[0].as_str()?.to_string(), a[1].as_str()?.to_string()]))
            .filter(|[a, b]| a != b && ROLES.contains(&a.as_str()) && ROLES.contains(&b.as_str()));
        let roles = match roles {
            Some(r) => r,
            None if strict => return None,
            None => default.roles.clone(),
        };

        let mut champs = BTreeMap::new();
        match v.get("champs").and_then(Value::as_object) {
            Some(map) => {
                for (key, list) in map {
                    if !is_list_key(key) {
                        continue;
                    }
                    let Some(list) = list.as_array() else {
                        if strict {
                            return None;
                        }
                        continue;
                    };
                    let mut ids = Vec::new();
                    for id in list {
                        match id.as_i64() {
                            Some(id) if !ids.contains(&id) => ids.push(id),
                            Some(_) => {}
                            None if strict => return None,
                            None => {}
                        }
                    }
                    ids.truncate(MAX_PER_LIST);
                    champs.insert(key.clone(), ids);
                }
            }
            None if strict => return None,
            None => champs = default.champs,
        }
        // Runes : { "<compte>": { "254": { "id": 2079585905, "name": "Lee Sin" } } }. Absent = runes du jeu.
        // Avant les comptes : { "254": 2079585905 }, rangé sous le compte "".
        let mut runes: BTreeMap<String, BTreeMap<i64, RunePage>> = BTreeMap::new();
        match v.get("runes") {
            None | Some(Value::Null) => {}
            Some(Value::Object(map)) => {
                for (key, val) in map {
                    match val {
                        Value::Number(_) => match (key.parse::<i64>(), val.as_i64().filter(|&p| p >= 0)) {
                            (Ok(c), Some(id)) => {
                                runes.entry(String::new()).or_default().insert(c, RunePage { id, name: String::new() });
                            }
                            _ if strict => return None,
                            _ => {}
                        },
                        Value::Object(champs) => {
                            for (champ, page) in champs {
                                match (champ.parse::<i64>(), rune_page(page)) {
                                    (Ok(c), Some(p)) => {
                                        runes.entry(key.clone()).or_default().insert(c, p);
                                    }
                                    _ if strict => return None,
                                    _ => {}
                                }
                            }
                        }
                        _ if strict => return None,
                        _ => {}
                    }
                }
            }
            Some(_) if strict => return None,
            Some(_) => {}
        }
        // Interrupteur : absent = sa valeur par défaut.
        let switch = |key: &str, default: bool| match v.get(key) {
            None | Some(Value::Null) => Some(default),
            Some(Value::Bool(b)) => Some(*b),
            Some(_) if strict => None,
            Some(_) => Some(default),
        };
        let runes_on = switch("runes_on", true)?;
        let launch_league = switch("launch_league", false)?;
        let hide_in_game = switch("hide_in_game", true)?;
        let runes_when_off = switch("runes_when_off", true)?;
        // Sorts : { "JUNGLE:254": [11, 4] }. Absent = ceux du client.
        let mut spells = BTreeMap::new();
        match v.get("spells") {
            None | Some(Value::Null) => {}
            Some(Value::Object(map)) => {
                for (champ, pair) in map {
                    let ids = pair.as_array().filter(|a| a.len() == 2).and_then(|a| Some([a[0].as_i64()?, a[1].as_i64()?]));
                    let valid_key = champ
                        .split_once(':')
                        .is_some_and(|(list, id)| is_list_key(list) && list != "BAN" && id.parse::<i64>().is_ok());
                    match ids {
                        Some([d, f]) if d != f && valid_key => {
                            spells.insert(champ.clone(), [d, f]);
                        }
                        _ if strict => return None,
                        _ => {}
                    }
                }
            }
            Some(_) if strict => return None,
            Some(_) => {}
        }
        let flash = match v.get("flash") {
            None | Some(Value::Null) => None,
            Some(Value::String(k)) if k == "D" => Some(0),
            Some(Value::String(k)) if k == "F" => Some(1),
            Some(_) if strict => return None,
            Some(_) => None,
        };
        // Au hasard : [ "JUNGLE", "MIDDLE" ]. Absent = l'ordre de la liste.
        let mut random = BTreeSet::new();
        match v.get("random") {
            None | Some(Value::Null) => {}
            Some(Value::Array(keys)) => {
                for key in keys {
                    match key.as_str() {
                        Some(k) if is_list_key(k) && k != "BAN" => {
                            random.insert(k.to_string());
                        }
                        _ if strict => return None,
                        _ => {}
                    }
                }
            }
            Some(_) if strict => return None,
            Some(_) => {}
        }
        Some(Config { enabled, roles, champs, runes, runes_on, spells, flash, launch_league, hide_in_game, runes_when_off, random })
    }

    /// Runes à mettre pour ce champion sur ce compte, d'après ses pages (id, nom) :
    /// le choix fait sur ce compte (sa page, ou une page du même nom s'il l'a refaite) ;
    /// sinon une page choisie sur un autre compte qu'il a aussi (même page, ou même nom) ;
    /// sinon les runes du jeu.
    pub fn rune_choice(&self, account: &str, champ: i64, pages: &[(i64, String)]) -> RuneChoice {
        let by_id = |id: i64| pages.iter().find(|p| p.0 == id).map(|p| p.0);
        let by_name = |name: &str| pages.iter().find(|p| same_name(&p.1, name)).map(|p| p.0);
        if let Some(mine) = self.runes.get(account).and_then(|m| m.get(&champ)) {
            return match mine.id {
                0 => RuneChoice::Game,
                // Pages pas encore lues : on tente quand même, le client dira si elle existe.
                id if pages.is_empty() => RuneChoice::Page(id),
                id => by_id(id)
                    .or_else(|| by_name(&mine.name))
                    .map_or_else(|| RuneChoice::Missing(mine.name.clone()), RuneChoice::Page),
            };
        }
        let others: Vec<&RunePage> = self
            .runes
            .iter()
            .filter(|(a, _)| a.as_str() != account)
            .filter_map(|(_, m)| m.get(&champ))
            .filter(|p| p.id != 0)
            .collect();
        others
            .iter()
            .find_map(|p| by_id(p.id))
            .or_else(|| others.iter().find_map(|p| by_name(&p.name)))
            .map_or(RuneChoice::Game, RuneChoice::Page)
    }

    pub fn to_json(&self) -> Value {
        let runes: serde_json::Map<String, Value> = self
            .runes
            .iter()
            .map(|(account, champs)| {
                let champs: serde_json::Map<String, Value> = champs
                    .iter()
                    .map(|(c, p)| {
                        let page = if p.name.is_empty() { json!({ "id": p.id }) } else { json!({ "id": p.id, "name": p.name }) };
                        (c.to_string(), page)
                    })
                    .collect();
                (account.clone(), Value::Object(champs))
            })
            .collect();
        json!({ "enabled": self.enabled, "roles": self.roles, "champs": self.champs, "runes": runes, "runes_on": self.runes_on, "spells": self.spells,
            "flash": self.flash.map(|i| if i == 0 { "D" } else { "F" }),
            "launch_league": self.launch_league, "hide_in_game": self.hide_in_game, "runes_when_off": self.runes_when_off,
            "random": self.random })
    }

    pub fn load(path: &PathBuf) -> Config {
        std::fs::read(path)
            .ok()
            // Un fichier réenregistré avec le Bloc-notes peut commencer par une marque UTF-8 (BOM).
            .and_then(|b| serde_json::from_slice::<Value>(b.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&b)).ok())
            .and_then(|v| Config::parse(&v, false))
            .unwrap_or_default()
    }

    /// Écriture atomique : fichier temporaire puis renommage.
    pub fn save(&self, path: &PathBuf) -> std::io::Result<()> {
        let tmp = path.with_extension("json.tmp");
        let text = serde_json::to_vec_pretty(&self.to_json()).map_err(std::io::Error::other)?;
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, path)
    }
}

pub struct Inner {
    pub connected: bool,
    pub phase: String,
    pub status: String,
    pub summoner: String,
    /// Identifiant (puuid) du compte connecté, vide hors connexion : les runes sont par compte.
    pub account: String,
    pub log: VecDeque<(String, String)>,
    pub config: Config,
    /// Augmente à chaque changement de réglages (le robot refait alors les rôles du salon).
    pub config_version: u64,
    pub names: HashMap<i64, String>,
    pub owned: HashSet<i64>,
    /// Noms et champions possédés lus dans le client (sinon : noms pris sur internet, tous « possédés »).
    pub champions_live: bool,
    /// Augmente quand la liste des champions (ou ceux que tu possèdes) change : la page la relit.
    pub champions_rev: u64,
    /// Rôles que le client affiche dans le salon, une fois vérifiés par le robot.
    pub lobby_roles: Option<[String; 2]>,
    /// Nom du chef du groupe quand ce n'est pas toi (seul le chef peut lancer la file).
    pub leader: Option<String>,
    /// Mode de la partie dans le client (« Classé en solo/duo »…), vide hors salon.
    pub queue: String,
    /// Identifiant de ce mode (0 hors salon), pour cocher le bon dans le menu des modes.
    pub queue_id: i64,
    /// Secondes passées en file et temps estimé, pendant la recherche.
    pub queue_time: Option<(f64, f64)>,
    /// Pendant la sélection : les équipes, les bans et les échanges (voir `bot::cs_view`).
    pub cs: Option<Value>,
    /// Où en est la mise à jour : "", "checking", "uptodate", "waiting" (après la partie), "installing", "error".
    pub update: String,
    /// Révision globale de l'état (incrémentée à chaque changement visible) + révision hors timer de file.
    pub state_rev: u64,
    pub core_rev: u64,
    /// Dernière version d'historique vue dans `state_rev`.
    pub last_hist_ver: u64,
    /// Lancement avec Windows (mis en cache pour éviter un appel registre à chaque ouverture).
    pub autostart: bool,
    /// Cache binaire pré-encodé de la liste des champions (0 allocation par requête).
    pub champions_bin: Option<(u64, Arc<[u8]>)>,
    /// Cache de `/lol-game-queues/v1/queues` pour la session LCU courante (~100 Ko économisés par requête).
    pub queues_cache: Option<Arc<Value>>,
}

pub struct Shared {
    inner: Mutex<Inner>,
    notify: Condvar,
    config_path: PathBuf,
}

const LOG_SIZE: usize = 30;

impl Shared {
    /// Un fichier rangé à côté des réglages (ex. la liste de tes pages de runes).
    pub fn file(&self, name: &str) -> PathBuf {
        self.config_path.with_file_name(name)
    }

    pub fn new(config_path: PathBuf) -> Shared {
        let config = Config::load(&config_path);
        let autostart = crate::autostart::is_on();
        Shared {
            inner: Mutex::new(Inner {
                connected: false,
                phase: String::new(),
                status: "Connexion au client…".into(),
                summoner: String::new(),
                account: String::new(),
                log: VecDeque::with_capacity(LOG_SIZE + 1),
                config,
                config_version: 1,
                names: HashMap::new(),
                owned: HashSet::new(),
                champions_live: false,
                champions_rev: 0,
                lobby_roles: None,
                leader: None,
                queue: String::new(),
                queue_id: 0,
                queue_time: None,
                cs: None,
                update: String::new(),
                state_rev: 1,
                core_rev: 1,
                last_hist_ver: 0,
                autostart,
                champions_bin: None,
                queues_cache: None,
            }),
            notify: Condvar::new(),
            config_path,
        }
    }

    /// Un verrou empoisonné (panique dans un autre fil) ne bloque jamais le programme.
    pub fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Réveille immédiatement les clients en attente sur `/api/s` (latence < 1 ms).
    pub fn wake(&self) {
        self.notify.notify_all();
    }

    /// Met à jour `update` et réveille l'UI immédiatement.
    pub fn set_update(&self, u: impl Into<String>) {
        let u = u.into();
        let mut s = self.lock();
        if s.update != u {
            s.update = u;
            s.state_rev += 1;
            s.core_rev = s.state_rev;
            drop(s);
            self.notify.notify_all();
        }
    }

    /// Met à jour l'état autostart en cache et réveille l'UI.
    pub fn set_autostart_cached(&self, on: bool) {
        let mut s = self.lock();
        if s.autostart != on {
            s.autostart = on;
            s.state_rev += 1;
            s.core_rev = s.state_rev;
            drop(s);
            self.notify.notify_all();
        }
    }

    /// Ajoute une ligne au journal, sauf si c'est la même que la dernière (rien de nouveau).
    pub fn log(&self, msg: impl Into<String>) {
        let msg = msg.into();
        let mut s = self.lock();
        if s.log.front().is_some_and(|(_, last)| *last == msg) {
            return;
        }
        s.log.push_front((hhmm(), msg));
        s.log.truncate(LOG_SIZE);
    }

    pub fn set_status(&self, text: impl Into<String>) {
        let text = text.into();
        let mut s = self.lock();
        if s.status != text {
            s.status = text;
            s.state_rev += 1;
            s.core_rev = s.state_rev;
            drop(s);
            self.notify.notify_all();
        }
    }

    pub fn connected(&self) -> bool {
        self.lock().connected
    }

    pub fn name(&self, id: i64) -> String {
        self.lock().names.get(&id).cloned().unwrap_or_else(|| format!("#{id}"))
    }

    pub fn config(&self) -> (Config, u64) {
        let s = self.lock();
        (s.config.clone(), s.config_version)
    }

    /// Nouveaux réglages venant de la page. Renvoie false si l'écriture sur le disque a échoué
    /// (les réglages restent tout de même actifs jusqu'à la fermeture).
    pub fn set_config(&self, config: Config) -> bool {
        // Écriture et mise à jour sous le même verrou : deux enregistrements rapprochés
        // ne se marchent pas dessus (quelques centaines d'octets, c'est instantané).
        let (saved, changed) = {
            let mut s = self.lock();
            let saved = config.save(&self.config_path).is_ok();
            let was = s.config.enabled;
            s.config = config;
            s.config_version += 1;
            s.state_rev += 1;
            s.core_rev = s.state_rev;
            (saved, (was != s.config.enabled).then_some(s.config.enabled))
        };
        self.notify.notify_all();
        match changed {
            Some(true) => self.log("AFK Pick accepte et choisit pour toi"),
            Some(false) => self.log("AFK Pick en pause"),
            None => {}
        }
        saved
    }

    /// Applique un patch binaire (2 à 30 octets) directement sur la config, sauvegarde et notifie.
    pub fn patch_config(&self, patch: &[u8]) -> Option<bool> {
        let (saved, changed) = {
            let mut s = self.lock();
            let mut next = s.config.clone();
            crate::wire::apply_config_patch(&mut next, patch)?;
            let saved = next.save(&self.config_path).is_ok();
            let was = s.config.enabled;
            s.config = next;
            s.config_version += 1;
            s.state_rev += 1;
            s.core_rev = s.state_rev;
            (saved, (was != s.config.enabled).then_some(s.config.enabled))
        };
        self.notify.notify_all();
        match changed {
            Some(true) => self.log("AFK Pick accepte et choisit pour toi"),
            Some(false) => self.log("AFK Pick en pause"),
            None => {}
        }
        Some(saved)
    }

    /// État binaire delta/complet (avec attente Condvar optionnelle jusqu'à `wait_ms` ms).
    /// Renvoie `None` si rien n'a changé (le serveur répond `304 Not Modified`, 0 octet de corps).
    pub fn state_binary(&self, client_rev: u64, client_cfg_rev: u64, wait_ms: u64) -> Option<Vec<u8>> {
        let mut s = self.lock();
        let sync_hist = |s: &mut Inner| {
            let hv = crate::history::version();
            if hv != s.last_hist_ver {
                s.last_hist_ver = hv;
                s.state_rev += 1;
                s.core_rev = s.state_rev;
            }
        };
        sync_hist(&mut s);
        // Révision inconnue d'ici (page restée ouverte pendant un redémarrage) : on renvoie tout.
        let client_rev = if client_rev > s.state_rev { 0 } else { client_rev };
        if client_rev != 0 && s.state_rev == client_rev && s.config_version == client_cfg_rev {
            if wait_ms == 0 {
                return None;
            }
            let deadline = std::time::Instant::now() + Duration::from_millis(wait_ms);
            while s.state_rev == client_rev && s.config_version == client_cfg_rev {
                sync_hist(&mut s);
                if s.state_rev != client_rev {
                    break;
                }
                let rem = deadline.checked_duration_since(std::time::Instant::now())?;
                let (guard, res) = self.notify.wait_timeout(s, rem).unwrap_or_else(|e| e.into_inner());
                s = guard;
                if res.timed_out() {
                    sync_hist(&mut s);
                    if s.state_rev == client_rev && s.config_version == client_cfg_rev {
                        return None;
                    }
                    break;
                }
            }
        }
        let only_qt = client_rev != 0 && client_rev >= s.core_rev;
        let include_cfg = client_rev == 0 || client_cfg_rev != s.config_version;
        let hv = crate::history::version();
        Some(crate::wire::encode_state(
            s.state_rev,
            s.config_version,
            only_qt,
            include_cfg,
            s.connected,
            s.champions_live,
            s.autostart,
            &s.phase,
            &s.update,
            &s.status,
            &s.summoner,
            &s.queue,
            s.queue_id,
            s.lobby_roles.as_ref(),
            s.leader.as_deref(),
            s.queue_time,
            s.cs.as_ref(),
            s.champions_rev,
            hv,
            crate::update::VERSION,
            &s.config,
        ))
    }

    /// Liste binaire des champions, mise en cache par révision (0 allocation entre deux changements).
    pub fn champions_binary(&self) -> (u64, Arc<[u8]>) {
        let mut s = self.lock();
        if let Some((rev, ref buf)) = s.champions_bin
            && rev == s.champions_rev
        {
            return (rev, buf.clone());
        }
        let mut list: Vec<(&str, i64, bool)> =
            s.names.iter().map(|(&id, n)| (n.as_str(), id, s.owned.contains(&id))).collect();
        list.sort_unstable_by(|a, b| a.0.cmp(b.0).then(a.1.cmp(&b.1)));
        let rev = s.champions_rev;
        let bin: Arc<[u8]> = crate::wire::encode_champions(rev, s.champions_live, &list).into();
        s.champions_bin = Some((rev, bin.clone()));
        (rev, bin)
    }

    pub fn state_json(&self) -> Value {
        let s = self.lock();
        let log: Vec<Value> = s.log.iter().map(|(t, m)| json!({ "t": t, "msg": m })).collect();
        json!({
            "connected": s.connected,
            "phase": s.phase,
            "status": s.status,
            "summoner": s.summoner,
            "log": log,
            "config": s.config.to_json(),
            "lobby_roles": s.lobby_roles,
            "leader": s.leader,
            "champions_live": s.champions_live,
            "champions_rev": s.champions_rev,
            "queue": s.queue,
            "queue_id": s.queue_id,
            "queue_time": s.queue_time.map(|(t, e)| json!({ "elapsed": t, "estimate": e })),
            "cs": s.cs,
            "version": crate::update::VERSION,
            "history": crate::history::version(),
            "update": s.update,
        })
    }

    pub fn champions_json(&self) -> Value {
        let s = self.lock();
        let mut list: Vec<(&String, i64)> = s.names.iter().map(|(id, n)| (n, *id)).collect();
        list.sort();
        Value::Array(
            list.into_iter()
                .map(|(n, id)| json!({ "id": id, "name": n, "owned": s.owned.contains(&id) }))
                .collect(),
        )
    }
}

/// Heure locale « HH:MM ».
pub fn hhmm() -> String {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    // SAFETY: GetLocalTime remplit simplement la structure qu'on lui passe.
    let mut t: SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe { GetLocalTime(&mut t) };
    format!("{:02}:{:02}", t.wHour, t.wMinute)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_strict_refuse_les_mauvais_roles() {
        let ok = json!({"enabled": true, "roles": ["JUNGLE", "MIDDLE"], "champs": {"JUNGLE": [64], "BAN": [11]}});
        assert!(Config::parse(&ok, true).is_some());
        for bad in [
            json!({"roles": ["JUNGLE", "JUNGLE"], "champs": {}}),
            json!({"roles": ["JUNGLE", "FILL"], "champs": {}}),
            json!({"roles": ["JUNGLE"], "champs": {}}),
            json!({"roles": ["JUNGLE", "MIDDLE"]}),
            json!({"roles": ["JUNGLE", "MIDDLE"], "champs": {"JUNGLE": ["x"]}}),
        ] {
            assert!(Config::parse(&bad, true).is_none(), "{bad}");
        }
    }

    #[test]
    fn config_garde_les_bans_et_coupe_a_12() {
        let v = json!({"roles": ["TOP", "UTILITY"], "champs": {"BAN": (1..30).collect::<Vec<i64>>(), "XYZ": [1]}});
        let c = Config::parse(&v, true).unwrap();
        assert_eq!(c.list("BAN").len(), 12);
        assert!(!c.champs.contains_key("XYZ"));
    }

    #[test]
    fn config_sorts_par_champion() {
        let v = json!({"roles": ["JUNGLE", "BOTTOM"], "champs": {}, "spells": {"JUNGLE:254": [11, 4]}, "flash": "F"});
        let c = Config::parse(&v, true).unwrap();
        assert_eq!(c.spells.get("JUNGLE:254"), Some(&[11, 4]));
        assert_eq!(c.flash, Some(1));
        assert_eq!(Config::parse(&c.to_json(), true).unwrap(), c);
        let bad = |s: Value| Config::parse(&json!({"roles": ["JUNGLE", "BOTTOM"], "champs": {}, "spells": s}), true);
        assert!(bad(json!({"JUNGLE:254": [4, 4]})).is_none());
        assert!(bad(json!({"254": [11, 4]})).is_none());
    }

    fn page(id: i64, name: &str) -> RunePage {
        RunePage { id, name: name.into() }
    }

    #[test]
    fn config_runes_par_compte_et_ancien_format() {
        let with = |runes: Value| Config::parse(&json!({"roles": ["JUNGLE", "BOTTOM"], "champs": {}, "runes": runes}), true);
        // Ancien format (sans compte) : rangé sous le compte "".
        let old = with(json!({"254": 2079585905_i64})).unwrap();
        assert_eq!(old.runes[""][&254], page(2079585905, ""));
        let c = with(json!({"abc-puuid": {"254": {"id": 77, "name": "Lee Sin"}, "64": {"id": 0}}, "": {"121": {"id": 5}}})).unwrap();
        assert_eq!(c.runes["abc-puuid"][&254], page(77, "Lee Sin"));
        assert_eq!(c.runes["abc-puuid"][&64], page(0, ""));
        assert_eq!(c.runes[""][&121], page(5, ""));
        assert_eq!(Config::parse(&c.to_json(), true).unwrap(), c);
        for bad in [json!({"x": 1}), json!({"abc": {"254": {"id": -1}}}), json!({"abc": {"254": {"name": "x"}}}), json!({"abc": 3.5})] {
            assert!(with(bad.clone()).is_none(), "{bad}");
        }
    }

    #[test]
    fn runes_du_compte_puis_meme_page_ou_meme_nom_ailleurs() {
        let mut c = Config::default();
        c.runes.entry("A".into()).or_default().insert(64, page(10, "Lee Sin"));
        c.runes.entry("A".into()).or_default().insert(121, page(11, "Kha"));
        c.runes.entry("B".into()).or_default().insert(121, page(0, ""));
        c.runes.entry("".into()).or_default().insert(103, page(30, ""));
        let pages_a = [(10, "Lee Sin".to_string()), (12, "Autre".to_string()), (30, "Ahri".to_string())];
        let pages_b = [(20, " lee SIN ".to_string()), (21, "Kha".to_string())];
        // Compte A : ses choix, et ceux d'avant les comptes qui sont ses pages.
        assert_eq!(c.rune_choice("A", 64, &pages_a), RuneChoice::Page(10));
        assert_eq!(c.rune_choice("A", 103, &pages_a), RuneChoice::Page(30));
        // Compte B : rien choisi pour Lee Sin, mais une page du même nom.
        assert_eq!(c.rune_choice("B", 64, &pages_b), RuneChoice::Page(20));
        // Runes du jeu choisies exprès sur B : même s'il a une page « Kha ».
        assert_eq!(c.rune_choice("B", 121, &pages_b), RuneChoice::Game);
        // Page d'avant les comptes qui n'est pas à B, champion sans choix : runes du jeu.
        assert_eq!(c.rune_choice("B", 103, &pages_b), RuneChoice::Game);
        assert_eq!(c.rune_choice("B", 1, &pages_b), RuneChoice::Game);
        // Page supprimée sur A ; refaite sous le même nom, on la retrouve.
        assert_eq!(c.rune_choice("A", 121, &pages_a), RuneChoice::Missing("Kha".into()));
        assert_eq!(c.rune_choice("A", 121, &[(13, "kha".into())]), RuneChoice::Page(13));
        // Pages pas lues : on tente le choix du compte.
        assert_eq!(c.rune_choice("A", 64, &[]), RuneChoice::Page(10));
        assert_eq!(c.rune_choice("B", 64, &[]), RuneChoice::Game);
    }

    #[test]
    fn config_interrupteurs() {
        let v = json!({"roles": ["JUNGLE", "BOTTOM"], "champs": {}});
        let c = Config::parse(&v, true).unwrap();
        assert!(!c.launch_league && c.hide_in_game && c.runes_when_off);
        let v = json!({"roles": ["JUNGLE", "BOTTOM"], "champs": {}, "launch_league": true, "hide_in_game": false, "runes_when_off": false});
        let c = Config::parse(&v, true).unwrap();
        assert!(c.launch_league && !c.hide_in_game && !c.runes_when_off);
        assert_eq!(Config::parse(&c.to_json(), true).unwrap(), c);
        assert!(Config::parse(&json!({"roles": ["JUNGLE", "BOTTOM"], "champs": {}, "launch_league": 1}), true).is_none());
    }

    #[test]
    fn config_fichier_abime_donne_les_reglages_par_defaut() {
        let c = Config::parse(&json!({"roles": 3, "champs": "?"}), false).unwrap();
        assert_eq!(c, Config::default());
    }

    #[test]
    fn etat_binaire_complet_puis_rien_puis_seulement_ce_qui_change() {
        // Fichier à part : ce test enregistre un réglage.
        let path = std::env::temp_dir().join(format!("afk-pick-test-etat-{}.json", std::process::id()));
        let sh = Shared::new(path.clone());
        // Première lecture : tout (bit 0 = état, bit 2 = réglages).
        assert_eq!(sh.state_binary(0, 0, 0).unwrap()[0] & 0x05, 0x05);
        let (rev, cfg_rev) = {
            let s = sh.lock();
            (s.state_rev, s.config_version)
        };
        // Rien de nouveau : pas de réponse.
        assert!(sh.state_binary(rev, cfg_rev, 0).is_none());
        // Seul le chrono de file a bougé : quelques octets, sans l'état ni les réglages.
        {
            let mut s = sh.lock();
            s.queue_time = Some((3.0, 60.0));
            s.state_rev += 1;
        }
        let delta = sh.state_binary(rev, cfg_rev, 0).unwrap();
        assert_eq!(delta[0], 0x02);
        assert!(delta.len() <= 8, "{} octets", delta.len());
        // Le statut change : l'état revient, pas les réglages.
        sh.set_status("En file");
        assert_eq!(sh.state_binary(rev + 1, cfg_rev, 0).unwrap()[0] & 0x05, 0x01);
        // Un réglage change : les réglages reviennent.
        assert!(sh.patch_config(&[0x07, 0b10]).is_some());
        assert_eq!(sh.state_binary(rev + 2, cfg_rev, 0).unwrap()[0] & 0x04, 0x04);
        // Page restée ouverte pendant un redémarrage (révision inconnue d'ici) : tout.
        assert_eq!(sh.state_binary(rev + 1000, cfg_rev + 1, 0).unwrap()[0] & 0x05, 0x05);
        let _ = std::fs::remove_file(path);
    }
}
