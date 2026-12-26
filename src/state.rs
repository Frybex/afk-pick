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
    /// 0 : les runes du jeu, choisies exprès sur ce compte (`name` : laquelle des trois propositions,
    /// par son `recommendationId` ; vide : la première).
    pub id: i64,
    /// Nom de la page : un autre compte qui a une page du même nom la prend aussi.
    pub name: String,
}

/// Une proposition du jeu que tu as modifiée pendant la sélection en cours.
#[derive(Clone, Debug, PartialEq)]
pub struct RuneEdit {
    pub champ: i64,
    /// La proposition de départ (`recommendationId`).
    pub rec: String,
    pub main: i64,
    pub sub: i64,
    /// Les neuf runes, dans l'ordre du client : quatre, deux, puis trois petits bonus.
    pub perks: Vec<i64>,
}

impl RuneEdit {
    pub fn parse(v: &Value) -> Option<RuneEdit> {
        let champ = v["champ"].as_i64().filter(|c| (1..100_000).contains(c))?;
        let (main, sub, perks) = Self::parse_page(v)?;
        let rec = v["rec"].as_str().filter(|r| !r.is_empty() && r.len() <= 64)?.to_string();
        Some(RuneEdit { champ, rec, main, sub, perks })
    }

    /// Une page entière : ses deux arbres et ses neuf runes.
    pub fn parse_page(v: &Value) -> Option<(i64, i64, Vec<i64>)> {
        let id = |v: &Value| v.as_i64().filter(|n| (1..100_000).contains(n));
        let perks: Vec<i64> = v["p"].as_array()?.iter().map(id).collect::<Option<_>>()?;
        let (main, sub) = (id(&v["a"])?, id(&v["b"])?);
        (perks.len() == 9 && main != sub).then_some((main, sub, perks))
    }

    pub fn to_json(&self) -> Value {
        json!({ "champ": self.champ, "rec": self.rec, "a": self.main, "b": self.sub, "p": self.perks })
    }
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
    /// Les trois choses qu'AFK Pick fait à ta place, chacune avec son interrupteur.
    pub accept: bool,
    pub ban: bool,
    pub pick: bool,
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
    /// Skin (ou chroma) choisi pour un champion. Absent : celui que League met.
    pub skins: BTreeMap<i64, i64>,
    /// Touche de Saut éclair pour tous les champions : 0 = D, 1 = F. Absent : on n'y touche pas.
    pub flash: Option<usize>,
    /// Ouvre League quand AFK Pick se lance.
    pub launch_league: bool,
    /// Ouvre AFK Pick quand League se lance (voir `watch`).
    pub with_league: bool,
    /// Réduit la fenêtre d'AFK Pick pendant la partie (et la rouvre à la fin).
    pub hide_in_game: bool,
    /// « Cacher le launcher LoL » : sa fenêtre reste fermée (voir `hide`).
    pub hide_league: bool,
    /// AFK Pick désactivé : il met quand même tes runes et tes sorts sur le champion que tu choisis.
    pub runes_when_off: bool,
    /// AFK Pick cherche et installe ses mises à jour tout seul. Éteint : seulement au bouton
    /// « Chercher une mise à jour ».
    pub auto_update: bool,
    /// Les sons de League quand le launcher est caché, et le rappel quand la partie se charge (voir `alert`).
    pub sound: bool,
    /// Leur volume (0 à 100).
    pub volume: u8,
    /// Listes de champions où AFK Pick tire au hasard au lieu de suivre l'ordre (« JUNGLE »…).
    pub random: BTreeSet<String>,
    /// Modes de jeu (numéro de file) éteints dans l'historique. On garde ceux qui sont éteints,
    /// pas ceux qui sont choisis : un mode que Riot ajoute apparaît donc tout seul.
    pub hidden_modes: BTreeSet<i64>,
    /// Pareil pour le menu du salon, à part : ne regarder que ses classées n'empêche pas de lancer une ARAM.
    pub hidden_lobby: BTreeSet<i64>,
    /// Taille de la fenêtre : son numéro dans `app::SIZES`, 0 = celle qui va à l'écran.
    pub window: u8,
}

const VOLUME: u8 = 80;

impl Default for Config {
    fn default() -> Self {
        let mut champs: BTreeMap<String, Vec<i64>> = ["JUNGLE", "MIDDLE"]
            .iter()
            .map(|k| (k.to_string(), Vec::new()))
            .collect();
        // Ban par défaut tant que la personne n'a rien mis : Maître Yi (11).
        champs.insert("BAN".into(), vec![11]);
        Config { accept: true, ban: true, pick: true, window: 0, roles: ["JUNGLE".into(), "MIDDLE".into()], champs, runes: BTreeMap::new(), runes_on: true, spells: BTreeMap::new(), skins: BTreeMap::new(), flash: None,
            launch_league: false, with_league: false, hide_in_game: true, hide_league: false, runes_when_off: true, auto_update: true, sound: true, volume: VOLUME, random: BTreeSet::new(), hidden_modes: BTreeSet::new(), hidden_lobby: BTreeSet::new() }
    }
}

impl Config {
    pub fn list(&self, key: &str) -> &[i64] {
        self.champs.get(key).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Lit les réglages du fichier : on garde ce qui est bon et on complète par défaut.
    pub fn parse(v: &Value) -> Config {
        let default = Config::default();
        // Interrupteur : absent = sa valeur par défaut.
        let switch = |key: &str, default: bool| v.get(key).and_then(Value::as_bool).unwrap_or(default);

        let roles = v
            .get("roles")
            .and_then(Value::as_array)
            .filter(|a| a.len() == 2)
            .and_then(|a| Some([a[0].as_str()?.to_string(), a[1].as_str()?.to_string()]))
            .filter(|[a, b]| a != b && ROLES.contains(&a.as_str()) && ROLES.contains(&b.as_str()))
            .unwrap_or(default.roles);

        let mut champs = BTreeMap::new();
        match v.get("champs").and_then(Value::as_object) {
            Some(map) => {
                for (key, list) in map {
                    let Some(list) = list.as_array().filter(|_| is_list_key(key)) else { continue };
                    let mut ids = Vec::new();
                    for id in list.iter().filter_map(Value::as_i64) {
                        if !ids.contains(&id) {
                            ids.push(id);
                        }
                    }
                    ids.truncate(MAX_PER_LIST);
                    champs.insert(key.clone(), ids);
                }
            }
            None => champs = default.champs,
        }
        // Runes : { "<compte>": { "254": { "id": 2079585905, "name": "Lee Sin" } } }. Absent = runes du jeu.
        // Avant les comptes : { "254": 2079585905 }, rangé sous le compte "".
        let mut runes: BTreeMap<String, BTreeMap<i64, RunePage>> = BTreeMap::new();
        for (key, val) in v.get("runes").and_then(Value::as_object).into_iter().flatten() {
            match val {
                Value::Number(_) => {
                    if let (Ok(c), Some(id)) = (key.parse::<i64>(), val.as_i64().filter(|&p| p >= 0)) {
                        runes.entry(String::new()).or_default().insert(c, RunePage { id, name: String::new() });
                    }
                }
                Value::Object(champs) => {
                    for (champ, page) in champs {
                        if let (Ok(c), Some(p)) = (champ.parse::<i64>(), rune_page(page)) {
                            runes.entry(key.clone()).or_default().insert(c, p);
                        }
                    }
                }
                _ => {}
            }
        }
        // Sorts : { "JUNGLE:254": [11, 4] }. Absent = ceux du client.
        let mut spells = BTreeMap::new();
        for (champ, pair) in v.get("spells").and_then(Value::as_object).into_iter().flatten() {
            let ids = pair.as_array().filter(|a| a.len() == 2).and_then(|a| Some([a[0].as_i64()?, a[1].as_i64()?]));
            let valid_key = champ
                .split_once(':')
                .is_some_and(|(list, id)| is_list_key(list) && list != "BAN" && id.parse::<i64>().is_ok_and(|id| id >= 0));
            if let Some([d, f]) = ids
                && d != f
                && valid_key
            {
                spells.insert(champ.clone(), [d, f]);
            }
        }
        // Skins : { "64": 64004 }. Un numéro qui n'est pas de ce champion est ignoré.
        let skins = v
            .get("skins")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter_map(|(c, id)| Some((c.parse::<i64>().ok()?, id.as_i64()?)))
            .filter(|(c, id)| *c > 0 && id / 1000 == *c)
            .collect();
        let flash = match v.get("flash").and_then(Value::as_str) {
            Some("D") => Some(0),
            Some("F") => Some(1),
            _ => None,
        };
        // Avant la 1.1.0, Saut éclair allait toujours sur ta touche, même pour des sorts choisis.
        if let (Some(key), None) = (flash, v.get("accept")) {
            spells.values_mut().filter(|p: &&mut [i64; 2]| p[1 - key] == 4).for_each(|p| p.swap(0, 1));
        }
        // Au hasard : [ "JUNGLE", "MIDDLE" ]. Absent = l'ordre de la liste.
        let random = v
            .get("random")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|k| is_list_key(k) && *k != "BAN")
            .map(String::from)
            .collect();
        let modes = |key: &str| -> BTreeSet<i64> {
            v.get(key).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_i64).filter(|id| *id >= 0).collect()
        };
        Config {
            // Avant la 1.1.0, un seul interrupteur pour tout.
            accept: switch("accept", switch("enabled", true)),
            ban: switch("ban", switch("enabled", true)),
            pick: switch("pick", switch("enabled", true)),
            roles,
            champs,
            runes,
            runes_on: switch("runes_on", true),
            spells,
            skins,
            flash,
            launch_league: switch("launch_league", false),
            with_league: switch("with_league", false),
            hide_in_game: switch("hide_in_game", true),
            hide_league: switch("hide_league", false),
            runes_when_off: switch("runes_when_off", true),
            auto_update: switch("auto_update", true),
            sound: switch("sound", true),
            volume: v["volume"].as_u64().filter(|n| *n <= 100).map_or(VOLUME, |n| n as u8),
            random,
            hidden_modes: modes("hidden_modes"),
            hidden_lobby: modes("hidden_lobby"),
            window: v.get("window").and_then(Value::as_u64).filter(|n| *n <= crate::app::SIZES.len() as u64).unwrap_or(0) as u8,
        }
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

    /// Proposition du jeu choisie pour ce champion sur ce compte (vide : la première).
    pub fn game_rune(&self, account: &str, champ: i64) -> &str {
        self.runes.get(account).and_then(|m| m.get(&champ)).filter(|p| p.id == 0).map_or("", |p| &p.name)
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
        json!({ "enabled": self.accept || self.ban || self.pick, "accept": self.accept, "ban": self.ban, "pick": self.pick, "window": self.window, "roles": self.roles, "champs": self.champs, "runes": runes, "runes_on": self.runes_on, "spells": self.spells, "skins": self.skins,
            "flash": self.flash.map(|i| if i == 0 { "D" } else { "F" }),
            "launch_league": self.launch_league, "with_league": self.with_league, "hide_in_game": self.hide_in_game, "hide_league": self.hide_league, "runes_when_off": self.runes_when_off,
            "auto_update": self.auto_update, "sound": self.sound, "volume": self.volume,
            "random": self.random, "hidden_modes": self.hidden_modes, "hidden_lobby": self.hidden_lobby })
    }

    pub fn load(path: &PathBuf) -> Config {
        std::fs::read(path)
            .ok()
            // Un fichier réenregistré avec le Bloc-notes peut commencer par une marque UTF-8 (BOM).
            .and_then(|b| serde_json::from_slice::<Value>(b.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&b)).ok())
            .map(|v| Config::parse(&v))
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
    /// Honneurs terminés : essais restants pour revenir dans le groupe dès que League le permet.
    pub back: u8,
    /// Début de la file et temps estimé (secondes), pendant la recherche. Le début, pas la durée : elle vieillirait ici.
    pub queue_time: Option<(std::time::Instant, f64)>,
    /// Pendant la sélection : les équipes, les bans et les échanges (voir `bot::cs_view`).
    pub cs: Option<Value>,
    /// Tu as pris la main pendant cette sélection : pour le ban, pour le choix.
    pub cs_manual: [bool; 2],
    /// Runes du jeu modifiées pendant cette sélection.
    pub rune_edit: Option<RuneEdit>,
    /// Augmente quand les amis, le groupe ou les invitations changent : la page les relit.
    pub social_rev: u64,
    /// Augmente à chaque message arrivé, envoyé ou lu.
    pub chat_rev: u64,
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
    /// Tenu le temps d'un geste en sélection : AFK Pick et toi n'agissez jamais en même temps.
    hand: Mutex<()>,
    notify: Condvar,
    config_path: PathBuf,
}

const LOG_SIZE: usize = 30;

impl Shared {
    /// À prendre avant d'agir en sélection (puis relire `cs_manual`).
    pub fn hand(&self) -> std::sync::MutexGuard<'_, ()> {
        self.hand.lock().unwrap_or_else(|e| e.into_inner())
    }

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
                back: 0,
                queue_time: None,
                cs: None,
                cs_manual: [false; 2],
                rune_edit: None,
                social_rev: 0,
                chat_rev: 0,
                update: String::new(),
                state_rev: 1,
                core_rev: 1,
                last_hist_ver: 0,
                autostart,
                champions_bin: None,
                queues_cache: None,
            }),
            hand: Mutex::new(()),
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

    /// Attend un changement de l'état depuis la révision `seen` (ou un réveil), au plus `max`.
    pub fn wait_change(&self, seen: u64, max: Duration) {
        let s = self.lock();
        if s.state_rev == seen {
            drop(self.notify.wait_timeout(s, max));
        }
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

    /// Applique un patch binaire (2 à 30 octets) directement sur la config, sauvegarde et notifie.
    pub fn patch_config(&self, patch: &[u8]) -> Option<bool> {
        let saved = {
            let mut s = self.lock();
            let mut next = s.config.clone();
            crate::wire::apply_config_patch(&mut next, patch)?;
            let saved = next.save(&self.config_path).is_ok();
            s.config = next;
            s.config_version += 1;
            s.state_rev += 1;
            s.core_rev = s.state_rev;
            saved
        };
        self.notify.notify_all();
        crate::live::wake();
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
            s.queue_time.map(|(since, estimate)| (since.elapsed().as_secs_f64(), estimate)),
            s.cs.as_ref(),
            s.champions_rev,
            hv,
            s.social_rev,
            s.chat_rev,
            crate::update::VERSION,
            &s.config,
        ))
    }

    /// La page doit relire les messages.
    pub fn chat_changed(&self) {
        let mut s = self.lock();
        s.chat_rev += 1;
        s.state_rev += 1;
        s.core_rev = s.state_rev;
        drop(s);
        self.wake();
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
    fn config_garde_ce_qui_est_bon_et_remplace_le_reste() {
        let ok = json!({"enabled": false, "roles": ["TOP", "UTILITY"], "champs": {"TOP": [64, "x", 64, 5], "BAN": [11]}});
        let c = Config::parse(&ok);
        assert!(!c.accept && !c.ban && !c.pick, "ancien interrupteur unique");
        assert_eq!(c.roles, ["TOP", "UTILITY"]);
        assert_eq!(c.list("TOP"), [64, 5]);
        // Rôles impossibles : ceux par défaut.
        for bad in [json!(["JUNGLE", "JUNGLE"]), json!(["JUNGLE", "FILL"]), json!(["JUNGLE"]), json!(3)] {
            assert_eq!(Config::parse(&json!({"roles": bad, "champs": {}})).roles, Config::default().roles, "{bad}");
        }
        // Pas de listes du tout : celles par défaut.
        assert_eq!(Config::parse(&json!({"roles": ["TOP", "UTILITY"]})).champs, Config::default().champs);
    }

    #[test]
    fn config_garde_les_bans_et_coupe_a_12() {
        let v = json!({"roles": ["TOP", "UTILITY"], "champs": {"BAN": (1..30).collect::<Vec<i64>>(), "XYZ": [1]}});
        let c = Config::parse(&v);
        assert_eq!(c.list("BAN").len(), 12);
        assert!(!c.champs.contains_key("XYZ"));
    }

    #[test]
    fn config_sorts_par_champion() {
        let v = json!({"roles": ["JUNGLE", "BOTTOM"], "champs": {}, "spells": {"JUNGLE:254": [11, 4], "TOP:1": [4, 4], "JUNGLE:-1": [11, 4], "254": [11, 4]}, "flash": "F", "random": ["TOP", "BAN", 3]});
        let c = Config::parse(&v);
        // Deux fois le même sort, champion négatif, ou pas de liste devant le champion : ignoré.
        assert_eq!(c.spells, BTreeMap::from([("JUNGLE:254".to_string(), [11, 4])]));
        assert_eq!(c.flash, Some(1));
        assert_eq!(c.random, BTreeSet::from(["TOP".to_string()]));
        assert_eq!(Config::parse(&c.to_json()), c);
    }

    fn page(id: i64, name: &str) -> RunePage {
        RunePage { id, name: name.into() }
    }

    #[test]
    fn config_runes_par_compte_et_ancien_format() {
        let with = |runes: Value| Config::parse(&json!({"roles": ["JUNGLE", "BOTTOM"], "champs": {}, "runes": runes}));
        // Ancien format (sans compte) : rangé sous le compte "".
        let old = with(json!({"254": 2079585905_i64}));
        assert_eq!(old.runes[""][&254], page(2079585905, ""));
        let c = with(json!({"abc-puuid": {"254": {"id": 77, "name": "Lee Sin"}, "64": {"id": 0}}, "": {"121": {"id": 5}}}));
        assert_eq!(c.runes["abc-puuid"][&254], page(77, "Lee Sin"));
        assert_eq!(c.runes["abc-puuid"][&64], page(0, ""));
        assert_eq!(c.runes[""][&121], page(5, ""));
        assert_eq!(Config::parse(&c.to_json()), c);
        // Ce qui est abîmé est ignoré.
        for bad in [json!({"x": 1}), json!({"abc": {"254": {"id": -1}}}), json!({"abc": {"254": {"name": "x"}}}), json!({"abc": 3.5})] {
            assert!(with(bad.clone()).runes.is_empty(), "{bad}");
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
        let c = Config::parse(&v);
        assert!(!c.launch_league && !c.with_league && !c.hide_league && c.hide_in_game && c.runes_when_off && c.auto_update && c.sound);
        let v = json!({"roles": ["JUNGLE", "BOTTOM"], "champs": {}, "launch_league": true, "with_league": true, "hide_league": true, "hide_in_game": false, "runes_when_off": false, "auto_update": false, "sound": false});
        let c = Config::parse(&v);
        assert!(c.launch_league && c.with_league && c.hide_league && !c.hide_in_game && !c.runes_when_off && !c.auto_update && !c.sound);
        assert_eq!(Config::parse(&c.to_json()), c);
        // Volume : gardé (même coupé), et un volume impossible reprend celui d'origine.
        let quiet = Config { volume: 0, ..Config::default() };
        assert_eq!(Config::parse(&quiet.to_json()).volume, 0);
        assert_eq!(Config::parse(&json!({"volume": 300})).volume, VOLUME);
        // Autre chose qu'un oui/non : la valeur par défaut.
        assert!(!Config::parse(&json!({"roles": ["JUNGLE", "BOTTOM"], "champs": {}, "launch_league": 1})).launch_league);
    }

    #[test]
    fn config_fichier_abime_donne_les_reglages_par_defaut() {
        let c = Config::parse(&json!({"roles": 3, "champs": "?"}));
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
            s.queue_time = Some((std::time::Instant::now() - Duration::from_secs(3), 60.0));
            s.state_rev += 1;
        }
        let delta = sh.state_binary(rev, cfg_rev, 0).unwrap();
        assert_eq!(delta[0], 0x02);
        // Un état renvoyé plus tard pour autre chose (un ami se connecte) donne le temps du moment, pas celui d'avant.
        assert_eq!(delta[delta.len() - 2], 3);
        std::thread::sleep(Duration::from_millis(1100));
        let later = sh.state_binary(rev, cfg_rev, 0).unwrap();
        assert_eq!(later[later.len() - 2], 4);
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
