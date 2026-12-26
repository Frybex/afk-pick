//! Le robot : accepte la partie, règle les rôles du salon, bannit et choisit le champion.

use crate::lcu::{Api, ApiError, Lcu, Process};
use crate::state::{Config, RuneChoice, RuneEdit, Shared, role_name};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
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

/// Liste de champions renvoyée par le client. Il lui arrive de répondre `[-1]` (« tous ») :
/// on ne garde que les vrais identifiants, et une liste vide veut dire « pas de restriction ».
fn ids(v: Option<Value>) -> HashSet<i64> {
    v.as_ref()
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_i64).filter(|&id| id > 0).collect())
        .unwrap_or_default()
}

/// Corps qui choisit et valide d'un coup (le client ignore « /complete » seul).
fn lock_body(champion: i64) -> Value {
    json!({ "championId": champion, "completed": true })
}

/// Action faite par ta case (une case absente ne compte jamais comme la tienne).
fn mine(a: &Value, cell: i64) -> bool {
    a["actorCellId"].as_i64() == Some(cell)
}

/// Toutes les actions de la sélection (elles sont rangées par groupes).
fn actions(s: &Value) -> impl Iterator<Item = &Value> {
    arr(s, "actions").iter().flat_map(|g| g.as_array().map(Vec::as_slice).unwrap_or(&[]))
}

/// Action qui se joue maintenant. Pendant les annonces (« PLANNING », avant les bans), League marque déjà
/// les bans « en cours », mais il ignore sans rien dire toute demande de ban : ce n'est encore le tour de personne.
fn live(s: &Value, a: &Value) -> bool {
    flag(a, "isInProgress") && !flag(a, "completed") && !(a["type"] == "ban" && s["timer"]["phase"] == "PLANNING")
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

/// Liste de champions à utiliser pour le rôle reçu. Rôle 1 ou 2 : sa liste.
/// Partie sans rôle, ou autofill sur un autre rôle : les listes des rôles 1 puis 2.
fn pref_keys<'a>(cfg: &'a Config, role: &'a str) -> Vec<&'a str> {
    let [r1, r2] = &cfg.roles;
    if role == r1 || role == r2 { vec![role] } else { vec![r1, r2] }
}

/// Champions dans l'ordre où les essayer. Une liste « au hasard » est mélangée avec `seed`,
/// tiré une fois par sélection : le même champion reste visé tant qu'il est dispo.
fn pref_list(cfg: &Config, role: &str, seed: u64) -> Vec<i64> {
    let mut out = Vec::new();
    for key in pref_keys(cfg, role) {
        let mut list = cfg.list(key).to_vec();
        if cfg.random.contains(key) {
            list.sort_by_key(|&c| mix(seed ^ c as u64));
        }
        out.extend(list);
    }
    out
}

/// Mélange de bits (splitmix64) : un ordre au hasard sans dépendance.
fn mix(x: u64) -> u64 {
    let mut z = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Les trois sortes d'échange de la sélection : (clé dans la session, nom pour la page,
/// morceau d'adresse dans le client).
pub const SWAPS: [(&str, &str, &str); 3] = [
    ("trades", "trade", "champion-swaps"),
    ("pickOrderSwaps", "order", "pick-order-swaps"),
    ("positionSwaps", "position", "position-swaps"),
];

/// En classé, League cache les pseudos derrière ces surnoms, un par place dans l'équipe (ceux de son interface).
const ALIASES: [&str; 5] = ["Gromp", "Krug", "Lycan", "Corbin", "Carapateur"];

/// Écrit les noms comme League : « Gromp » pour un inconnu, « Pseudo (Lycan) » pour toi et ton duo.
/// Un joueur garde le surnom de sa première place, même s'il échange son tour : `places` s'en souvient.
fn name_allies(s: &Value, places: &mut Vec<(String, usize)>, view: &mut Value) {
    for (i, p) in arr(s, "myTeam").iter().enumerate() {
        let id = ["obfuscatedPuuid", "puuid"].iter().filter_map(|k| p[*k].as_str()).find(|x| !x.is_empty()).unwrap_or("");
        let place = match places.iter().find(|(x, _)| x == id) {
            Some(&(_, first)) => first,
            None => {
                if !id.is_empty() {
                    places.push((id.into(), i));
                }
                i
            }
        };
        let Some(alias) = ALIASES.get(place) else { continue };
        let name = p["gameName"].as_str().unwrap_or("");
        match p["nameVisibilityType"].as_str() {
            Some("HIDDEN") => view["ally"][i]["name"] = json!(alias),
            Some("UNHIDDEN") if !name.is_empty() => view["ally"][i]["name"] = json!(format!("{name} ({alias})")),
            _ => {}
        }
    }
}

/// Ce que la page montre pendant la sélection : les deux équipes, leurs bans, le temps
/// restant et les échanges (demandés par un allié, envoyés par toi, ou possibles).
pub fn cs_view(s: &Value) -> Value {
    let cell = s["localPlayerCellId"].as_i64().unwrap_or(-1);
    let me = arr(s, "myTeam").iter().find(|p| p["cellId"].as_i64() == Some(cell)).unwrap_or(&Value::Null);
    let picks: Vec<&Value> = actions(s).filter(|a| a["type"] == "pick").collect();
    // Ordre de passage de chaque case.
    let mut order: Vec<i64> = Vec::new();
    for a in &picks {
        let c = int(a, "actorCellId");
        if !order.contains(&c) {
            order.push(c);
        }
    }
    let player = |p: &Value| {
        let c = int(p, "cellId");
        let mine: Vec<&&Value> = picks.iter().filter(|a| int(a, "actorCellId") == c).collect();
        let champ = int(p, "championId");
        let shown = if champ > 0 { champ } else { int(p, "championPickIntent") };
        // Sans action de pick (ARAM…), le champion donné est déjà le sien.
        let locked = champ > 0 && (mine.is_empty() || mine.iter().all(|a| flag(a, "completed")));
        let acting = actions(s).any(|a| int(a, "actorCellId") == c && live(s, a));
        let hidden = p["nameVisibilityType"].as_str() == Some("HIDDEN");
        let name = if hidden { "" } else { p["gameName"].as_str().unwrap_or("") };
        json!({
            "cell": c,
            "me": c == cell,
            "champ": shown.max(0),
            "locked": locked,
            "acting": acting,
            "pos": p["assignedPosition"].as_str().unwrap_or("").to_uppercase(),
            "name": name,
            "order": order.iter().position(|&x| x == c).map(|i| i + 1),
        })
    };
    let team = |key: &str| Value::Array(arr(s, key).iter().map(&player).collect());

    // Une case par ban, dans l'ordre du client : 0 tant que le joueur n'a pas banni, ou s'il a passé.
    // (À défaut, les bans rangés à part par le client ; aucune case : pas de bans dans ce mode.)
    let bans = s.get("bans").unwrap_or(&Value::Null);
    let side = |ally: bool, key: &str| {
        let cases: Vec<i64> = actions(s)
            .filter(|a| a["type"] == "ban" && flag(a, "isAllyAction") == ally)
            .map(|a| if flag(a, "completed") { int(a, "championId").max(0) } else { 0 })
            .collect();
        let slots = cases.len();
        let shown = if cases.iter().any(|&id| id > 0) {
            cases
        } else {
            arr(bans, key).iter().filter_map(Value::as_i64).filter(|&id| id > 0).collect()
        };
        (shown, slots)
    };
    let (ours, our_slots) = side(true, "myTeamBans");
    let (theirs, their_slots) = side(false, "theirTeamBans");
    // Ce qui se joue maintenant : « ban », « pick », ou « ten_bans_reveal » (en classé, juste après les bans,
    // League montre ceux des deux équipes).
    let step = actions(s)
        .find(|a| live(s, a))
        .and_then(|a| a["type"].as_str())
        .unwrap_or("");

    let swaps: Vec<Value> = SWAPS
        .iter()
        .flat_map(|&(key, kind, _)| {
            arr(s, key).iter().filter_map(move |x| {
                let state = x["state"].as_str()?;
                matches!(state, "RECEIVED" | "SENT" | "AVAILABLE")
                    .then(|| json!({ "kind": kind, "id": int(x, "id"), "cell": int(x, "cellId"), "state": state }))
            })
        })
        .collect();

    // Fin de la phase en cours, en millisecondes depuis 1970 (même horloge que ce PC).
    let timer = &s["timer"];
    let ends = match (timer["internalNowInEpochMs"].as_f64(), timer["adjustedTimeLeftInPhase"].as_f64()) {
        (Some(now), Some(left)) if left > 0.0 => Some((now + left) as i64),
        _ => None,
    };
    json!({
        "phase": timer["phase"].as_str().unwrap_or(""),
        "step": step,
        "ends": ends,
        "ally": team("myTeam"),
        "enemy": team("theirTeam"),
        "bans": { "ally": ours, "enemy": theirs, "slots": [our_slots, their_slots] },
        "swaps": swaps,
        "act": [0, 0],
        "hover": my_action(s, cell).map_or(0, |a| int(a, "championId").max(0)),
        "bench": (s["benchEnabled"] == true).then(|| {
            arr(s, "benchChampions").iter().map(|c| c.as_i64().unwrap_or_else(|| int(c, "championId"))).filter(|&c| c > 0).collect::<Vec<_>>()
        }),
        "rerolls": if s["allowRerolling"] == true { int(s, "rerollsRemaining").max(0) } else { 0 },
        "skin": int(me, "selectedSkinId").max(0),
        "spells": [int(me, "spell1Id").max(0), int(me, "spell2Id").max(0)],
    })
}

/// Ce que tu as à faire : ton ban en cours, sinon ton choix pas encore verrouillé.
fn my_action(s: &Value, cell: i64) -> Option<&Value> {
    let todo = |kind: &'static str| actions(s).filter(move |a| mine(a, cell) && a["type"] == kind && !flag(a, "completed"));
    todo("ban").filter(|a| live(s, a)).last().or_else(|| todo("pick").next())
}

/// Un geste fait dans la page pendant la sélection. L'erreur est montrée telle quelle.
pub fn cs_action(api: &dyn Api, sh: &Shared, v: &Value) -> Result<(), &'static str> {
    const REFUSED: &str = "League a refusé";
    let send = |method: &str, path: &str, body: Option<&Value>| api.call(method, path, body).map(|_| ()).map_err(|_| REFUSED);
    let champ = int(v, "champ");
    let mine_path = format!("{SESSION}/my-selection");
    match v["do"].as_str().unwrap_or("") {
        "skin" => return send("PATCH", &mine_path, Some(&json!({ "selectedSkinId": int(v, "id") }))),
        "bench" if champ > 0 => return send("POST", &format!("{SESSION}/bench/swap/{champ}"), None),
        "reroll" => return send("POST", &format!("{mine_path}/reroll"), None),
        _ => {}
    }
    let _hand = sh.hand();
    let s = api.get(SESSION).ok().flatten().ok_or("La sélection est terminée")?;
    let cell = s["localPlayerCellId"].as_i64().unwrap_or(-1);
    let act = my_action(&s, cell).ok_or("Ce n'est plus à toi")?;
    let path = format!("{SESSION}/actions/{}", int(act, "id"));
    let step = (act["type"] == "pick") as usize;
    // La page dit si elle montrait un ban : fini entre-temps, il ne devient jamais ton choix.
    if v["ban"].as_bool().is_some_and(|ban| ban != (step == 0)) {
        return Err("Trop tard, ce tour est passé");
    }
    // Tu rends la main : AFK Pick reprend, avec le champion affiché s'il est libre.
    if v["do"] == "auto" {
        sh.lock().cs_manual[step] = false;
        return Ok(());
    }
    // Avant l'appel : le robot ne doit pas passer entre les deux.
    let before = std::mem::replace(&mut sh.lock().cs_manual[step], true);
    let done = match v["do"].as_str() {
        // « Choisir moi-même » : le champion affiché le reste, dans League aussi.
        Some("main") if champ == 0 || int(act, "championId") == champ => Ok(()),
        Some("main") => {
            let _ = send("PATCH", &path, Some(&json!({ "championId": champ })));
            Ok(())
        }
        Some("hover") if champ > 0 => send("PATCH", &path, Some(&json!({ "championId": champ }))),
        Some("lock") if champ > 0 => match flag(act, "isInProgress") {
            true => lock_sure(api, act, || send("PATCH", &path, Some(&lock_body(champ)))),
            false => Err("Attends ton tour"),
        },
        _ => Err("Demande inconnue"),
    };
    if done.is_err() {
        sh.lock().cs_manual[step] = before;
    }
    done
}

/// Enregistre dans League une de tes pages de runes modifiée. Il accepte sans rien dire une page
/// invalide : on relit, et l'ancienne revient si la nouvelle n'est pas bonne.
pub fn save_rune_page(api: &dyn Api, v: &Value) -> Result<(), &'static str> {
    const REFUSED: &str = "League n'a pas enregistré ta page";
    let id = int(v, "page");
    let (main, sub, perks) = RuneEdit::parse_page(v).ok_or("Page de runes incomplète")?;
    let pages = api.get("/lol-perks/v1/pages").map_err(|_| "Lance League pour modifier tes pages")?.unwrap_or_default();
    let mut old = pages
        .as_array()
        .and_then(|l| l.iter().find(|p| int(p, "id") == id && crate::lcu::is_user_page(p) && p["isEditable"] != false))
        .cloned()
        .ok_or("Cette page n'existe plus dans League")?;
    if let Some(o) = old.as_object_mut() {
        o.remove("pageKeystone");
    }
    let mut new = old.clone();
    (new["primaryStyleId"], new["subStyleId"], new["selectedPerkIds"]) = (json!(main), json!(sub), json!(perks));
    let path = format!("/lol-perks/v1/pages/{id}");
    api.call("PUT", &path, Some(&new)).map_err(|_| REFUSED)?;
    let now = api.get(&path).ok().flatten().ok_or(REFUSED)?;
    if now["isValid"] != false && ["primaryStyleId", "subStyleId", "selectedPerkIds"].iter().all(|k| now[*k] == new[*k]) {
        return Ok(());
    }
    let _ = api.call("PUT", &path, Some(&old));
    Err(REFUSED)
}

/// Valide, puis vérifie : League répond parfois « d'accord » sans rien faire. Un clic ne reste jamais sans effet.
fn lock_sure(api: &dyn Api, act: &Value, lock: impl Fn() -> Result<(), &'static str>) -> Result<(), &'static str> {
    for _ in 0..4 {
        lock()?;
        for _ in 0..3 {
            if !cfg!(test) {
                std::thread::sleep(Duration::from_millis(100));
            }
            // Sélection finie ou illisible : rien ne dit que ça a raté.
            let Ok(Some(now)) = api.get(SESSION) else { return Ok(()) };
            if actions(&now).any(|a| a["id"] == act["id"] && flag(a, "completed")) {
                return Ok(());
            }
        }
    }
    Err("League n'a pas validé, réessaie")
}

fn epoch_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// Tu as pris la main et le temps s'achève : le champion affiché est validé juste avant zéro (ms).
const LAST_CALL: f64 = 1500.0;
/// AFK Pick n'attend jamais jusqu'à ce qu'il reste moins que ça (ms).
const NEVER_UNDER: f64 = 6000.0;

/// Ton tour en cours : le délai voulu est passé, à quel moment il finit, et si le chrono arrive à zéro.
#[derive(Clone, Copy)]
struct Turn {
    ready: bool,
    at: i64,
    last_call: bool,
}

#[derive(Default)]
pub struct Bot {
    last_phase: Option<String>,
    /// Note les LP gagnés ou perdus à chaque partie classée.
    history: crate::history::Tracker,
    /// Rôles déjà réglés dans ce salon, pour ces réglages.
    lobby_done: Option<(String, String)>,
    /// Mode du salon au dernier passage (un autre mode = un nouveau salon).
    lobby_queue: i64,
    /// Identifiant de la sélection en cours.
    cs_key: Option<String>,
    /// La première place de chaque allié dans cette sélection (voir `name_allies`).
    places: Vec<(String, usize)>,
    /// Champion que le robot a survolé lui-même.
    my_hover: i64,
    /// Tirage de la sélection en cours pour les listes « au hasard ».
    seed: u64,
    /// Tu as choisi un autre champion à la main.
    user_override: bool,
    locked: bool,
    accepted_at: Option<Instant>,
    /// Partie trouvée quand, et combien de temps avant de l'accepter.
    found: Option<(Instant, Duration)>,
    /// Champion que le robot a mis en ban lui-même.
    my_ban: i64,
    ban_warned: bool,
    warned: bool,
    /// Champion que le client a refusé de survoler avant ton tour, et quand : on réessaie plus tard.
    hover_refused: Option<(i64, Instant)>,
    /// Essais de verrouillage acceptés par le client sans effet visible (pour ne pas boucler en silence).
    lock_tries: u32,
    /// Champions que le client a refusés au moment de verrouiller ou de bannir.
    refused: HashSet<i64>,
    /// Début de la sélection, et délai avant de pré-choisir ton champion.
    cs_start: Option<(Instant, Duration)>,
    /// Ton tour en cours (action, début, délai avant d'agir).
    turn: Option<(i64, Instant, Duration)>,
    /// Ce qu'AFK Pick va faire, montré dans la page : champion, et à quel moment (ms, 0 : à ton tour).
    act: (i64, i64),
    /// Tu as pris la main : dernier moment pour valider le champion affiché.
    last_call: Option<(Instant, Duration)>,
    /// Réglages déjà suivis pour cette sélection (changés : on refait tes runes et tes sorts).
    cfg_seen: Option<Config>,
    /// Runes du jeu modifiées déjà suivies.
    edit_seen: Option<RuneEdit>,
    /// Sorts ou runes choisis pendant la sélection : on les met, quels que soient les réglages.
    asked: bool,
    /// Délais « humains » activés (désactivés dans les tests).
    human: bool,
    /// Moment où ton champion a été verrouillé (les runes sont encore vérifiées juste après).
    locked_at: Option<Instant>,
    /// Champion verrouillé : s'il change ensuite, c'est un échange avec un allié.
    locked_champ: i64,
    /// Ton rôle dans la sélection en cours (il change si tu échanges de rôle).
    cs_role: String,
    /// Champion pour qui on règle les runes : dès le pré-choix, puis vérifiées au verrouillage.
    runes_champ: i64,
    /// Le poste pour lequel on les règle (les runes du jeu en dépendent).
    runes_pos: String,
    /// Runes réglées pour ce champion à cette étape, et nombre d'essais.
    runes_done: bool,
    runes_tries: u32,
    /// Sa page a été vue en place (ou son absence écrite dans le journal).
    runes_seen: bool,
    /// AFK Pick a mis une de tes pages pendant cette sélection : le client ne met plus celles du jeu.
    runes_put: bool,
    /// Page des runes du jeu créée par AFK Pick (0 : aucune), et si elle est pour le champion en cours.
    game_page: i64,
    game_page_ready: bool,
    /// Sorts d'invocateur réglés pour cette sélection, et nombre d'essais.
    spells_done: bool,
    spells_tries: u32,
    /// Sorts voulus pour cette sélection (calculés une fois), et s'il faut l'écrire dans le journal.
    spells_want: Option<([i64; 2], bool)>,
    /// Champion dont le skin est réglé pour cette sélection (0 : pas encore), et nombre d'essais.
    skin_champ: i64,
    skin_tries: u32,
    /// Dernier état de l'interrupteur des runes appliqué au client depuis la connexion.
    autorunes: Option<bool>,
    /// Noms des joueurs déjà cherchés (puuid → nom), pour afficher le chef du groupe.
    player_names: HashMap<String, String>,
    /// Dernière lecture de tes champions possédés (on la refait de temps en temps : achats, rotation).
    champs_at: Option<Instant>,
    /// Dernière fois qu'on a dit à la page de relire les amis.
    social_at: Option<Instant>,
    /// Un changement attend d'être dit.
    social_due: bool,
    /// Caches valables toute la durée d'une sélection (évite 2 appels LCU par seconde).
    cs_pickable: Option<HashSet<i64>>,
    cs_bannable: Option<HashSet<i64>>,
    /// Session déjà lue pour la phase en cours (évite de relire 30 Ko pendant toute la partie ou sélection).
    phase_session_done: bool,
    /// Dernière lecture de `/lol-matchmaking/v1/search` (la page compte elle-même les secondes).
    search_at: Option<Instant>,
    search_cached: Option<(Instant, f64)>,
}

impl Bot {
    pub fn new() -> Bot {
        Bot { human: true, ..Bot::default() }
    }
}

/// Noms des champions et ceux que tu possèdes (ou en rotation gratuite), lus dans le client.
/// `champion-summary.json` (~60-150 Ko) ne change jamais en cours de session : lu une seule fois par connexion.
pub fn load_champions(api: &dyn Api, sh: &Shared) -> Result<(), ApiError> {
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

    let need_summary = {
        let s = sh.lock();
        !s.champions_live || s.names.is_empty()
    };
    let every: Vec<(i64, String)> = if need_summary {
        let summary = api.get("/lol-game-data/assets/v1/champion-summary.json")?.unwrap_or_default();
        summary.as_array().map(Vec::as_slice).unwrap_or(&[]).iter().filter(|c| valid(c)).map(name).collect()
    } else {
        Vec::new()
    };

    if need_summary && every.is_empty() && mine.is_empty() {
        return Ok(()); // client pas encore prêt : on réessaiera
    }
    let mut s = sh.lock();
    let names_changed = if need_summary {
        let names: HashMap<i64, String> =
            if every.is_empty() { mine.iter().cloned().collect() } else { every.iter().cloned().collect() };
        let diff = s.names != names;
        if diff {
            s.names = names;
        }
        diff
    } else {
        false
    };
    let owned: HashSet<i64> = match () {
        _ if !mine.is_empty() => mine.iter().map(|c| c.0).collect(),
        _ if s.champions_live => s.owned.clone(),
        _ => s.names.keys().copied().collect(),
    };
    let changed = !s.champions_live || names_changed || s.owned != owned;
    if changed {
        s.champions_rev += 1;
        s.champions_bin = None;
        s.state_rev += 1;
        s.core_rev = s.state_rev;
    }
    s.champions_live = true;
    s.owned = owned;
    let names = names_changed.then(|| s.names.clone());
    drop(s);
    if changed {
        sh.wake();
    }
    if let Some(names) = names {
        save_names(sh, &names);
    }
    crate::mem::soil();
    Ok(())
}

/// Noms des champions gardés sur le PC, pour ne pas les redemander à internet à chaque lancement.
const NAMES: &str = "champions.json";

fn save_names(sh: &Shared, names: &HashMap<i64, String>) {
    let _ = std::fs::write(sh.file(NAMES), json!(names).to_string());
}

fn saved_names(sh: &Shared) -> HashMap<i64, String> {
    let saved: Value = std::fs::read(sh.file(NAMES)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let names = saved.as_object().into_iter().flatten();
    names.filter_map(|(id, n)| Some((id.parse().ok()?, n.as_str()?.to_string()))).collect()
}

/// Noms des champions pour afficher tes listes même quand League n'est pas lancé : ceux gardés sur le PC,
/// sinon (tout premier lancement) CommunityDragon, la copie publique des fichiers du jeu. Le client les
/// remplace dès qu'il répond.
pub fn preload_names(sh: &Shared) {
    const URL: &str =
        "https://raw.communitydragon.org/latest/plugins/rcp-be-lol-game-data/global/fr_fr/v1/champion-summary.json";
    let mut names = saved_names(sh);
    if names.is_empty() {
        let Some(body) = crate::http::get_url(URL, "application/json", 2 * 1024 * 1024) else { return };
        let Some(Value::Array(list)) = crate::slim::only(&body, &["id", "name"]) else { return };
        names = list
            .iter()
            .filter(|c| (1..10000).contains(&int(c, "id")))
            .filter_map(|c| Some((int(c, "id"), c["name"].as_str()?.to_string())))
            .collect();
        save_names(sh, &names);
    }
    let mut s = sh.lock();
    if !s.champions_live && !names.is_empty() {
        s.owned = names.keys().copied().collect();
        s.names = names;
        s.champions_rev += 1;
        s.champions_bin = None;
        s.state_rev += 1;
        s.core_rev = s.state_rev;
        drop(s);
        sh.wake();
    }
}

/// Tous les combien on relit tes champions possédés (hors partie ; la recherche relit aussi à la demande).
const CHAMPS_EVERY: Duration = Duration::from_secs(60);
/// Pareil quand le client signale lui-même les achats : juste une vérification.
const CHAMPS_EVERY_LIVE: Duration = Duration::from_secs(15 * 60);

/// Boucle principale, ne s'arrête jamais.
/// `guard` : ouvre la fenêtre quand League se lance (rien pour une copie de test).
pub fn run(lcu: &Lcu, sh: &Shared, mut guard: Option<crate::watch::League>) -> ! {
    let mut bot = Bot::new();
    let mut window: Option<Process> = None;
    let mut following = false;
    let mut was_hidden = false;
    loop {
        if let Some(g) = &mut guard {
            g.tick(sh);
        }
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
                if was {
                    crate::riot::forget_failure();
                }
                let status = crate::riot::status();
                let news = s.status != status;
                let changed = was || !s.phase.is_empty() || news;
                s.connected = false;
                s.phase.clear();
                s.summoner.clear();
                s.account.clear();
                s.cs = None;
                s.queue.clear();
                s.queue_id = 0;
                s.back = 0;
                s.queue_time = None;
                s.leader = None;
                s.lobby_roles = None;
                s.queues_cache = None;
                s.status = status.into();
                if changed {
                    s.state_rev += 1;
                    s.core_rev = s.state_rev;
                }
                drop(s);
                if changed {
                    sh.wake();
                }
                if was {
                    sh.log("Client League fermé");
                }
                if news && status == crate::riot::FAILED {
                    sh.log("League ne s'ouvre pas : lance-le à la main");
                }
                lcu.disconnect();
                bot = Bot::new();
                following = false;
                2000
            }
            _ => {
                // Le client répond : à lui de nous prévenir maintenant.
                if !following && sh.connected() {
                    following = true;
                    lcu.follow();
                }
                bot.pause(lcu.live())
            }
        };
        crate::hide::tick(sh);
        // Fenêtre cachée exprès : c'est la fin du client lui-même qui compte.
        let hidden = crate::hide::on();
        if std::mem::replace(&mut was_hidden, hidden) != hidden {
            window = None;
        }
        if window.is_none() && lcu.is_connected() {
            window = if hidden { Process::league_client() } else { Process::league_window() };
        }
        crate::mem::tidy();
        // On attend la suite en guettant la fermeture de la fenêtre de League : fermée hors partie
        // (en partie, League peut la fermer lui-même), c'est qu'on a quitté League.
        if crate::live::sleep(window.as_ref(), wait) {
            window = None;
            if matches!(bot.last_phase.as_deref(), None | Some("None" | "Lobby" | "EndOfGame")) {
                lcu.disconnect();
            }
        }
    }
}

/// Temps jusqu'à la fin d'un délai commencé, au plus `max` (délai fini ou absent : `max`).
fn soonest(delay: Option<(Instant, Duration)>, max: u64) -> u64 {
    match delay.and_then(|(since, wait)| wait.checked_sub(since.elapsed())) {
        Some(left) if !left.is_zero() => (left.as_millis() as u64 + 1).min(max),
        _ => max,
    }
}

/// Une lecture secondaire en panne ne doit pas arrêter le tour (seule la déconnexion compte).
fn soft<T: Default>(r: Result<T, ApiError>) -> Result<T, ApiError> {
    match r {
        Err(ApiError::Http(_)) => Ok(T::default()),
        r => r,
    }
}

impl Bot {
    /// Temps avant le prochain tour (ms), si rien ne réveille le robot d'ici là. `live` : le client
    /// prévient des changements, on ne repasse que pour les délais du robot et par sécurité.
    fn pause(&self, live: bool) -> u64 {
        match self.last_phase.as_deref() {
            // Réveil pile à la fin du délai voulu, au lieu du tour suivant.
            Some("ReadyCheck") => soonest(self.found, 500),
            Some("ChampSelect") => soonest(self.last_call, soonest(self.turn.map(|t| (t.1, t.2)), soonest(self.cs_start, 1000))),
            Some("Lobby" | "Matchmaking") if !live => 1000,
            // Une partie trouvée s'accepte en dix secondes : même une alerte perdue ne la fait pas rater.
            Some("Matchmaking") => 4000,
            // Les étapes de fin de partie se suivent sans que le client prévienne.
            Some("WaitingForStats" | "PreEndOfGame") => 1000,
            // Fin de partie classée : on guette les LP.
            _ if !live || self.history.waiting() => 2000,
            Some("GameStart" | "InProgress" | "Reconnect") => 30_000,
            _ if self.social_due => 2000,
            _ => 15_000,
        }
    }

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
                // Autre compte (ou client relancé) : on relit ses champions possédés.
                s.champions_live = false;
                s.queues_cache = None;
                s.summoner = name;
                s.account = me["puuid"].as_str().unwrap_or("").to_string();
                s.state_rev += 1;
                s.core_rev = s.state_rev;
            }
            sh.wake();
            sh.log("Connecté au client League");
        }

        let phase = api
            .get("/lol-gameflow/v1/gameflow-phase")?
            .and_then(|v| v.as_str().map(String::from))
            .unwrap_or_else(|| "None".into());
        let in_game_now = matches!(phase.as_str(), "GameStart" | "InProgress" | "Reconnect");

        // Champion acheté pendant qu'AFK Pick tourne : on relit la liste régulièrement (jamais en partie).
        let every = if api.live() { CHAMPS_EVERY_LIVE } else { CHAMPS_EVERY };
        let stale = self.champs_at.is_none_or(|t| t.elapsed() >= every) || (!in_game_now && api.owned_changed());
        if phase != "ReadyCheck" && (!sh.lock().champions_live || (!in_game_now && stale)) {
            self.champs_at = Some(Instant::now());
            soft(load_champions(api, sh))?;
        }

        // Messages : signalés tout de suite, même en partie (la page ne les lit que si elle est visible).
        if api.chat_changed() {
            sh.chat_changed();
        }

        // Amis : au plus toutes les deux secondes, et jamais en partie (personne ne les regarde).
        if !in_game_now {
            self.social_due |= !api.live() || api.social_changed();
            let every = Duration::from_secs(if api.live() { 2 } else { 15 });
            if self.social_due && self.social_at.is_none_or(|t| t.elapsed() >= every) {
                (self.social_at, self.social_due) = (Some(Instant::now()), false);
                crate::social::changed(sh);
                if !api.live() {
                    sh.chat_changed();
                }
            }
        }

        let mut core_changed = false;
        if self.last_phase.as_deref() != Some(phase.as_str()) {
            if phase != "ChampSelect" {
                self.cs_key = None;
                self.cs_pickable = None;
                self.cs_bannable = None;
                sh.lock().cs = None;
            }
            if phase == "Lobby" {
                self.lobby_done = None;
            }
            self.found = None;
            self.phase_session_done = false;
            self.search_at = None;
            self.search_cached = None;
            sh.lock().lobby_roles = None;
            // Fenêtre réduite pendant la partie ; à la fin, elle revient sur l'historique de cette partie.
            let in_game = |p: &str| matches!(p, "GameStart" | "InProgress" | "Reconnect");
            let was = self.last_phase.as_deref().is_some_and(in_game);
            if in_game(&phase) && !was {
                // AFK Pick ouvert en pleine partie : elle a déjà commencé, rien à rappeler.
                if sh.config().0.sound && self.last_phase.is_some() {
                    crate::alert::loading();
                }
                if sh.config().0.hide_in_game {
                    crate::app::game(true);
                }
            } else if was && !in_game(&phase) {
                crate::alert::stop(crate::alert::LOADING);
                if finished(&phase) {
                    let id = self.history.game().or_else(|| crate::history::game_id(api));
                    // League annonce la fin alors que le jeu montre encore « Victoire » et son bouton « Continuer ».
                    std::thread::spawn(move || {
                        game_closed(|| crate::lcu::process_running("League of Legends.exe"), Duration::from_millis(300));
                        crate::app::ended(id.unwrap_or(0));
                    });
                } else {
                    crate::app::game(false);
                }
            }
            if phase == "ReadyCheck" && self.last_phase.is_some() {
                crate::alert::found();
            } else if self.last_phase.as_deref() == Some("ChampSelect") {
                crate::alert::stop(crate::alert::SELECT);
            }
            // League est caché : c'est AFK Pick qui vient devant quand il faut quelqu'un.
            if crate::hide::on() && self.last_phase.is_some() {
                let c = sh.config().0;
                if (phase == "ReadyCheck" && !c.accept) || (phase == "ChampSelect" && !(c.ban && c.pick)) {
                    crate::app::show();
                }
            }
            self.last_phase = Some(phase.clone());
            core_changed = true;
        }
        {
            let mut s = sh.lock();
            if s.phase != phase {
                s.phase = phase.clone();
                core_changed = true;
            }
            if core_changed {
                s.state_rev += 1;
                s.core_rev = s.state_rev;
            }
        }
        if core_changed {
            sh.wake();
        }

        // Partie trouvée : on accepte d'abord, sans rien lire d'autre dans le client. Sans session ni salon,
        // ces deux appels ne demandent rien : ils effacent juste le temps de file et le chef du groupe.
        if phase == "ReadyCheck" {
            self.queue_info(api, sh, &phase, None)?;
            self.leader(api, sh, None)?;
            return self.ready_check(api, sh, sh.config().0.accept);
        }

        // Lecture unique de /lol-gameflow/v1/session par phase (partagée entre queue_info et history::Tracker,
        // et jamais relue en boucle pendant InProgress ou ChampSelect → économise ~54 Mo par partie).
        let need_session = matches!(phase.as_str(), "Lobby" | "Matchmaking")
            || ((in_game_now || phase == "ChampSelect") && !self.phase_session_done);
        let session = if need_session {
            let s = soft(api.get("/lol-gameflow/v1/session"))?;
            if (in_game_now || phase == "ChampSelect") && s.is_some() {
                self.phase_session_done = true;
            }
            s
        } else {
            None
        };

        self.history.tick(api, sh, &phase, session.as_ref());
        crate::honor::back(api, sh, &phase);
        // Sans sa fenêtre, League attendrait pour toujours les étapes qu'elle seule termine (« clash »).
        if phase == "PreEndOfGame" && crate::hide::on() {
            crate::honor::pass(api, false);
        }
        soft(self.queue_info(api, sh, &phase, session.as_ref()))?;

        // Lecture unique de /lol-lobby/v2/lobby (partagée entre leader et sync_lobby_roles).
        let lobby = match phase.as_str() {
            "Lobby" | "Matchmaking" => api.get("/lol-lobby/v2/lobby")?,
            _ => None,
        };
        self.leader(api, sh, lobby.as_ref())?;

        let (cfg, _) = sh.config();
        if (cfg.pick || cfg.runes_when_off) && self.autorunes != Some(cfg.runes_on) {
            let switched = self.autorunes.is_some();
            self.autorunes = Some(cfg.runes_on);
            self.auto_runes(api, sh, cfg.runes_on, switched)?;
        }

        match phase.as_str() {
            "Lobby" => {
                sh.set_status("Dans le salon");
                self.sync_lobby_roles(api, sh, &cfg, lobby.as_ref())?;
            }
            "Matchmaking" => sh.set_status("En file"),
            "ChampSelect" => self.champ_select(api, sh, &cfg)?,
            "GameStart" | "InProgress" | "Reconnect" => sh.set_status("En partie"),
            "WaitingForStats" | "PreEndOfGame" | "EndOfGame" => sh.set_status("Fin de partie"),
            _ => sh.set_status("Ouvre un salon dans League"),
        }
        Ok(())
    }

    /// Mode de jeu affiché dans le client, et temps passé en file pendant la recherche.
    fn queue_info(&mut self, api: &dyn Api, sh: &Shared, phase: &str, session: Option<&Value>) -> Result<(), ApiError> {
        let active = matches!(
            phase,
            "Lobby" | "Matchmaking" | "ReadyCheck" | "ChampSelect" | "GameStart" | "InProgress" | "Reconnect"
        );
        let in_game = matches!(phase, "GameStart" | "InProgress" | "Reconnect");
        let (queue, queue_id) = if let Some(session) = session {
            let q = &session["gameData"]["queue"];
            let name = [&q["description"], &q["shortName"], &session["map"]["name"]]
                .into_iter()
                .filter_map(Value::as_str)
                .find(|s| !s.is_empty())
                .unwrap_or("")
                .to_string();
            (Some(name), Some(q["id"].as_i64().unwrap_or(0)))
        } else if active && in_game {
            // Déjà lu au début de la partie : on garde la valeur actuelle.
            (None, None)
        } else if !active {
            (Some(String::new()), Some(0))
        } else {
            (None, None)
        };
        if let Some(qid) = queue_id {
            // Mode du salon changé (depuis AFK Pick ou le client) : nouveau salon, on y remet tes rôles.
            if phase == "Lobby" && qid != self.lobby_queue {
                self.lobby_done = None;
            }
            self.lobby_queue = qid;
        }
        let time = if phase == "Matchmaking" {
            // La page incrémente elle-même le chrono : on ne relit `/lol-matchmaking/v1/search`
            // qu'à l'entrée en file puis toutes les 25 s (ou sans WebSocket).
            let need = !api.live() || self.search_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(25));
            if need {
                self.search_cached = api.get("/lol-matchmaking/v1/search")?.and_then(|s| {
                    let spent = Duration::try_from_secs_f64(s["timeInQueue"].as_f64()?).ok()?;
                    let now = Instant::now();
                    Some((now.checked_sub(spent).unwrap_or(now), s["estimatedQueueTime"].as_f64().unwrap_or(0.0)))
                });
                self.search_at = Some(Instant::now());
            }
            self.search_cached
        } else {
            None
        };
        let mut notify = false;
        {
            let mut s = sh.lock();
            let mut core = false;
            if let Some(q) = queue
                && s.queue != q
            {
                s.queue = q;
                core = true;
            }
            if let Some(qid) = queue_id
                && s.queue_id != qid
            {
                s.queue_id = qid;
                core = true;
            }
            let same_qt = match (s.queue_time, time) {
                (None, None) => true,
                // Le client arrondit : un écart d'une seconde n'est pas un changement.
                (Some((a, x)), Some((b, y))) => a.max(b) - a.min(b) < Duration::from_millis(1500) && x as u64 == y as u64,
                _ => false,
            };
            if !same_qt {
                // Passage Some<->None touche le layout (core), sinon seulement le chrono (delta 7 octets !).
                if s.queue_time.is_some() != time.is_some() {
                    core = true;
                }
                s.queue_time = time;
                s.state_rev += 1;
                notify = true;
            }
            if core {
                if !notify {
                    s.state_rev += 1;
                }
                s.core_rev = s.state_rev;
                notify = true;
            }
        }
        if notify {
            sh.wake();
        }
        Ok(())
    }

    /// Chef du groupe, quand ce n'est pas toi : le bouton « Lancer la file » ne marche que pour lui.
    fn leader(&mut self, api: &dyn Api, sh: &Shared, lobby: Option<&Value>) -> Result<(), ApiError> {
        let leader = match lobby {
            Some(lobby) if !flag(&lobby["localMember"], "isLeader") => {
                let puuid = lobby["members"]
                    .as_array()
                    .and_then(|m| m.iter().find(|x| flag(x, "isLeader")))
                    .and_then(|x| x["puuid"].as_str())
                    .unwrap_or("")
                    .to_string();
                Some(self.player_name(api, &puuid)?)
            }
            _ => None,
        };
        let mut s = sh.lock();
        if s.leader != leader {
            s.leader = leader;
            s.state_rev += 1;
            s.core_rev = s.state_rev;
            drop(s);
            sh.wake();
        }
        Ok(())
    }

    fn player_name(&mut self, api: &dyn Api, puuid: &str) -> Result<String, ApiError> {
        if puuid.is_empty() {
            return Ok(String::new());
        }
        if let Some(n) = self.player_names.get(puuid) {
            return Ok(n.clone());
        }
        let who = api.get(&format!("/lol-summoner/v2/summoners/puuid/{puuid}"))?.unwrap_or_default();
        let name = who["gameName"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or(who["displayName"].as_str())
            .unwrap_or("")
            .to_string();
        self.player_names.insert(puuid.to_string(), name.clone());
        Ok(name)
    }

    /// Règle les deux rôles du salon, une fois par salon et par choix de rôles,
    /// pour ne pas écraser ce que tu changes à la main dans le client.
    fn sync_lobby_roles(&mut self, api: &dyn Api, sh: &Shared, cfg: &Config, lobby: Option<&Value>) -> Result<(), ApiError> {
        let [r1, r2] = &cfg.roles;
        let key = (r1.clone(), r2.clone());
        if self.lobby_done.as_ref() == Some(&key) {
            return Ok(());
        }
        let Some(lobby) = lobby else { return Ok(()) };
        if !flag(&lobby["gameConfig"], "showPositionSelector") {
            let mut s = sh.lock();
            if s.lobby_roles.is_some() {
                s.lobby_roles = None;
                s.state_rev += 1;
                s.core_rev = s.state_rev;
                drop(s);
                sh.wake();
            }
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
        {
            let mut s = sh.lock();
            s.lobby_roles = Some([r1.clone(), r2.clone()]);
            s.state_rev += 1;
            s.core_rev = s.state_rev;
        }
        sh.wake();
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
            sh.set_status("Partie trouvée, à toi d'accepter");
            return Ok(());
        }
        // Une à deux secondes avant d'accepter : le temps de voir la partie et de la refuser soi-même.
        // Le client laisse une dizaine de secondes : arrivé en cours de route, on n'attend pas.
        let (since, wait) = *self.found.get_or_insert((Instant::now(), self.jitter(1000, 2000)));
        if since.elapsed() < wait && rc["timer"].as_f64().unwrap_or(0.0) < 5.0 {
            sh.set_status("Partie trouvée");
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
        let key = format!("{}|{}", s["gameId"], s["id"]);
        if self.cs_key.as_deref() != Some(key.as_str()) {
            self.act = (0, 0);
            self.places.clear();
            let mut l = sh.lock();
            l.cs_manual = [false; 2];
            l.rune_edit = None;
        }
        let mut view = cs_view(&s);
        name_allies(&s, &mut self.places, &mut view);
        self.act = (0, 0);
        self.last_call = None;
        let done = self.play(api, sh, cfg, &s, &mut view, key);
        self.publish(sh, &mut view);
        done
    }

    fn publish(&mut self, sh: &Shared, view: &mut Value) {
        view["act"] = json!([self.act.0, self.act.1]);
        let mut l = sh.lock();
        self.history.skin = int(view, "skin");
        if l.cs.as_ref() != Some(&*view) {
            let before = l.cs.replace(view.clone());
            l.state_rev += 1;
            l.core_rev = l.state_rev;
            drop(l);
            if let Some(before) = before {
                crate::alert::selection(&before, view);
            }
            sh.wake();
        }
    }

    fn play(&mut self, api: &dyn Api, sh: &Shared, cfg: &Config, s: &Value, view: &mut Value, key: String) -> Result<(), ApiError> {
        let cell = s["localPlayerCellId"].as_i64().unwrap_or(-1);
        let me = arr(s, "myTeam").iter().find(|p| p["cellId"].as_i64() == Some(cell)).unwrap_or(&Value::Null);
        let role = me["assignedPosition"].as_str().unwrap_or("").to_uppercase();

        if self.cs_key.as_deref() != Some(key.as_str()) {
            self.cs_key = Some(key);
            self.cfg_seen = Some(cfg.clone());
            self.edit_seen = None;
            self.asked = false;
            self.cs_pickable = None;
            self.cs_bannable = None;
            self.my_hover = 0;
            self.user_override = false;
            self.locked = false;
            self.my_ban = 0;
            self.ban_warned = false;
            self.warned = false;
            self.hover_refused = None;
            self.lock_tries = 0;
            self.refused.clear();
            self.turn = None;
            self.cs_start = Some((Instant::now(), self.jitter(1500, 3000)));
            self.seed = mix(std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0));
            self.locked_at = None;
            self.locked_champ = 0;
            self.cs_role = role.clone();
            self.runes_champ = 0;
            self.runes_put = false;
            self.game_page_ready = false;
            self.spells_done = false;
            self.spells_tries = 0;
            self.spells_want = None;
            (self.skin_champ, self.skin_tries) = (0, 0);
            sh.log(format!("Sélection des champions, rôle : {}", role_name(&role).unwrap_or("libre")));
            // Ta page choisie la partie d'avant a coupé les runes du jeu dans le client : on les remet,
            // tout de suite (après, ça passerait par-dessus la page mise pour ton pré-choix).
            self.autorunes = None;
            if cfg.pick || cfg.runes_when_off {
                self.auto_runes(api, sh, cfg.runes_on, false)?;
                self.autorunes = Some(cfg.runes_on);
            }
        }
        if self.cfg_seen.as_ref() != Some(cfg) {
            // Réglage changé pendant la sélection (sorts, runes…) : on refait, avec le nouveau choix.
            if let Some(old) = self.cfg_seen.replace(cfg.clone()) {
                self.asked |= old.spells != cfg.spells || old.runes != cfg.runes;
                if old.spells != cfg.spells || old.flash != cfg.flash {
                    (self.spells_done, self.spells_tries, self.spells_want) = (false, 0, None);
                }
                if old.runes != cfg.runes || old.runes_on != cfg.runes_on {
                    self.runes_champ = 0;
                }
            }
        }
        // Runes du jeu modifiées (ou remises comme avant) : une nouvelle page.
        let edit = sh.lock().rune_edit.clone();
        if self.edit_seen != edit {
            self.edit_seen = edit;
            self.asked = true;
            self.runes_champ = 0;
        }
        if role != self.cs_role {
            self.cs_role = role.clone();
            // Rôle échangé, même après le verrouillage : tes sorts sont refaits (Châtiment en jungle).
            (self.spells_done, self.spells_tries, self.spells_want) = (false, 0, None);
            sh.log(format!("Nouveau rôle : {}", role_name(&role).unwrap_or("libre")));
        }
        let prefix = match role_name(&role) {
            Some(r) => format!("Sélection des champions ({r})"),
            None => "Sélection des champions".to_string(),
        };

        // Ton tour de bannir (en classé, tout le monde bannit en même temps).
        let ban_turn = actions(s)
            .filter(|a| mine(a, cell) && a["type"] == "ban" && live(s, a))
            .last()
            .cloned();
        // Ton action de pick pas encore terminée. Tant qu'elle existe, un champion sur ta case
        // n'est qu'un survol : on ne le considère verrouillé qu'une fois l'action terminée.
        let my_pick = actions(s).find(|a| mine(a, cell) && a["type"] == "pick" && !flag(a, "completed")).cloned();
        let my_champion = int(me, "championId");
        // Désactivé : tes runes et sorts quand même, sur le champion que tu as pris toi-même.
        let loadout = cfg.pick || cfg.runes_when_off || self.asked;
        if my_pick.is_none() && ban_turn.is_none() {
            if my_champion != 0 {
                if !self.locked {
                    self.locked = true;
                    self.locked_at = Some(Instant::now());
                    self.locked_champ = my_champion;
                    self.runes_done = false;
                    self.runes_tries = 0;
                    sh.log(format!("{} verrouillé", sh.name(my_champion)));
                } else if self.locked_champ != my_champion {
                    // Échange de champion avec un allié : on refait ses runes et ses sorts.
                    self.locked_champ = my_champion;
                    self.locked_at = Some(Instant::now());
                    self.spells_done = false;
                    self.spells_tries = 0;
                    self.spells_want = None;
                    (self.skin_champ, self.skin_tries) = (0, 0);
                    sh.log(format!("Échange : tu joues {}", sh.name(my_champion)));
                }
                sh.set_status(format!("{} verrouillé, la partie va se lancer", sh.name(my_champion)));
                self.publish(sh, view);
                if loadout {
                    self.spells(api, sh, cfg, my_champion, &me.clone(), &role.to_lowercase())?;
                    self.skin(api, sh, cfg, my_champion, int(me, "selectedSkinId"))?;
                }
                if loadout && cfg.runes_on {
                    self.runes(api, sh, cfg, my_champion, &role.to_lowercase(), true)?;
                }
            } else {
                sh.set_status(prefix);
            }
            return Ok(());
        }
        // Champion survolé pour l'instant (avant ton tour, le client le range dans « championPickIntent »).
        let hovered = match my_champion {
            0 => int(me, "championPickIntent"),
            c => c,
        };
        // Temps restant dans la phase en cours : on n'attend jamais au point de le rater.
        // Le client donne le temps restant à l'instant « internalNowInEpochMs » (même horloge que ce PC).
        let timer = &s["timer"];
        let elapsed = timer["internalNowInEpochMs"].as_f64().map_or(0.0, |at| (epoch_ms() as f64 - at).max(0.0));
        let time_left = timer["adjustedTimeLeftInPhase"].as_f64().map_or(f64::MAX, |t| t - elapsed);
        let turn_id = ban_turn.as_ref().or(my_pick.as_ref().filter(|p| flag(p, "isInProgress"))).map(|a| int(a, "id"));
        // Tant que tu as la main, le délai repart : si tu la rends, rien ne part dans la seconde.
        let yours = turn_id.is_some() && sh.lock().cs_manual[ban_turn.is_none() as usize];
        if turn_id.is_some() && (yours || self.turn.map(|t| t.0) != turn_id) {
            // Un humain met quelques secondes à réagir : on fait pareil, le temps de te laisser prendre la main.
            let most = Duration::from_millis((time_left - NEVER_UNDER).clamp(0.0, 60_000.0) as u64);
            self.turn = Some((turn_id.unwrap_or(0), Instant::now(), self.jitter(4500, 6000).min(most)));
        }
        let (turn_ready, at) = match self.turn {
            Some((id, since, wait)) if Some(id) == turn_id => {
                let left = wait.saturating_sub(since.elapsed());
                // Arrondi : le même moment à chaque passage, à quelques millisecondes près.
                (left.is_zero() || time_left < NEVER_UNDER - 1000.0, (epoch_ms() + left.as_millis() as i64 + 50) / 100 * 100)
            }
            _ => (true, 0),
        };
        let manual = sh.lock().cs_manual;
        // Tu as pris la main : on ne touche à rien, sauf si le temps s'achève.
        let last_call = time_left < LAST_CALL;
        if turn_id.is_some() && time_left < 1e9 {
            self.last_call = Some((Instant::now(), Duration::from_millis((time_left - LAST_CALL).max(0.0) as u64)));
        }
        let turn = Turn { ready: turn_ready, at, last_call };

        // D'abord le pick : pré-choisi dès les premières secondes (tes alliés le voient et ne le
        // bannissent pas), verrouillé à ton tour.
        let pick = match &my_pick {
            Some(p) if cfg.pick && !manual[1] => self.pick(api, sh, s, cell, me, p, cfg, &role, ban_turn.is_none(), turn)?,
            Some(p) => {
                if ban_turn.is_none() {
                    sh.set_status(prefix);
                    if manual[1] && flag(p, "isInProgress") {
                        self.lock_mine(api, sh, p, last_call)?;
                    }
                }
                hovered
            }
            None => 0,
        };
        if let Some(act) = &ban_turn {
            if cfg.ban && !manual[0] {
                self.ban(api, sh, s, cell, cfg, act, pick, turn)?;
            } else {
                sh.set_status("À toi de bannir");
                if manual[0] {
                    self.lock_mine(api, sh, act, last_call)?;
                }
            }
        }
        self.publish(sh, view);
        // Les runes en dernier, dès le pré-choix : elles ne retardent jamais un pick ni un ban.
        let next = if pick > 0 { pick } else { hovered };
        if loadout && cfg.runes_on && next > 0 {
            self.runes(api, sh, cfg, next, &role.to_lowercase(), false)?;
        }
        Ok(())
    }

    /// Tu as pris la main et le chrono arrive à zéro : on valide le champion que tu as affiché, jamais un autre.
    fn lock_mine(&mut self, api: &dyn Api, sh: &Shared, act: &Value, last_call: bool) -> Result<(), ApiError> {
        if !last_call {
            return Ok(());
        }
        // Relu à l'instant : tu as pu en changer depuis.
        let _hand = sh.hand();
        let now = api.get(SESSION)?.unwrap_or_default();
        let Some(act) = actions(&now).find(|a| a["id"] == act["id"] && !flag(a, "completed")) else { return Ok(()) };
        let champ = int(act, "championId");
        if champ <= 0 {
            return Ok(());
        }
        match api.call("PATCH", &format!("{SESSION}/actions/{}", int(act, "id")), Some(&lock_body(champ))) {
            Ok(_) => sh.log(format!("Temps écoulé : {} validé", sh.name(champ))),
            Err(ApiError::Http(_)) => {}
            Err(e) => return Err(e),
        }
        Ok(())
    }

    /// Runes du jeu par défaut : le client sait mettre tout seul la page recommandée quand tu
    /// verrouilles, mais ce réglage est éteint d'origine. On l'allume une fois par connexion.
    /// Runes du jeu dans le client : on les allume (au besoin, à chaque sélection).
    /// Runes désactivées dans AFK Pick : on n'y touche plus ; si tu viens de les couper (`switched`),
    /// on éteint aussi ce mode du client pour laisser la place à une autre appli.
    /// Le client ne sait que l'allumer : pour l'éteindre, il suffit de choisir une page (la page active).
    fn auto_runes(&mut self, api: &dyn Api, sh: &Shared, on: bool, switched: bool) -> Result<(), ApiError> {
        const PATH: &str = "/lol-perks/v1/rune-recommender-auto-select";
        if !on && !switched {
            return Ok(());
        }
        if api.get(PATH)? != Some(Value::Bool(!on)) {
            return Ok(());
        }
        let done = if on {
            api.call("POST", PATH, Some(&Value::Bool(true)))
        } else {
            match api.get("/lol-perks/v1/currentpage")?.and_then(|p| p["id"].as_i64()) {
                Some(id) => api.call("PUT", "/lol-perks/v1/currentpage", Some(&json!(id))),
                None => return Ok(()),
            }
        };
        match done {
            Ok(_) if !on => sh.log("AFK Pick ne touche plus aux runes"),
            Ok(_) => {}
            Err(ApiError::Http(_)) => sh.log("Le client refuse de changer le réglage des runes"),
            Err(e) => return Err(e),
        }
        Ok(())
    }

    /// Dès que ton champion est pré-choisi : ta page de runes choisie pour lui sur ce compte (voir
    /// `Config::rune_choice`), sinon celle du jeu. Le client sait mettre la sienne tout seul, mais
    /// seulement six secondes avant le lancement : on la met nous-mêmes, sauf dans les modes sans poste.
    /// Une fois verrouillé, on vérifie pendant un instant que le client n'a pas mis la sienne
    /// par-dessus. Le journal dit quelle page est active.
    fn runes(&mut self, api: &dyn Api, sh: &Shared, cfg: &Config, champ: i64, pos: &str, locked: bool) -> Result<(), ApiError> {
        if self.runes_champ != champ || self.runes_pos != pos {
            self.runes_champ = champ;
            self.runes_pos = pos.to_string();
            self.game_page_ready = false;
            self.runes_done = false;
            self.runes_tries = 0;
            self.runes_seen = false;
        }
        if self.runes_done {
            return Ok(());
        }
        let wait = if self.human { Duration::from_millis(2500) } else { Duration::ZERO };
        let settled = !locked || self.locked_at.is_some_and(|t| t.elapsed() >= wait);
        let current = api.get("/lol-perks/v1/currentpage")?.unwrap_or_default();
        let current_name = current["name"].as_str().unwrap_or("").to_string();
        let pages: Vec<(i64, String)> = api
            .get("/lol-perks/v1/pages")?
            .as_ref()
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[])
            .iter()
            .filter(|p| crate::lcu::is_user_page(p))
            .filter_map(|p| Some((p["id"].as_i64()?, p["name"].as_str().unwrap_or("").to_string())))
            .collect();
        let account = sh.lock().account.clone();
        let choice = cfg.rune_choice(&account, champ, &pages);
        let game = choice == RuneChoice::Game;
        let page = match choice {
            RuneChoice::Page(id) => id,
            RuneChoice::Game if self.game_page_ready || self.make_game_page(api, sh, champ, pos, cfg.game_rune(&account, champ))? => self.game_page,
            RuneChoice::Game => {
                self.game_runes_back(api, sh)?;
                self.runes_done = settled;
                // Avant le verrouillage, le client n'a pas encore mis les siennes.
                if locked && settled && !current_name.is_empty() {
                    sh.log(format!("Runes du jeu : {current_name}"));
                }
                return Ok(());
            }
            RuneChoice::Missing(name) => {
                self.game_runes_back(api, sh)?;
                self.runes_done = true;
                if !std::mem::replace(&mut self.runes_seen, true) {
                    sh.log(match name.as_str() {
                        "" => "Ta page de runes n'existe plus : runes du jeu gardées".to_string(),
                        _ => format!("Ta page de runes « {name} » n'existe plus : runes du jeu gardées"),
                    });
                }
                return Ok(());
            }
        };
        let current_id = current["id"].as_i64();
        // On choisit la page même si elle est déjà active (deux parties de suite avec le même champion) :
        // c'est ce qui empêche le client de mettre les siennes à la place juste avant le lancement.
        if current_id == Some(page) && self.runes_put {
            self.runes_done = settled;
            if !std::mem::replace(&mut self.runes_seen, true) {
                sh.log(format!("{} : {current_name}", if game { "Runes du jeu" } else { "Runes" }));
            }
            return Ok(());
        }
        // Tu as pris une autre de tes pages après coup (ou d'autres runes que celles du jeu) : on respecte ton choix.
        if self.runes_seen && (game || pages.iter().any(|p| Some(p.0) == current_id && p.0 != page)) {
            self.runes_done = true;
            sh.log(format!("Runes choisies à la main : {current_name}"));
            return Ok(());
        }
        if self.runes_tries >= 3 {
            self.runes_done = true;
            sh.log("Le client n'a pas pris ta page de runes");
            return Ok(());
        }
        self.runes_tries += 1;
        match api.call("PUT", "/lol-perks/v1/currentpage", Some(&json!(page))) {
            Ok(_) => self.runes_put = true, // vérifié au prochain passage
            Err(ApiError::Http(_)) => {
                self.runes_done = true;
                sh.log("Ta page de runes n'existe plus : runes du jeu gardées");
            }
            Err(e) => return Err(e),
        }
        Ok(())
    }

    /// Crée la page des runes recommandées par le jeu pour ce champion à ce poste, comme le client le
    /// fait lui-même (page temporaire) : la proposition `want`, sinon la première (autre poste, nouveau patch),
    /// avec tes changements si tu l'as modifiée. Faux si le jeu n'en donne pas ou la refuse.
    fn make_game_page(&mut self, api: &dyn Api, sh: &Shared, champ: i64, pos: &str, want: &str) -> Result<bool, ApiError> {
        if pos.is_empty() {
            return Ok(false);
        }
        // Un refus du client n'est pas grave : il mettra ses runes lui-même avant le lancement.
        let soft = |r: Result<Option<Value>, ApiError>| match r {
            Err(ApiError::Http(_)) => Ok(None),
            r => r,
        };
        let list = soft(api.get(&format!("/lol-perks/v1/recommended-pages/champion/{champ}/position/{pos}/map/11")))?;
        let list = list.as_ref().and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
        let Some(rec) = list.iter().find(|r| r["recommendationId"] == want).or(list.first()) else { return Ok(false) };
        let edit = self.edit_seen.as_ref().filter(|e| e.champ == champ && rec["recommendationId"] == e.rec.as_str());
        let (main, sub, perks) = match edit {
            Some(e) => (e.main, e.sub, e.perks.clone()),
            None => (int(rec, "primaryPerkStyleId"), int(rec, "secondaryPerkStyleId"), arr(rec, "perks").iter().map(|p| int(p, "id")).collect()),
        };
        let name = format!("{} - {}", sh.name(champ), rec["keystone"]["name"].as_str().unwrap_or("Runes du jeu"));
        let body = json!({
            "name": name, "current": true, "isTemporary": true,
            "primaryStyleId": main, "subStyleId": sub,
            "selectedPerkIds": perks,
            "runeRecommendationId": rec["recommendationId"], "recommendationChampionId": champ,
        });
        let made = soft(api.call("POST", "/lol-perks/v1/pages", Some(&body)))?;
        let Some(id) = made.as_ref().and_then(|p| p["id"].as_i64()).filter(|&id| id > 0) else {
            if edit.is_some() {
                sh.log("Le client refuse tes runes modifiées");
            }
            return Ok(false);
        };
        if edit.is_some() {
            sh.log("Runes du jeu modifiées");
        }
        let old = std::mem::replace(&mut self.game_page, id);
        self.game_page_ready = true;
        // Celle qu'on avait faite avant (autre champion, autre proposition) ne sert plus.
        if old != 0 && old != id {
            soft(api.call("DELETE", &format!("/lol-perks/v1/pages/{old}"), None))?;
        }
        Ok(true)
    }

    /// Une page mise pour un autre champion a coupé les runes du jeu dans le client : on les rallume.
    fn game_runes_back(&mut self, api: &dyn Api, sh: &Shared) -> Result<(), ApiError> {
        if self.runes_put {
            self.auto_runes(api, sh, true, false)?;
            self.runes_put = false;
        }
        Ok(())
    }

    /// Une fois ton champion verrouillé, les sorts : ceux choisis pour lui (sinon ceux du client),
    /// avec Châtiment obligatoire en jungle (et retiré ailleurs), et Saut éclair sur ta touche.
    fn spells(&mut self, api: &dyn Api, sh: &Shared, cfg: &Config, champ: i64, me: &Value, pos: &str) -> Result<(), ApiError> {
        if self.spells_done || self.locked_at.is_none() {
            return Ok(());
        }
        let current = [me["spell1Id"].as_i64().unwrap_or(0), me["spell2Id"].as_i64().unwrap_or(0)];
        if self.spells_want.is_none() {
            // Les sorts de ce champion dans la liste de ton poste, sinon dans une autre de tes listes.
            let chosen = cfg
                .spells
                .get(&format!("{}:{champ}", pos.to_uppercase()))
                .or_else(|| cfg.spells.get(&format!("FILL:{champ}")).filter(|_| pos.is_empty()))
                .or_else(|| {
                    // Sans poste (ARAM…), Châtiment et Téléportation n'existent pas.
                    let fits = |v: &[i64; 2]| !pos.is_empty() || !v.iter().any(|s| [SMITE, TELEPORT].contains(s));
                    cfg.spells.iter().find(|(k, v)| k.ends_with(&format!(":{champ}")) && !k.starts_with("FILL") && fits(v)).map(|(_, v)| v)
                })
                .copied();
            let mut want = chosen.unwrap_or(current);
            // Une seule case choisie : l'autre reste celle de League.
            for i in [0, 1] {
                if want[i] == 0 {
                    want[i] = if current[i] != want[1 - i] { current[i] } else { current[1 - i] };
                }
            }
            if want.contains(&0) {
                self.spells_done = true;
                return Ok(());
            }
            if pos == "jungle" && !want.contains(&SMITE) {
                // Châtiment à la place du sort qui n'est pas Saut éclair.
                let i = if want[1] == FLASH { 0 } else { 1 };
                want[i] = SMITE;
            } else if !pos.is_empty() && pos != "jungle" && want.contains(&SMITE) {
                let i = if want[0] == SMITE { 0 } else { 1 };
                want[i] = self.recommended_spell(api, champ, pos, want[1 - i])?;
            }
            // Des sorts choisis pour ce champion restent dans leurs cases, même Saut éclair.
            if let (None, Some(key), Some(i)) = (chosen, cfg.flash, want.iter().position(|&s| s == FLASH))
                && i != key
            {
                want.swap(0, 1);
            }
            self.spells_want = Some((want, chosen.is_some() || want != current));
        }
        let Some(([d, f], log)) = self.spells_want else { return Ok(()) };
        if current == [d, f] {
            self.spells_done = true;
            if log {
                sh.log(format!("Sorts : {} et {}", spell_name(d), spell_name(f)));
            }
            return Ok(());
        }
        if self.spells_tries >= 3 {
            self.spells_done = true;
            sh.log("Le client n'a pas pris tes sorts");
            return Ok(());
        }
        self.spells_tries += 1;
        let body = json!({ "spell1Id": d, "spell2Id": f });
        match api.call("PATCH", "/lol-champ-select/v1/session/my-selection", Some(&body)) {
            Ok(_) => {} // vérifié au prochain passage
            Err(ApiError::Http(_)) => {
                self.spells_done = true;
                sh.log("Le client refuse tes sorts");
            }
            Err(e) => return Err(e),
        }
        Ok(())
    }

    /// Une fois ton champion verrouillé, le skin choisi sur l'accueil. Mis une seule fois : si tu en
    /// prends un autre dans la sélection, il reste.
    fn skin(&mut self, api: &dyn Api, sh: &Shared, cfg: &Config, champ: i64, current: i64) -> Result<(), ApiError> {
        let Some(&want) = cfg.skins.get(&champ) else { return Ok(()) };
        // Le client met d'abord le skin d'avant : on attend qu'il l'ait fait, sinon il passerait par-dessus.
        if self.skin_champ == champ || current / 1000 != champ {
            return Ok(());
        }
        if current == want {
            self.skin_champ = champ;
            sh.log("Skin choisi mis");
            return Ok(());
        }
        if self.skin_tries >= 3 {
            self.skin_champ = champ;
            sh.log("Le client n'a pas pris ton skin");
            return Ok(());
        }
        self.skin_tries += 1;
        match api.call("PATCH", "/lol-champ-select/v1/session/my-selection", Some(&json!({ "selectedSkinId": want }))) {
            Ok(_) => {} // vérifié au prochain passage
            // Un skin d'un autre compte.
            Err(ApiError::Http(_)) => {
                self.skin_champ = champ;
                sh.log("Le client refuse ton skin");
            }
            Err(e) => return Err(e),
        }
        Ok(())
    }

    /// Sort conseillé par le jeu pour ce champion à ce poste (autre que Châtiment et `other`).
    fn recommended_spell(&self, api: &dyn Api, champ: i64, pos: &str, other: i64) -> Result<i64, ApiError> {
        let path = format!("/lol-perks/v1/recommended-pages/champion/{champ}/position/{pos}/map/11");
        let pages = api.get(&path)?.unwrap_or_default();
        let found = pages
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|p| p["summonerSpellIds"].as_array().cloned().unwrap_or_default())
            .filter_map(|s| s.as_i64())
            .find(|&s| s != SMITE && s != other && s != 0);
        Ok(found.unwrap_or(if other == IGNITE { TELEPORT } else { IGNITE }))
    }

    /// Attente au hasard entre `min` et `max` millisecondes (rien pendant les tests).
    fn jitter(&self, min: u64, max: u64) -> Duration {
        if !self.human {
            return Duration::ZERO;
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos() as u64)
            .unwrap_or(0);
        Duration::from_millis(min + nanos % (max - min + 1))
    }

    /// Choisit ton champion : survolé avant ton tour, verrouillé quand c'est à toi.
    /// Renvoie le champion visé (0 si aucun de ta liste n'est dispo).
    #[allow(clippy::too_many_arguments)]
    fn pick(
        &mut self,
        api: &dyn Api,
        sh: &Shared,
        s: &Value,
        cell: i64,
        me: &Value,
        my_pick: &Value,
        cfg: &Config,
        role: &str,
        show: bool,
        turn: Turn,
    ) -> Result<i64, ApiError> {
        let status = |text: String| {
            if show {
                sh.set_status(text)
            }
        };
        // Avant ton tour, le client range ton choix dans « championPickIntent ».
        let in_progress = flag(my_pick, "isInProgress");
        let current = match int(my_pick, "championId") {
            0 if !in_progress => int(me, "championPickIntent"),
            c => c,
        };
        // Tu as survolé un autre champion à la main : on respecte ton choix.
        if current > 0 && current != self.my_hover {
            if !self.user_override {
                sh.log(format!("Choix manuel repéré : {}", sh.name(current)));
            }
            self.user_override = true;
        }

        let pickable = match &self.cs_pickable {
            Some(p) => p.clone(),
            None => {
                let mut p = ids(api.get("/lol-champ-select/v1/pickable-champion-ids")?);
                if p.is_empty() {
                    p = sh.lock().owned.clone();
                } else {
                    self.cs_pickable = Some(p.clone());
                }
                p
            }
        };
        let banned = banned(s);
        let others = arr(s, "myTeam").iter().chain(arr(s, "theirTeam")).filter(|p| p["cellId"].as_i64() != Some(cell));
        let mut taken: HashSet<i64> = others.map(|p| int(p, "championId")).collect();
        let mut intents: HashSet<i64> = arr(s, "myTeam")
            .iter()
            .filter(|p| p["cellId"].as_i64() != Some(cell))
            .map(|p| int(p, "championPickIntent"))
            .collect();
        // Picks des autres joueurs que l'équipe n'affiche pas encore.
        for a in actions(s).filter(|a| a["type"] == "pick" && !mine(a, cell)) {
            if flag(a, "completed") {
                taken.insert(int(a, "championId"));
            } else if flag(a, "isAllyAction") {
                intents.insert(int(a, "championId"));
            }
        }
        let refused = &self.refused;
        let ok = |c: i64| {
            c > 0
                && (pickable.is_empty() || pickable.contains(&c))
                && !banned.contains(&c)
                && !taken.contains(&c)
                && !refused.contains(&c)
        };

        let choice = if self.user_override && ok(current) {
            current
        } else {
            let free: Vec<i64> = pref_list(cfg, role, self.seed).into_iter().filter(|&c| ok(c)).collect();
            // Évite ce qu'un allié a survolé, sauf s'il ne reste que ça.
            free.iter().copied().find(|c| !intents.contains(c)).or(free.first().copied()).unwrap_or(0)
        };

        if choice == 0 {
            status("Aucun champion de ta liste n'est dispo".into());
            if in_progress && !self.warned {
                sh.log("Aucun champion de ta liste n'est dispo : à toi de choisir");
                self.warned = true;
            }
            return Ok(0);
        }
        self.warned = false;

        let path = format!("{SESSION}/actions/{}", int(my_pick, "id"));
        let name = sh.name(choice);
        let lucky = !self.user_override
            && pref_keys(cfg, role).iter().any(|k| cfg.random.contains(*k) && cfg.list(k).contains(&choice));
        if in_progress {
            self.act = (choice, turn.at);
            if !turn.ready {
                status(format!("À toi : {name} dans un instant"));
                return Ok(choice);
            }
            let _hand = sh.hand();
            if sh.lock().cs_manual[1] {
                return Ok(choice); // tu viens de prendre la main
            }
            match api.call("PATCH", &path, Some(&lock_body(choice))) {
                Ok(_) => {
                    self.my_hover = choice;
                    self.lock_tries += 1;
                    if self.lock_tries >= 3 {
                        // Le client a accepté sans verrouiller : on tente aussi l'autre méthode.
                        let _ = api.call("POST", &format!("{path}/complete"), None);
                    }
                    if self.lock_tries == 5 {
                        sh.log(format!("Le client ne valide pas {name}, on insiste"));
                    }
                    status(format!("Verrouillage de {name}…"));
                }
                Err(ApiError::Http(_)) => {
                    // Refusé (pris au même moment, par exemple) : on passe au suivant au prochain tour.
                    self.refused.insert(choice);
                    sh.log(format!("{name} refusé par le client, on essaie le suivant"));
                }
                Err(e) => return Err(e),
            }
        } else {
            if show {
                self.act = (choice, 0);
            }
            status(format!("{name} {}, en attente de ton tour", if lucky { "tiré au hasard" } else { "pré-choisi" }));
            let started = self.cs_start.is_none_or(|(t, wait)| t.elapsed() >= wait);
            let refused_now = self.hover_refused.is_some_and(|(c, t)| c == choice && t.elapsed() < Duration::from_secs(3));
            if current != choice && started && !refused_now {
                let _hand = sh.hand();
                if sh.lock().cs_manual[1] {
                    return Ok(choice);
                }
                // Survoler n'est pas indispensable : un refus du client n'arrête rien.
                match api.call("PATCH", &path, Some(&json!({ "championId": choice }))) {
                    Ok(_) => {
                        if self.my_hover != choice {
                            sh.log(if lucky {
                                format!("{name} tiré au hasard : tes alliés le voient")
                            } else {
                                format!("{name} pré-choisi : tes alliés le voient")
                            });
                        }
                        self.my_hover = choice;
                    }
                    Err(ApiError::Http(_)) => self.hover_refused = Some((choice, Instant::now())),
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(choice)
    }

    /// Ton tour de bannir : premier champion de ta liste encore bannissable, jamais un
    /// champion que toi ou un allié voulez jouer. Un ban survolé à la main est respecté.
    #[allow(clippy::too_many_arguments)]
    fn ban(
        &mut self,
        api: &dyn Api,
        sh: &Shared,
        s: &Value,
        cell: i64,
        cfg: &Config,
        act: &Value,
        pick: i64,
        turn: Turn,
    ) -> Result<(), ApiError> {
        let wanted = cfg.list("BAN");
        if wanted.is_empty() {
            sh.set_status("À toi de bannir");
            return Ok(()); // pas de liste : tu bannis toi-même
        }
        let current = int(act, "championId");
        if current > 0 && current != self.my_ban {
            // Tu es là et tu as choisi toi-même : on te laisse finir.
            sh.set_status("À toi de bannir");
            return self.lock_mine(api, sh, act, turn.last_call);
        }

        let bannable = match &self.cs_bannable {
            Some(b) => b.clone(),
            None => {
                let b = ids(api.get("/lol-champ-select/v1/bannable-champion-ids")?);
                if !b.is_empty() {
                    self.cs_bannable = Some(b.clone());
                }
                b
            }
        };
        let banned = banned(s);
        // Jamais ton champion ni un champion qu'un allié veut jouer, ni celui qu'un allié est en train de bannir.
        let mut avoid: HashSet<i64> = HashSet::from([pick, self.my_hover]);
        for p in arr(s, "myTeam") {
            avoid.insert(int(p, "championPickIntent"));
            avoid.insert(int(p, "championId"));
        }
        for a in actions(s).filter(|a| !mine(a, cell) && flag(a, "isAllyAction") && !flag(a, "completed")) {
            avoid.insert(int(a, "championId"));
        }
        let ok = |c: i64| {
            c > 0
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
            return Ok(());
        }
        let name = sh.name(choice);
        self.act = (choice, turn.at);
        if !turn.ready {
            sh.set_status(format!("Ban de {name} dans un instant"));
            return Ok(());
        }
        let path = format!("{SESSION}/actions/{}", int(act, "id"));
        let _hand = sh.hand();
        if sh.lock().cs_manual[0] {
            return Ok(()); // tu viens de prendre la main
        }
        match api.call("PATCH", &path, Some(&lock_body(choice))) {
            Ok(_) => {
                if self.my_ban != choice {
                    sh.log(format!("{name} banni"));
                }
                self.my_ban = choice;
                sh.set_status(format!("{name} banni"));
            }
            Err(ApiError::Http(_)) => {
                self.refused.insert(choice);
                sh.log(format!("Ban de {name} refusé par le client, on essaie le suivant"));
            }
            Err(e) => return Err(e),
        }
        Ok(())
    }
}

const FLASH: i64 = 4;
const SMITE: i64 = 11;
const TELEPORT: i64 = 12;
const IGNITE: i64 = 14;

/// Nom français d'un sort d'invocateur (pour le journal).
fn spell_name(id: i64) -> &'static str {
    match id {
        1 => "Purge",
        3 => "Fatigue",
        4 => "Saut éclair",
        6 => "Fantôme",
        7 => "Soins",
        11 => "Châtiment",
        12 => "Téléportation",
        13 => "Clarté",
        14 => "Embrasement",
        21 => "Barrière",
        32 => "Marque",
        _ => "un sort",
    }
}

/// Attend que le jeu se ferme (« Continuer »), cinq minutes au plus.
fn game_closed(running: impl Fn() -> bool, every: Duration) {
    let since = Instant::now();
    while running() && since.elapsed() < Duration::from_secs(300) {
        std::thread::sleep(every);
    }
}

/// La partie est allée au bout. (Annulée ou quittée, le client revient directement au salon ou à l'accueil.)
fn finished(phase: &str) -> bool {
    matches!(phase, "WaitForStats" | "WaitingForStats" | "PreEndOfGame" | "EndOfGame")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const AUTO: &str = "/lol-perks/v1/rune-recommender-auto-select";

    /// Faux client League : garde une sélection en mémoire et note les requêtes envoyées.
    struct Fake {
        sess: RefCell<Value>,
        pickable: Vec<i64>,
        bannable: Vec<i64>,
        /// Champions que le client refuse de verrouiller (pris au même moment…).
        refuse: Vec<i64>,
        calls: RefCell<Vec<(String, String, Option<i64>)>>,
        /// Page de runes active (id, nom).
        page: RefCell<(i64, String)>,
        /// Runes recommandées par le jeu.
        recommended: Value,
        /// Propositions dont une page a été créée.
        made: RefCell<Vec<String>>,
        /// Les runes de chaque page créée.
        perks: RefCell<Vec<Value>>,
        /// Réglage du client « mettre les runes du jeu au verrouillage ».
        auto: RefCell<bool>,
        /// Tes pages de runes (id, nom) ; aucune : le client ne les donne pas.
        pages: Vec<(i64, &'static str)>,
    }

    impl Api for Fake {
        fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Option<Value>, ApiError> {
            if method == "GET" {
                return Ok(Some(match path {
                    SESSION => self.sess.borrow().clone(),
                    p if p.contains("pickable") => json!(self.pickable),
                    p if p.contains("bannable") => json!(self.bannable),
                    AUTO => json!(*self.auto.borrow()),
                    p if p.contains("recommended-pages") && !self.recommended.is_null() => self.recommended.clone(),
                    "/lol-perks/v1/currentpage" => {
                        let (id, name) = self.page.borrow().clone();
                        json!({ "id": id, "name": name })
                    }
                    "/lol-perks/v1/pages" if !self.pages.is_empty() => {
                        let mut list: Vec<Value> =
                            self.pages.iter().map(|(id, n)| json!({ "id": id, "name": n, "isDeletable": true })).collect();
                        // Une page du jeu, jamais prise pour une des tiennes.
                        list.push(json!({ "id": 5, "name": "Lee Sin", "isDeletable": false }));
                        json!(list)
                    }
                    _ => return Ok(None),
                }));
            }
            if path == "/lol-perks/v1/currentpage" {
                let id = body.and_then(Value::as_i64).unwrap_or(0);
                self.calls.borrow_mut().push((method.to_string(), "currentpage".into(), Some(id)));
                *self.page.borrow_mut() = (id, format!("Page {id}"));
                *self.auto.borrow_mut() = false;
                return Ok(None);
            }
            if path.starts_with("/lol-perks/v1/pages") {
                let champ = body.map(|b| int(b, "recommendationChampionId"));
                let last = path.rsplit('/').next().unwrap_or("").to_string();
                self.calls.borrow_mut().push((method.to_string(), last, champ));
                // La page créée devient active (l'identifiant est 9000 + le champion).
                if let Some(r) = body.and_then(|b| b["runeRecommendationId"].as_str()) {
                    self.made.borrow_mut().push(r.into());
                    self.perks.borrow_mut().push(body.unwrap()["selectedPerkIds"].clone());
                }
                return Ok(champ.map(|c| {
                    *self.page.borrow_mut() = (9000 + c, body.unwrap()["name"].as_str().unwrap().into());
                    json!({ "id": 9000 + c })
                }));
            }
            if path == AUTO {
                *self.auto.borrow_mut() = true;
                return Ok(None);
            }
            if path.ends_with("/my-selection") {
                let b = body.cloned().unwrap_or_default();
                if let Some(id) = b["selectedSkinId"].as_i64() {
                    self.calls.borrow_mut().push((method.to_string(), "skin".into(), Some(id)));
                    self.sess.borrow_mut()["myTeam"][0]["selectedSkinId"] = json!(id);
                    return Ok(None);
                }
                self.calls.borrow_mut().push((method.to_string(), "my-selection".into(), b["spell1Id"].as_i64()));
                let mut s = self.sess.borrow_mut();
                s["myTeam"][0]["spell1Id"] = b["spell1Id"].clone();
                s["myTeam"][0]["spell2Id"] = b["spell2Id"].clone();
                return Ok(None);
            }
            // Choisir et valider d'un coup (« completed »), comme le vrai client l'accepte.
            let lock = body.is_some_and(|b| b["completed"] == true);
            let last = if lock { "lock".to_string() } else { path.rsplit('/').next().unwrap_or("").to_string() };
            let champ = body.and_then(|b| b["championId"].as_i64());
            self.calls.borrow_mut().push((method.to_string(), last.clone(), champ));
            let aid: i64 = path.split('/').nth(5).and_then(|x| x.parse().ok()).unwrap_or(0);
            let mut s = self.sess.borrow_mut();
            // Comme le vrai client : pendant les annonces, un ban est accepté mais ignoré.
            if lock && s["timer"]["phase"] == "PLANNING" {
                return Ok(None);
            }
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
                    if last == "complete" || lock {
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
            page: RefCell::new((1, "Recommandée".into())),
            recommended: Value::Null,
            made: RefCell::new(vec![]),
            perks: RefCell::new(vec![]),
            auto: RefCell::new(true),
            pages: vec![],
        }
    }

    fn set_rune(cfg: &mut Config, account: &str, champ: i64, id: i64, name: &str) {
        let page = crate::state::RunePage { id, name: name.into() };
        cfg.runes.entry(account.into()).or_default().insert(champ, page);
    }

    fn calls(f: &Fake) -> Vec<(String, String, Option<i64>)> {
        f.calls.borrow().clone()
    }

    fn c(m: &str, last: &str, champ: Option<i64>) -> (String, String, Option<i64>) {
        (m.into(), last.into(), champ)
    }

    #[test]
    fn attend_que_le_jeu_se_ferme() {
        let left = std::cell::Cell::new(3);
        game_closed(|| left.replace(left.get() - 1) > 0, Duration::ZERO);
        assert_eq!(left.get(), -1);
    }

    #[test]
    fn cas1_lee_banni_viego_survole_par_un_allie_on_survole_khazix() {
        let cfg = config(&[]);
        let sh = shared(cfg.clone());
        let f = fake(session("jungle", false, false, &[64], 234));
        Bot::default().champ_select(&f, &sh, &cfg).unwrap();
        assert_eq!(calls(&f), vec![c("PATCH", "7", Some(121))]);
        assert_eq!(sh.lock().status, "Kha'Zix pré-choisi, en attente de ton tour");
    }

    #[test]
    fn au_hasard_melange_la_liste_et_garde_le_meme_tirage() {
        let mut cfg = config(&[]);
        assert_eq!(pref_list(&cfg, "JUNGLE", 7), vec![64, 234, 121]);
        cfg.random.insert("JUNGLE".into());
        let firsts: HashSet<i64> = (0..64u64).map(|seed| pref_list(&cfg, "JUNGLE", seed)[0]).collect();
        assert_eq!(firsts, HashSet::from([64, 234, 121]));
        for seed in 0..64u64 {
            let mut l = pref_list(&cfg, "JUNGLE", seed);
            assert_eq!(l, pref_list(&cfg, "JUNGLE", seed));
            l.sort();
            assert_eq!(l, vec![64, 121, 234]);
            // Le mid n'est pas au hasard : son ordre ne bouge pas.
            assert_eq!(pref_list(&cfg, "MIDDLE", seed), vec![103, 134, 61]);
        }
    }

    #[test]
    fn au_hasard_le_robot_garde_son_champion_toute_la_selection() {
        let mut cfg = config(&[]);
        cfg.random.insert("JUNGLE".into());
        let sh = shared(cfg.clone());
        let f = fake(session("jungle", false, false, &[], 0));
        let mut bot = Bot::default();
        bot.champ_select(&f, &sh, &cfg).unwrap();
        let hover = calls(&f)[0].clone();
        let champ = hover.2.unwrap();
        assert!([64, 234, 121].contains(&champ));
        assert!(sh.lock().status.ends_with("tiré au hasard, en attente de ton tour"));
        f.sess.borrow_mut()["actions"][1][0]["isInProgress"] = json!(true);
        bot.champ_select(&f, &sh, &cfg).unwrap();
        assert_eq!(calls(&f), vec![hover, c("PATCH", "lock", Some(champ))]);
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
        assert_eq!(calls(&f), vec![c("PATCH", "7", Some(121)), c("PATCH", "lock", Some(121))]);
        bot.champ_select(&f, &sh, &cfg).unwrap();
        assert_eq!(sh.lock().status, "Kha'Zix verrouillé, la partie va se lancer");
    }

    #[test]
    fn cas3_autofill_support_on_prend_le_premier_du_role_1() {
        let cfg = config(&[]);
        let sh = shared(cfg.clone());
        let f = fake(session("utility", true, false, &[], 0));
        Bot::default().champ_select(&f, &sh, &cfg).unwrap();
        assert_eq!(calls(&f), vec![c("PATCH", "lock", Some(64))]);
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
        assert_eq!(calls(&f), vec![c("PATCH", "7", Some(103)), c("PATCH", "lock", Some(1))]);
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
        // Pré-choix de Lee Sin d'abord (tes alliés le voient), puis le ban.
        assert_eq!(calls(&f), vec![c("PATCH", "7", Some(64)), c("PATCH", "lock", Some(11))]);
        assert_eq!(sh.lock().status, "Maître Yi banni");
    }

    #[test]
    fn ban_saute_un_champion_deja_banni() {
        let cfg = config(&[82, 11]);
        let sh = shared(cfg.clone());
        let f = fake(session("jungle", false, true, &[82], 0));
        Bot::default().champ_select(&f, &sh, &cfg).unwrap();
        assert_eq!(calls(&f), vec![c("PATCH", "7", Some(64)), c("PATCH", "lock", Some(11))]);
    }

    #[test]
    fn ban_manuel_respecte() {
        let cfg = config(&[82]);
        let sh = shared(cfg.clone());
        let mut sess = session("jungle", false, true, &[], 0);
        sess["actions"][0][0]["championId"] = json!(25);
        let f = fake(sess);
        Bot::default().champ_select(&f, &sh, &cfg).unwrap();
        assert_eq!(calls(&f), vec![c("PATCH", "7", Some(64))]);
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
        assert_eq!(calls(&f), vec![c("PATCH", "7", Some(64))]);
        assert_eq!(sh.lock().status, "À toi de bannir");
    }

    #[test]
    fn robot_en_pause_ne_touche_a_rien() {
        let mut cfg = config(&[11]);
        (cfg.ban, cfg.pick) = (false, false);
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
        assert_eq!(calls(&f), vec![c("PATCH", "lock", Some(103))]);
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
        assert_eq!(calls(&f), vec![c("PATCH", "lock", Some(234))]);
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
                c("PATCH", "lock", Some(64)),
                c("PATCH", "lock", Some(234))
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
        assert_eq!(sh.lock().log.iter().filter(|l| l.1.contains("pré-choisi")).count(), 1);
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
        assert_eq!(calls(&f), vec![c("PATCH", "lock", Some(11))]);
    }

    #[test]
    fn client_qui_repond_moins_un_pour_tout_le_monde() {
        // Vu en vrai : le client renvoie [-1] comme liste de champions bannissables.
        let cfg = config(&[11]);
        let sh = shared(cfg.clone());
        let mut f = fake(session("jungle", false, true, &[], 0));
        f.bannable = vec![-1];
        f.pickable = vec![-1];
        Bot::default().champ_select(&f, &sh, &cfg).unwrap();
        assert_eq!(calls(&f), vec![c("PATCH", "7", Some(64)), c("PATCH", "lock", Some(11))]);
    }

    #[test]
    fn verrouille_et_le_journal_ne_se_repete_pas() {
        let cfg = config(&[]);
        let sh = shared(cfg.clone());
        let f = fake(session("jungle", true, false, &[], 0));
        let mut bot = Bot::default();
        for _ in 0..4 {
            bot.champ_select(&f, &sh, &cfg).unwrap();
        }
        assert_eq!(calls(&f), vec![c("PATCH", "lock", Some(64))]);
        assert_eq!(sh.lock().log.iter().filter(|l| l.1.contains("verrouillé")).count(), 1);
        assert_eq!(sh.lock().status, "Lee Sin verrouillé, la partie va se lancer");
    }

    #[test]
    fn attend_un_peu_avant_de_verrouiller_sauf_si_le_temps_presse() {
        let cfg = config(&[]);
        let sh = shared(cfg.clone());
        let f = fake(session("jungle", true, false, &[], 0));
        let mut bot = Bot { human: true, ..Bot::default() };
        bot.champ_select(&f, &sh, &cfg).unwrap();
        assert!(calls(&f).is_empty());
        assert_eq!(sh.lock().status, "À toi : Lee Sin dans un instant");
        f.sess.borrow_mut()["timer"] = json!({"adjustedTimeLeftInPhase": 4500});
        bot.champ_select(&f, &sh, &cfg).unwrap();
        assert_eq!(calls(&f), vec![c("PATCH", "lock", Some(64))]);
    }

    #[test]
    fn la_page_sait_ce_qu_afk_pick_va_faire_et_quand() {
        let cfg = config(&[11]);
        let sh = shared(cfg.clone());
        let f = fake(session("jungle", false, true, &[], 0));
        f.sess.borrow_mut()["timer"] = json!({"adjustedTimeLeftInPhase": 27000});
        let mut bot = Bot { human: true, ..Bot::default() };
        bot.champ_select(&f, &sh, &cfg).unwrap();
        let act = sh.lock().cs.clone().unwrap()["act"].clone();
        assert_eq!(act[0], 11);
        let left = act[1].as_i64().unwrap() - epoch_ms();
        assert!((3500..=6100).contains(&left), "{left}");
        // Pas ton tour : on sait qui, sans heure.
        *f.sess.borrow_mut() = session("jungle", false, false, &[], 0);
        bot.champ_select(&f, &sh, &cfg).unwrap();
        assert_eq!(sh.lock().cs.clone().unwrap()["act"], json!([64, 0]));
    }

    #[test]
    fn tu_prends_la_main_on_ne_touche_a_rien_sauf_a_la_derniere_seconde() {
        let cfg = config(&[11]);
        let sh = shared(cfg.clone());
        let f = fake(session("jungle", true, false, &[], 0));
        let timer = |ms: i64| f.sess.borrow_mut()["timer"] = json!({"adjustedTimeLeftInPhase": ms});
        timer(20000);
        let mut bot = Bot { human: true, ..Bot::default() };
        bot.champ_select(&f, &sh, &cfg).unwrap();
        cs_action(&f, &sh, &json!({ "do": "hover", "champ": 103 })).unwrap();
        f.sess.borrow_mut()["actions"][1][0]["championId"] = json!(103);
        bot.turn = bot.turn.map(|t| (t.0, t.1, Duration::ZERO));
        bot.champ_select(&f, &sh, &cfg).unwrap();
        assert_eq!(calls(&f), vec![c("PATCH", "7", Some(103))], "le délai est passé, mais c'est toi qui choisis");
        assert_eq!(sh.lock().cs.clone().unwrap()["act"], json!([0, 0]));
        timer(1200);
        bot.champ_select(&f, &sh, &cfg).unwrap();
        assert_eq!(calls(&f).last(), Some(&c("PATCH", "lock", Some(103))), "ton champion, pas celui de ta liste");
        // Nouvelle sélection : AFK Pick reprend.
        *f.sess.borrow_mut() = session("jungle", true, false, &[], 0);
        f.sess.borrow_mut()["id"] = json!("b");
        Bot { cs_key: bot.cs_key.clone(), ..Bot::default() }.champ_select(&f, &sh, &cfg).unwrap();
        assert_eq!(calls(&f).last(), Some(&c("PATCH", "lock", Some(64))));
    }

    #[test]
    fn choisir_soi_meme_garde_le_champion_affiche() {
        let cfg = config(&[11]);
        let sh = shared(cfg.clone());
        let f = fake(session("jungle", false, true, &[], 0));
        cs_action(&f, &sh, &json!({ "do": "main", "champ": 11 })).unwrap();
        assert_eq!(calls(&f), vec![c("PATCH", "1", Some(11))]);
        assert_eq!(sh.lock().cs_manual, [true, false], "le ban seulement : le choix reste automatique");
        assert!(cs_action(&f, &sh, &json!({ "do": "lock" })).is_err());
        // La page montrait ton choix, League en est encore au ban (et l'inverse) : rien n'est envoyé.
        let before = calls(&f).len();
        assert!(cs_action(&f, &sh, &json!({ "do": "lock", "champ": 11, "ban": false })).is_err());
        assert_eq!(calls(&f).len(), before);
        cs_action(&f, &sh, &json!({ "do": "lock", "champ": 11 })).unwrap();
        assert_eq!(calls(&f).last(), Some(&c("PATCH", "lock", Some(11))));
        // Pas encore ton tour de choisir.
        let g = fake(session("jungle", false, false, &[], 0));
        assert_eq!(cs_action(&g, &sh, &json!({ "do": "lock", "champ": 64 })), Err("Attends ton tour"));
        assert!(!sh.lock().cs_manual[1], "rien n'a été fait : AFK Pick garde la main");
    }

    #[test]
    fn verrouillage_automatique_coupe_puis_remis_avant_mon_tour() {
        let cfg = config(&[]);
        let sh = shared(cfg.clone());
        let f = fake(session("jungle", false, false, &[], 0));
        let mut bot = Bot::default();
        bot.champ_select(&f, &sh, &cfg).unwrap();
        cs_action(&f, &sh, &json!({ "do": "main", "champ": 64, "ban": false })).unwrap();
        // À ton tour, rien n'est verrouillé tout seul.
        *f.sess.borrow_mut() = session("jungle", true, false, &[], 0);
        f.sess.borrow_mut()["actions"][1][0]["championId"] = json!(64);
        bot.champ_select(&f, &sh, &cfg).unwrap();
        assert!(!calls(&f).iter().any(|x| x.1 == "lock"));
        assert_eq!(sh.lock().cs.clone().unwrap()["act"], json!([0, 0]));
        // Remis : le champion affiché est verrouillé.
        cs_action(&f, &sh, &json!({ "do": "auto", "ban": false })).unwrap();
        bot.champ_select(&f, &sh, &cfg).unwrap();
        assert_eq!(calls(&f).last(), Some(&c("PATCH", "lock", Some(64))));
    }

    #[test]
    fn main_rendue_pendant_mon_tour_laisse_quelques_secondes() {
        let cfg = config(&[11]);
        let sh = shared(cfg.clone());
        let f = fake(session("jungle", false, true, &[], 0));
        f.sess.borrow_mut()["timer"] = json!({"adjustedTimeLeftInPhase": 27000});
        let mut bot = Bot { human: true, ..Bot::default() };
        bot.champ_select(&f, &sh, &cfg).unwrap();
        cs_action(&f, &sh, &json!({ "do": "main", "ban": true })).unwrap();
        bot.turn = bot.turn.map(|t| (t.0, t.1, Duration::ZERO));
        bot.champ_select(&f, &sh, &cfg).unwrap();
        cs_action(&f, &sh, &json!({ "do": "auto", "ban": true })).unwrap();
        bot.champ_select(&f, &sh, &cfg).unwrap();
        assert!(!calls(&f).iter().any(|x| x.1 == "lock"), "pas de ban immédiat");
        assert_eq!(sh.lock().cs.clone().unwrap()["act"][0], 11);
    }

    /// Vu dans les journaux de League le 23/12/2026 : bans « en cours » pendant les annonces, demandes ignorées.
    #[test]
    fn pas_de_ban_pendant_les_annonces() {
        let cfg = config(&[11]);
        let sh = shared(cfg.clone());
        let f = fake(session("jungle", false, true, &[], 0));
        f.sess.borrow_mut()["timer"] = json!({"phase": "PLANNING", "adjustedTimeLeftInPhase": 9000});
        let mut bot = Bot::default();
        bot.champ_select(&f, &sh, &cfg).unwrap();
        assert!(!calls(&f).iter().any(|x| x.1 == "lock"));
        let cs = sh.lock().cs.clone().unwrap();
        assert_eq!((cs["step"].as_str(), cs["ally"][0]["acting"].as_bool()), (Some(""), Some(false)));
        assert_eq!(cs["act"], json!([64, 0]), "la page montre ton champion, pas un ban");
        assert_eq!(cs_action(&f, &sh, &json!({ "do": "lock", "champ": 11, "ban": true })), Err("Trop tard, ce tour est passé"));
        assert_eq!(sh.lock().cs_manual, [false; 2], "AFK Pick garde la main pour le ban");
        // Les bans commencent vraiment : une seule demande suffit.
        f.sess.borrow_mut()["timer"]["phase"] = json!("BAN_PICK");
        bot.champ_select(&f, &sh, &cfg).unwrap();
        assert_eq!(calls(&f).iter().filter(|x| x.1 == "lock").count(), 1);
    }

    #[test]
    fn un_clic_ignore_par_league_se_dit_et_rend_la_main() {
        let cfg = config(&[11]);
        let sh = shared(cfg.clone());
        let f = fake(session("jungle", true, false, &[], 0));
        f.sess.borrow_mut()["timer"] = json!({"phase": "PLANNING"}); // le faux client ignore alors les validations
        assert_eq!(cs_action(&f, &sh, &json!({ "do": "lock", "champ": 64 })), Err("League n'a pas validé, réessaie"));
        assert_eq!(sh.lock().cs_manual, [false; 2]);
    }

    #[test]
    fn les_bans_d_en_face_arrivent_a_leur_revelation() {
        let ban = |cell: i64, id: i64| json!({"actorCellId": cell, "type": "ban", "completed": true, "isAllyAction": cell < 5, "championId": id});
        let s = json!({"actions": [
            [ban(0, 35), ban(5, 25)],
            [{"id": 101, "actorCellId": -1, "type": "ten_bans_reveal", "isInProgress": true, "completed": false, "isAllyAction": true}]
        ]});
        let v = cs_view(&s);
        assert_eq!(v["step"], "ten_bans_reveal");
        assert_eq!(v["bans"], json!({"ally": [35], "enemy": [25], "slots": [1, 1]}));
    }

    #[test]
    fn bannir_et_choisir_sont_separes() {
        let mut cfg = config(&[11]);
        cfg.ban = false;
        let sh = shared(cfg.clone());
        let f = fake(session("jungle", false, true, &[], 0));
        Bot::default().champ_select(&f, &sh, &cfg).unwrap();
        assert_eq!(calls(&f), vec![c("PATCH", "7", Some(64))], "pré-choisit, ne bannit pas");
        (cfg.ban, cfg.pick) = (true, false);
        let f = fake(session("jungle", false, true, &[], 0));
        Bot::default().champ_select(&f, &shared(cfg.clone()), &cfg).unwrap();
        assert_eq!(calls(&f), vec![c("PATCH", "lock", Some(11))], "bannit, ne choisit pas");
    }

    #[test]
    fn accepte_la_partie_apres_une_seconde_ou_deux() {
        /// Partie trouvée depuis tant de secondes ; compte les acceptations.
        struct Found(f64, RefCell<u32>);
        impl Api for Found {
            fn call(&self, method: &str, _: &str, _: Option<&Value>) -> Result<Option<Value>, ApiError> {
                if method == "POST" {
                    *self.1.borrow_mut() += 1;
                }
                Ok(Some(json!({ "playerResponse": "None", "state": "InProgress", "timer": self.0 })))
            }
        }
        let sh = shared(config(&[]));
        let mut bot = Bot { human: true, ..Bot::default() };
        let f = Found(0.0, RefCell::new(0));
        bot.ready_check(&f, &sh, true).unwrap();
        assert_eq!((*f.1.borrow(), sh.lock().status.as_str()), (0, "Partie trouvée"));
        let (since, wait) = bot.found.unwrap();
        assert!(wait >= Duration::from_secs(1) && wait <= Duration::from_secs(2));
        bot.found = Some((since.checked_sub(wait).unwrap(), wait));
        bot.ready_check(&f, &sh, true).unwrap();
        assert_eq!(*f.1.borrow(), 1);
        // AFK Pick lancé alors que la partie attend déjà : tout de suite.
        let late = Found(6.0, RefCell::new(0));
        Bot { human: true, ..Bot::default() }.ready_check(&late, &sh, true).unwrap();
        assert_eq!(*late.1.borrow(), 1);
        // En pause : jamais.
        let paused = Found(9.0, RefCell::new(0));
        Bot::default().ready_check(&paused, &sh, false).unwrap();
        assert_eq!(*paused.1.borrow(), 0);
    }

    /// Client où une partie est trouvée, et dont presque tout le reste répond par une erreur 500.
    struct Broken {
        phase: RefCell<&'static str>,
        asked: RefCell<Vec<String>>,
    }

    impl Broken {
        fn count(&self, what: &str) -> usize {
            self.asked.borrow().iter().filter(|p| p.contains(what)).count()
        }
    }

    impl Api for Broken {
        fn call(&self, _: &str, path: &str, _: Option<&Value>) -> Result<Option<Value>, ApiError> {
            self.asked.borrow_mut().push(path.into());
            match path {
                "/lol-gameflow/v1/gameflow-phase" => Ok(Some(json!(*self.phase.borrow()))),
                "/lol-matchmaking/v1/ready-check" => {
                    Ok(Some(json!({ "playerResponse": "None", "state": "InProgress", "timer": 0.0 })))
                }
                "/lol-matchmaking/v1/ready-check/accept" => Ok(None),
                _ => Err(ApiError::Http(500)),
            }
        }
    }

    fn broken(phase: &'static str, enabled: bool) -> (Broken, Shared) {
        let sh = shared(Config { accept: enabled, ..config(&[]) });
        sh.lock().connected = true;
        (Broken { phase: RefCell::new(phase), asked: RefCell::default() }, sh)
    }

    #[test]
    fn partie_acceptee_meme_si_la_session_repond_500() {
        let (api, sh) = broken("ReadyCheck", true);
        // Restes de la file : la page doit les voir disparaître.
        (sh.lock().queue_time, sh.lock().leader) = (Some((Instant::now(), 60.0)), Some("Ami".into()));
        let mut bot = Bot::default();
        bot.tick(&api, &sh).unwrap();
        assert_eq!(api.count("/accept"), 1);
        // Rien d'autre n'est lu avant d'accepter.
        assert_eq!(api.asked.borrow().len(), 3);
        let s = sh.lock();
        assert_eq!((s.queue_time, &s.leader, s.core_rev), (None, &None, s.state_rev));
        assert_eq!(s.status, "Partie acceptée, on attend les autres");
        drop(s);
        // Au tour suivant, pas de deuxième acceptation.
        bot.tick(&api, &sh).unwrap();
        assert_eq!(api.count("/accept"), 1);
        // En pause : jamais acceptée.
        let (api, sh) = broken("ReadyCheck", false);
        Bot::default().tick(&api, &sh).unwrap();
        assert_eq!(api.count("/accept"), 0);
    }

    #[test]
    fn une_lecture_en_panne_n_arrete_pas_le_robot() {
        // Champions, session et temps de file en erreur 500 : le tour va jusqu'au salon.
        let (api, sh) = broken("Matchmaking", true);
        assert_eq!(Bot::default().tick(&api, &sh), Err(ApiError::Http(500)));
        assert_eq!(api.count("/lol-lobby/v2/lobby"), 1);
        // Un client fermé reste une vraie erreur.
        assert_eq!(soft::<()>(Err(ApiError::Disconnected)), Err(ApiError::Disconnected));
    }

    #[test]
    fn reveil_a_la_fin_du_delai() {
        let ago = |ms: u64| Instant::now().checked_sub(Duration::from_millis(ms)).unwrap();
        let (api, sh) = broken("ReadyCheck", true);
        let mut bot = Bot { human: true, ..Bot::default() };
        bot.tick(&api, &sh).unwrap();
        assert_eq!((api.count("/accept"), bot.pause(true)), (0, 500));
        // Il reste 200 ms : on dort ça, pas 500, et le tour d'après accepte.
        bot.found = Some((ago(1000), Duration::from_millis(1200)));
        let nap = bot.pause(true);
        assert!((1..=201).contains(&nap), "{nap}");
        std::thread::sleep(Duration::from_millis(nap));
        bot.tick(&api, &sh).unwrap();
        assert_eq!((api.count("/accept"), bot.pause(true)), (1, 500));

        // Sélection : le plus proche du pré-choix et de ton tour, une seconde au plus.
        bot.last_phase = Some("ChampSelect".into());
        assert_eq!(bot.pause(true), 1000);
        bot.cs_start = Some((ago(0), Duration::from_millis(600)));
        assert!((1..=601).contains(&bot.pause(true)));
        bot.turn = Some((7, ago(2300), Duration::from_millis(2500)));
        assert!((1..=201).contains(&bot.pause(true)));
        (bot.cs_start, bot.turn) = (Some((ago(3000), Duration::ZERO)), Some((7, ago(3000), Duration::from_secs(1))));
        assert_eq!(bot.pause(true), 1000);
    }

    #[test]
    fn pre_choix_apres_quelques_secondes_seulement() {
        let cfg = config(&[]);
        let sh = shared(cfg.clone());
        let f = fake(session("jungle", false, false, &[], 0));
        let mut bot = Bot { human: true, ..Bot::default() };
        bot.champ_select(&f, &sh, &cfg).unwrap();
        assert!(calls(&f).is_empty());
        bot.cs_start = Some((Instant::now(), Duration::ZERO));
        bot.champ_select(&f, &sh, &cfg).unwrap();
        assert_eq!(calls(&f), vec![c("PATCH", "7", Some(64))]);
    }

    #[test]
    fn runes_du_jeu_par_defaut_on_ne_touche_a_rien() {
        let cfg = config(&[]);
        let sh = shared(cfg.clone());
        let f = fake(session("jungle", true, false, &[], 0));
        let mut bot = Bot::default();
        for _ in 0..3 {
            bot.champ_select(&f, &sh, &cfg).unwrap();
        }
        assert_eq!(calls(&f), vec![c("PATCH", "lock", Some(64))]);
        assert_eq!(sh.lock().log.iter().filter(|l| l.1 == "Runes du jeu : Recommandée").count(), 1);
    }

    #[test]
    fn page_de_runes_choisie_pour_le_champion() {
        let mut cfg = config(&[]);
        set_rune(&mut cfg, "", 64, 777, "");
        let sh = shared(cfg.clone());
        let f = fake(session("jungle", true, false, &[], 0));
        let mut bot = Bot::default();
        for _ in 0..4 {
            bot.champ_select(&f, &sh, &cfg).unwrap();
        }
        assert_eq!(calls(&f), vec![c("PATCH", "lock", Some(64)), c("PUT", "currentpage", Some(777))]);
        assert_eq!(sh.lock().log.iter().filter(|l| l.1 == "Runes : Page 777").count(), 1);
    }

    #[test]
    fn page_de_runes_mise_des_le_pre_choix() {
        let mut cfg = config(&[]);
        set_rune(&mut cfg, "", 64, 777, "");
        let sh = shared(cfg.clone());
        let f = fake(session("jungle", false, false, &[], 0));
        // Déjà active : on la choisit quand même, pour que le client n'y touche plus au verrouillage.
        *f.page.borrow_mut() = (777, "Page 777".into());
        let mut bot = Bot { human: true, ..Bot::default() };
        for _ in 0..3 {
            bot.champ_select(&f, &sh, &cfg).unwrap();
        }
        // Avant même que tes alliés voient ton champion.
        assert_eq!(calls(&f), vec![c("PUT", "currentpage", Some(777))]);
        assert!(!*f.auto.borrow());
        // Lee Sin banni : Viego n'a pas de page, le client doit remettre les runes du jeu.
        f.sess.borrow_mut()["bans"]["theirTeamBans"] = json!([64]);
        bot.champ_select(&f, &sh, &cfg).unwrap();
        assert!(*f.auto.borrow());
        assert_eq!(calls(&f).len(), 1);
    }

    #[test]
    fn page_deja_active_choisie_quand_meme_apres_verrouillage() {
        let mut cfg = config(&[]);
        set_rune(&mut cfg, "", 64, 777, "");
        let sh = shared(cfg.clone());
        let mut sess = session("jungle", false, false, &[], 0);
        sess["myTeam"][0]["championId"] = json!(64);
        sess["actions"][1][0]["completed"] = json!(true);
        let f = fake(sess);
        *f.page.borrow_mut() = (777, "Page 777".into());
        let mut bot = Bot::default();
        for _ in 0..3 {
            bot.champ_select(&f, &sh, &cfg).unwrap();
        }
        assert_eq!(calls(&f), vec![c("PUT", "currentpage", Some(777))]);
        assert!(!*f.auto.borrow());
    }

    #[test]
    fn runes_du_jeu_mises_des_le_pre_choix() {
        let cfg = config(&[]);
        let sh = shared(cfg.clone());
        let mut f = fake(session("jungle", false, false, &[], 0));
        f.recommended = json!([{
            "keystone": {"name": "Conquérant"}, "perks": [{"id": 8010}], "primaryPerkStyleId": 8000,
            "secondaryPerkStyleId": 8100, "recommendationId": "r1"
        }]);
        let mut bot = Bot { human: true, ..Bot::default() };
        for _ in 0..3 {
            bot.champ_select(&f, &sh, &cfg).unwrap();
        }
        assert_eq!(calls(&f), vec![c("POST", "pages", Some(64)), c("PUT", "currentpage", Some(9064))]);
        assert!(!*f.auto.borrow());
        // Lee Sin banni : les runes de Viego, et la page de Lee Sin est effacée.
        f.sess.borrow_mut()["bans"]["theirTeamBans"] = json!([64]);
        for _ in 0..3 {
            bot.champ_select(&f, &sh, &cfg).unwrap();
        }
        let after = [c("POST", "pages", Some(234)), c("DELETE", "9064", None), c("PUT", "currentpage", Some(9234))];
        assert_eq!(calls(&f)[2..], after);
        // Tu prends d'autres runes : on n'y touche plus, même au verrouillage.
        *f.page.borrow_mut() = (5, "À moi".into());
        {
            let mut s = f.sess.borrow_mut();
            s["myTeam"][0]["championId"] = json!(234);
            s["actions"][1][0]["completed"] = json!(true);
        }
        for _ in 0..3 {
            bot.champ_select(&f, &sh, &cfg).unwrap();
        }
        assert_eq!(f.page.borrow().0, 5);
        assert_eq!(calls(&f).len(), 5);
    }

    #[test]
    fn proposition_du_jeu_choisie_pendant_la_selection() {
        let mut cfg = config(&[]);
        let sh = shared(cfg.clone());
        let mut f = fake(session("jungle", false, false, &[], 0));
        let rec = |id: &str, name: &str| json!({
            "keystone": {"name": name}, "perks": [{"id": 1}], "primaryPerkStyleId": 1, "secondaryPerkStyleId": 2, "recommendationId": id
        });
        f.recommended = json!([rec("r1", "Conquérant"), rec("r2", "Électrocution"), rec("r3", "Comète")]);
        let mut bot = Bot::default();
        let mut play = |cfg: &Config| {
            for _ in 0..3 {
                bot.champ_select(&f, &sh, cfg).unwrap();
            }
            calls(&f).iter().filter(|c| c.0 == "POST").count()
        };
        assert_eq!(play(&cfg), 1);
        let log = |name: &str| sh.lock().log.iter().any(|l| l.1.ends_with(name));
        // La deuxième, choisie en pleine sélection : une nouvelle page, avec ses runes.
        set_rune(&mut cfg, "", 64, 0, "r2");
        assert_eq!(play(&cfg), 2);
        // Une proposition que le jeu ne donne plus : la première.
        set_rune(&mut cfg, "", 64, 0, "disparue");
        assert_eq!(play(&cfg), 3);
        let made = f.made.borrow().clone();
        assert_eq!(made, ["r1", "r2", "r1"]);
        assert!(!log("Le client n'a pas pris ta page de runes"));
    }

    #[test]
    fn page_du_joueur_modifiee_et_enregistree() {
        /// Tes pages dans le client. Comme le vrai, il garde une page invalide (rune 9999) sans rien dire.
        struct Pages(RefCell<Vec<Value>>);
        impl Api for Pages {
            fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Option<Value>, ApiError> {
                let mut l = self.0.borrow_mut();
                if path == "/lol-perks/v1/pages" {
                    return Ok(Some(json!(*l)));
                }
                let id: i64 = path.rsplit('/').next().unwrap().parse().unwrap();
                let p = l.iter_mut().find(|p| p["id"] == id).unwrap();
                if method == "PUT" {
                    *p = body.unwrap().clone();
                    p["isValid"] = json!(!arr(p, "selectedPerkIds").contains(&json!(9999)));
                }
                Ok(Some(p.clone()))
            }
        }
        let page = |id: i64, temp: bool| json!({
            "id": id, "name": "Ma page", "order": 1, "current": true, "isDeletable": true, "isEditable": true, "isTemporary": temp,
            "isValid": true, "primaryStyleId": 8000, "subStyleId": 8100, "selectedPerkIds": [1, 2, 3, 4, 5, 6, 7, 8, 9], "quickPlayChampionIds": [64]
        });
        let api = Pages(RefCell::new(vec![page(7, false), page(8, true)]));
        let save = |id: i64, p: &[i64]| save_rune_page(&api, &json!({ "page": id, "a": 8200, "b": 8300, "p": p }));
        assert_eq!(save(7, &[11, 12, 13, 14, 15, 16, 17, 18, 19]), Ok(()));
        let mut want = page(7, false);
        (want["primaryStyleId"], want["subStyleId"], want["selectedPerkIds"]) = (json!(8200), json!(8300), json!([11, 12, 13, 14, 15, 16, 17, 18, 19]));
        assert_eq!(api.0.borrow()[0], want, "le nom, l'ordre et le reste ne changent pas");
        // Refusée : l'ancienne revient.
        assert!(save(7, &[9999, 12, 13, 14, 15, 16, 17, 18, 19]).is_err());
        assert_eq!(api.0.borrow()[0], want);
        // Incomplète, disparue, ou page temporaire du jeu : rien n'est touché.
        assert!(save(7, &[11]).is_err() && save(99, &[1; 9]).is_err() && save(8, &[1; 9]).is_err());
        assert_eq!(*api.0.borrow(), [want, page(8, true)]);
    }

    #[test]
    fn runes_du_jeu_modifiees_pendant_la_selection() {
        let cfg = config(&[]);
        let sh = shared(cfg.clone());
        let mut f = fake(session("jungle", false, false, &[], 0));
        f.recommended = json!([{
            "keystone": {"name": "Conquérant"}, "perks": [{"id": 8010}], "primaryPerkStyleId": 8000,
            "secondaryPerkStyleId": 8100, "recommendationId": "r1"
        }]);
        let mine = json!([8005, 9111, 9104, 8014, 8233, 8236, 5005, 5008, 5001]);
        let edit = |champ: i64, rec: &str| RuneEdit::parse(&json!({ "champ": champ, "rec": rec, "a": 8000, "b": 8200, "p": mine }));
        // Reste de la sélection d'avant : oublié.
        sh.lock().rune_edit = edit(64, "r1");
        let mut bot = Bot::default();
        let mut play = |e: Option<Option<RuneEdit>>| {
            if let Some(e) = e {
                sh.lock().rune_edit = e;
            }
            for _ in 0..3 {
                bot.champ_select(&f, &sh, &cfg).unwrap();
            }
            f.perks.borrow().clone()
        };
        assert_eq!(play(None), [json!([8010])]);
        // Modifiées : une seule nouvelle page, avec tes runes.
        assert_eq!(play(Some(edit(64, "r1"))), [json!([8010]), mine.clone()]);
        // Celles d'un autre champion ou d'une autre proposition ne s'appliquent pas.
        assert_eq!(play(Some(edit(234, "r1"))).last(), Some(&json!([8010])));
        assert_eq!(play(Some(edit(64, "r2"))).last(), Some(&json!([8010])));
        // Après le verrouillage aussi, puis remises comme avant.
        f.sess.borrow_mut()["myTeam"][0]["championId"] = json!(64);
        f.sess.borrow_mut()["actions"][1][0]["completed"] = json!(true);
        assert_eq!(play(Some(edit(64, "r1"))).last(), Some(&mine));
        assert_eq!(f.page.borrow().0, 9064);
        assert_eq!(play(Some(None)).last(), Some(&json!([8010])));
        // Une page incomplète n'est jamais envoyée au client.
        assert_eq!(RuneEdit::parse(&json!({ "champ": 64, "rec": "r1", "a": 8000, "b": 8200, "p": [8005] })), None);
    }

    #[test]
    fn runes_remises_si_le_client_passe_par_dessus_au_verrouillage() {
        let mut cfg = config(&[]);
        set_rune(&mut cfg, "", 64, 777, "Ma page");
        for (now, want) in [(1, 777), (888, 888)] {
            let sh = shared(cfg.clone());
            let mut f = fake(session("jungle", false, false, &[], 0));
            f.pages = vec![(777, "Ma page"), (888, "Autre")];
            let mut bot = Bot::default();
            for _ in 0..3 {
                bot.champ_select(&f, &sh, &cfg).unwrap();
            }
            assert_eq!(f.page.borrow().0, 777);
            // Verrouillé, et la page a changé : celle du jeu (1) est remplacée, une des tiennes (888) gardée.
            {
                let mut s = f.sess.borrow_mut();
                s["myTeam"][0]["championId"] = json!(64);
                s["actions"][1][0]["completed"] = json!(true);
            }
            *f.page.borrow_mut() = (now, "Changée".into());
            for _ in 0..3 {
                bot.champ_select(&f, &sh, &cfg).unwrap();
            }
            assert_eq!(f.page.borrow().0, want);
        }
    }

    #[test]
    fn desactive_runes_des_le_survol() {
        let mut cfg = config(&[]);
        (cfg.ban, cfg.pick) = (false, false);
        set_rune(&mut cfg, "", 64, 777, "");
        let sh = shared(cfg.clone());
        let mut sess = session("jungle", false, false, &[], 0);
        sess["myTeam"][0]["championPickIntent"] = json!(64);
        let f = fake(sess);
        Bot::default().champ_select(&f, &sh, &cfg).unwrap();
        assert_eq!(calls(&f), vec![c("PUT", "currentpage", Some(777))]);
    }

    #[test]
    fn desactive_on_met_quand_meme_tes_runes_sur_ton_choix() {
        for keep in [true, false] {
            let mut cfg = config(&[]);
            (cfg.ban, cfg.pick) = (false, false);
            cfg.runes_when_off = keep;
            set_rune(&mut cfg, "", 64, 777, "");
            let sh = shared(cfg.clone());
            // Tu as verrouillé Lee Sin toi-même.
            let mut sess = session("jungle", false, false, &[], 0);
            sess["myTeam"][0]["championId"] = json!(64);
            sess["actions"][1][0]["completed"] = json!(true);
            sess["actions"][1][0]["championId"] = json!(64);
            let f = fake(sess);
            let mut bot = Bot::default();
            for _ in 0..3 {
                bot.champ_select(&f, &sh, &cfg).unwrap();
            }
            let want = if keep { vec![c("PUT", "currentpage", Some(777))] } else { vec![] };
            assert_eq!(calls(&f), want);
        }
    }

    /// Lee Sin verrouillé sur le compte « B » qui a ces pages ; renvoie les requêtes et le journal.
    fn lock_lee_on_account_b(cfg: Config, pages: Vec<(i64, &'static str)>) -> (Vec<(String, String, Option<i64>)>, Vec<String>) {
        let sh = shared(cfg.clone());
        sh.lock().account = "B".into();
        let mut f = fake(session("jungle", true, false, &[], 0));
        f.pages = pages;
        let mut bot = Bot::default();
        for _ in 0..4 {
            bot.champ_select(&f, &sh, &cfg).unwrap();
        }
        let log = sh.lock().log.iter().map(|l| l.1.clone()).collect();
        (calls(&f), log)
    }

    #[test]
    fn autre_compte_page_du_meme_nom() {
        let mut cfg = config(&[]);
        set_rune(&mut cfg, "A", 64, 777, "Lee Sin jungle");
        let (calls, log) = lock_lee_on_account_b(cfg, vec![(999, "Autre"), (888, "lee sin Jungle ")]);
        assert_eq!(calls, vec![c("PATCH", "lock", Some(64)), c("PUT", "currentpage", Some(888))]);
        assert!(log.contains(&"Runes : Page 888".to_string()), "{log:?}");
    }

    #[test]
    fn autre_compte_sans_page_pareille_runes_du_jeu() {
        let mut cfg = config(&[]);
        set_rune(&mut cfg, "A", 64, 777, "Lee Sin jungle");
        let (calls, log) = lock_lee_on_account_b(cfg, vec![(999, "Autre")]);
        assert_eq!(calls, vec![c("PATCH", "lock", Some(64))]);
        assert!(log.contains(&"Runes du jeu : Recommandée".to_string()), "{log:?}");
    }

    #[test]
    fn runes_du_jeu_choisies_sur_ce_compte() {
        let mut cfg = config(&[]);
        set_rune(&mut cfg, "A", 64, 777, "Lee Sin jungle");
        set_rune(&mut cfg, "B", 64, 0, "");
        let (calls, _) = lock_lee_on_account_b(cfg, vec![(888, "Lee Sin jungle")]);
        assert_eq!(calls, vec![c("PATCH", "lock", Some(64))]);
    }

    #[test]
    fn page_du_compte_supprimee() {
        let mut cfg = config(&[]);
        set_rune(&mut cfg, "B", 64, 777, "Vieille page");
        let (calls, log) = lock_lee_on_account_b(cfg, vec![(888, "Autre")]);
        assert_eq!(calls, vec![c("PATCH", "lock", Some(64))]);
        assert!(log.contains(&"Ta page de runes « Vieille page » n'existe plus : runes du jeu gardées".to_string()), "{log:?}");
    }

    #[test]
    fn runes_desactivees_on_ne_touche_a_rien() {
        let mut cfg = config(&[]);
        set_rune(&mut cfg, "", 64, 777, "");
        cfg.runes_on = false;
        let sh = shared(cfg.clone());
        let f = fake(session("jungle", true, false, &[], 0));
        let mut bot = Bot::default();
        for _ in 0..4 {
            bot.champ_select(&f, &sh, &cfg).unwrap();
        }
        assert_eq!(calls(&f), vec![c("PATCH", "lock", Some(64))]);
        assert!(!sh.lock().log.iter().any(|l| l.1.starts_with("Runes")));
    }

    #[test]
    fn sorts_choisis_pour_le_champion() {
        let mut cfg = config(&[]);
        cfg.spells.insert("JUNGLE:64".into(), [11, 4]);
        let sh = shared(cfg.clone());
        let f = fake(session("jungle", true, false, &[], 0));
        let mut bot = Bot::default();
        for _ in 0..4 {
            bot.champ_select(&f, &sh, &cfg).unwrap();
        }
        assert_eq!(calls(&f), vec![c("PATCH", "lock", Some(64)), c("PATCH", "my-selection", Some(11))]);
        assert_eq!(sh.lock().log.iter().filter(|l| l.1 == "Sorts : Châtiment et Saut éclair").count(), 1);
    }

    #[test]
    fn skin_choisi_mis_une_seule_fois() {
        let mut cfg = config(&[]);
        cfg.skins.insert(64, 64004);
        let sh = shared(cfg.clone());
        let f = fake(session("jungle", true, false, &[], 0));
        let mut bot = Bot::default();
        let turn = |bot: &mut Bot| (0..4).for_each(|_| bot.champ_select(&f, &sh, &cfg).unwrap());
        turn(&mut bot);
        // Verrouillé, mais le client n'a pas encore mis le skin d'avant : on attend.
        assert_eq!(calls(&f), vec![c("PATCH", "lock", Some(64))]);
        f.sess.borrow_mut()["myTeam"][0]["selectedSkinId"] = json!(64001);
        turn(&mut bot);
        let once = vec![c("PATCH", "lock", Some(64)), c("PATCH", "skin", Some(64004))];
        assert_eq!(calls(&f), once);
        // Un autre skin pris à la main dans la sélection : il reste.
        f.sess.borrow_mut()["myTeam"][0]["selectedSkinId"] = json!(64006);
        turn(&mut bot);
        assert_eq!(calls(&f), once);
    }

    /// Sélection où le client a déjà mis des sorts (D, F) sur ma case.
    fn with_spells(role: &str, d: i64, f: i64) -> Value {
        let mut s = session(role, true, false, &[], 0);
        s["myTeam"][0]["spell1Id"] = json!(d);
        s["myTeam"][0]["spell2Id"] = json!(f);
        s
    }

    fn spells_after(cfg: &Config, sess: Value) -> (Vec<(String, String, Option<i64>)>, Value) {
        let sh = shared(cfg.clone());
        let f = fake(sess);
        let mut bot = Bot::default();
        for _ in 0..4 {
            bot.champ_select(&f, &sh, cfg).unwrap();
        }
        let me = f.sess.borrow()["myTeam"][0].clone();
        (calls(&f), json!([me["spell1Id"], me["spell2Id"]]))
    }

    #[test]
    fn chatiment_obligatoire_en_jungle_et_flash_sur_sa_touche() {
        let mut cfg = config(&[]);
        cfg.spells.insert("JUNGLE:64".into(), [4, 14]); // Saut éclair + Embrasement choisis pour Lee Sin
        cfg.flash = Some(1); // Saut éclair sur F, sauf pour Lee Sin : choisi exprès sur D
        let (_, spells) = spells_after(&cfg, with_spells("jungle", 4, 14));
        assert_eq!(spells, json!([4, 11]));
        cfg.spells.clear();
        let (_, spells) = spells_after(&cfg, with_spells("jungle", 4, 14));
        assert_eq!(spells, json!([11, 4]));
        // Une seule case choisie : l'autre reste celle de League.
        cfg.spells.insert("TOP:64".into(), [0, 14]);
        let (_, spells) = spells_after(&cfg, with_spells("top", 4, 12));
        assert_eq!(spells, json!([4, 14]));
        let (_, spells) = spells_after(&cfg, with_spells("top", 14, 4));
        assert_eq!(spells, json!([4, 14]));
    }

    #[test]
    fn sorts_du_client_on_corrige_seulement_ce_qui_cloche() {
        let mut cfg = config(&[]);
        cfg.flash = Some(0);
        // Rien de choisi, le client a déjà Châtiment et Saut éclair sur D : on ne touche à rien.
        let (calls, spells) = spells_after(&cfg, with_spells("jungle", 4, 11));
        assert_eq!(calls, vec![c("PATCH", "lock", Some(64))]);
        assert_eq!(spells, json!([4, 11]));
        // Autofill au milieu avec Châtiment : remplacé (Embrasement), Saut éclair reste sur D.
        let (_, spells) = spells_after(&cfg, with_spells("middle", 11, 4));
        assert_eq!(spells, json!([4, 14]));
    }

    #[test]
    fn vue_de_la_selection_equipes_bans_et_echanges() {
        let s = json!({
            "localPlayerCellId": 1,
            "myTeam": [
                {"cellId": 0, "assignedPosition": "top", "championId": 86, "gameName": "Caché", "nameVisibilityType": "HIDDEN"},
                {"cellId": 1, "assignedPosition": "jungle", "championId": 0, "championPickIntent": 64, "gameName": "Moi"}
            ],
            "theirTeam": [{"cellId": 5, "championId": 0}],
            "bans": {"myTeamBans": [], "theirTeamBans": [99]},
            "actions": [
                [{"id": 1, "actorCellId": 0, "type": "ban", "completed": true, "isAllyAction": true, "championId": 11},
                 {"id": 2, "actorCellId": 1, "type": "ban", "completed": true, "isAllyAction": true, "championId": 0}],
                [{"id": 3, "actorCellId": 0, "type": "pick", "completed": true, "championId": 86}],
                [{"id": 4, "actorCellId": 5, "type": "pick", "completed": false, "isInProgress": true, "championId": 0}],
                [{"id": 5, "actorCellId": 1, "type": "pick", "completed": false, "championId": 0}]
            ],
            "trades": [{"id": 9, "cellId": 0, "state": "INVALID"}],
            "positionSwaps": [{"id": 4, "cellId": 0, "state": "RECEIVED"}],
            "pickOrderSwaps": [{"id": 6, "cellId": 0, "state": "AVAILABLE"}],
            "timer": {"phase": "BAN_PICK", "internalNowInEpochMs": 1000, "adjustedTimeLeftInPhase": 30000}
        });
        let v = cs_view(&s);
        let top = &v["ally"][0];
        assert_eq!((top["champ"].as_i64(), top["locked"].as_bool(), top["name"].as_str()), (Some(86), Some(true), Some("")));
        assert_eq!(top["pos"], "TOP");
        let me = &v["ally"][1];
        assert_eq!((me["me"].as_bool(), me["champ"].as_i64(), me["locked"].as_bool()), (Some(true), Some(64), Some(false)));
        assert_eq!((me["name"].as_str(), me["order"].as_i64()), (Some("Moi"), Some(3)));
        assert_eq!(v["enemy"][0]["acting"], true);
        // Un ban passé (0) laisse sa case vide ; ceux de l'adversaire viennent de la liste à part.
        assert_eq!(v["bans"], json!({"ally": [11, 0], "enemy": [99], "slots": [2, 0]}));
        assert_eq!(v["step"], "pick");
        assert_eq!(
            v["swaps"],
            json!([
                {"kind": "order", "id": 6, "cell": 0, "state": "AVAILABLE"},
                {"kind": "position", "id": 4, "cell": 0, "state": "RECEIVED"}
            ])
        );
        assert_eq!((v["phase"].as_str(), v["ends"].as_i64()), (Some("BAN_PICK"), Some(31000)));
    }

    #[test]
    fn surnoms_du_classe_comme_dans_league() {
        let hidden = |cell: i64, id: &str| json!({"cellId": cell, "nameVisibilityType": "HIDDEN", "gameName": "", "puuid": "", "obfuscatedPuuid": id});
        let known = |cell: i64, name: &str| json!({"cellId": cell, "nameVisibilityType": "UNHIDDEN", "gameName": name, "puuid": name, "obfuscatedPuuid": ""});
        let mut places = vec![];
        let mut names = |team: Value| -> Vec<String> {
            let s = json!({"localPlayerCellId": 7, "myTeam": team});
            let mut v = cs_view(&s);
            name_allies(&s, &mut places, &mut v);
            arr(&v, "ally").iter().map(|p| p["name"].as_str().unwrap().into()).collect()
        };
        // Côté rouge : les cases vont de 5 à 9, les surnoms partent quand même du premier.
        let start = json!([hidden(5, "a"), hidden(6, "b"), known(7, "Moi"), hidden(8, "c"), known(9, "Duo")]);
        assert_eq!(names(start), ["Gromp", "Krug", "Moi (Lycan)", "Corbin", "Duo (Carapateur)"]);
        // Le duo échange son tour : chacun garde son surnom.
        let swapped = json!([hidden(5, "a"), known(6, "Duo"), known(7, "Moi"), hidden(8, "c"), hidden(9, "b")]);
        assert_eq!(names(swapped), ["Gromp", "Duo (Carapateur)", "Moi (Lycan)", "Corbin", "Krug"]);
        // Hors classé : les pseudos, sans surnom.
        assert_eq!(names(json!([{"cellId": 0, "nameVisibilityType": "VISIBLE", "gameName": "Léa", "puuid": "l"}])), ["Léa"]);
    }

    #[test]
    fn bans_dans_les_cases_du_client() {
        let ban = |cell: i64, id: i64, done: bool| {
            json!({"actorCellId": cell, "type": "ban", "completed": done, "isInProgress": !done, "isAllyAction": cell < 5, "championId": id})
        };
        // Les deux premiers n'ont pas fini (le 2e survole Miss Fortune) : leurs cases restent vides, rien ne se décale.
        let mut s = json!({"actions": [[
            ban(0, 0, false), ban(1, 21, false), ban(2, 99, true), ban(3, 11, true), ban(4, 74, true),
            ban(5, 0, false), ban(6, 0, true)
        ]]});
        assert_eq!(cs_view(&s)["bans"], json!({"ally": [0, 0, 99, 11, 74], "enemy": [], "slots": [5, 2]}));
        s["actions"][0][0] = ban(0, 35, true);
        s["actions"][0][6] = ban(6, 20, true);
        assert_eq!(cs_view(&s)["bans"], json!({"ally": [35, 0, 99, 11, 74], "enemy": [0, 20], "slots": [5, 2]}));
    }

    #[test]
    fn echange_de_role_apres_verrouillage_refait_les_sorts() {
        let mut cfg = config(&[]);
        cfg.spells.insert("MIDDLE:64".into(), [4, 14]);
        cfg.spells.insert("JUNGLE:64".into(), [4, 11]);
        let sh = shared(cfg.clone());
        let mut s = session("middle", true, false, &[], 0);
        s["myTeam"][0]["championId"] = json!(64);
        s["actions"][1][0]["championId"] = json!(64);
        s["actions"][1][0]["completed"] = json!(true);
        let f = fake(s);
        let mut bot = Bot::default();
        for _ in 0..3 {
            bot.champ_select(&f, &sh, &cfg).unwrap();
        }
        f.sess.borrow_mut()["myTeam"][0]["assignedPosition"] = json!("jungle");
        for _ in 0..3 {
            bot.champ_select(&f, &sh, &cfg).unwrap();
        }
        let me = f.sess.borrow()["myTeam"][0].clone();
        assert_eq!([int(&me, "spell1Id"), int(&me, "spell2Id")], [4, 11], "Châtiment après l'échange");
    }

    #[test]
    fn echange_de_champion_apres_verrouillage_refait_les_sorts() {
        let mut cfg = config(&[]);
        cfg.spells.insert("JUNGLE:64".into(), [11, 4]);
        cfg.spells.insert("JUNGLE:121".into(), [4, 11]);
        let sh = shared(cfg.clone());
        let f = fake(session("jungle", true, false, &[], 0));
        let mut bot = Bot::default();
        for _ in 0..4 {
            bot.champ_select(&f, &sh, &cfg).unwrap();
        }
        // Un allié échange son Kha'Zix contre ton Lee Sin.
        f.sess.borrow_mut()["myTeam"][0]["championId"] = json!(121);
        for _ in 0..3 {
            bot.champ_select(&f, &sh, &cfg).unwrap();
        }
        assert_eq!(
            calls(&f),
            vec![c("PATCH", "lock", Some(64)), c("PATCH", "my-selection", Some(11)), c("PATCH", "my-selection", Some(4))]
        );
        assert_eq!(sh.lock().log.iter().filter(|l| l.1 == "Échange : tu joues Kha'Zix").count(), 1);
    }
}
