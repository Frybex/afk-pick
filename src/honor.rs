//! Les honneurs de fin de partie, sans passer par la fenêtre de League. Comme elle : chaque clic envoie un
//! honneur tout de suite, puis le bulletin est rendu une fois, et le client passe à la suite. Les votes non
//! utilisés restent pour la partie suivante (quatre au plus).

use crate::lcu::Api;
use crate::state::Shared;
use serde_json::{Value, json};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const BALLOT: &str = "/lol-honor-v2/v1/ballot";
/// Ce que le client attend avant de quitter l'écran de fin : le vote, puis un défi, une mission, un rang…
const STEP: &str = "/lol-pre-end-of-game/v1/currentSequenceEvent";
const VOTE: &str = "honor-vote";

fn list(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or(&[])
}

/// Le vote ouvert en ce moment, ou rien : `votes` au total, `done` les joueurs déjà honorés, `ally` et `foe`.
pub fn view(api: &dyn Api, players: impl Fn(i64) -> Option<Value>) -> Option<Value> {
    if api.get(STEP).ok()??["name"] != VOTE {
        return None;
    }
    let ballot = api.get(BALLOT).ok()??;
    let game = ballot["gameId"].as_i64().unwrap_or(0);
    if game == 0 {
        // Pas encore reçu : la fenêtre de League le redemande aussi, de temps en temps.
        static ASKED: Mutex<Option<Instant>> = Mutex::new(None);
        let mut at = ASKED.lock().unwrap_or_else(|e| e.into_inner());
        if at.is_none_or(|t| t.elapsed() > Duration::from_secs(3)) {
            *at = Some(Instant::now());
            let _ = api.call("POST", "/lol-honor-v2/v1/ballot/refresh", None);
        }
        return None;
    }
    compose(&ballot, &players(game).unwrap_or_default(), &crate::history::ally_grades(api, game))
}

fn compose(ballot: &Value, game: &Value, grades: &[(String, String)]) -> Option<Value> {
    let votes = ballot["votePool"]["votes"].as_i64().unwrap_or(0);
    let side = |key: &str| -> Vec<Value> {
        list(&ballot[key])
            .iter()
            .filter(|p| p["puuid"].as_str().is_some_and(|p| !p.is_empty()))
            .map(|p| {
                let seen = list(&game["players"]).iter().find(|g| g["puuid"] == p["puuid"]).unwrap_or(&Value::Null);
                let name = [&seen["name"], &p["summonerName"]].into_iter().filter_map(Value::as_str).find(|n| !n.is_empty());
                let grade = grades.iter().find(|g| p["puuid"] == g.0.as_str()).map(|g| &g.1);
                json!({ "g": grade, "p": p["puuid"], "n": name.unwrap_or(""), "c": p["championId"], "k": seen["k"], "d": seen["d"], "a": seen["a"] })
            })
            .collect()
    };
    let (ally, foe) = (side("eligibleAllies"), side("eligibleOpponents"));
    let done: Vec<&Value> = list(&ballot["honoredPlayers"]).iter().map(|h| &h["recipientPuuid"]).collect();
    (votes > 0 && !(ally.is_empty() && foe.is_empty()))
        .then(|| json!({ "id": ballot["gameId"], "votes": votes, "done": done, "ally": ally, "foe": foe }))
}

/// `{"p": joueur}` : l'honorer. `{"fin": true}` : rendre le bulletin.
pub fn act(api: &dyn Api, sh: &Shared, v: &Value) -> Result<(), &'static str> {
    const LATE: &str = "Trop tard, League a fermé le vote";
    if let Some(p) = v["p"].as_str() {
        // Seulement quelqu'un du bulletin en cours, et une seule fois.
        let ballot = api.get(BALLOT).ok().flatten().unwrap_or_default();
        if !["eligibleAllies", "eligibleOpponents"].iter().any(|k| list(&ballot[*k]).iter().any(|e| e["puuid"] == p)) {
            return Err(LATE);
        }
        if list(&ballot["honoredPlayers"]).iter().any(|h| h["recipientPuuid"] == p) {
            return Ok(());
        }
        api.call("POST", "/lol-honor/v1/honor", Some(&json!({ "recipientPuuid": p, "honorType": "HEART" }))).map_err(|_| LATE)?;
        sh.log("Honneur donné");
        return Ok(());
    }
    if v["fin"] != true {
        return Err("Demande inconnue");
    }
    // Ensuite, le robot revient dans le groupe (voir `back`).
    sh.lock().back = 3;
    // Déjà rendu dans League : rien à faire.
    if api.get(STEP).ok().flatten().is_none_or(|s| s["name"] != VOTE) {
        return Ok(());
    }
    api.call("POST", "/lol-honor/v1/ballot", None).map_err(|_| LATE)?;
    Ok(())
}

/// Termine l'étape en cours, comme la fenêtre de League. Jamais `skip-pre-end-of-game` : il efface aussi les
/// étapes des parties suivantes, et le vote ne s'ouvre plus jusqu'au redémarrage de League.
pub fn pass(api: &dyn Api, vote_too: bool) {
    let step = api.get(STEP).ok().flatten().unwrap_or_default();
    if let Some(name) = step["name"].as_str().filter(|n| !n.is_empty() && (vote_too || *n != VOTE)) {
        let _ = api.call("POST", &format!("/lol-pre-end-of-game/v1/complete/{name}"), None);
    }
}

/// Après les honneurs : « Rejouer », comme le bouton de League. Sans lui on reste sur l'écran de fin, hors du groupe.
pub fn back(api: &dyn Api, sh: &Shared, phase: &str) {
    let left = sh.lock().back;
    if left == 0 {
        return;
    }
    match phase {
        // Pas encore : le bulletin part, ou League montre encore un défi ou un rang.
        "WaitingForStats" | "PreEndOfGame" => {}
        "EndOfGame" => {
            let done = api.call("POST", crate::server::PLAY_AGAIN, None).is_ok();
            sh.lock().back = if done { 0 } else { left - 1 };
            if done {
                sh.log("De retour dans le groupe");
            }
        }
        _ => sh.lock().back = 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lcu::ApiError;
    use std::cell::RefCell;

    struct Fake {
        step: &'static str,
        ballot: Value,
        graded: i64,
        sent: RefCell<Vec<(String, Value)>>,
    }

    impl Api for Fake {
        fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Option<Value>, ApiError> {
            if method == "POST" {
                self.sent.borrow_mut().push((path.into(), body.cloned().unwrap_or_default()));
                return Ok(None);
            }
            Ok(match path {
                STEP => Some(json!({ "name": self.step, "priority": 0 })),
                BALLOT => Some(self.ballot.clone()),
                "/lol-champion-mastery/v1/notifications" => Some(json!({ "gameId": self.graded, "playerGrade": "B", "memberGrades": [
                    { "puuid": "a", "grade": "S+" }, { "puuid": "b", "grade": "?" }] })),
                _ => None,
            })
        }
    }

    fn fake(step: &'static str, votes: i64) -> Fake {
        let ballot = json!({ "gameId": 9, "votePool": { "votes": votes }, "honoredPlayers": [{ "recipientPuuid": "b", "honorType": "HEART" }],
            "eligibleAllies": [{ "puuid": "a", "summonerName": "", "championId": 64 }, { "puuid": "b", "summonerName": "Bob", "championId": 1 }],
            "eligibleOpponents": [{ "puuid": "c", "summonerName": "", "championId": 2 }] });
        Fake { step, ballot, graded: 9, sent: Default::default() }
    }

    #[test]
    fn bulletin_reduit_avec_les_scores() {
        let game = |id| (id == 9).then(|| json!({ "players": [{ "puuid": "a", "name": "Ana", "k": 1, "d": 2, "a": 3 }] }));
        let v = view(&fake(VOTE, 2), game).unwrap();
        assert_eq!((&v["votes"], &v["done"]), (&json!(2), &json!(["b"])));
        assert_eq!(v["ally"][0], json!({ "g": "S+", "p": "a", "n": "Ana", "c": 64, "k": 1, "d": 2, "a": 3 }));
        assert!(v["ally"][1]["g"].is_null(), "pas une note");
        let old = Fake { graded: 8, ..fake(VOTE, 2) };
        assert!(view(&old, game).unwrap()["ally"][0]["g"].is_null(), "note d'une autre partie");
        assert_eq!((&v["ally"][1]["n"], &v["foe"][0]["n"]), (&json!("Bob"), &json!("")));
        assert!(view(&fake("missions-celebration", 2), game).is_none(), "vote fini");
        assert!(view(&fake(VOTE, 0), game).is_none(), "aucun vote");
    }

    #[test]
    fn bulletin_pas_encore_recu_redemande() {
        let mut api = fake(VOTE, 1);
        api.ballot = json!({ "gameId": 0, "eligibleAllies": [], "eligibleOpponents": [], "votePool": { "votes": 1 } });
        assert!(view(&api, |_| None).is_none() && view(&api, |_| None).is_none());
        assert_eq!(api.sent.borrow().len(), 1);
    }

    #[test]
    fn honorer_puis_rendre_le_bulletin() {
        let sh = Shared::new(std::env::temp_dir().join(format!("afk-pick-honneur-{}.json", std::process::id())));
        let api = fake(VOTE, 2);
        assert!(act(&api, &sh, &json!({ "p": "inconnu" })).is_err());
        assert!(act(&api, &sh, &json!({ "p": "b" })).is_ok(), "déjà honoré");
        assert!(api.sent.borrow().is_empty());
        act(&api, &sh, &json!({ "p": "a" })).unwrap();
        act(&api, &sh, &json!({ "fin": true })).unwrap();
        let ballot = || ("/lol-honor/v1/ballot".to_string(), Value::Null);
        assert_eq!(*api.sent.borrow(), [("/lol-honor/v1/honor".into(), json!({ "recipientPuuid": "a", "honorType": "HEART" })), ballot()]);
        // Déjà rendu dans League.
        let over = fake("", 2);
        act(&over, &sh, &json!({ "fin": true })).unwrap();
        assert!(over.sent.borrow().is_empty());
        // Puis retour dans le groupe, une seule fois, et seulement à l'écran de fin.
        back(&over, &sh, "PreEndOfGame");
        assert!(over.sent.borrow().is_empty());
        back(&over, &sh, "EndOfGame");
        back(&over, &sh, "EndOfGame");
        assert_eq!(*over.sent.borrow(), [(crate::server::PLAY_AGAIN.to_string(), Value::Null)]);
        // Déjà reparti autrement : on oublie.
        act(&over, &sh, &json!({ "fin": true })).unwrap();
        back(&over, &sh, "Lobby");
        back(&over, &sh, "EndOfGame");
        assert_eq!(over.sent.borrow().len(), 1);
    }

    #[test]
    fn etape_sans_fenetre_terminee_mais_pas_le_vote() {
        let sent = |step, vote_too| {
            let api = fake(step, 2);
            pass(&api, vote_too);
            api.sent.into_inner().into_iter().map(|s| s.0).collect::<Vec<_>>()
        };
        assert_eq!(sent("clash", false), ["/lol-pre-end-of-game/v1/complete/clash"]);
        assert!(sent(VOTE, false).is_empty(), "le vote attend la personne");
        assert_eq!(sent(VOTE, true), ["/lol-pre-end-of-game/v1/complete/honor-vote"]);
        assert!(sent("", true).is_empty());
    }
}
