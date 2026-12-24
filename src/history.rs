//! Historique des parties, compte par compte, et LP gagnés ou perdus à chaque partie classée.
//!
//! Le client League donne les parties d'un compte, connecté ou non, par pages de 200, mais pas les LP de
//! chaque partie. Comme les sites de stats, AFK Pick note donc ton rang au début d'une partie classée,
//! puis à nouveau quand le client a compté le résultat : la différence, ce sont les LP de la partie.
//! Le client ne donne que la note (S+, A-…) de la dernière partie : on la lit à la fin de chacune.
//! Tout est gardé sur le PC (un fichier par compte) pour revoir l'historique League fermé.

use crate::lcu::{Api, ApiError, Lcu};
use crate::state::Shared;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Parties gardées par compte.
const KEEP: usize = 3000;
/// Le client compte parfois le résultat d'une partie classée une minute ou deux après la fin.
const WAIT_LP: Duration = Duration::from_secs(10 * 60);
/// Intervalles adaptatifs après fin de partie : très rapide au début (1 s → attrape les LP dès
/// l'écran de fin), puis espacé pour ne pas saturer le client si Riot met du temps.
const LP_BACKOFF_SECS: [u64; 8] = [1, 1, 2, 2, 3, 5, 8, 12];
/// Le client ne donne jamais plus de 200 parties à la fois.
const PAGE: i64 = 200;
/// Après une partie, temps laissé au client pour l'ajouter à sa liste (et entre deux essais ratés).
const SETTLE: Duration = Duration::from_secs(20);
/// Le client garde 5 minutes sa réponse pour un compte et la redonne telle quelle, même si on demande
/// d'autres parties (mesuré ; redemander ne prolonge pas) : la page suivante attend ce délai, pas plus.
const CLIENT_CACHE: Duration = Duration::from_secs(301);
/// La partie qui vient de finir, demandée seule par son numéro : le client la donne tout de suite, sans
/// passer par sa liste. Un essai par seconde, puis on s'en remet à la liste.
const FRESH_TRIES: u32 = 30;
/// Réponse trop vieille reçue quand même : on redemande vite, ça ne coûte presque rien au client.
const PAGE_RETRY: Duration = Duration::from_secs(15);
/// Un autre compte consulté n'est relu dans le client que toutes les 5 minutes.
const OTHER_EVERY: Duration = Duration::from_secs(5 * 60);

/// Un seul fil à la fois lit ou écrit les fichiers (le robot note les LP, la page relit l'historique).
static FILES: Mutex<()> = Mutex::new(());
/// Augmente quand l'historique change (LP notés) : la page le relit alors.
static VERSION: AtomicU64 = AtomicU64::new(0);
/// Comptes connus, gardés en mémoire : évite de relire tous les fichiers à chaque appel.
static ACCOUNTS: Mutex<Option<Vec<Account>>> = Mutex::new(None);
/// Compte non connecté que la page regarde : à relire dans le client.
static ASKED: Mutex<Option<String>> = Mutex::new(None);

#[derive(Clone)]
struct Account {
    puuid: String,
    name: String,
    /// Dernière connexion (ms).
    seen: i64,
    /// Rang solo/duo.
    rank: Value,
}

impl Account {
    fn from(puuid: &str, acc: &Value) -> Account {
        Account {
            puuid: puuid.into(),
            name: acc["name"].as_str().unwrap_or("").into(),
            seen: acc["seen"].as_i64().unwrap_or(0),
            rank: acc["ranks"]["solo"].clone(),
        }
    }
}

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

/// Partie en cours ou finie dont on attend la note.
struct Grading {
    game: i64,
    ended: Option<Instant>,
    checked: Option<Instant>,
    attempts: usize,
}

/// Où le client donne la note à la fin d'une partie (la seconde garde celle de la dernière partie).
const GRADES: [&str; 2] = ["/lol-end-of-game/v1/champion-mastery-updates", "/lol-champion-mastery/v1/notifications"];

/// Notes du joueur dans une réponse du client (un objet ou une liste) : numéro de partie et note.
fn grades(v: &Value, account: &str) -> Vec<(i64, String)> {
    v.as_array()
        .map_or(std::slice::from_ref(v), Vec::as_slice)
        .iter()
        .filter(|g| g["puuid"].as_str().is_none_or(|p| p.is_empty() || p == account))
        .filter_map(|g| {
            let grade = g["grade"].as_str().or(g["playerGrade"].as_str())?;
            let id = g["gameId"].as_i64().filter(|id| *id > 0)?;
            is_grade(grade).then(|| (id, grade.to_string()))
        })
        .collect()
}

/// Une lettre, puis + ou - : tout le reste n'est pas une note.
fn is_grade(grade: &str) -> bool {
    let mut c = grade.chars();
    matches!(c.next(), Some('S' | 'A' | 'B' | 'C' | 'D')) && matches!(c.as_str(), "" | "+" | "-")
}

/// Notes de tes alliés pour cette partie (joueur, note), données avec la tienne. Riot n'envoie que les S.
pub fn ally_grades(api: &dyn Api, game: i64) -> Vec<(String, String)> {
    let read = |path: &&str| {
        let v = api.get(path).ok()??;
        let one = v.as_array().map_or(std::slice::from_ref(&v), Vec::as_slice).iter().find(|g| g["gameId"] == game)?;
        let text = |m: &Value, k: &str| m[k].as_str().map(String::from);
        let list = one["memberGrades"].as_array()?.iter().filter_map(|m| Some((text(m, "puuid")?, text(m, "grade").filter(|g| is_grade(g))?)));
        Some(list.collect())
    };
    GRADES.iter().find_map(read).unwrap_or_default()
}

/// Garde une chose de plus sur une partie (`grades`, `skins`).
fn keep(sh: &Shared, account: &str, key: &str, id: i64, value: Value) {
    if with_account(&dir(sh), account, |acc| {
        map(acc, key).insert(id.to_string(), value);
    }) {
        changed(sh);
    }
}

/// Ce que le jeu écrit au chargement d'une partie : ton compte, le numéro de la partie et de ton skin (sur 1000).
fn played(log: &str) -> Option<(&str, i64, i64)> {
    fn after<'a>(text: &'a str, key: &str, end: char) -> Option<&'a str> {
        text.split_once(key)?.1.split(end).next()
    }
    let game = after(log, "GameStartData::GameID=", '\n')?.trim().parse().ok().filter(|id| *id > 0)?;
    let me = log.lines().find(|l| l.contains("**LOCAL**"))?;
    let skin = after(me, "SkinID(", ')')?.parse().ok().filter(|n| (0..1000).contains(n))?;
    Some((after(me, "PUUID(", ')').filter(|p| valid_puuid(p))?, game, skin))
}

/// Tes skins, dans les journaux du jeu (les `last` plus récents) : ni le client ni son historique ne les donnent
/// après coup. Seulement pour les comptes déjà connus, et sans toucher à ce qui est déjà noté.
fn read_skins(sh: &Shared, league: &Path, last: usize) {
    use std::io::Read;
    let logs = league.join("Logs").join("GameLogs");
    let Ok(list) = std::fs::read_dir(&logs) else { return };
    // Un dossier par partie, à sa date : le nom donne l'ordre.
    let mut names: Vec<String> = list.flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
    names.sort_unstable_by(|a, b| b.cmp(a));
    let mut found: std::collections::HashMap<String, Vec<(String, i64)>> = Default::default();
    for name in names.iter().take(last) {
        let Ok(f) = std::fs::File::open(logs.join(name).join(format!("{name}_r3dlog.txt"))) else { continue };
        // Tout est dans les premières lignes.
        let mut head = Vec::new();
        if f.take(64 * 1024).read_to_end(&mut head).is_ok()
            && let Some((account, game, skin)) = played(&String::from_utf8_lossy(&head))
        {
            found.entry(account.into()).or_default().push((game.to_string(), skin));
        }
    }
    let dir = dir(sh);
    let mut new = false;
    for a in known(&dir) {
        let Some(mut games) = found.remove(&a.puuid) else { continue };
        {
            let _lock = FILES.lock().unwrap_or_else(|e| e.into_inner());
            let acc = read(&file(&dir, &a.puuid));
            games.retain(|(id, _)| acc["skins"].get(id).is_none());
        }
        new |= !games.is_empty()
            && with_account(&dir, &a.puuid, |acc| {
                let skins = map(acc, "skins");
                for (id, skin) in games {
                    skins.entry(id).or_insert(json!(skin));
                }
            });
    }
    if new {
        changed(sh);
    }
}

/// Suit les parties du compte connecté pour garder leur note et, en classé, leurs LP. Vit dans le robot.
#[derive(Default)]
pub struct Tracker {
    in_game: bool,
    /// Note de la dernière partie déjà cherchée depuis la connexion.
    caught_up: bool,
    grading: Option<Grading>,
    pending: Option<Pending>,
    checked: Option<Instant>,
    /// Ton skin (ou chroma) dans la sélection : l'historique du client ne le donne pas.
    pub skin: i64,
}

impl Tracker {
    /// Une partie vient de finir et sa note ou ses LP ne sont pas encore connus.
    pub fn waiting(&self) -> bool {
        (self.pending.is_some() || self.grading.is_some()) && !self.in_game
    }

    /// Numéro de la partie en cours, ou qui vient de finir.
    pub fn game(&self) -> Option<i64> {
        self.grading.as_ref().map(|g| g.game)
    }

    /// À chaque tour du robot. Réutilise `session` déjà lue par le robot (évite un double appel LCU de ~30 Ko).
    pub fn tick(&mut self, api: &dyn Api, sh: &Shared, phase: &str, session: Option<&Value>) {
        let _ = self.step(api, sh, phase, session);
    }

    fn step(&mut self, api: &dyn Api, sh: &Shared, phase: &str, session: Option<&Value>) -> Result<(), ApiError> {
        if !self.caught_up {
            self.caught_up = true;
            self.catch_up(api, sh);
        }
        if matches!(phase, "GameStart" | "InProgress" | "Reconnect") {
            if !self.in_game {
                self.start(api, sh, session)?;
                self.in_game = true;
            }
            return Ok(());
        }
        self.in_game = false;
        self.grade(api, sh);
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
                map(acc, "lp").insert(p.game.to_string(), json!({ "delta": delta, "after": after.to_json() }));
            });
            if saved {
                VERSION.fetch_add(1, Ordering::Relaxed);
                sh.wake();
            }
            sh.log(format!("Partie classée : {}{delta} LP", if delta >= 0 { "+" } else { "" }));
        }
        self.pending = None;
        Ok(())
    }

    /// À la connexion : la dernière partie a pu finir sans AFK Pick, sa note est encore dans le client.
    fn catch_up(&self, api: &dyn Api, sh: &Shared) {
        let account = sh.lock().account.clone();
        if !valid_puuid(&account) {
            return;
        }
        let v = api.get(GRADES[1]).ok().flatten().unwrap_or_default();
        for (id, grade) in grades(&v, &account) {
            keep(sh, &account, "grades", id, json!(grade));
        }
    }

    /// Fin de partie : garde la note dès que le client la donne. Un mode sans note est abandonné
    /// après `WAIT_LP`.
    fn grade(&mut self, api: &dyn Api, sh: &Shared) {
        let Some(g) = &mut self.grading else { return };
        if g.ended.get_or_insert_with(Instant::now).elapsed() > WAIT_LP {
            self.grading = None;
            return;
        }
        let interval = Duration::from_secs(LP_BACKOFF_SECS[g.attempts.min(LP_BACKOFF_SECS.len() - 1)]);
        if g.checked.is_some_and(|t| t.elapsed() < interval) {
            return;
        }
        g.checked = Some(Instant::now());
        g.attempts += 1;
        let account = sh.lock().account.clone();
        if !valid_puuid(&account) {
            return;
        }
        let found = GRADES.iter().find_map(|path| {
            let v = api.get(path).ok()??;
            grades(&v, &account).into_iter().find(|(id, _)| *id == g.game)
        });
        let Some((id, grade)) = found else { return };
        keep(sh, &account, "grades", id, json!(grade));
        sh.log(format!("Note de la partie : {grade}"));
        self.grading = None;
    }

    /// Début de partie : on attendra sa note et, si elle est classée, on garde ton rang avant le résultat.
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
        if game > 0 && self.grading.as_ref().is_none_or(|g| g.game != game) {
            self.grading = Some(Grading { game, ended: None, checked: None, attempts: 0 });
            let (skin, account) = (std::mem::take(&mut self.skin), sh.lock().account.clone());
            if skin > 0 && valid_puuid(&account) {
                keep(sh, &account, "skins", game, json!(skin));
            }
        }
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

/// Lit les parties dans le client, sur son propre fil : une page de 200 parties prend jusqu'à 20 s.
pub fn spawn(sh: Arc<Shared>, lcu: Arc<Lcu>) {
    let _ = std::thread::Builder::new().stack_size(256 * 1024).spawn(move || {
        let mut keeper = Keeper::default();
        loop {
            let seen = sh.lock().state_rev;
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| keeper.step(&*lcu, &sh)));
            // Rien à faire avant la prochaine lecture prévue, sauf si l'état change (compte, phase…).
            sh.wait_change(seen, keeper.rest());
        }
    });
}

/// Garde les parties du compte connecté (à la connexion et après chaque partie), remonte peu à peu
/// dans ses anciennes parties, et relit les autres comptes quand on les regarde.
#[derive(Default)]
struct Keeper {
    account: String,
    /// Prochaine lecture des parties récentes, et essais ratés.
    due: Option<Instant>,
    tries: u32,
    in_game: bool,
    /// Partie qui vient de finir, pas encore reçue, et essais faits.
    fresh: Option<(i64, u32)>,
    /// Partie la plus récente avant celle qui vient de finir : on relit jusqu'à en voir une autre.
    before: Option<i64>,
    /// Pour chaque compte, quand demander sa prochaine page d'anciennes parties.
    page_at: std::collections::HashMap<String, Instant>,
    /// Sélection ou partie en cours : rien à lire avant qu'elle finisse.
    blocked: bool,
    /// Autres comptes déjà relus.
    others: std::collections::HashMap<String, Instant>,
}

impl Keeper {
    /// Temps avant la prochaine lecture prévue.
    fn rest(&self) -> Duration {
        if !self.blocked && ASKED.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
            return Duration::from_secs(1);
        }
        if self.fresh.is_some() && !self.blocked {
            return Duration::from_secs(1);
        }
        let next = self.due.iter().chain(self.page_at.values()).min().filter(|_| !self.blocked);
        next.map_or(Duration::from_secs(3600), |t| t.saturating_duration_since(Instant::now())).max(Duration::from_secs(1))
    }

    fn step(&mut self, api: &dyn Api, sh: &Shared) {
        let (connected, account, name, phase) = {
            let s = sh.lock();
            (s.connected, s.account.clone(), s.summoner.clone(), s.phase.clone())
        };
        if !connected || !valid_puuid(&account) {
            *self = Keeper::default();
            *ASKED.lock().unwrap_or_else(|e| e.into_inner()) = None;
            return;
        }
        self.blocked = matches!(phase.as_str(), "GameStart" | "InProgress" | "Reconnect" | "ReadyCheck" | "ChampSelect");
        let dir = dir(sh);
        // Jamais de grosse lecture pendant une sélection ou une partie.
        match phase.as_str() {
            "GameStart" | "InProgress" | "Reconnect" => {
                if !std::mem::replace(&mut self.in_game, true) {
                    self.before = latest(&dir, &account);
                }
                return;
            }
            "ReadyCheck" | "ChampSelect" => return,
            _ => {}
        }
        let now = Instant::now();
        if account != self.account {
            // Le compte apparaît tout de suite dans la page, ses parties arrivent ensuite.
            with_account(&dir, &account, |acc| {
                acc["name"] = json!(name);
                acc["seen"] = json!(now_ms());
            });
            changed(sh);
            *self = Keeper { account: account.clone(), due: Some(now), ..Keeper::default() };
            if let Some(league) = crate::lcu::league_dir() {
                read_skins(sh, &league, usize::MAX);
            }
        }
        // Un compte pas encore regardé passe dès le prochain tour (`rest` s'en sert pour dormir).
        for a in known(&dir) {
            self.page_at.entry(a.puuid).or_insert(now);
        }
        if std::mem::take(&mut self.in_game) {
            (self.due, self.tries) = (Some(now + SETTLE), 0);
            self.fresh = game_id(api).map(|id| (id, 0));
            // Partie relancée ou reprise après un plantage : elle a plusieurs journaux.
            if let Some(league) = crate::lcu::league_dir() {
                read_skins(sh, &league, 5);
            }
        }
        if let Some((id, tries)) = self.fresh {
            let done = one(api, sh, &account, id);
            self.fresh = (!done && tries + 1 < FRESH_TRIES).then_some((id, tries + 1));
            if done {
                return;
            }
        }
        if self.due.is_some_and(|t| now >= t) {
            let read = pull(api, sh, &account, false) == Ok(true);
            let missing = self.before.is_some() && latest(&dir, &account) == self.before;
            self.tries += 1;
            if (read && !missing) || self.tries >= 8 {
                (self.due, self.before) = (None, None);
            } else {
                // De plus en plus espacé : le client garde sa première réponse 5 minutes.
                self.due = Some(Instant::now() + SETTLE * self.tries);
            }
            self.page_at.insert(account, Instant::now() + if read { CLIENT_CACHE } else { PAGE_RETRY });
            return;
        }
        let asked = ASKED.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(p) = asked.filter(|p| *p != account && self.others.get(p).is_none_or(|t| t.elapsed() > OTHER_EVERY)) {
            let read = pull(api, sh, &p, false) == Ok(true);
            self.others.insert(p.clone(), Instant::now());
            self.page_at.insert(p, Instant::now() + if read { CLIENT_CACHE } else { PAGE_RETRY });
            return;
        }
        // Le compte connecté d'abord, puis les autres : chacun attend de son côté.
        let ready = std::iter::once(account)
            .chain(known(&dir).into_iter().map(|a| a.puuid))
            .find(|p| self.page_at.get(p).is_none_or(|t| now >= *t));
        if let Some(p) = ready {
            let wait = if next_page(&dir, &p) < 0 {
                // Tout est lu : on ne rouvre pas son fichier chaque seconde pour rien.
                Duration::from_secs(3600)
            } else if pull(api, sh, &p, true) == Ok(false) {
                PAGE_RETRY
            } else {
                CLIENT_CACHE
            };
            self.page_at.insert(p, Instant::now() + wait);
        }
    }
}

/// Prévient la page que l'historique a changé.
fn changed(sh: &Shared) {
    VERSION.fetch_add(1, Ordering::Relaxed);
    sh.wake();
}

/// Première partie de la prochaine page à lire : 0 rien n'a encore été lu, -1 tout est gardé.
///
/// Les parties gardées avant la 1.1.0 n'ont pas leurs objets : on les relit une fois.
fn next_page(dir: &Path, puuid: &str) -> i64 {
    let _lock = FILES.lock().unwrap_or_else(|e| e.into_inner());
    let acc = read(&file(dir, puuid));
    if acc["items"] != true { 0 } else { acc["next"].as_i64().unwrap_or(0) }
}

/// Les six objets d'un joueur (0 : case vide).
fn items(stats: &Value) -> Vec<i64> {
    (0..6).map(|i| stats[format!("item{i}")].as_i64().unwrap_or(0)).collect()
}

/// Lit dans le client une page de parties (`older` : la suivante, sinon les plus récentes) et le rang
/// d'un compte, et les garde. Vrai si le client a bien rendu la page demandée.
fn pull(api: &dyn Api, sh: &Shared, puuid: &str, older: bool) -> Result<bool, ApiError> {
    let dir = dir(sh);
    let next = next_page(&dir, puuid);
    let (from, count) = if older || next == 0 { (next.max(0), PAGE) } else { (0, 20) };
    let path = format!("/lol-match-history/v1/products/lol/{puuid}/matches?begIndex={from}&endIndex={}", from + count - 1);
    let list = api.get_patient(&path)?.ok_or(ApiError::Http(404))?;
    let raw = list["games"]["games"].as_array().ok_or(ApiError::Http(0))?;
    // Le client redonne parfois sa réponse d'avant, pour d'autres parties que celles demandées.
    let asked = list["games"]["gameIndexBegin"] == from
        && (count != PAGE || list["games"]["gameIndexEnd"] == from + count - 1);
    if older && !asked {
        return Ok(false);
    }

    let queues = cached_queues(sh, api);
    let games: Vec<Value> = raw.iter().filter_map(|g| game(g, &queues)).collect();
    let connected = sh.lock().account == puuid;
    let stats = api.get(&format!("/lol-ranked/v1/ranked-stats/{puuid}")).ok().flatten();
    let name = if connected {
        None
    } else {
        let who = api.get(&format!("/lol-summoner/v2/summoners/puuid/{puuid}")).ok().flatten().unwrap_or_default();
        who["gameName"].as_str().filter(|n| !n.is_empty()).map(String::from)
    };
    with_account(&dir, puuid, |acc| {
        if let Some(name) = name {
            acc["name"] = json!(name);
        }
        if let Some(stats) = &stats {
            let rank = |q: &str, key: &str| {
                let v = &stats["queueMap"][q];
                let r = Rank::from(v);
                if r.tier.is_empty() {
                    return Value::Null;
                }
                let (mut j, old) = (r.to_json(), &acc["ranks"][key]);
                let wins = v["wins"].as_i64().unwrap_or(0);
                let mut losses = v["losses"].as_i64().unwrap_or(0);
                // Le client cache les défaites (0) d'un compte non connecté : celles qu'on avait
                // restent justes tant que rien n'a été joué.
                if !connected && old["wins"] == wins && old["lp"] == r.lp {
                    losses = losses.max(old["losses"].as_i64().unwrap_or(0));
                }
                j["wins"] = json!(wins);
                j["losses"] = json!(losses);
                j
            };
            let ranks = json!({ "solo": rank("RANKED_SOLO_5x5", "solo"), "flex": rank("RANKED_FLEX_SR", "flex") });
            acc["ranks"] = ranks;
        }
        let old = acc["games"].as_array().cloned().unwrap_or_default();
        if count == PAGE && asked {
            let done = (raw.len() as i64) < PAGE || (from + PAGE) as usize >= KEEP;
            acc["next"] = json!(if done { -1 } else { from + PAGE });
            acc["items"] = json!(true);
        } else if count != PAGE && asked && !games.is_empty() && !games.iter().any(|g| old.iter().any(|o| o["id"] == g["id"])) {
            // Plus de 20 parties jouées sans AFK Pick : on reprend tout depuis le début.
            acc["next"] = json!(0);
        }
        acc["games"] = Value::Array(merge(old, games));
    });
    changed(sh);
    crate::mem::soil();
    Ok(asked)
}

/// Partie en cours, ou qui vient de finir, d'après le client.
pub fn game_id(api: &dyn Api) -> Option<i64> {
    let session = api.get("/lol-gameflow/v1/session").ok()??;
    session["gameData"]["gameId"].as_i64().filter(|id| *id > 0)
}

/// Ajoute une seule partie à l'historique d'un compte. Faux si le client ne l'a pas encore.
fn one(api: &dyn Api, sh: &Shared, puuid: &str, id: i64) -> bool {
    let Some(mut g) = api.get(&format!("/lol-match-history/v1/games/{id}")).ok().flatten() else { return false };
    // Demandée seule, elle contient tous les joueurs : on ne garde que celui du compte.
    let who = |i: &&Value| i["player"]["puuid"] == puuid;
    let Some(n) = g["participantIdentities"].as_array().and_then(|l| l.iter().find(who)).map(|i| i["participantId"].clone()) else {
        return false;
    };
    if let Some(l) = g["participants"].as_array_mut() {
        l.retain(|p| p["participantId"] == n);
    }
    let Some(new) = game(&g, &cached_queues(sh, api)) else { return false };
    let saved = with_account(&dir(sh), puuid, |acc| {
        let old = acc["games"].as_array().cloned().unwrap_or_default();
        acc["games"] = Value::Array(merge(old, vec![new]));
    });
    if saved {
        changed(sh);
    }
    saved
}

/// L'historique à afficher, gardé sur le PC : celui du compte demandé, sinon du compte connecté,
/// sinon du dernier compte vu.
pub fn get(sh: &Shared, wanted: Option<&str>) -> Value {
    let dir = dir(sh);
    let (connected, current) = {
        let s = sh.lock();
        (s.connected, s.account.clone())
    };
    let list = known(&dir);
    let find = |p: &str| list.iter().find(|a| a.puuid == p).map(|a| a.puuid.clone());
    let puuid = wanted
        .and_then(find)
        .or_else(|| if connected { find(&current) } else { None })
        .or_else(|| list.first().map(|a| a.puuid.clone()));
    if connected && puuid.as_ref().is_some_and(|p| *p != current) {
        *ASKED.lock().unwrap_or_else(|e| e.into_inner()) = puuid.clone();
        sh.wake();
    }
    let accounts: Vec<Value> = list
        .iter()
        .map(|a| {
            json!({ "puuid": a.puuid, "name": a.name, "rank": a.rank })
        })
        .collect();
    let Some(puuid) = puuid else {
        return json!({ "live": false, "account": null, "accounts": [], "ranks": {}, "games": [] });
    };
    let mut acc = {
        let _lock = FILES.lock().unwrap_or_else(|e| e.into_inner());
        read(&file(&dir, &puuid))
    };
    // Jusqu'à 3000 parties : on les déplace au lieu de les copier.
    let list = match acc.get_mut("games").map(Value::take) {
        Some(Value::Array(list)) => list,
        _ => Vec::new(),
    };
    let lp = &acc["lp"];
    let games: Vec<Value> = list
        .into_iter()
        .map(|mut g| {
            let id = g["id"].as_i64().unwrap_or(0).to_string();
            if let Some(change) = lp.get(&id) {
                g["lp"] = change.clone();
            }
            if let Some(grade) = acc["grades"].get(&id) {
                g["grade"] = grade.clone();
            }
            if let Some(skin) = acc["skins"].get(&id) {
                // Le journal du jeu ne donne que le numéro du skin chez ce champion.
                let n = skin.as_i64().unwrap_or(0);
                g["skin"] = json!(if n < 1000 { g["champ"].as_i64().unwrap_or(0) * 1000 + n } else { n });
            }
            g
        })
        .collect();
    let mut out = json!({
        "live": connected && puuid == current,
        // Première lecture en cours : la page le dit au lieu d'afficher une liste vide.
        "loading": connected && acc["next"].as_i64().unwrap_or(0) == 0,
        "account": { "puuid": puuid, "name": acc["name"] },
        "accounts": accounts,
        "ranks": acc["ranks"],
    });
    // Ajouté à part : `json!` recopierait toute la liste.
    out["games"] = Value::Array(games);
    out
}

/// Les dernières parties d'un autre joueur, lues dans le client et jamais gardées sur le PC. Vingt suffisent :
/// elles arrivent en 2 s (200 en prennent 17), et le client redonne ensuite cette même réponse pendant 5 minutes.
/// Un de tes comptes est déjà sur le PC : il s'affiche tel quel.
pub fn visit(sh: &Shared, api: Option<&dyn Api>, puuid: &str) -> Option<Value> {
    if !visible(puuid) {
        return None;
    }
    if known(&dir(sh)).iter().any(|a| a.puuid == puuid) {
        return Some(get(sh, Some(puuid)));
    }
    let api = api?;
    let path = format!("/lol-match-history/v1/products/lol/{puuid}/matches?begIndex=0&endIndex=19");
    let list = api.get_patient(&path).ok()??;
    let queues = cached_queues(sh, api);
    let all = list["games"]["games"].as_array()?;
    let games: Vec<Value> = all.iter().filter_map(|g| game(g, &queues)).collect();
    let stats = api.get(&format!("/lol-ranked/v1/ranked-stats/{puuid}")).ok().flatten().unwrap_or_default();
    let who = api.get(&format!("/lol-summoner/v2/summoners/puuid/{puuid}")).ok().flatten().unwrap_or_default();
    let rank = |queue: &str| {
        let r = Rank::from(&stats["queueMap"][queue]);
        if r.tier.is_empty() { Value::Null } else { r.to_json() }
    };
    Some(json!({
        "live": false,
        // Il a sans doute d'autres parties : son jour le plus ancien peut être coupé, la page n'en fait pas d'image.
        "loading": all.len() >= 20,
        "account": { "puuid": puuid, "name": who["gameName"].as_str().unwrap_or("") },
        "accounts": [],
        "ranks": { "solo": rank("RANKED_SOLO_5x5"), "flex": rank("RANKED_FLEX_SR") },
        "games": games,
    }))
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

/// Dernière partie gardée d'un compte.
fn latest(dir: &Path, puuid: &str) -> Option<i64> {
    let _lock = FILES.lock().unwrap_or_else(|e| e.into_inner());
    read(&file(dir, puuid))["games"].as_array()?.first()?["id"].as_i64()
}

/// Les joueurs d'une partie, vus depuis un compte. Le client répond vite pour la partie, mais met
/// jusqu'à une seconde pour les dix rangs : la page demande d'abord sans (`ranks` faux), puis avec.
/// La partie est gardée sur le PC pour la revoir League fermé.
pub fn detail(sh: &Shared, api: Option<&(dyn Api + Sync)>, id: i64, wanted: Option<&str>, ranks: bool) -> Option<Value> {
    let account = wanted.filter(|p| valid_puuid(p)).map(String::from).unwrap_or_else(|| sh.lock().account.clone());
    let dir = dir(sh).join("games");
    let path = dir.join(format!("{id}.json"));
    let saved = read(&path);
    // Gardée avant la 1.1.0, sans les objets : relue si League est là, montrée telle quelle sinon.
    let old = saved["players"].is_array();
    if old && (api.is_none() || saved["players"][0]["items"].is_array()) {
        return Some(seen_by(saved, &account));
    }
    let api = api?;
    let Some(g) = api.get(&format!("/lol-match-history/v1/games/{id}")).ok().flatten() else {
        return old.then(|| seen_by(saved, &account));
    };
    let mut players = players(&g)?;
    if ranks {
        let queue = ranked_queue(g["queueId"].as_i64().unwrap_or(0)).unwrap_or("RANKED_SOLO_5x5");
        std::thread::scope(|s| {
            for p in &mut players {
                s.spawn(move || {
                    if let Some(rank) = player_rank(api, p["puuid"].as_str().unwrap_or(""), queue) {
                        p["rank"] = rank;
                    }
                });
            }
        });
    }
    let game = json!({ "players": players });
    {
        let _ = std::fs::create_dir_all(&dir);
        let _lock = FILES.lock().unwrap_or_else(|e| e.into_inner());
        let _ = write_compact(&path, &game);
    }
    Some(seen_by(game, &account))
}

/// Rang actuel d'un joueur (le client ne garde pas celui du jour de la partie). `{}` : non classé ;
/// rien : le client n'a pas répondu.
fn player_rank(api: &dyn Api, puuid: &str, queue: &str) -> Option<Value> {
    if !visible(puuid) {
        return Some(json!({}));
    }
    let stats = api.get(&format!("/lol-ranked/v1/ranked-stats/{puuid}")).ok()?.unwrap_or_default();
    let rank = Rank::from(&stats["queueMap"][queue]);
    Some(if rank.tier.is_empty() { json!({}) } else { rank.to_json() })
}

/// Joueurs d'une partie du client, réduits à ce qu'on affiche.
fn players(g: &Value) -> Option<Vec<Value>> {
    let ids = g["participantIdentities"].as_array()?;
    let list: Vec<Value> = g["participants"]
        .as_array()?
        .iter()
        .map(|p| {
            let who = ids.iter().find(|i| i["participantId"] == p["participantId"]).map_or(&Value::Null, |i| &i["player"]);
            let s = &p["stats"];
            let n = |k: &str| s[k].as_i64().unwrap_or(0);
            let text = |k: &str| who[k].as_str().unwrap_or("");
            let name = if text("gameName").is_empty() { text("summonerName") } else { text("gameName") };
            // Arena : plusieurs petites équipes au lieu de deux.
            let team = if n("playerSubteamId") > 0 { n("playerSubteamId") } else { p["teamId"].as_i64().unwrap_or(0) };
            json!({
                "puuid": text("puuid"), "name": name, "tag": text("tagLine"), "team": team,
                "champ": p["championId"].as_i64().unwrap_or(0),
                "k": n("kills"), "d": n("deaths"), "a": n("assists"),
                "cs": n("totalMinionsKilled") + n("neutralMinionsKilled"),
                "dmg": n("totalDamageDealtToChampions"),
                "level": n("champLevel"), "items": items(s),
                "rank": null,
            })
        })
        .collect();
    (!list.is_empty()).then_some(list)
}

/// Marque le joueur du compte et ses alliés (deux de tes comptes peuvent être dans la même partie).
fn seen_by(mut game: Value, account: &str) -> Value {
    let Some(list) = game["players"].as_array_mut() else { return game };
    let team = list.iter().find(|p| p["puuid"] == account).or(list.first()).map(|p| p["team"].clone());
    for p in list {
        p["me"] = json!(p["puuid"] == account);
        p["ally"] = json!(Some(&p["team"]) == team.as_ref());
    }
    game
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
        "items": items(s),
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

/// Comptes connus sur ce PC, le dernier connecté d'abord.
fn known(dir: &Path) -> Vec<Account> {
    let mut cache = ACCOUNTS.lock().unwrap_or_else(|e| e.into_inner());
    cache
        .get_or_insert_with(|| {
            let _lock = FILES.lock().unwrap_or_else(|e| e.into_inner());
            let mut seen_ids = std::collections::HashSet::new();
            let mut l: Vec<Account> = std::fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    let puuid = name
                        .strip_suffix(".lzms")
                        .or_else(|| name.strip_suffix(".json"))
                        .filter(|p| valid_puuid(p))?;
                    if !seen_ids.insert(puuid.to_string()) {
                        return None;
                    }
                    Some(Account::from(puuid, &read(&file(dir, puuid))))
                })
                .collect();
            l.sort_by_key(|a| std::cmp::Reverse(a.seen));
            l
        })
        .clone()
}

/// Ce qu'on garde par partie (`lp`, `grades`, `skins`), rangé par numéro de partie.
fn map<'a>(acc: &'a mut Value, key: &str) -> &'a mut Map<String, Value> {
    if !acc[key].is_object() {
        acc[key] = json!({});
    }
    acc[key].as_object_mut().expect("objet créé juste au-dessus")
}

/// Lit, change puis réécrit le fichier d'un compte. Renvoie false si l'écriture a échoué.
fn with_account(dir: &Path, puuid: &str, change: impl FnOnce(&mut Value)) -> bool {
    let (ok, account) = {
        let _lock = FILES.lock().unwrap_or_else(|e| e.into_inner());
        let path = file(dir, puuid);
        let mut acc = read(&path);
        if !acc.is_object() {
            acc = json!({});
        }
        change(&mut acc);
        let _ = std::fs::create_dir_all(dir);
        let ok = write_compact(&path, &acc);
        (ok, Account::from(puuid, &acc))
    };
    if ok
        && let Some(list) = ACCOUNTS.lock().unwrap_or_else(|e| e.into_inner()).as_mut()
    {
        list.retain(|a| a.puuid != puuid);
        list.push(account);
        list.sort_by_key(|a| std::cmp::Reverse(a.seen));
    }
    ok
}

/// Au-delà, `read` ne relirait pas le fichier compressé : on garde le JSON.
const LZMS_MAX: usize = 16 * 1024 * 1024;

/// Écrit en LZMS (4–10× plus léger sur disque via cabinet.dll), avec repli JSON si indisponible.
fn write_compact(json_path: &Path, val: &Value) -> bool {
    let Ok(raw) = serde_json::to_vec(val) else { return false };
    let lzms_path = json_path.with_extension("lzms");
    if raw.len() <= LZMS_MAX
        && let Some(packed) = crate::mem::compress_lzms(&raw)
        && packed.len() < raw.len()
    {
        let tmp = lzms_path.with_extension("lzms.tmp");
        if std::fs::write(&tmp, &packed).is_ok() && std::fs::rename(&tmp, &lzms_path).is_ok() {
            let _ = std::fs::remove_file(json_path);
            return true;
        }
        let _ = std::fs::remove_file(&tmp);
    }
    let tmp = json_path.with_extension("json.tmp");
    if std::fs::write(&tmp, raw).is_err() || std::fs::rename(&tmp, json_path).is_err() {
        return false;
    }
    // Le fichier compressé est lu en premier : une version d'avant cacherait celle qu'on vient d'écrire.
    std::fs::remove_file(&lzms_path).is_ok() || !lzms_path.exists()
}

fn read(path: &Path) -> Value {
    let lzms = path.with_extension("lzms");
    if let Ok(packed) = std::fs::read(&lzms)
        && let Some(raw) = crate::mem::decompress_lzms(&packed, LZMS_MAX)
        && let Ok(v) = serde_json::from_slice(&raw)
    {
        return v;
    }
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

/// Un vrai joueur : ni un bot, ni quelqu'un que Riot cache.
pub fn visible(puuid: &str) -> bool {
    valid_puuid(puuid) && !puuid.bytes().all(|c| c == b'0' || c == b'-')
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn la_derniere_version_ecrite_est_celle_relue() {
        let dir = std::env::temp_dir().join(format!("afk-pick-lzms-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.json");
        // Assez long pour être compressé, puis trop court : le repli JSON ne reste pas caché derrière l'ancien.
        let long = json!({ "v": "abc".repeat(500) });
        assert!(write_compact(&path, &long));
        assert!(path.with_extension("lzms").exists() && !path.exists());
        assert_eq!(read(&path), long);
        assert!(write_compact(&path, &json!({ "v": 2 })));
        assert_eq!(read(&path), json!({ "v": 2 }));
        let _ = std::fs::remove_dir_all(&dir);
    }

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

    /// Client League avec une partie à deux joueurs et un bot ; `ranked` faux : les rangs ne répondent pas.
    struct Fake {
        ranked: bool,
    }

    const ME: &str = "8be8f8d9-1917-56f6-ab98-e4282c7a89dd";
    const FOE: &str = "0a1b2c3d-4e5f-5a6b-8c7d-9e0f1a2b3c4d";

    impl Api for Fake {
        fn call(&self, _: &str, path: &str, _: Option<&Value>) -> Result<Option<Value>, ApiError> {
            let player = |id: i64, team: i64, champ: i64| json!({ "participantId": id, "teamId": team, "championId": champ,
                "stats": { "kills": id, "deaths": 2, "assists": 3, "totalMinionsKilled": 100, "neutralMinionsKilled": 20,
                    "totalDamageDealtToChampions": 28576 } });
            Ok(match path {
                "/lol-match-history/v1/games/7" => Some(json!({ "gameId": 7, "queueId": 440,
                    "participants": [player(1, 100, 875), player(2, 200, 59), player(3, 200, 122)],
                    "participantIdentities": [
                        { "participantId": 2, "player": { "puuid": ME, "gameName": "Moi", "tagLine": "EUW" } },
                        { "participantId": 1, "player": { "puuid": FOE, "gameName": "Lui", "tagLine": "1234" } },
                        { "participantId": 3, "player": { "puuid": "", "gameName": "", "summonerName": "" } }] })),
                p if p.starts_with("/lol-ranked/") && !self.ranked => return Err(ApiError::Http(500)),
                p if p.ends_with(ME) => Some(json!({ "queueMap": {
                    "RANKED_SOLO_5x5": { "tier": "GOLD", "division": "I", "leaguePoints": 1 },
                    "RANKED_FLEX_SR": { "tier": "BRONZE", "division": "II", "leaguePoints": 12 } } })),
                _ => None,
            })
        }
    }

    #[test]
    fn joueurs_d_une_partie_puis_gardes_league_ferme() {
        let root = std::env::temp_dir().join(format!("afk-pick-detail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let sh = Shared::new(root.join("config.json"));
        let saved = root.join("history").join("games").join("7.json");
        let remove_saved = || {
            let _ = std::fs::remove_file(&saved);
            let _ = std::fs::remove_file(saved.with_extension("lzms"));
        };

        // La page ne demande plus les rangs : la partie est quand même gardée, et relue League fermé.
        let first = detail(&sh, Some(&Fake { ranked: true }), 7, Some(ME), false).unwrap();
        assert!(first["players"][1]["rank"].is_null());
        assert_eq!(detail(&sh, None, 7, Some(ME), false).unwrap()["players"][1]["me"], true);
        remove_saved();
        assert!(detail(&sh, Some(&Fake { ranked: false }), 7, Some(ME), true).unwrap()["players"][1]["rank"].is_null());
        remove_saved();

        detail(&sh, Some(&Fake { ranked: true }), 7, Some(ME), true).unwrap();
        // League fermé : relue sur le PC. Partie flex : c'est le rang flex.
        let g = detail(&sh, None, 7, Some(ME), true).unwrap();
        let p = g["players"].as_array().unwrap();
        assert_eq!((&p[0]["name"], &p[0]["ally"], &p[0]["rank"]), (&json!("Lui"), &json!(false), &json!({})));
        assert_eq!((&p[1]["name"], &p[1]["me"], &p[1]["cs"]), (&json!("Moi"), &json!(true), &json!(120)));
        assert_eq!(p[1]["rank"], json!({ "tier": "BRONZE", "division": "II", "lp": 12 }));
        assert_eq!((&p[2]["ally"], &p[2]["rank"]), (&json!(true), &json!({})));
        // Vue depuis l'autre compte, les équipes s'inversent.
        assert_eq!(detail(&sh, None, 7, Some(FOE), true).unwrap()["players"][0]["me"], true);
        assert!(detail(&sh, None, 8, Some(ME), true).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn partie_finie_ajoutee_seule_tout_de_suite() {
        let root = std::env::temp_dir().join(format!("afk-pick-seule-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let sh = Shared::new(root.join("config.json"));
        with_account(&dir(&sh), ME, |acc| acc["games"] = json!([{ "id": 6, "at": -1 }]));
        // Pas encore dans le client.
        assert!(!one(&Fake { ranked: true }, &sh, ME, 8));
        assert!(one(&Fake { ranked: true }, &sh, ME, 7));
        let games = read(&file(&dir(&sh), ME))["games"].clone();
        // Mon champion et mes chiffres, pas ceux du premier joueur de la partie.
        assert_eq!((&games[0]["id"], &games[1]["id"]), (&json!(7), &json!(6)));
        assert_eq!((&games[0]["champ"], &games[0]["k"]), (&json!(59), &json!(2)));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Client qui a `total` parties (la plus récente a le plus grand numéro) et garde en mémoire sa
    /// première réponse, comme le vrai.
    struct Pages {
        total: std::cell::Cell<i64>,
        cache: std::cell::RefCell<Option<Value>>,
    }

    impl Api for Pages {
        fn call(&self, _: &str, path: &str, _: Option<&Value>) -> Result<Option<Value>, ApiError> {
            let Some((_, q)) = path.split_once("matches?begIndex=") else {
                return Ok(None);
            };
            let (beg, end) = q.split_once("&endIndex=").unwrap();
            let (beg, end): (i64, i64) = (beg.parse().unwrap(), end.parse().unwrap());
            let total = self.total.get();
            let reply = self.cache.borrow_mut().get_or_insert_with(|| {
                let games: Vec<Value> = (beg..=end)
                    .filter(|i| *i < total)
                    .map(|i| json!({ "gameId": total - i, "gameCreation": total - i, "participants": [{ "championId": 1 }] }))
                    .collect();
                json!({ "games": { "gameIndexBegin": beg, "gameIndexEnd": end, "games": games } })
            }).clone();
            Ok(Some(reply))
        }
    }

    #[test]
    fn toutes_les_parties_page_par_page() {
        let root = std::env::temp_dir().join(format!("afk-pick-pages-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let sh = Shared::new(root.join("config.json"));
        sh.lock().account = ME.into();
        let api = Pages { total: 230.into(), cache: None.into() };
        let count = || read(&file(&dir(&sh), ME))["games"].as_array().map_or(0, Vec::len);
        let next = || next_page(&dir(&sh), ME);
        let forget = || *api.cache.borrow_mut() = None;

        assert_eq!((pull(&api, &sh, ME, false), count(), next()), (Ok(true), 200, 200));
        // Le client redonne sa réponse d'avant : la page suivante reste à lire.
        assert_eq!((pull(&api, &sh, ME, true), count(), next()), (Ok(false), 200, 200));
        // Même chose avec une vieille page quand on demande les plus récentes : rien à relire pour autant.
        forget();
        api.get_patient(&format!("/lol-match-history/v1/products/lol/{ME}/matches?begIndex=200&endIndex=399")).unwrap();
        assert_eq!((pull(&api, &sh, ME, false), count(), next()), (Ok(false), 230, 200));
        forget();
        assert_eq!((pull(&api, &sh, ME, true), count(), next()), (Ok(true), 230, -1));
        // Une partie de plus : seulement les plus récentes.
        forget();
        api.total.set(231);
        assert_eq!((pull(&api, &sh, ME, false), count(), next()), (Ok(true), 231, -1));
        // 50 parties jouées sans AFK Pick : il y a un trou, on relit tout.
        forget();
        api.total.set(281);
        assert_eq!((pull(&api, &sh, ME, false), next()), (Ok(true), 0));
        forget();
        assert_eq!((pull(&api, &sh, ME, true), count(), next()), (Ok(true), 281, 200));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parties_d_un_autre_joueur_sans_rien_garder() {
        const OTHER: &str = "1f2e3d4c-5b6a-5978-8a9b-0c1d2e3f4a5b";
        const MINE: &str = "un-autre-de-mes-comptes";
        let root = std::env::temp_dir().join(format!("afk-pick-visite-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let sh = Shared::new(root.join("config.json"));
        let api = Pages { total: 230.into(), cache: None.into() };
        let v = visit(&sh, Some(&api), OTHER).unwrap();
        assert_eq!((v["games"].as_array().unwrap().len(), &v["games"][0]["id"]), (20, &json!(230)));
        assert_eq!(v["loading"], json!(true), "le jour le plus ancien peut être coupé");
        assert_eq!((&v["account"]["puuid"], &v["ranks"]["solo"]), (&json!(OTHER), &json!(null)));
        assert!(!file(&dir(&sh), OTHER).exists());
        assert!(!known(&dir(&sh)).iter().any(|a| a.puuid == OTHER));
        // League fermé, bot ou joueur caché : rien. Un de mes comptes : ce qui est gardé.
        assert!(visit(&sh, None, OTHER).is_none());
        assert!(visit(&sh, Some(&api), "00000000-0000-0000-0000-000000000000").is_none());
        assert!(visit(&sh, Some(&api), "../../config").is_none());
        with_account(&dir(&sh), MINE, |acc| acc["games"] = json!([{ "id": 5 }]));
        assert_eq!(visit(&sh, None, MINE).unwrap()["games"], json!([{ "id": 5 }]));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Client dont l'écran de fin répond `reply` ; il garde la note de la partie 7, jouée sans AFK Pick.
    struct End {
        reply: std::cell::RefCell<Option<Value>>,
    }

    impl Api for End {
        fn call(&self, _: &str, path: &str, _: Option<&Value>) -> Result<Option<Value>, ApiError> {
            Ok(match path {
                p if p == GRADES[0] => self.reply.borrow().clone(),
                p if p == GRADES[1] => Some(json!({ "gameId": 7, "puuid": ME, "playerGrade": "A-",
                    "memberGrades": [{ "puuid": FOE, "grade": "S" }] })),
                _ => None,
            })
        }
    }

    #[test]
    fn note_gardee_a_la_fin_de_la_partie() {
        let root = std::env::temp_dir().join(format!("afk-pick-note-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let sh = Shared::new(root.join("config.json"));
        sh.lock().account = ME.into();
        let api = End { reply: None.into() };
        let mut t = Tracker::default();
        let saved = || read(&file(&dir(&sh), ME))["grades"].clone();
        // À la connexion, la note de la dernière partie est rattrapée.
        t.tick(&api, &sh, "Lobby", None);
        assert_eq!(saved(), json!({ "7": "A-" }));
        // Partie normale : pas de LP, mais une note.
        let session = json!({ "gameData": { "gameId": 8, "queue": { "id": 400 } } });
        t.skin = 32012;
        t.tick(&api, &sh, "InProgress", Some(&session));
        assert!(!t.waiting());
        assert_eq!((t.skin, &read(&file(&dir(&sh), ME))["skins"]), (0, &json!({ "8": 32012 })));
        let mut end = |reply: Value| {
            *api.reply.borrow_mut() = Some(reply);
            t.grading.as_mut().unwrap().checked = None;
            t.tick(&api, &sh, "EndOfGame", None);
            t.waiting()
        };
        assert!(end(json!(null)));
        assert!(end(json!({ "gameId": 7, "puuid": ME, "grade": "A" })));
        assert!(end(json!({ "gameId": 8, "puuid": ME, "grade": "" })));
        assert!(end(json!({ "gameId": 8, "puuid": FOE, "grade": "D" })));
        assert_eq!(saved(), json!({ "7": "A-" }));
        assert!(!end(json!([{ "gameId": 8, "puuid": ME, "playerGrade": "S+" }])));
        assert_eq!(saved(), json!({ "7": "A-", "8": "S+" }));

        with_account(&dir(&sh), ME, |acc| acc["games"] = json!([{ "id": 8 }, { "id": 7 }, { "id": 6 }]));
        let h = get(&sh, Some(ME));
        assert!(h["games"][2]["grade"].is_null() && h["games"][1]["skin"].is_null());
        assert_eq!(h["games"][0]["skin"], 32012);
        assert_eq!((&h["games"][0]["grade"], &h["games"][1]["grade"]), (&json!("S+"), &json!("A-")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn skins_retrouves_dans_les_journaux_du_jeu() {
        let root = std::env::temp_dir().join(format!("afk-pick-skins-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let log = |name: &str, game: i64, who: &str, skin: &str| {
            let dir = root.join("Logs").join("GameLogs").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            let text = format!(
                "000001.688| ALWAYS| GameStartData::GameID={game}\r\n\
                 000001.859| ALWAYS|  ROST| CONNECTION READY | TeamOrder 0) 'A#1' - Champion(Mel) SkinID(9) PUUID({FOE}) ConnectionState(Disconnected)\r\n\
                 000001.859| ALWAYS|  ROST| CONNECTION READY | TeamChaos 1) 'M#0' **LOCAL** - Champion(Amumu) SkinID({skin}) TeamBuilderRole(JUNGLE) PUUID({who}) ConnectionState(Connected)\r\n"
            );
            std::fs::write(dir.join(format!("{name}_r3dlog.txt")), text).unwrap();
        };
        log("2026-12-20T10-00-00", 6, ME, "6");
        log("2026-12-21T10-00-00", 7, ME, "4");
        log("2026-12-22T10-00-00", 8, ME, "pas un numéro");
        log("2026-12-23T10-00-00", 9, "../../ailleurs", "3");
        let sh = Shared::new(root.join("config.json"));
        with_account(&dir(&sh), ME, |acc| {
            acc["games"] = json!([{ "id": 8, "champ": 32 }, { "id": 7, "champ": 32 }, { "id": 6, "champ": 32 }]);
            acc["skins"] = json!({ "7": 32012 });
        });
        let skins = || read(&file(&dir(&sh), ME))["skins"].clone();
        read_skins(&sh, &root, 2);
        assert_eq!(skins(), json!({ "7": 32012 }), "seulement les plus récents");
        read_skins(&sh, &root, usize::MAX);
        assert_eq!(skins(), json!({ "6": 6, "7": 32012 }), "ce qui était noté reste");
        let h = get(&sh, Some(ME));
        assert_eq!((&h["games"][1]["skin"], &h["games"][2]["skin"]), (&json!(32012), &json!(32006)));
        assert!(h["games"][0]["skin"].is_null());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn compte_sans_partie_garde_le_reste() {
        const NEW: &str = "compte-sans-aucune-partie";
        let root = std::env::temp_dir().join(format!("afk-pick-vide-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let sh = Shared::new(root.join("config.json"));
        (sh.lock().connected, sh.lock().account) = (true, NEW.into());
        let gold = json!({ "tier": "GOLD", "division": "II", "lp": 40 });
        let seen = |games: Option<Value>, next: Option<i64>| {
            with_account(&dir(&sh), NEW, |acc| {
                *acc = json!({ "name": "Neuf", "seen": 1, "ranks": { "solo": gold, "flex": null } });
                if let Some(g) = games {
                    acc["games"] = g;
                }
                if let Some(n) = next {
                    acc["next"] = json!(n);
                }
            });
            let mut h = get(&sh, Some(NEW));
            // Les autres tests ont leurs propres comptes dans la même liste.
            h["accounts"].as_array_mut().unwrap().retain(|a| a["puuid"] == NEW);
            h
        };
        let want = |loading: bool, games: Value| {
            json!({ "live": true, "loading": loading, "account": { "puuid": NEW, "name": "Neuf" },
                "accounts": [{ "puuid": NEW, "name": "Neuf", "rank": gold }],
                "ranks": { "solo": gold, "flex": null }, "games": games })
        };
        // Pas encore lu, puis lu sans aucune partie, puis liste absente ou abîmée.
        assert_eq!(seen(None, None), want(true, json!([])));
        assert_eq!(seen(Some(json!([])), Some(-1)), want(false, json!([])));
        assert_eq!(seen(Some(json!(null)), Some(-1)), want(false, json!([])));
        // Une première partie : ses LP suivent.
        with_account(&dir(&sh), NEW, |acc| {
            acc["games"] = json!([{ "id": 5 }]);
            acc["lp"] = json!({ "5": { "delta": 21 } });
        });
        assert_eq!(get(&sh, Some(NEW))["games"], json!([{ "id": 5, "lp": { "delta": 21 } }]));
        let _ = std::fs::remove_dir_all(&root);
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
