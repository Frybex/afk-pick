//! Historique des parties, compte par compte, et LP gagnés ou perdus à chaque partie classée.
//!
//! Le client League donne les dernières parties du compte connecté, mais pas les LP de chaque
//! partie. Comme les sites de stats, AFK Pick note donc ton rang au début d'une partie classée,
//! puis à nouveau quand le client a compté le résultat : la différence, ce sont les LP de la partie.
//! Tout est gardé sur le PC (un fichier par compte) pour revoir l'historique League fermé.

use crate::lcu::{Api, ApiError};
use crate::state::Shared;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Parties gardées par compte. Le client n'en donne que 20 à la fois : en les gardant ici,
/// l'historique grandit au fil de la saison.
const KEEP: usize = 3000;
/// Le client compte parfois le résultat d'une partie classée une minute ou deux après la fin.
const WAIT_LP: Duration = Duration::from_secs(10 * 60);
/// Intervalles adaptatifs après fin de partie : très rapide au début (1 s → attrape les LP dès
/// l'écran de fin), puis espacé pour ne pas saturer le client si Riot met du temps.
const LP_BACKOFF_SECS: [u64; 8] = [1, 1, 2, 2, 3, 5, 8, 12];
/// Délai minimum entre deux lectures LCU de l'historique complet (évite de relire 300 Ko à chaque clic).
const REFRESH_COOLDOWN: Duration = Duration::from_secs(4);

/// Un seul fil à la fois lit ou écrit les fichiers (le robot note les LP, la page relit l'historique).
static FILES: Mutex<()> = Mutex::new(());
/// Augmente quand l'historique change (LP notés) : la page le relit alors.
static VERSION: AtomicU64 = AtomicU64::new(0);
/// Cache mémoire des en-têtes de comptes (puuid, nom, vu) : évite de relire tous les fichiers à chaque appel.
static ACCOUNTS_CACHE: Mutex<Option<Vec<(i64, String, String)>>> = Mutex::new(None);
/// Dernier rafraîchissement LCU réussi (puuid, instant).
static LAST_REFRESH: Mutex<Option<(String, Instant)>> = Mutex::new(None);

pub fn version() -> u64 {
    VERSION.load(Ordering::Relaxed)
}

/// File classée d'une file de jeu (420 solo/duo, 440 flexible).
fn ranked_queue(queue_id: i64) -> Option<&'static str> {
    match queue_id {
        420 => Some("RANKED_SOLO_5x5"),
        440 => Some("RANKED_FLEX_SR"),
        _ => None,
    }
}

/// Ton rang dans une file classée, tel que le client le donne.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Rank {
    pub tier: String,
    pub division: String,
    pub lp: i64,
    pub games: i64,
}

impl Rank {
    pub fn from(v: &Value) -> Rank {
        let tier = v["tier"].as_str().filter(|t| !t.is_empty() && *t != "NONE").unwrap_or("").to_string();
        Rank {
            tier: if v["isProvisional"] == true { String::new() } else { tier },
            division: v["division"].as_str().unwrap_or("").to_string(),
            lp: v["leaguePoints"].as_i64().unwrap_or(0),
            games: v["wins"].as_i64().unwrap_or(0) + v["losses"].as_i64().unwrap_or(0),
        }
    }

    /// LP comptés depuis Fer IV 0 LP : 400 par palier, 100 par division. Maître et au-dessus
    /// partagent une seule échelle de LP. Sans rang (placements) : rien.
    fn score(&self) -> Option<i64> {
        const TIERS: [&str; 10] =
            ["IRON", "BRONZE", "SILVER", "GOLD", "PLATINUM", "EMERALD", "DIAMOND", "MASTER", "GRANDMASTER", "CHALLENGER"];
        let tier = TIERS.iter().position(|t| *t == self.tier)?.min(7) as i64;
        let division = if tier >= 7 { 0 } else { ["IV", "III", "II", "I"].iter().position(|d| *d == self.division)? as i64 };
        Some(tier * 400 + division * 100 + self.lp)
    }

    fn to_json(&self) -> Value {
        json!({ "tier": self.tier, "division": self.division, "lp": self.lp })
    }
}

/// LP gagnés (positif) ou perdus (négatif) entre deux rangs, montées de division comprises.
pub fn lp_delta(before: &Rank, after: &Rank) -> Option<i64> {
    Some(after.score()? - before.score()?)
}

/// Partie classée en cours, dont on attend le résultat.
struct Pending {
    puuid: String,
    game: i64,
    queue: &'static str,
    before: Rank,
    ended: Option<Instant>,
    attempts: usize,
}

/// Suit les parties classées du compte connecté pour noter leurs LP. Vit dans le robot.
#[derive(Default)]
pub struct Tracker {
    in_game: bool,
    pending: Option<Pending>,
    checked: Option<Instant>,
}

impl Tracker {
    /// À chaque tour du robot. Réutilise `session` déjà lue par le robot (évite un double appel LCU de ~30 Ko).
    pub fn tick(&mut self, api: &dyn Api, sh: &Shared, phase: &str, session: Option<&Value>) {
        let _ = self.step(api, sh, phase, session);
    }

    fn step(&mut self, api: &dyn Api, sh: &Shared, phase: &str, session: Option<&Value>) -> Result<(), ApiError> {
        if matches!(phase, "GameStart" | "InProgress" | "Reconnect") {
            if !self.in_game {
                self.start(api, sh, session)?;
                self.in_game = true;
            }
            return Ok(());
        }
        self.in_game = false;
        let Some(p) = &mut self.pending else { return Ok(()) };
        let ended = *p.ended.get_or_insert_with(Instant::now);
        if ended.elapsed() > WAIT_LP {
            self.pending = None;
            return Ok(());
        }
        // Pendant WaitingForStats (les premières secondes), le client n'a pas encore les stats classées.
        if phase == "WaitingForStats" && ended.elapsed() < Duration::from_secs(15) {
            return Ok(());
        }
        let interval = Duration::from_secs(LP_BACKOFF_SECS[p.attempts.min(LP_BACKOFF_SECS.len() - 1)]);
        if self.checked.is_some_and(|t| t.elapsed() < interval) {
            return Ok(());
        }
        self.checked = Some(Instant::now());
        p.attempts += 1;
        let stats = api.get("/lol-ranked/v1/current-ranked-stats")?.unwrap_or_default();
        let after = Rank::from(&stats["queueMap"][p.queue]);
        // Le client n'a pas encore compté cette partie.
        if after.games <= p.before.games {
            return Ok(());
        }
        if let Some(delta) = lp_delta(&p.before, &after) {
            let saved = with_account(&dir(sh), &p.puuid, |acc| {
                lp_map(acc).insert(p.game.to_string(), json!({ "delta": delta, "after": after.to_json() }));
            });
            if saved {
                VERSION.fetch_add(1, Ordering::Relaxed);
                // Force la prochaine lecture d'historique à inclure cette partie fraîchement terminée.
                *LAST_REFRESH.lock().unwrap_or_else(|e| e.into_inner()) = None;
                sh.wake();
            }
            sh.log(format!("Partie classée : {}{delta} LP", if delta >= 0 { "+" } else { "" }));
        }
        self.pending = None;
        Ok(())
    }

    /// Début de partie : si elle est classée, on note ton rang avant le résultat.
    fn start(&mut self, api: &dyn Api, sh: &Shared, session: Option<&Value>) -> Result<(), ApiError> {
        let fetched;
        let session = match session {
            Some(s) => s,
            None => {
                fetched = api.get("/lol-gameflow/v1/session")?.unwrap_or_default();
                &fetched
            }
        };
        let game = session["gameData"]["gameId"].as_i64().unwrap_or(0);
        let queue = session["gameData"]["queue"]["id"].as_i64().and_then(ranked_queue);
        let (Some(queue), true) = (queue, game > 0) else { return Ok(()) };
        if self.pending.as_ref().is_some_and(|p| p.game == game && p.ended.is_none()) {
            return Ok(());
        }
        // Réutilise le puuid déjà connu à la connexion (évite un GET /current-summoner).
        let cached_puuid = sh.lock().account.clone();
        let puuid = if valid_puuid(&cached_puuid) {
            cached_puuid
        } else {
            let me = api.get("/lol-summoner/v1/current-summoner")?.unwrap_or_default();
            let Some(p) = me["puuid"].as_str().filter(|p| valid_puuid(p)) else { return Ok(()) };
            p.to_string()
        };
        let stats = api.get("/lol-ranked/v1/current-ranked-stats")?.unwrap_or_default();
        let before = Rank::from(&stats["queueMap"][queue]);
        self.pending = Some(Pending { puuid, game, queue, before, ended: None, attempts: 0 });
        self.checked = None;
        Ok(())
    }
}

/// L'historique à afficher : celui du compte demandé, sinon du compte connecté (relu dans le
/// client et gardé sur le PC), sinon du dernier compte vu.
pub fn get(sh: &Shared, api: Option<&dyn Api>, wanted: Option<&str>) -> Value {
    let dir = dir(sh);
    let current_acct = sh.lock().account.clone();
    // Si l'utilisateur consulte un autre compte, inutile d'interroger le LCU pour le compte actif.
    let viewing_other = wanted.is_some_and(|w| !w.is_empty() && w != current_acct);
    let live = if viewing_other {
        api.is_some().then_some(current_acct.clone()).filter(|p| valid_puuid(p))
    } else {
        api.and_then(|api| refresh_cached(sh, api, &dir).ok())
    };
    let accounts = accounts(&dir);
    let known = |p: &&str| accounts.iter().any(|a| a["puuid"] == *p);
    let puuid = wanted
        .filter(known)
        .map(String::from)
        .or_else(|| live.clone())
        .or_else(|| accounts.first().and_then(|a| a["puuid"].as_str()).map(String::from));
    let Some(puuid) = puuid else {
        return json!({ "live": false, "account": null, "accounts": [], "ranks": {}, "games": [] });
    };
    let acc = {
        let _lock = FILES.lock().unwrap_or_else(|e| e.into_inner());
        read(&file(&dir, &puuid))
    };
    let lp = acc["lp"].as_object().cloned().unwrap_or_default();
    let games: Vec<Value> = acc["games"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
        .iter()
        .map(|g| {
            let mut g = g.clone();
            if let Some(change) = g["id"].as_i64().and_then(|id| lp.get(&id.to_string())) {
                g["lp"] = change.clone();
            }
            g
        })
        .collect();
    json!({
        "live": live.as_deref() == Some(puuid.as_str()),
        "account": { "puuid": puuid, "name": acc["name"] },
        "accounts": accounts,
        "ranks": acc["ranks"],
        "games": games,
    })
}

/// Évite de refaire 3-4 appels LCU (~300 Ko) si on vient juste de rafraîchir le même compte.
fn refresh_cached(sh: &Shared, api: &dyn Api, dir: &Path) -> Result<String, ApiError> {
    let cur = sh.lock().account.clone();
    if valid_puuid(&cur)
        && let Some((ref p, t)) = *LAST_REFRESH.lock().unwrap_or_else(|e| e.into_inner())
        && *p == cur
        && t.elapsed() < REFRESH_COOLDOWN
    {
        return Ok(cur);
    }
    let puuid = refresh(sh, api, dir)?;
    *LAST_REFRESH.lock().unwrap_or_else(|e| e.into_inner()) = Some((puuid.clone(), Instant::now()));
    Ok(puuid)
}

/// Réinitialise le cache de rafraîchissement (appelé à la fin d'une partie).
pub fn invalidate_refresh() {
    *LAST_REFRESH.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Files de jeu LCU mises en cache pour toute la session (~100 Ko économisés à chaque appel).
pub fn cached_queues(sh: &Shared, api: &dyn Api) -> std::sync::Arc<Value> {
    if let Some(q) = sh.lock().queues_cache.clone() {
        return q;
    }
    let q = std::sync::Arc::new(api.get("/lol-game-queues/v1/queues").ok().flatten().unwrap_or_default());
    if q.is_array() {
        sh.lock().queues_cache = Some(q.clone());
    }
    q
}

/// Relit dans le client les dernières parties et le rang du compte connecté, et les garde.
/// Lecture incrémentale : si le compte a déjà des parties locales, on ne demande d'abord que
/// les 5 dernières (~4× moins de données), et on ne demande les 20 que s'il y a un trou.
fn refresh(sh: &Shared, api: &dyn Api, dir: &Path) -> Result<String, ApiError> {
    let (cached_puuid, cached_name) = {
        let s = sh.lock();
        (s.account.clone(), s.summoner.clone())
    };
    let (puuid, name) = if valid_puuid(&cached_puuid) && !cached_name.is_empty() {
        (cached_puuid, cached_name)
    } else {
        let me = api.get("/lol-summoner/v1/current-summoner")?.unwrap_or_default();
        let puuid = me["puuid"].as_str().filter(|p| valid_puuid(p)).ok_or(ApiError::Http(0))?.to_string();
        let name = match (me["gameName"].as_str().filter(|s| !s.is_empty()), me["tagLine"].as_str().filter(|s| !s.is_empty())) {
            (Some(n), Some(t)) => format!("{n}#{t}"),
            (Some(n), None) => n.to_string(),
            _ => me["displayName"].as_str().unwrap_or("").to_string(),
        };
        (puuid, name)
    };

    // Dernière partie déjà connue sur ce PC ?
    let latest_known: Option<i64> = {
        let _lock = FILES.lock().unwrap_or_else(|e| e.into_inner());
        let p = file(dir, &puuid);
        p.exists().then(|| read(&p)["games"].as_array().and_then(|a| a.first()).and_then(|g| g["id"].as_i64())).flatten()
    };

    let mut list = if latest_known.is_some() {
        api.get("/lol-match-history/v1/products/lol/current-summoner/matches?begIndex=0&endIndex=4")?.unwrap_or_default()
    } else {
        api.get("/lol-match-history/v1/products/lol/current-summoner/matches?begIndex=0&endIndex=19")?.unwrap_or_default()
    };
    // Si plus de 4 parties ont été jouées hors d'AFK Pick, on complète avec les 20 dernières.
    if let Some(known_id) = latest_known {
        let arr = list["games"]["games"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        if arr.len() >= 5 && !arr.iter().any(|g| g["gameId"].as_i64() == Some(known_id)) {
            list = api
                .get("/lol-match-history/v1/products/lol/current-summoner/matches?begIndex=0&endIndex=19")?
                .unwrap_or_default();
        }
    }

    let queues = cached_queues(sh, api);
    let stats = api.get("/lol-ranked/v1/current-ranked-stats").ok().flatten();
    let games: Vec<Value> =
        list["games"]["games"].as_array().map(Vec::as_slice).unwrap_or(&[]).iter().filter_map(|g| game(g, &queues)).collect();
    with_account(dir, &puuid, |acc| {
        acc["name"] = json!(name);
        acc["seen"] = json!(now_ms());
        if let Some(stats) = &stats {
            // Avec les victoires et défaites de la saison, comptées par le client.
            let rank = |q: &str| {
                let v = &stats["queueMap"][q];
                let r = Rank::from(v);
                (!r.tier.is_empty()).then(|| {
                    let mut j = r.to_json();
                    j["wins"] = json!(v["wins"].as_i64().unwrap_or(0));
                    j["losses"] = json!(v["losses"].as_i64().unwrap_or(0));
                    j
                })
            };
            acc["ranks"] = json!({ "solo": rank("RANKED_SOLO_5x5"), "flex": rank("RANKED_FLEX_SR") });
        }
        let old = acc["games"].as_array().cloned().unwrap_or_default();
        acc["games"] = Value::Array(merge(old, games));
    });
    Ok(puuid)
}

/// Une partie du client, réduite à ce qu'on affiche.
fn game(g: &Value, queues: &Value) -> Option<Value> {
    let id = g["gameId"].as_i64()?;
    let p = g["participants"].as_array()?.first()?;
    let s = &p["stats"];
    let queue = g["queueId"].as_i64().unwrap_or(0);
    let n = |k: &str| s[k].as_i64().unwrap_or(0);
    Some(json!({
        "id": id,
        "at": g["gameCreation"].as_i64().unwrap_or(0),
        "duration": g["gameDuration"].as_i64().unwrap_or(0),
        "queue": queue,
        "mode": mode_name(queue, g, queues),
        "champ": p["championId"].as_i64().unwrap_or(0),
        "win": s["win"] == true,
        "remake": s["gameEndedInEarlySurrender"] == true,
        "k": n("kills"), "d": n("deaths"), "a": n("assists"),
        "cs": n("totalMinionsKilled") + n("neutralMinionsKilled"),
    }))
}

/// Nom du mode, comme dans le client (« Classé en solo/duo »), en plus clair pour les normales.
fn mode_name(queue: i64, g: &Value, queues: &Value) -> String {
    let fixed = match queue {
        400 => Some("Normale (draft)"),
        430 => Some("Normale (aveugle)"),
        420 => Some("Classé solo/duo"),
        440 => Some("Classé flex"),
        830 | 840 | 850 | 870 | 880 | 890 => Some("Contre l'IA"),
        _ => None,
    };
    if let Some(name) = fixed {
        return name.into();
    }
    let known = queues.as_array().and_then(|l| l.iter().find(|q| q["id"].as_i64() == Some(queue))).and_then(|q| {
        [&q["name"], &q["description"]].into_iter().filter_map(Value::as_str).find(|s| !s.is_empty() && *s != "Normal")
    });
    match known {
        Some(name) => name.into(),
        None if g["gameType"] == "CUSTOM_GAME" => "Personnalisée".into(),
        None => g["gameMode"].as_str().unwrap_or("Partie").into(),
    }
}

/// Parties déjà gardées et parties relues : sans doublon, la plus récente d'abord.
fn merge(old: Vec<Value>, new: Vec<Value>) -> Vec<Value> {
    let fresh: std::collections::HashSet<i64> = new.iter().filter_map(|g| g["id"].as_i64()).collect();
    let mut all: Vec<Value> = new.into_iter().chain(old.into_iter().filter(|g| g["id"].as_i64().is_some_and(|id| !fresh.contains(&id)))).collect();
    all.sort_by_key(|g| std::cmp::Reverse(g["at"].as_i64().unwrap_or(0)));
    all.truncate(KEEP);
    all
}

/// Comptes déjà vus sur ce PC, le dernier connecté d'abord (mis en cache en mémoire).
fn accounts(dir: &Path) -> Vec<Value> {
    let mut cache = ACCOUNTS_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let list = cache.get_or_insert_with(|| {
        let _lock = FILES.lock().unwrap_or_else(|e| e.into_inner());
        let mut l: Vec<(i64, String, String)> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let puuid = name.strip_suffix(".json").filter(|p| valid_puuid(p))?.to_string();
                let acc = read(&e.path());
                Some((acc["seen"].as_i64().unwrap_or(0), puuid, acc["name"].as_str().unwrap_or("").to_string()))
            })
            .collect();
        l.sort_by_key(|(seen, _, _)| std::cmp::Reverse(*seen));
        l
    });
    list.iter().map(|(_, puuid, name)| json!({ "puuid": puuid, "name": name })).collect()
}

fn lp_map(acc: &mut Value) -> &mut Map<String, Value> {
    if !acc["lp"].is_object() {
        acc["lp"] = json!({});
    }
    acc["lp"].as_object_mut().expect("objet créé juste au-dessus")
}

/// Lit, change puis réécrit le fichier d'un compte. Renvoie false si l'écriture a échoué.
fn with_account(dir: &Path, puuid: &str, change: impl FnOnce(&mut Value)) -> bool {
    let (ok, seen, name) = {
        let _lock = FILES.lock().unwrap_or_else(|e| e.into_inner());
        let path = file(dir, puuid);
        let mut acc = read(&path);
        if !acc.is_object() {
            acc = json!({});
        }
        change(&mut acc);
        let _ = std::fs::create_dir_all(dir);
        let tmp = path.with_extension("json.tmp");
        let ok = serde_json::to_vec(&acc)
            .is_ok_and(|text| std::fs::write(&tmp, text).is_ok() && std::fs::rename(&tmp, &path).is_ok());
        (ok, acc["seen"].as_i64().unwrap_or(0), acc["name"].as_str().unwrap_or("").to_string())
    };
    if ok
        && let Some(list) = ACCOUNTS_CACHE.lock().unwrap_or_else(|e| e.into_inner()).as_mut()
    {
        if let Some(entry) = list.iter_mut().find(|(_, p, _)| p == puuid) {
            entry.0 = seen;
            entry.2 = name;
        } else {
            list.push((seen, puuid.to_string(), name));
        }
        list.sort_by_key(|(s, _, _)| std::cmp::Reverse(*s));
    }
    ok
}

fn read(path: &Path) -> Value {
    std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_else(|| json!({}))
}

fn dir(sh: &Shared) -> PathBuf {
    sh.file("history")
}

fn file(dir: &Path, puuid: &str) -> PathBuf {
    dir.join(format!("{puuid}.json"))
}

/// Identifiant de compte Riot : lettres, chiffres et tirets (sert de nom de fichier).
fn valid_puuid(p: &str) -> bool {
    (8..=100).contains(&p.len()) && p.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rank(tier: &str, division: &str, lp: i64) -> Rank {
        Rank { tier: tier.into(), division: division.into(), lp, games: 0 }
    }

    #[test]
    fn lp_dans_la_division_et_en_changeant_de_division() {
        assert_eq!(lp_delta(&rank("BRONZE", "IV", 86), &rank("BRONZE", "III", 8)), Some(22));
        assert_eq!(lp_delta(&rank("BRONZE", "I", 90), &rank("SILVER", "IV", 12)), Some(22));
        assert_eq!(lp_delta(&rank("GOLD", "II", 40), &rank("GOLD", "II", 21)), Some(-19));
        assert_eq!(lp_delta(&rank("MASTER", "I", 120), &rank("GRANDMASTER", "I", 410)), Some(290));
        assert_eq!(lp_delta(&rank("DIAMOND", "I", 95), &rank("MASTER", "I", 15)), Some(20));
        // Placements : pas de LP.
        assert_eq!(lp_delta(&rank("", "NA", 0), &rank("SILVER", "II", 0)), None);
    }

    #[test]
    fn rang_lu_dans_le_client() {
        let v = json!({ "tier": "BRONZE", "division": "IV", "leaguePoints": 86, "wins": 6, "losses": 8, "isProvisional": false });
        assert_eq!(Rank::from(&v), Rank { tier: "BRONZE".into(), division: "IV".into(), lp: 86, games: 14 });
        let placements = json!({ "tier": "SILVER", "division": "IV", "leaguePoints": 0, "wins": 2, "losses": 1, "isProvisional": true });
        assert_eq!(Rank::from(&placements).tier, "");
        assert_eq!(Rank::from(&json!(null)), Rank::default());
    }

    #[test]
    fn partie_du_client_reduite() {
        let g = json!({ "gameId": 8082276420_i64, "gameCreation": 1797771958471_i64, "gameDuration": 1914, "queueId": 420,
            "gameMode": "CLASSIC", "gameType": "MATCHED_GAME",
            "participants": [{ "championId": 63, "stats": { "kills": 7, "deaths": 9, "assists": 10, "win": true,
                "gameEndedInEarlySurrender": false, "totalMinionsKilled": 66, "neutralMinionsKilled": 4 } }] });
        let queues = json!([{ "id": 420, "name": "Classé en solo/duo", "description": "Classé en solo/duo" }]);
        let out = game(&g, &queues).unwrap();
        assert_eq!(out["mode"], "Classé solo/duo");
        assert_eq!((out["k"].as_i64(), out["d"].as_i64(), out["a"].as_i64(), out["cs"].as_i64()), (Some(7), Some(9), Some(10), Some(70)));
        assert_eq!(out["win"], true);
        let mut custom = g.clone();
        custom["queueId"] = json!(0);
        custom["gameType"] = json!("CUSTOM_GAME");
        assert_eq!(game(&custom, &json!([])).unwrap()["mode"], "Personnalisée");
        let mut normal = g.clone();
        normal["queueId"] = json!(400);
        assert_eq!(game(&normal, &queues).unwrap()["mode"], "Normale (draft)");
    }

    #[test]
    fn parties_fusionnees_sans_doublon() {
        let g = |id: i64, at: i64, k: i64| json!({ "id": id, "at": at, "k": k });
        let all = merge(vec![g(1, 10, 0), g(2, 20, 0)], vec![g(2, 20, 5), g(3, 30, 0)]);
        let ids: Vec<i64> = all.iter().map(|g| g["id"].as_i64().unwrap()).collect();
        assert_eq!(ids, [3, 2, 1]);
        assert_eq!(all[1]["k"], 5);
    }

    #[test]
    fn identifiant_de_compte_sans_chemin() {
        assert!(valid_puuid("8be8f8d9-1917-56f6-ab98-e4282c7a89dd"));
        assert!(!valid_puuid("../../config"));
        assert!(!valid_puuid("a\\b"));
    }
}
