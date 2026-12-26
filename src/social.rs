//! Les amis, leurs dossiers, ton groupe et les invitations, lus dans le client League et réduits à ce que
//! la page montre. Rien n'est gardé sur le PC.

use crate::lcu::Api;
use crate::state::Shared;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Mutex;

const FRIENDS: &str = "/lol-chat/v1/friends";
const GROUPS: &str = "/lol-chat/v1/friend-groups";
const LOBBY: &str = "/lol-lobby/v2/lobby";
const RECEIVED: &str = "/lol-lobby/v2/received-invitations";

/// Ce que le client signale quand ça change (voir `live`). Le salon est déjà suivi par le robot.
pub const TOPICS: [&str; 3] = [FRIENDS, GROUPS, RECEIVED];

pub fn list(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or(&[])
}

pub fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or("")
}

/// 0 en ligne dans League, 1 en partie, 2 en sélection, 3 absent, 4 connecté ailleurs que dans League, 5 hors ligne.
fn status(f: &Value) -> u8 {
    let game = f["lol"]["gameStatus"].as_str().unwrap_or("");
    match text(f, "availability") {
        "" | "offline" | "mobile" => 5,
        _ if text(f, "product") != "league_of_legends" => 4,
        _ if game == "championSelect" => 2,
        "dnd" if game != "inQueue" && !game.starts_with("hosting") => 1,
        _ if matches!(game, "inGame" | "spectating" | "tutorial") => 1,
        "away" => 3,
        _ => 0,
    }
}

/// Nom et icône d'un joueur qui n'est pas dans tes amis (gardés : ils ne changent pas en cours de session).
fn who(api: &dyn Api, puuid: &str) -> (String, i64) {
    static SEEN: Mutex<Option<HashMap<String, (String, i64)>>> = Mutex::new(None);
    if puuid.is_empty() {
        return Default::default();
    }
    if let Some(hit) = SEEN.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(puuid)) {
        return hit.clone();
    }
    let Some(v) = api.get(&format!("/lol-summoner/v2/summoners/puuid/{puuid}")).ok().flatten() else { return Default::default() };
    let name = [text(&v, "gameName"), text(&v, "displayName")].into_iter().find(|n| !n.is_empty()).unwrap_or("").to_string();
    let found = (name, v["profileIconId"].as_i64().unwrap_or(0));
    SEEN.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default().insert(puuid.into(), found.clone());
    found
}

/// Tout ce que la page montre : `dos` les dossiers dans l'ordre du client, `amis`, `gr` ton groupe (chef en
/// premier, vide si tu es seul), `inv` les invités qui n'ont pas répondu, `rec` les invitations reçues.
pub fn view(api: &dyn Api, sh: &Shared) -> Option<Value> {
    let friends = api.get(FRIENDS).ok()??;
    let groups = api.get(GROUPS).ok().flatten().unwrap_or_default();
    let lobby = api.get(LOBBY).ok().flatten().unwrap_or_default();
    let received = api.get(RECEIVED).ok().flatten().unwrap_or_default();
    let me = sh.lock().account.clone();
    Some(compose(&friends, &groups, &lobby, &received, &me, |p| who(api, p)))
}

fn compose(friends: &Value, groups: &Value, lobby: &Value, received: &Value, me: &str, who: impl Fn(&str) -> (String, i64)) -> Value {
    let friends = list(friends);
    let mut dos: Vec<&Value> = list(groups).iter().filter(|g| g["isMetaGroup"] != true).collect();
    dos.sort_by_key(|g| -g["priority"].as_i64().unwrap_or(0));
    // « Général » est le dossier du client qu'on ne renomme pas.
    let general = |g: &Value| text(g, "name").starts_with("**");
    let named = |puuid: &str, name: &str, icon: i64| -> (String, i64) {
        match friends.iter().find(|f| f["puuid"] == puuid) {
            Some(f) => (text(f, "gameName").into(), f["icon"].as_i64().unwrap_or(0)),
            None if !name.is_empty() && icon > 0 => (name.into(), icon),
            None => who(puuid),
        }
    };
    let mut members: Vec<&Value> = list(&lobby["members"]).iter().filter(|m| m["isBot"] != true).collect();
    members.sort_by_key(|m| m["isLeader"] != true);
    let member = |m: &&Value| {
        let (name, icon) = named(text(m, "puuid"), text(m, "summonerName"), m["summonerIconId"].as_i64().unwrap_or(0));
        json!({ "p": m["puuid"], "n": name, "i": icon, "me": m["puuid"] == me })
    };
    let waiting = |i: &&Value| i["state"] == "Pending" && !members.iter().any(|m| m["puuid"] == i["toPuuid"]);
    json!({
        "dos": dos.iter().map(|g| json!({ "id": g["id"], "n": if general(g) { "Général" } else { text(g, "name") }, "fix": general(g) })).collect::<Vec<_>>(),
        "amis": friends.iter().filter(|f| !text(f, "gameName").is_empty()).map(|f| json!({
            "id": f["id"], "p": f["puuid"], "n": f["gameName"], "t": f["gameTag"], "i": f["icon"], "s": status(f),
            "d": if f["displayGroupId"].is_null() { &f["groupId"] } else { &f["displayGroupId"] },
        })).collect::<Vec<_>>(),
        "gr": if members.len() > 1 { members.iter().map(member).collect::<Vec<_>>() } else { Vec::new() },
        "max": lobby["gameConfig"]["maxLobbySize"],
        "peut": lobby["localMember"]["allowedInviteOthers"] != false,
        "chef": lobby["localMember"]["isLeader"] != false,
        "inv": list(&lobby["invitations"]).iter().filter(waiting).map(|i| i["toPuuid"].clone()).collect::<Vec<_>>(),
        "rec": list(received).iter().filter(|r| r["state"] == "Pending" && r["canAcceptInvitation"] != false).map(|r| {
            let (name, icon) = named(text(r, "fromPuuid"), "", 0);
            json!({ "id": r["invitationId"], "n": if name.is_empty() { text(r, "fromSummonerName").into() } else { name }, "i": icon, "q": r["gameConfig"]["queueId"] })
        }).collect::<Vec<_>>(),
    })
}

/// Un morceau d'adresse venu de la page : rien qui puisse mener ailleurs dans le client.
pub fn safe(id: &str) -> Option<&str> {
    (!id.is_empty() && id.len() <= 160 && id.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_@.".contains(&c)) && !id.contains("..")).then_some(id)
}

/// Un geste de la page (inviter, ranger…). L'erreur est montrée telle quelle.
pub fn act(api: &dyn Api, sh: &Shared, v: &Value) -> Result<(), &'static str> {
    const REFUSED: &str = "League a refusé";
    const UNKNOWN: &str = "Demande inconnue";
    let send = |method: &str, path: &str, body: Option<&Value>| api.call(method, path, body).map_err(|_| REFUSED);
    let id = || v["id"].as_str().and_then(safe).ok_or(UNKNOWN);
    let folder = |key: &str| v[key].as_i64().filter(|n| *n >= 0).ok_or(UNKNOWN);
    // Un nom de dossier vide ou déjà pris serait refusé par le client sans explication.
    let name = |skip: i64| -> Result<String, &'static str> {
        let n: String = v["n"].as_str().unwrap_or("").trim().chars().take(24).collect();
        if n.is_empty() || n.starts_with("**") {
            return Err("Écris un nom pour ce dossier.");
        }
        let groups = send("GET", GROUPS, None)?.unwrap_or_default();
        let taken = list(&groups).iter().any(|g| g["id"] != skip && text(g, "name").to_lowercase() == n.to_lowercase());
        if taken { Err("Un dossier porte déjà ce nom.") } else { Ok(n) }
    };
    let move_to = |friend: &str, group: i64| send("PUT", &format!("{FRIENDS}/{friend}"), Some(&json!({ "groupId": group })));
    match v["do"].as_str().unwrap_or("") {
        "inviter" => {
            let friends = send("GET", FRIENDS, None)?.unwrap_or_default();
            let who = list(&friends).iter().find(|f| f["puuid"] == v["p"]).ok_or("Cet ami n'est plus dans ta liste")?;
            // Tout seul, pas encore de salon : on l'ouvre dans le mode choisi.
            if send("GET", LOBBY, None)?.is_none() {
                crate::server::open_lobby(api, sh, v["q"].as_i64().unwrap_or(0))?;
            }
            let who = who["puuid"].as_str().ok_or(UNKNOWN)?;
            let summoner = send("GET", &format!("/lol-summoner/v2/summoners/puuid/{}", safe(who).ok_or(UNKNOWN)?), None)?.unwrap_or_default();
            let sid = summoner["summonerId"].as_u64().filter(|n| *n > 0).ok_or(REFUSED)?;
            send("POST", &format!("{LOBBY}/invitations"), Some(&json!([{ "toSummonerId": sid, "toPuuid": who }])))?;
        }
        "retirer" => {
            let lobby = send("GET", LOBBY, None)?.unwrap_or_default();
            let who = list(&lobby["members"]).iter().find(|m| m["puuid"] == v["p"]).ok_or("Ce joueur n'est plus dans le groupe")?;
            send("POST", &format!("{LOBBY}/members/{}/kick", who["summonerId"].as_u64().unwrap_or(0)), None)?;
        }
        "quitter" => {
            send("DELETE", LOBBY, None)?;
        }
        "rejoindre" => {
            send("POST", &format!("{RECEIVED}/{}/accept", id()?), None)?;
        }
        "refuser" => {
            send("POST", &format!("{RECEIVED}/{}/decline", id()?), None)?;
        }
        "ajouter" => {
            // Quelqu'un de ton groupe : son nom complet est lu dans League.
            let full = match v["p"].as_str() {
                Some(p) => {
                    let s = send("GET", &format!("/lol-summoner/v2/summoners/puuid/{}", safe(p).ok_or(UNKNOWN)?), None)?.unwrap_or_default();
                    format!("{}#{}", text(&s, "gameName"), text(&s, "tagLine"))
                }
                None => text(v, "n").into(),
            };
            let (n, t) = full.split_once('#').ok_or("Écris son nom complet, comme Nono#EUW")?;
            let body = json!({ "gameName": n.trim(), "tagLine": t.trim(), "gameTag": t.trim() });
            send("POST", "/lol-chat/v2/friend-requests", Some(&body)).map_err(|_| "Personne à ce nom, ou demande déjà envoyée")?;
        }
        "nouveau" => {
            let n = name(-1)?;
            send("POST", GROUPS, Some(&json!({ "name": n })))?;
            // Créé depuis le menu d'un ami : il y va tout de suite.
            if let Some(friend) = v["id"].as_str().and_then(safe) {
                let groups = send("GET", GROUPS, None)?.unwrap_or_default();
                let made = list(&groups).iter().find(|g| g["name"] == n.as_str()).and_then(|g| g["id"].as_i64()).ok_or(REFUSED)?;
                move_to(friend, made)?;
            }
        }
        "renommer" => {
            let g = folder("d")?;
            let n = name(g)?;
            send("PUT", &format!("{GROUPS}/{g}"), Some(&json!({ "id": g, "name": n })))?;
        }
        "supprimer" => {
            // Zéro est « Général ». Ses amis y vont d'abord : aucun ne reste sans dossier.
            let g = folder("d").ok().filter(|g| *g > 0).ok_or(UNKNOWN)?;
            let friends = send("GET", FRIENDS, None)?.unwrap_or_default();
            for f in list(&friends).iter().filter(|f| f["groupId"] == g) {
                if let Some(f) = f["id"].as_str().and_then(safe) {
                    move_to(f, 0)?;
                }
            }
            send("DELETE", &format!("{GROUPS}/{g}"), None)?;
        }
        "ranger" => {
            move_to(id()?, folder("d")?)?;
        }
        _ => return Err(UNKNOWN),
    }
    changed(sh);
    Ok(())
}

/// La page doit relire les amis.
pub fn changed(sh: &Shared) {
    let mut s = sh.lock();
    s.social_rev += 1;
    s.state_rev += 1;
    s.core_rev = s.state_rev;
    drop(s);
    sh.wake();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn etat_d_un_ami() {
        let f = |a: &str, p: &str, g: &str| status(&json!({ "availability": a, "product": p, "lol": { "gameStatus": g } }));
        const L: &str = "league_of_legends";
        assert_eq!(f("chat", L, "outOfGame"), 0);
        assert_eq!(f("chat", L, "hosting_RANKED_SOLO_5x5"), 0);
        assert_eq!(f("dnd", L, "inGame"), 1);
        assert_eq!(f("dnd", L, "championSelect"), 2);
        assert_eq!(f("away", L, "outOfGame"), 3);
        assert_eq!(f("chat", "valorant", ""), 4);
        assert_eq!(f("offline", "", ""), 5);
        assert_eq!(f("mobile", L, ""), 5);
    }

    #[test]
    fn groupe_dossiers_et_invitations() {
        let friends = json!([
            { "id": "a@x", "puuid": "A", "gameName": "Léa", "gameTag": "EUW", "icon": 5, "availability": "chat", "product": "league_of_legends", "groupId": 1, "displayGroupId": 1, "lol": {} },
            { "id": "b@x", "puuid": "B", "gameName": "", "icon": 1 },
        ]);
        let groups = json!([{ "id": 0, "name": "**Default", "priority": 1 }, { "id": 1, "name": "Potes", "priority": 3 }]);
        let lobby = json!({
            "members": [{ "puuid": "MOI", "isLeader": false, "summonerName": "" }, { "puuid": "A", "isLeader": true, "summonerName": "" }],
            "localMember": { "isLeader": false, "allowedInviteOthers": false }, "gameConfig": { "maxLobbySize": 5 },
            "invitations": [{ "toPuuid": "C", "state": "Pending" }, { "toPuuid": "A", "state": "Pending" }, { "toPuuid": "D", "state": "Declined" }],
        });
        let rec = json!([{ "invitationId": "i1", "fromPuuid": "Z", "state": "Pending", "gameConfig": { "queueId": 440 } }]);
        let v = compose(&friends, &groups, &lobby, &rec, "MOI", |p| (format!("nom {p}"), 9));
        assert_eq!(v["dos"], json!([{ "id": 1, "n": "Potes", "fix": false }, { "id": 0, "n": "Général", "fix": true }]));
        assert_eq!(v["amis"].as_array().unwrap().len(), 1, "un ami sans nom n'est pas montré");
        assert_eq!(v["gr"][0]["n"], "Léa", "le chef en premier");
        assert_eq!(v["gr"][1], json!({ "p": "MOI", "n": "nom MOI", "i": 9, "me": true }));
        assert_eq!((&v["chef"], &v["peut"], &v["inv"]), (&json!(false), &json!(false), &json!(["C"])));
        assert_eq!(v["rec"][0], json!({ "id": "i1", "n": "nom Z", "i": 9, "q": 440 }));
        // Tout seul dans son salon : pas de groupe à montrer.
        let seul = compose(&friends, &groups, &json!({ "members": [{ "puuid": "MOI" }] }), &json!(null), "MOI", |_| Default::default());
        assert_eq!((&seul["gr"], &seul["chef"], &seul["rec"]), (&json!([]), &json!(true), &json!([])));
    }

    #[test]
    fn ajouter_quelqu_un_du_groupe() {
        struct Fake(std::cell::RefCell<Vec<Value>>);
        impl Api for Fake {
            fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Option<Value>, crate::lcu::ApiError> {
                if method == "GET" {
                    return Ok((path == "/lol-summoner/v2/summoners/puuid/P-1").then(|| json!({ "gameName": "Zoé", "tagLine": "EUW" })));
                }
                assert_eq!(path, "/lol-chat/v2/friend-requests");
                self.0.borrow_mut().push(body.cloned().unwrap());
                Ok(None)
            }
        }
        let sh = Shared::new(std::env::temp_dir().join("afk-pick-test-inexistant.json"));
        let api = Fake(Default::default());
        act(&api, &sh, &json!({ "do": "ajouter", "p": "P-1" })).unwrap();
        act(&api, &sh, &json!({ "do": "ajouter", "n": "Zoé#EUW" })).unwrap();
        let zoe = json!({ "gameName": "Zoé", "tagLine": "EUW", "gameTag": "EUW" });
        assert_eq!(*api.0.borrow(), [zoe.clone(), zoe]);
        assert!(act(&api, &sh, &json!({ "do": "ajouter", "p": "../x" })).is_err());
    }

    #[test]
    fn adresses_venues_de_la_page() {
        assert!(safe("1b2c-3d@eu1.pvp.net").is_some());
        assert!(safe("../x").is_none() && safe("a/b").is_none() && safe("a?b").is_none() && safe("").is_none());
    }
}
