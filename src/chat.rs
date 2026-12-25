//! Les messages privés avec tes amis, lus et envoyés par le client League. Rien n'est gardé sur le PC.

use crate::lcu::Api;
use crate::social::{list, safe, text};
use serde_json::{Value, json};

/// Les conversations, et ce que le client signale quand un message arrive (voir `live`).
pub const TOPIC: &str = "/lol-chat/v1/conversations";
const ACTIVE: &str = "/lol-chat/v1/conversations/active";

/// Un message réduit à ce que la page montre. `m` : c'est toi qui l'as écrit.
fn message(conv: &str, m: &Value) -> Value {
    json!({ "m": text(m, "fromId") != conv, "t": m["timestamp"], "b": m["body"] })
}

/// Les conversations avec tes amis (pas le salon ni la sélection) : le dernier message et les non lus.
pub fn view(api: &dyn Api) -> Option<Value> {
    let all = api.get(TOPIC).ok()??;
    Some(list(&all).iter().filter(|c| c["type"] == "chat").map(|c| {
        let last = &c["lastMessage"];
        json!({
            "id": c["id"], "n": c["gameName"], "u": c["unreadMessageCount"].as_u64().unwrap_or(0),
            "d": if last["type"] == "chat" { message(text(c, "id"), last) } else { Value::Null },
        })
    }).collect())
}

/// Les messages d'une conversation, du plus vieux au plus récent. Vide si vous ne vous êtes jamais écrit.
pub fn thread(api: &dyn Api, id: &str) -> Option<Value> {
    let id = safe(id)?;
    let all = api.get(&format!("{TOPIC}/{id}/messages")).ok()?.unwrap_or_default();
    // « system » : le client note les arrivées et les départs.
    Some(list(&all).iter().filter(|m| m["type"] == "chat").map(|m| message(id, m)).collect())
}

/// Envoyer un message, ou dire au client qu'une conversation est lue.
pub fn act(api: &dyn Api, v: &Value) -> Result<(), &'static str> {
    const REFUSED: &str = "Message pas envoyé : League a refusé";
    let id = v["id"].as_str().and_then(safe).ok_or("Demande inconnue")?;
    let call = |method: &str, path: &str, body: &Value| api.call(method, path, Some(body)).map_err(|_| REFUSED);
    match v["do"].as_str().unwrap_or("") {
        "envoyer" => {
            let t: String = text(v, "t").trim().chars().take(500).collect();
            if t.is_empty() {
                return Err("Écris d'abord un message");
            }
            let (path, body) = (format!("{TOPIC}/{id}/messages"), json!({ "body": t, "type": "chat" }));
            // Rien en réponse : pas encore de conversation avec cet ami, on l'ouvre.
            if call("POST", &path, &body)?.is_none() {
                call("POST", TOPIC, &json!({ "id": id, "type": "chat" }))?;
                call("POST", &path, &body)?.ok_or(REFUSED)?;
            }
        }
        // Le client marque comme lue la conversation ouverte à l'écran : on l'ouvre, puis on remet celle d'avant.
        "lu" => {
            let before = api.get(ACTIVE).ok().flatten().unwrap_or_default();
            call("PUT", ACTIVE, &json!({ "id": id }))?;
            match text(&before, "id") {
                "" => api.call("DELETE", ACTIVE, None).map_err(|_| REFUSED)?,
                b if b == id => None,
                b => call("PUT", ACTIVE, &json!({ "id": b }))?,
            };
        }
        _ => return Err("Demande inconnue"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lcu::ApiError;
    use std::cell::RefCell;

    /// Un client où la conversation « b@x » n'existe pas tant qu'on ne l'a pas ouverte.
    #[derive(Default)]
    struct Fake(RefCell<Vec<String>>);
    impl Api for Fake {
        fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Option<Value>, ApiError> {
            let opened = self.0.borrow().iter().any(|l| l.starts_with("POST /lol-chat/v1/conversations {"));
            if method != "GET" {
                self.0.borrow_mut().push(format!("{method} {path} {}", body.map(Value::to_string).unwrap_or_default()));
            }
            Ok(match (method, path) {
                ("GET", TOPIC) => Some(json!([
                    { "id": "a@x", "type": "chat", "gameName": "Léa", "unreadMessageCount": 2, "lastMessage": { "type": "chat", "fromId": "a@x", "body": "go ?", "timestamp": "T" } },
                    { "id": "s@x", "type": "championSelect" },
                ])),
                ("GET", "/lol-chat/v1/conversations/a@x/messages") => Some(json!([
                    { "type": "system", "body": "joined_room", "fromId": "moi@x" },
                    { "type": "chat", "body": "oui", "fromId": "moi@x", "timestamp": "T" },
                ])),
                ("POST", "/lol-chat/v1/conversations/b@x/messages") if !opened => None,
                ("POST", _) => Some(json!({})),
                _ => None,
            })
        }
    }

    #[test]
    fn conversations_et_messages() {
        let api = Fake::default();
        assert_eq!(view(&api), Some(json!([{ "id": "a@x", "n": "Léa", "u": 2, "d": { "m": false, "t": "T", "b": "go ?" } }])));
        assert_eq!(thread(&api, "a@x"), Some(json!([{ "m": true, "t": "T", "b": "oui" }])));
        assert_eq!(thread(&api, "b@x"), Some(json!([])), "jamais écrit");
        assert_eq!(thread(&api, "../x"), None);
    }

    #[test]
    fn envoyer_et_marquer_lu() {
        let api = Fake::default();
        assert!(act(&api, &json!({ "do": "envoyer", "id": "a@x", "t": "  " })).is_err());
        assert!(api.0.borrow().is_empty(), "un message vide ne part pas");
        assert!(act(&api, &json!({ "do": "envoyer", "id": "a@x", "t": " salut " })).is_ok());
        assert_eq!(api.0.take(), [r#"POST /lol-chat/v1/conversations/a@x/messages {"body":"salut","type":"chat"}"#], "envoyé une seule fois");
        assert!(act(&api, &json!({ "do": "envoyer", "id": "b@x", "t": "yo" })).is_ok());
        assert_eq!(api.0.take().len(), 3, "refusé, ouvert, renvoyé");
        assert!(act(&api, &json!({ "do": "lu", "id": "a@x" })).is_ok());
        assert_eq!(api.0.take(), [r#"PUT /lol-chat/v1/conversations/active {"id":"a@x"}"#, "DELETE /lol-chat/v1/conversations/active "]);
    }
}
