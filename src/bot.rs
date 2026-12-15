//! Le robot : accepte la partie, règle les rôles du salon, bannit et choisit le champion.

use crate::lcu::{Api, ApiError, Lcu};
use crate::state::{Config, Shared, role_name};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::{Duration, Instant};

const SESSION: &str = "/lol-champ-select/v1/session";

fn int(v: &Value, key: &str) -> i64 {
    v.get(key).and_then(Value::as_i64).unwrap_or(0)
}

fn flag(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn arr<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v.get(key).and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[])
}

fn ids(v: Option<Value>) -> HashSet<i64> {
    v.as_ref()
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default()
}

/// Action faite par ta case (une case absente ne compte jamais comme la tienne).
fn mine(a: &Value, cell: i64) -> bool {
    a["actorCellId"].as_i64() == Some(cell)
}

/// Toutes les actions de la sélection (elles sont rangées par groupes).
fn actions(s: &Value) -> impl Iterator<Item = &Value> {
    arr(s, "actions").iter().flat_map(|g| g.as_array().map(Vec::as_slice).unwrap_or(&[]))
}

/// Champions déjà bannis, des deux côtés.
fn banned(s: &Value) -> HashSet<i64> {
    let bans = s.get("bans").unwrap_or(&Value::Null);
    let mut out: HashSet<i64> = arr(bans, "myTeamBans")
        .iter()
        .chain(arr(bans, "theirTeamBans"))
        .filter_map(Value::as_i64)
        .collect();
    out.extend(actions(s).filter(|a| a["type"] == "ban" && flag(a, "completed")).map(|a| int(a, "championId")));
    out
}

/// Liste de champions à utiliser pour le rôle reçu.
fn pref_list(cfg: &Config, role: &str) -> Vec<i64> {
    let [r1, r2] = &cfg.roles;
    let both = || [cfg.list(r1), cfg.list(r2)].concat();
    if role == r1 || role == r2 {
        cfg.list(role).to_vec()
    } else if role.is_empty() || role == "NONE" {
        both() // partie sans rôle (normale à l'aveugle…)
    } else if !cfg.list("FILL").is_empty() {
        cfg.list("FILL").to_vec()
    } else {
        both()
    }
}

#[derive(Default)]
pub struct Bot {
    last_phase: Option<String>,
    /// Rôles déjà réglés dans ce salon, pour ces réglages.
    lobby_done: Option<(String, String)>,
    /// Identifiant de la sélection en cours.
    cs_key: Option<String>,
    /// Champion que le robot a survolé lui-même.
    my_hover: i64,
    /// Tu as choisi un autre champion à la main.
    user_override: bool,
    locked: bool,
    accepted_at: Option<Instant>,
    /// Champion que le robot a mis en ban lui-même.
    my_ban: i64,
    ban_warned: bool,
    warned: bool,
    /// Champion que le client a refusé de survoler avant ton tour : on n'insiste pas.
    hover_refused: i64,
    /// Champions que le client a refusés au moment de verrouiller ou de bannir.
    refused: HashSet<i64>,
}

/// Boucle principale, ne s'arrête jamais.
pub fn run(lcu: &Lcu, sh: &Shared) -> ! {
    let mut bot = Bot::default();
    loop {
        let result = if lcu.is_connected() || lcu.connect() {
            // Une erreur imprévue ne doit jamais arrêter le robot : on la rattrape.
            catch_unwind(AssertUnwindSafe(|| bot.tick(lcu, sh))).unwrap_or(Ok(()))
        } else {
            Err(ApiError::Disconnected)
        };
        let wait = match result {
            Err(ApiError::Disconnected) => {
                let mut s = sh.lock();
                let was = s.connected;
                s.connected = false;
                s.phase.clear();
                s.summoner.clear();
                s.status = "League n'est pas lancé".into();
                drop(s);
                if was {
                    sh.log("Client League fermé");
                }
                lcu.disconnect();
                bot = Bot::default();
                3000
            }
            _ => match bot.last_phase.as_deref() {
                Some("Lobby" | "Matchmaking" | "ReadyCheck" | "ChampSelect") => 1000,
                _ => 2000,
            },
        };
        std::thread::sleep(Duration::from_millis(wait));
    }
}

impl Bot {
    pub fn tick(&mut self, api: &dyn Api, sh: &Shared) -> Result<(), ApiError> {
        if !sh.connected() {
            let Some(me) = api.get("/lol-summoner/v1/current-summoner")? else {
                sh.set_status("Le client démarre…");
                return Ok(());
            };
            let name = me["gameName"]
                .as_str()
                .filter(|s| !s.is_empty())
                .or(me["displayName"].as_str())
                .unwrap_or("")
                .to_string();
            {
                let mut s = sh.lock();
                s.connected = true;
                s.summoner = name;
            }
            sh.log("Connecté au client League");
        }
        if sh.lock().names.is_empty() {
            self.load_champions(api, sh)?;
        }

        let phase = api
            .get("/lol-gameflow/v1/gameflow-phase")?
            .and_then(|v| v.as_str().map(String::from))
            .unwrap_or_else(|| "None".into());
        if self.last_phase.as_deref() != Some(phase.as_str()) {
            if phase != "ChampSelect" {
                self.cs_key = None;
            }
            if phase == "Lobby" {
                self.lobby_done = None;
            }
            sh.lock().lobby_roles = None;
            self.last_phase = Some(phase.clone());
        }
        sh.lock().phase = phase.clone();
        self.queue_info(api, sh, &phase)?;
        let (cfg, _) = sh.config();

        match phase.as_str() {
            "Lobby" => {
                sh.set_status("Dans le salon");
                self.sync_lobby_roles(api, sh, &cfg)?;
            }
            "Matchmaking" => sh.set_status("En file"),
            "ReadyCheck" => self.ready_check(api, sh, cfg.enabled)?,
            "ChampSelect" => self.champ_select(api, sh, &cfg)?,
            "GameStart" | "InProgress" | "Reconnect" => sh.set_status("En partie"),
            "WaitingForStats" | "PreEndOfGame" | "EndOfGame" => sh.set_status("Fin de partie"),
            _ => sh.set_status("Dans le menu"),
        }
        Ok(())
    }

    /// Mode de jeu affiché dans le client, et temps passé en file pendant la recherche.
    fn queue_info(&mut self, api: &dyn Api, sh: &Shared, phase: &str) -> Result<(), ApiError> {
        let active = matches!(
            phase,
            "Lobby" | "Matchmaking" | "ReadyCheck" | "ChampSelect" | "GameStart" | "InProgress" | "Reconnect"
        );
        let queue = if active {
            let session = api.get("/lol-gameflow/v1/session")?.unwrap_or_default();
            let q = &session["gameData"]["queue"];
            [&q["description"], &q["shortName"], &session["map"]["name"]]
                .into_iter()
                .filter_map(Value::as_str)
                .find(|s| !s.is_empty())
                .unwrap_or("")
                .to_string()
        } else {
            String::new()
        };
        let time = if phase == "Matchmaking" {
            api.get("/lol-matchmaking/v1/search")?.and_then(|s| {
                Some((s["timeInQueue"].as_f64()?, s["estimatedQueueTime"].as_f64().unwrap_or(0.0)))
            })
        } else {
            None
        };
        let mut s = sh.lock();
        s.queue = queue;
        s.queue_time = time;
        Ok(())
    }

    fn load_champions(&mut self, api: &dyn Api, sh: &Shared) -> Result<(), ApiError> {
        let valid = |c: &Value| (1..10000).contains(&int(c, "id"));
        let name = |c: &Value| (int(c, "id"), c["name"].as_str().unwrap_or("").to_string());
        let owned_list = api.get("/lol-champions/v1/owned-champions-minimal")?.unwrap_or_default();
        let mine: Vec<(i64, String)> = owned_list
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[])
            .iter()
            .filter(|c| valid(c) && (flag(&c["ownership"], "owned") || flag(c, "freeToPlay")))
            .map(name)
            .collect();
        let summary = api.get("/lol-game-data/assets/v1/champion-summary.json")?.unwrap_or_default();
        let every: Vec<(i64, String)> =
            summary.as_array().map(Vec::as_slice).unwrap_or(&[]).iter().filter(|c| valid(c)).map(name).collect();

        let mut s = sh.lock();
        s.names = if every.is_empty() { mine.iter().cloned().collect() } else { every.iter().cloned().collect() };
        // Liste des champions possédés pas encore prête : on considère qu'ils le sont tous.
        s.owned = if mine.is_empty() { every.iter().map(|c| c.0).collect() } else { mine.iter().map(|c| c.0).collect() };
        Ok(())
    }

    /// Règle les deux rôles du salon, une fois par salon et par choix de rôles,
    /// pour ne pas écraser ce que tu changes à la main dans le client.
    fn sync_lobby_roles(&mut self, api: &dyn Api, sh: &Shared, cfg: &Config) -> Result<(), ApiError> {
        if !cfg.enabled {
            return Ok(());
        }
        let [r1, r2] = &cfg.roles;
        let key = (r1.clone(), r2.clone());
        if self.lobby_done.as_ref() == Some(&key) {
            return Ok(());
        }
        let Some(lobby) = api.get("/lol-lobby/v2/lobby")? else { return Ok(()) };
        if !flag(&lobby["gameConfig"], "showPositionSelector") {
            sh.lock().lobby_roles = None;
            return Ok(());
        }
        let me = &lobby["localMember"];
        if me["firstPositionPreference"].as_str() != Some(r1) || me["secondPositionPreference"].as_str() != Some(r2) {
            api.call(
                "PUT",
                "/lol-lobby/v2/lobby/members/localMember/position-preferences",
                Some(&json!({ "firstPreference": r1, "secondPreference": r2 })),
            )?;
            sh.log(format!(
                "Rôles du salon : {} et {}",
                role_name(r1).unwrap_or(r1),
                role_name(r2).unwrap_or(r2)
            ));
        }
        sh.lock().lobby_roles = Some([r1.clone(), r2.clone()]);
        self.lobby_done = Some(key);
        Ok(())
    }

    fn ready_check(&mut self, api: &dyn Api, sh: &Shared, enabled: bool) -> Result<(), ApiError> {
        let rc = api.get("/lol-matchmaking/v1/ready-check")?.unwrap_or_default();
        match rc["playerResponse"].as_str() {
            Some("Accepted") => {
                sh.set_status("Partie acceptée, on attend les autres");
                return Ok(());
            }
            Some("Declined") => {
                sh.set_status("Partie refusée");
                return Ok(());
            }
            _ => {}
        }
        if !enabled {
            sh.set_status("Partie trouvée (robot en pause)");
            return Ok(());
        }
        if self.accepted_at.is_none_or(|t| t.elapsed() > Duration::from_secs(3)) {
            self.accepted_at = Some(Instant::now());
            api.call("POST", "/lol-matchmaking/v1/ready-check/accept", None)?;
            sh.log("Partie trouvée : acceptée");
        }
        sh.set_status("Partie acceptée, on attend les autres");
        Ok(())
    }

    pub(crate) fn champ_select(&mut self, api: &dyn Api, sh: &Shared, cfg: &Config) -> Result<(), ApiError> {
        let Some(s) = api.get(SESSION)? else { return Ok(()) };
        let enabled = cfg.enabled;
        let cell = s["localPlayerCellId"].as_i64().unwrap_or(-1);
        let me = arr(&s, "myTeam").iter().find(|p| p["cellId"].as_i64() == Some(cell)).unwrap_or(&Value::Null);
        let role = me["assignedPosition"].as_str().unwrap_or("").to_uppercase();

        let key = format!("{}|{}", s["gameId"], s["id"]);
        if self.cs_key.as_deref() != Some(key.as_str()) {
            self.cs_key = Some(key);
            self.my_hover = 0;
            self.user_override = false;
            self.locked = false;
            self.my_ban = 0;
            self.ban_warned = false;
            self.warned = false;
            self.hover_refused = 0;
            self.refused.clear();
            sh.log(format!("Sélection des champions, rôle : {}", role_name(&role).unwrap_or("libre")));
        }
        let prefix = match role_name(&role) {
            Some(r) => format!("Sélection des champions ({r})"),
            None => "Sélection des champions".to_string(),
        };

        if enabled && self.ban(api, sh, &s, cell, cfg)? {
            return Ok(());
        }

        // Ton action de pick pas encore terminée. Tant qu'elle existe, un champion sur ta case
        // n'est qu'un survol : on ne le considère verrouillé qu'une fois l'action terminée.
        let my_pick = actions(&s).find(|a| mine(a, cell) && a["type"] == "pick" && !flag(a, "completed"));
        let my_champion = int(me, "championId");
        let Some(my_pick) = my_pick else {
            if my_champion != 0 {
                if !self.locked {
                    self.locked = true;
                    if !enabled || self.user_override {
                        sh.log(format!("{} verrouillé", sh.name(my_champion)));
                    }
                }
                sh.set_status(format!("{} verrouillé, la partie va se lancer", sh.name(my_champion)));
            } else {
                sh.set_status(prefix);
            }
            return Ok(());
        };
        if !enabled {
            sh.set_status(format!("{prefix} (robot en pause)"));
            return Ok(());
        }

        // Avant ton tour, le client range ton choix dans « championPickIntent ».
        let in_progress = flag(my_pick, "isInProgress");
        let current = match int(my_pick, "championId") {
            0 if !in_progress => int(me, "championPickIntent"),
            c => c,
        };
        // Tu as survolé un autre champion à la main : on respecte ton choix.
        if current != 0 && current != self.my_hover {
            if !self.user_override {
                sh.log(format!("Choix manuel repéré : {}", sh.name(current)));
            }
            self.user_override = true;
        }

        let mut pickable = ids(api.get("/lol-champ-select/v1/pickable-champion-ids")?);
        if pickable.is_empty() {
            pickable = sh.lock().owned.clone();
        }
        let banned = banned(&s);
        let others = arr(&s, "myTeam").iter().chain(arr(&s, "theirTeam")).filter(|p| p["cellId"].as_i64() != Some(cell));
        let mut taken: HashSet<i64> = others.map(|p| int(p, "championId")).collect();
        let mut intents: HashSet<i64> = arr(&s, "myTeam")
            .iter()
            .filter(|p| p["cellId"].as_i64() != Some(cell))
            .map(|p| int(p, "championPickIntent"))
            .collect();
        // Picks des autres joueurs que l'équipe n'affiche pas encore.
        for a in actions(&s).filter(|a| a["type"] == "pick" && !mine(a, cell)) {
            if flag(a, "completed") {
                taken.insert(int(a, "championId"));
            } else if flag(a, "isAllyAction") {
                intents.insert(int(a, "championId"));
            }
        }
        let refused = &self.refused;
        let ok = |c: i64| {
            c != 0
                && (pickable.is_empty() || pickable.contains(&c))
                && !banned.contains(&c)
                && !taken.contains(&c)
                && !refused.contains(&c)
        };

        let choice = if self.user_override && ok(current) {
            current
        } else {
            let free: Vec<i64> = pref_list(cfg, &role).into_iter().filter(|&c| ok(c)).collect();
            // Évite ce qu'un allié a survolé, sauf s'il ne reste que ça.
            free.iter().copied().find(|c| !intents.contains(c)).or(free.first().copied()).unwrap_or(0)
        };

        if choice == 0 {
            sh.set_status("Aucun champion de ta liste n'est dispo");
            if in_progress && !self.warned {
                sh.log("Aucun champion de ta liste n'est dispo : à toi de choisir");
                self.warned = true;
            }
            return Ok(());
        }
        self.warned = false;

        let path = format!("{SESSION}/actions/{}", int(my_pick, "id"));
        let name = sh.name(choice);
        if in_progress {
            let lock = api.call("PATCH", &path, Some(&json!({ "championId": choice }))).and_then(|_| {
                self.my_hover = choice;
                api.call("POST", &format!("{path}/complete"), None)
            });
            match lock {
                Ok(_) => {
                    sh.log(format!("{name} verrouillé"));
                    sh.set_status(format!("{name} verrouillé"));
                }
                Err(ApiError::Http(_)) => {
                    // Refusé (pris au même moment, par exemple) : on passe au suivant au prochain tour.
                    self.refused.insert(choice);
                    sh.log(format!("{name} refusé par le client, on essaie le suivant"));
                }
                Err(e) => return Err(e),
            }
        } else {
            sh.set_status(format!("{name} prêt, en attente de ton tour"));
            if current != choice && self.hover_refused != choice {
                // Survoler n'est pas indispensable : un refus du client n'arrête rien.
                match api.call("PATCH", &path, Some(&json!({ "championId": choice }))) {
                    Ok(_) => {
                        if self.my_hover != choice {
                            sh.log(format!("{name} survolé, en attente de ton tour"));
                        }
                        self.my_hover = choice;
                    }
                    Err(ApiError::Http(_)) => self.hover_refused = choice,
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(())
    }

    /// Ton tour de bannir : premier champion de ta liste encore bannissable, jamais un
    /// champion qu'un allié veut jouer. Un ban survolé à la main est respecté.
    /// Renvoie true si c'était ton tour de bannir.
    fn ban(&mut self, api: &dyn Api, sh: &Shared, s: &Value, cell: i64, cfg: &Config) -> Result<bool, ApiError> {
        let act = actions(s)
            .filter(|a| mine(a, cell) && a["type"] == "ban" && !flag(a, "completed") && flag(a, "isInProgress"))
            .last();
        let Some(act) = act else { return Ok(false) };
        let wanted = cfg.list("BAN");
        if wanted.is_empty() {
            return Ok(false); // pas de liste : tu bannis toi-même
        }
        let current = int(act, "championId");
        if current != 0 && current != self.my_ban {
            // Tu es là et tu as choisi toi-même : on te laisse finir.
            sh.set_status("À toi de bannir");
            return Ok(true);
        }

        let bannable = ids(api.get("/lol-champ-select/v1/bannable-champion-ids")?);
        let banned = banned(s);
        // Jamais un champion que toi ou un allié voulez jouer, ni celui qu'un allié est en train de bannir.
        let mut avoid: HashSet<i64> = HashSet::new();
        for p in arr(s, "myTeam") {
            avoid.insert(int(p, "championPickIntent"));
            avoid.insert(int(p, "championId"));
        }
        for a in actions(s).filter(|a| !mine(a, cell) && flag(a, "isAllyAction") && !flag(a, "completed")) {
            avoid.insert(int(a, "championId"));
        }
        let ok = |c: i64| {
            c != 0
                && (bannable.is_empty() || bannable.contains(&c))
                && !banned.contains(&c)
                && !avoid.contains(&c)
                && !self.refused.contains(&c)
        };

        let choice = wanted.iter().copied().find(|&c| ok(c)).unwrap_or(0);
        if choice == 0 {
            if !self.ban_warned {
                sh.log("Aucun champion de ta liste de bans n'est dispo : à toi de bannir");
                self.ban_warned = true;
            }
            sh.set_status("À toi de bannir");
            return Ok(true);
        }
        let path = format!("{SESSION}/actions/{}", int(act, "id"));
        let name = sh.name(choice);
        let done = api.call("PATCH", &path, Some(&json!({ "championId": choice }))).and_then(|_| {
            self.my_ban = choice;
            api.call("POST", &format!("{path}/complete"), None)
        });
        match done {
            Ok(_) => {
                sh.log(format!("{name} banni"));
                sh.set_status(format!("{name} banni"));
            }
            Err(ApiError::Http(_)) => {
                self.refused.insert(choice);
                sh.log(format!("Ban de {name} refusé par le client, on essaie le suivant"));
            }
            Err(e) => return Err(e),
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Faux client League : garde une sélection en mémoire et note les requêtes envoyées.
    struct Fake {
        sess: RefCell<Value>,
        pickable: Vec<i64>,
        bannable: Vec<i64>,
        /// Champions que le client refuse de verrouiller (pris au même moment…).
        refuse: Vec<i64>,
        calls: RefCell<Vec<(String, String, Option<i64>)>>,
    }

    impl Api for Fake {
        fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Option<Value>, ApiError> {
            if method == "GET" {
                return Ok(Some(match path {
                    SESSION => self.sess.borrow().clone(),
                    p if p.contains("pickable") => json!(self.pickable),
                    p if p.contains("bannable") => json!(self.bannable),
                    _ => return Ok(None),
                }));
            }
            let last = path.rsplit('/').next().unwrap_or("").to_string();
            let champ = body.and_then(|b| b["championId"].as_i64());
            self.calls.borrow_mut().push((method.to_string(), last.clone(), champ));
            let aid: i64 = path.split('/').nth(5).and_then(|x| x.parse().ok()).unwrap_or(0);
            let mut s = self.sess.borrow_mut();
            let groups = s["actions"].as_array_mut().unwrap();
            let mut hover = None;
            for a in groups.iter_mut().flat_map(|g| g.as_array_mut().unwrap().iter_mut()) {
                if a["id"] == aid {
                    if let Some(c) = champ {
                        a["championId"] = json!(c);
                        if a["type"] == "pick" {
                            hover = Some((c, a["isInProgress"] == true));
                        }
                    }
                    if last == "complete" {
                        if self.refuse.contains(&a["championId"].as_i64().unwrap_or(0)) {
                            return Err(ApiError::Http(400));
                        }
                        a["completed"] = json!(true);
                        if a["type"] == "pick" {
                            let c = a["championId"].clone();
                            s["myTeam"][0]["championId"] = c;
                            break;
                        }
                    }
                }
            }
            // Comme le vrai client : un survol apparaît aussi sur ta case dans l'équipe.
            if let Some((c, turn)) = hover {
                s["myTeam"][0][if turn { "championId" } else { "championPickIntent" }] = json!(c);
            }
            Ok(None)
        }
    }

    fn shared(cfg: Config) -> Shared {
        let sh = Shared::new(std::env::temp_dir().join("afk-pick-test-inexistant.json"));
        {
            let mut s = sh.lock();
            s.config = cfg;
            for (id, n) in [
                (64, "Lee Sin"), (234, "Viego"), (121, "Kha'Zix"), (103, "Ahri"), (134, "Syndra"),
                (61, "Orianna"), (1, "Annie"), (82, "Mordekaiser"), (25, "Morgana"), (11, "Maître Yi"),
            ] {
                s.names.insert(id, n.into());
            }
        }
        sh
    }

    fn config(ban: &[i64]) -> Config {
        let mut c = Config::default();
        c.champs.insert("JUNGLE".into(), vec![64, 234, 121]);
        c.champs.insert("MIDDLE".into(), vec![103, 134, 61]);
        c.champs.insert("FILL".into(), vec![1]);
        c.champs.insert("BAN".into(), ban.to_vec());
        c
    }

    /// Sélection avec moi (case 0) et un allié (case 1) ; action 1 = mon ban, 7 = mon pick.
    fn session(role: &str, pick_turn: bool, ban_turn: bool, banned: &[i64], ally_intent: i64) -> Value {
        json!({
            "gameId": 1, "id": "a", "localPlayerCellId": 0,
            "myTeam": [
                {"cellId": 0, "assignedPosition": role, "championId": 0, "championPickIntent": 0},
                {"cellId": 1, "championId": 0, "championPickIntent": ally_intent}
            ],
            "theirTeam": [],
            "bans": {"myTeamBans": [], "theirTeamBans": banned},
            "actions": [
                [{"id": 1, "actorCellId": 0, "type": "ban", "completed": !ban_turn, "isInProgress": ban_turn, "championId": 0}],
                [{"id": 7, "actorCellId": 0, "type": "pick", "completed": false, "isInProgress": pick_turn, "championId": 0}]
            ]
        })
    }

    fn fake(sess: Value) -> Fake {
        Fake {
            sess: RefCell::new(sess),
            pickable: vec![64, 234, 121, 103, 134, 61, 1],
            bannable: vec![64, 234, 121, 103, 134, 61, 1, 82, 25, 11],
            refuse: vec![],
            calls: RefCell::new(vec![]),
        }
    }

    fn calls(f: &Fake) -> Vec<(String, String, Option<i64>)> {
        f.calls.borrow().clone()
    }

    fn c(m: &str, last: &str, champ: Option<i64>) -> (String, String, Option<i64>) {
        (m.into(), last.into(), champ)
    }

    #[test]
    fn cas1_lee_banni_viego_survole_par_un_allie_on_survole_khazix() {
        let cfg = config(&[]);
        let sh = shared(cfg.clone());
        let f = fake(session("jungle", false, false, &[64], 234));
        Bot::default().champ_select(&f, &sh, &cfg).unwrap();
        assert_eq!(calls(&f), vec![c("PATCH", "7", Some(121))]);
        assert_eq!(sh.lock().status, "Kha'Zix prêt, en attente de ton tour");
    }

    #[test]
    fn cas2_mon_tour_on_verrouille_khazix() {
        let cfg = config(&[]);
        let sh = shared(cfg.clone());
        let f = fake(session("jungle", false, false, &[64], 234));
        let mut bot = Bot::default();
        bot.champ_select(&f, &sh, &cfg).unwrap();
        f.sess.borrow_mut()["actions"][1][0]["isInProgress"] = json!(true);
        bot.champ_select(&f, &sh, &cfg).unwrap();
        assert_eq!(calls(&f), vec![c("PATCH", "7", Some(121)), c("PATCH", "7", Some(121)), c("POST", "complete", None)]);
        bot.champ_select(&f, &sh, &cfg).unwrap();
        assert_eq!(sh.lock().status, "Kha'Zix verrouillé, la partie va se lancer");
    }

    #[test]
    fn cas3_autofill_support_on_prend_annie() {
        let cfg = config(&[]);
        let sh = shared(cfg.clone());
        let f = fake(session("utility", true, false, &[], 0));
        Bot::default().champ_select(&f, &sh, &cfg).unwrap();
        assert_eq!(calls(&f), vec![c("PATCH", "7", Some(1)), c("POST", "complete", None)]);
    }

    #[test]
    fn cas4_choix_manuel_respecte() {
        let cfg = config(&[]);
        let sh = shared(cfg.clone());
        let f = fake(session("middle", false, false, &[], 0));
        let mut bot = Bot::default();
        bot.champ_select(&f, &sh, &cfg).unwrap();
        f.sess.borrow_mut()["actions"][1][0]["championId"] = json!(1);
        bot.champ_select(&f, &sh, &cfg).unwrap();
        f.sess.borrow_mut()["actions"][1][0]["isInProgress"] = json!(true);
        bot.champ_select(&f, &sh, &cfg).unwrap();
        assert_eq!(calls(&f), vec![c("PATCH", "7", Some(103)), c("PATCH", "7", Some(1)), c("POST", "complete", None)]);
    }

    #[test]
    fn cas5_tout_est_banni_on_ne_fait_rien() {
        let cfg = config(&[]);
        let sh = shared(cfg.clone());
        let f = fake(session("middle", true, false, &[103, 134, 61], 0));
        Bot::default().champ_select(&f, &sh, &cfg).unwrap();
        assert!(calls(&f).is_empty());
        assert_eq!(sh.lock().status, "Aucun champion de ta liste n'est dispo");
    }

    #[test]
    fn ban_saute_le_champion_qu_un_allie_veut_jouer() {
        let cfg = config(&[82, 11]);
        let sh = shared(cfg.clone());
        let f = fake(session("jungle", false, true, &[], 82));
        Bot::default().champ_select(&f, &sh, &cfg).unwrap();
        assert_eq!(calls(&f), vec![c("PATCH", "1", Some(11)), c("POST", "complete", None)]);
        assert_eq!(sh.lock().status, "Maître Yi banni");
    }

    #[test]
    fn ban_saute_un_champion_deja_banni() {
        let cfg = config(&[82, 11]);
        let sh = shared(cfg.clone());
        let f = fake(session("jungle", false, true, &[82], 0));
        Bot::default().champ_select(&f, &sh, &cfg).unwrap();
        assert_eq!(calls(&f), vec![c("PATCH", "1", Some(11)), c("POST", "complete", None)]);
    }

    #[test]
    fn ban_manuel_respecte() {
        let cfg = config(&[82]);
        let sh = shared(cfg.clone());
        let mut sess = session("jungle", false, true, &[], 0);
        sess["actions"][0][0]["championId"] = json!(25);
        let f = fake(sess);
        Bot::default().champ_select(&f, &sh, &cfg).unwrap();
        assert!(calls(&f).is_empty());
        assert_eq!(sh.lock().status, "À toi de bannir");
    }

    #[test]
    fn sans_liste_de_bans_on_survole_deja_le_pick() {
        let cfg = config(&[]);
        let sh = shared(cfg.clone());
        let f = fake(session("jungle", false, true, &[], 0));
        Bot::default().champ_select(&f, &sh, &cfg).unwrap();
        assert_eq!(calls(&f), vec![c("PATCH", "7", Some(64))]);
    }

    #[test]
    fn ban_rien_de_dispo() {
        let cfg = config(&[82]);
        let sh = shared(cfg.clone());
        let f = fake(session("jungle", false, true, &[82], 0));
        Bot::default().champ_select(&f, &sh, &cfg).unwrap();
        assert!(calls(&f).is_empty());
        assert_eq!(sh.lock().status, "À toi de bannir");
    }

    #[test]
    fn robot_en_pause_ne_touche_a_rien() {
        let mut cfg = config(&[11]);
        cfg.enabled = false;
        let sh = shared(cfg.clone());
        let f = fake(session("jungle", true, true, &[], 0));
        Bot::default().champ_select(&f, &sh, &cfg).unwrap();
        assert!(calls(&f).is_empty());
    }

    #[test]
    fn partie_sans_role_prend_les_deux_listes() {
        let cfg = config(&[]);
        let sh = shared(cfg.clone());
        let f = fake(session("", true, false, &[64, 234, 121], 0));
        Bot::default().champ_select(&f, &sh, &cfg).unwrap();
        assert_eq!(calls(&f), vec![c("PATCH", "7", Some(103)), c("POST", "complete", None)]);
    }

    #[test]
    fn un_survol_a_mon_tour_n_est_pas_un_verrouillage() {
        let cfg = config(&[]);
        let sh = shared(cfg.clone());
        let mut sess = session("jungle", true, false, &[], 0);
        // Tu as cliqué sur Viego sans verrouiller : la case affiche Viego, l'action n'est pas finie.
        sess["myTeam"][0]["championId"] = json!(234);
        sess["actions"][1][0]["championId"] = json!(234);
        let f = fake(sess);
        Bot::default().champ_select(&f, &sh, &cfg).unwrap();
        assert_eq!(calls(&f), vec![c("PATCH", "7", Some(234)), c("POST", "complete", None)]);
    }

    #[test]
    fn verrouillage_refuse_on_passe_au_suivant() {
        let cfg = config(&[]);
        let sh = shared(cfg.clone());
        let mut f = fake(session("jungle", true, false, &[], 0));
        f.refuse = vec![64];
        let mut bot = Bot::default();
        bot.champ_select(&f, &sh, &cfg).unwrap();
        bot.champ_select(&f, &sh, &cfg).unwrap();
        assert_eq!(
            calls(&f),
            vec![
                c("PATCH", "7", Some(64)),
                c("POST", "complete", None),
                c("PATCH", "7", Some(234)),
                c("POST", "complete", None)
            ]
        );
    }

    #[test]
    fn survol_avant_mon_tour_une_seule_fois() {
        let cfg = config(&[]);
        let sh = shared(cfg.clone());
        let f = fake(session("jungle", false, false, &[], 0));
        let mut bot = Bot::default();
        for _ in 0..5 {
            bot.champ_select(&f, &sh, &cfg).unwrap();
        }
        assert_eq!(calls(&f), vec![c("PATCH", "7", Some(64))]);
        assert_eq!(sh.lock().log.iter().filter(|l| l.1.contains("survolé")).count(), 1);
    }

    #[test]
    fn ne_bannit_pas_mon_propre_champion_ni_le_ban_d_un_allie() {
        let cfg = config(&[64, 82, 11]);
        let sh = shared(cfg.clone());
        let mut sess = session("jungle", false, true, &[], 0);
        sess["myTeam"][0]["championPickIntent"] = json!(64);
        sess["actions"][0].as_array_mut().unwrap().push(
            json!({"id": 2, "actorCellId": 1, "type": "ban", "completed": false, "isInProgress": true, "isAllyAction": true, "championId": 82}),
        );
        let f = fake(sess);
        Bot::default().champ_select(&f, &sh, &cfg).unwrap();
        assert_eq!(calls(&f), vec![c("PATCH", "1", Some(11)), c("POST", "complete", None)]);
    }
}
