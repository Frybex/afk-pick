//! Lecture JSON qui ne garde que les champs utiles. Le client League répond souvent 100 à 2 000 Ko
//! dont AFK Pick n'affiche que quelques champs : le reste est sauté sans jamais occuper de mémoire.

use serde_core::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};

/// Champs gardés pour chaque grosse réponse du client (début de l'adresse, champs à tous les niveaux).
const KEEP: [(&str, &[&str]); 17] = [
    (
        "/lol-gameflow/v1/session",
        &["gameData", "gameId", "queue", "id", "description", "shortName", "map", "name"],
    ),
    (
        "/lol-lobby/v2/lobby",
        &[
            "gameConfig", "queueId", "showPositionSelector", "maxLobbySize", "localMember", "isLeader",
            "allowedInviteOthers", "firstPositionPreference", "secondPositionPreference", "puuid", "members",
            "isBot", "summonerName", "summonerIconId", "summonerId", "invitations", "toPuuid", "state",
        ],
    ),
    (
        "/lol-champ-select/v1/session",
        &[
            "id", "gameId", "localPlayerCellId", "myTeam", "theirTeam", "cellId", "championId",
            "championPickIntent", "assignedPosition", "gameName", "nameVisibilityType", "puuid", "obfuscatedPuuid",
            "spell1Id", "spell2Id",
            "selectedSkinId", "bans", "myTeamBans", "theirTeamBans", "actions", "actorCellId", "completed",
            "isAllyAction", "isInProgress", "type", "timer", "phase", "adjustedTimeLeftInPhase",
            "internalNowInEpochMs", "trades", "pickOrderSwaps", "positionSwaps", "state", "benchEnabled",
            "benchChampions", "allowRerolling", "rerollsRemaining",
        ],
    ),
    (
        "/lol-match-history/",
        &[
            "games", "gameIndexBegin", "gameIndexEnd", "gameId", "gameCreation", "gameDuration", "queueId", "gameMode",
            "gameType", "participants", "participantId", "participantIdentities", "player", "puuid", "gameName",
            "summonerName", "tagLine", "teamId", "championId", "stats", "win", "gameEndedInEarlySurrender",
            "playerSubteamId", "kills", "deaths", "assists", "totalMinionsKilled", "neutralMinionsKilled",
            "totalDamageDealtToChampions", "champLevel", "item0", "item1", "item2", "item3", "item4", "item5",
        ],
    ),
    ("/lol-champions/v1/owned-champions-minimal", &["id", "name", "ownership", "owned", "freeToPlay"]),
    ("/lol-game-data/assets/v1/champion-summary.json", &["id", "name"]),
    ("/lol-game-data/assets/v1/summoner-spells.json", &["id", "name", "iconPath", "gameModes"]),
    ("/lol-perks/v1/pages", &["id", "name", "isDeletable", "isTemporary", "pageKeystone", "iconPath", "primaryStyleId", "subStyleId",
        "selectedPerkIds", "current", "order", "isEditable", "isValid", "quickPlayChampionIds", "runeRecommendationId", "recommendationChampionId"]),
    ("/lol-perks/v1/perks", &["id", "name", "iconPath", "shortDesc"]),
    ("/lol-perks/v1/styles", &["id", "name", "iconPath", "slots", "perks", "defaultPerks"]),
    (
        "/lol-perks/v1/recommended-pages/",
        &[
            "id", "name", "iconPath", "keystone", "perks", "primaryPerkStyleId", "secondaryPerkStyleId", "recommendationId",
            "summonerSpellIds",
        ],
    ),
    (
        "/lol-chat/v1/friends",
        &["id", "puuid", "gameName", "gameTag", "icon", "availability", "product", "displayGroupId", "groupId", "lol", "gameStatus"],
    ),
    ("/lol-game-data/assets/v1/items.json", &["id", "name", "iconPath"]),
    (
        "/lol-game-data/assets/v1/champions/",
        &["id", "name", "skins", "splashPath", "tilePath", "chromas", "chromaPath", "colors"],
    ),
    ("/lol-champions/v1/inventories/", &["id", "disabled", "ownership", "owned", "rental", "rented", "chromas"]),
    (
        "/lol-champ-select/v1/skin-carousel-skins",
        &["id", "name", "unlocked", "disabled", "childSkins", "colors"],
    ),
    (
        "/lol-game-queues/v1/queues",
        &[
            "id", "name", "shortName", "description", "queueAvailability", "isVisible", "isEnabled", "isCustom",
            "gameSelectCategory", "gameMode", "gameSelectModeGroup", "gameSelectPriority",
        ],
    ),
];

/// Lit la réponse du client à cette adresse.
pub fn parse(path: &str, body: &[u8]) -> Option<Value> {
    match KEEP.iter().find(|(start, _)| path.starts_with(start)) {
        Some((_, keep)) => only(body, keep),
        None => serde_json::from_slice(body).ok(),
    }
}

/// Lit `body` en ne gardant que ces champs.
pub fn only(body: &[u8], keep: &[&str]) -> Option<Value> {
    let mut de = serde_json::Deserializer::from_slice(body);
    let v = Keep(keep).deserialize(&mut de).ok()?;
    de.end().ok()?;
    Some(v)
}

#[derive(Clone, Copy)]
struct Keep<'a>(&'a [&'a str]);

impl<'de> DeserializeSeed<'de> for Keep<'_> {
    type Value = Value;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Keep<'_> {
    type Value = Value;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("du JSON")
    }
    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_f64<E>(self, v: f64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Value, A::Error> {
        let mut out = Vec::new();
        while let Some(v) = a.next_element_seed(self)? {
            out.push(v);
        }
        Ok(Value::Array(out))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Value, A::Error> {
        let mut out = Map::new();
        while let Some(key) = a.next_key_seed(Key(self.0))? {
            match key {
                Some(k) => {
                    out.insert(k.into(), a.next_value_seed(self)?);
                }
                None => {
                    a.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Value::Object(out))
    }
}

/// Un nom de champ : celui de la liste, ou rien (sans le copier) s'il n'y est pas.
struct Key<'a>(&'a [&'a str]);

impl<'de, 'a> DeserializeSeed<'de> for Key<'a> {
    type Value = Option<&'a str>;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_str(self)
    }
}

impl<'de, 'a> Visitor<'de> for Key<'a> {
    type Value = Option<&'a str>;
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("un nom de champ")
    }
    fn visit_str<E>(self, k: &str) -> Result<Self::Value, E> {
        Ok(self.0.iter().find(|x| **x == k).copied())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn garde_seulement_les_champs_utiles() {
        let body = br#"[{"id":64,"name":"Lee \"Sin\"","alias":"x","roles":[{"id":1}],"n":-3,"f":1.5}, null]"#;
        assert_eq!(parse("/lol-game-data/assets/v1/champion-summary.json", body), Some(json!([{"id":64,"name":"Lee \"Sin\""}, null])));
        // Adresse sans filtre : tout est gardé.
        assert_eq!(parse("/lol-summoner/v1/current-summoner", body), serde_json::from_slice(body).ok());
    }

    #[test]
    fn reponse_coupee_refusee() {
        assert_eq!(parse("/lol-perks/v1/pages", br#"[{"id":1"#), None);
        assert_eq!(parse("/lol-perks/v1/pages", br#"[] suite"#), None);
    }
}
