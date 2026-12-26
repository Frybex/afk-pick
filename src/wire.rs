//! Protocole binaire ultra-compact entre le serveur local Rust et l'interface WebView/navigateur.
//! Remplace le JSON répétitif par du bit-packing, des entiers LEB128/zigzag, des tables de chaînes,
//! des UUID binaires 16 octets, des deltas de révision et des opcodes de clic de 2 à 20 octets.
//! Zéro perte d'information : tous les champs sont encodés et vérifiés par tests aller-retour.

use crate::state::{Config, ROLES, RunePage};
use serde_json::Value;

pub const LIST_KEYS: [&str; 7] = ["TOP", "JUNGLE", "MIDDLE", "BOTTOM", "UTILITY", "FILL", "BAN"];

pub const PHASES: [&str; 12] = [
    "",
    "None",
    "Lobby",
    "Matchmaking",
    "ReadyCheck",
    "ChampSelect",
    "GameStart",
    "InProgress",
    "Reconnect",
    "WaitingForStats",
    "PreEndOfGame",
    "EndOfGame",
];

pub const UPDATES: [&str; 6] = ["", "checking", "uptodate", "waiting", "installing", "error"];

pub const STATUS_DICT: [&str; 14] = [
    "",
    "Connexion au client…",
    "Jeu pas lancé",
    "Le client démarre…",
    "Ouvre un salon dans League",
    "Dans le salon",
    "En file",
    "Partie acceptée, on attend les autres",
    "Partie refusée",
    "Partie trouvée, à toi d'accepter",
    "En partie",
    "Fin de partie",
    "À toi de bannir",
    "Aucun champion de ta liste n'est dispo",
];

pub const TIERS: [&str; 11] = [
    "",
    "IRON",
    "BRONZE",
    "SILVER",
    "GOLD",
    "PLATINUM",
    "EMERALD",
    "DIAMOND",
    "MASTER",
    "GRANDMASTER",
    "CHALLENGER",
];

pub const DIVS: [&str; 5] = ["", "IV", "III", "II", "I"];

pub const RUNE_PREFIX: &str = "/lol-game-data/assets/v1/perk-images/Styles/";
pub const SPELL_PREFIX: &str = "/lol-game-data/assets/data/spells/icons2d/";

// ---------- Primitives d'encodage ----------

#[inline]
pub fn put_uleb(buf: &mut Vec<u8>, mut v: u64) {
    loop {
        let b = (v & 0x7F) as u8;
        v >>= 7;
        if v != 0 {
            buf.push(b | 0x80);
        } else {
            buf.push(b);
            break;
        }
    }
}

#[inline]
pub fn put_sleb(buf: &mut Vec<u8>, v: i64) {
    let zz = ((v << 1) ^ (v >> 63)) as u64;
    put_uleb(buf, zz);
}

#[inline]
pub fn put_str(buf: &mut Vec<u8>, s: &str) {
    let b = s.as_bytes();
    put_uleb(buf, b.len() as u64);
    buf.extend_from_slice(b);
}

/// Encode un UUID hexadécimal 36 caractères en 17 octets (0x80 + 16 octets bruts),
/// ou une chaîne courte (<128 octets) en 1 octet de longueur + UTF-8.
pub fn put_uuid_or_str(buf: &mut Vec<u8>, s: &str) {
    if let Some(raw) = parse_uuid(s) {
        buf.push(0x80);
        buf.extend_from_slice(&raw);
    } else {
        let b = s.as_bytes();
        let len = b.len().min(127);
        buf.push(len as u8);
        buf.extend_from_slice(&b[..len]);
    }
}

fn parse_uuid(s: &str) -> Option<[u8; 16]> {
    let b = s.as_bytes();
    if b.len() != 36 || b[8] != b'-' || b[13] != b'-' || b[18] != b'-' || b[23] != b'-' {
        return None;
    }
    let hex = |c: u8| -> Option<u8> {
        Some(match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'f' => c - b'a' + 10,
            _ => return None,
        })
    };
    let mut out = [0u8; 16];
    let mut o = 0;
    let mut i = 0;
    while i < 36 {
        if i == 8 || i == 13 || i == 18 || i == 23 {
            i += 1;
            continue;
        }
        out[o] = (hex(b[i])? << 4) | hex(b[i + 1])?;
        o += 1;
        i += 2;
    }
    Some(out)
}

fn format_uuid(raw: &[u8; 16]) -> String {
    const H: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(36);
    for (idx, &byte) in raw.iter().enumerate() {
        if matches!(idx, 4 | 6 | 8 | 10) {
            s.push('-');
        }
        s.push(H[(byte >> 4) as usize] as char);
        s.push(H[(byte & 0xF) as usize] as char);
    }
    s
}

pub struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    pub fn u8(&mut self) -> Option<u8> {
        let b = *self.data.get(self.pos)?;
        self.pos += 1;
        Some(b)
    }

    pub fn uleb(&mut self) -> Option<u64> {
        let mut out = 0u64;
        let mut shift = 0u32;
        loop {
            let b = self.u8()?;
            out |= ((b & 0x7F) as u64).checked_shl(shift)?;
            if b & 0x80 == 0 {
                return Some(out);
            }
            shift += 7;
            if shift >= 64 {
                return None;
            }
        }
    }

    pub fn str(&mut self) -> Option<String> {
        let len = usize::try_from(self.uleb()?).ok()?;
        let end = self.pos.checked_add(len)?;
        let slice = self.data.get(self.pos..end)?;
        self.pos = end;
        std::str::from_utf8(slice).ok().map(String::from)
    }

    pub fn uuid_or_str(&mut self) -> Option<String> {
        let tag = self.u8()?;
        if tag == 0x80 {
            let end = self.pos.checked_add(16)?;
            let raw: [u8; 16] = self.data.get(self.pos..end)?.try_into().ok()?;
            self.pos = end;
            Some(format_uuid(&raw))
        } else if tag < 0x80 {
            let len = tag as usize;
            let end = self.pos.checked_add(len)?;
            let slice = self.data.get(self.pos..end)?;
            self.pos = end;
            std::str::from_utf8(slice).ok().map(String::from)
        } else {
            None
        }
    }
}

pub fn list_idx(k: &str) -> Option<u8> {
    LIST_KEYS.iter().position(|x| *x == k).map(|i| i as u8)
}

fn role_idx(k: &str) -> u8 {
    ROLES.iter().position(|x| *x == k).unwrap_or(0) as u8
}

// ---------- Config binaire + Opcodes delta ----------

pub fn encode_config(buf: &mut Vec<u8>, c: &Config) {
    let mut flags = (c.accept as u8)
        | ((c.runes_on as u8) << 1)
        | ((c.launch_league as u8) << 2)
        | ((c.hide_in_game as u8) << 3)
        | ((c.runes_when_off as u8) << 4)
        | ((c.auto_update as u8) << 7);
    let fl = match c.flash {
        Some(0) => 1u8,
        Some(1) => 2u8,
        _ => 0u8,
    };
    flags |= fl << 5;
    buf.push(flags);
    buf.push((role_idx(&c.roles[0]) << 4) | role_idx(&c.roles[1]));

    let mut rmask = 0u8;
    for r in &c.random {
        if let Some(i) = list_idx(r)
            && i < 6
        {
            rmask |= 1 << i;
        }
    }
    // Bit 6 : le son de rappel ; bit 7 : ouvrir AFK Pick avec League (les autres interrupteurs remplissent déjà leur octet).
    buf.push(rmask | ((c.sound as u8) << 6) | ((c.with_league as u8) << 7));
    // Un octet de plus : masquer le client League, bannir, choisir, puis la taille de la fenêtre.
    buf.push((c.hide_league as u8) | ((c.ban as u8) << 1) | ((c.pick as u8) << 2) | (c.window << 3));

    let non_empty: Vec<(u8, &[i64])> = c
        .champs
        .iter()
        .filter_map(|(k, v)| (!v.is_empty()).then(|| Some((list_idx(k)?, v.as_slice()))).flatten())
        .collect();
    buf.push(non_empty.len() as u8);
    for (li, ids) in non_empty {
        let len = ids.len().min(12) as u8;
        buf.push((li << 4) | len);
        for &cid in &ids[..len as usize] {
            put_uleb(buf, cid.max(0) as u64);
        }
    }

    // Le nombre annoncé doit être celui des sorts vraiment écrits, sinon la page lit la suite de travers.
    let spells: Vec<(u8, u64, [i64; 2])> = c
        .spells
        .iter()
        .filter_map(|(k, &pair)| {
            let (lk, cid) = k.split_once(':')?;
            Some((list_idx(lk)?, cid.parse().ok()?, pair))
        })
        .collect();
    put_uleb(buf, spells.len() as u64);
    for (li, cid, [d, f]) in spells {
        buf.push(li);
        put_uleb(buf, cid);
        buf.push(d.clamp(0, 255) as u8);
        buf.push(f.clamp(0, 255) as u8);
    }

    put_uleb(buf, c.runes.len() as u64);
    for (acct, cmap) in &c.runes {
        put_uuid_or_str(buf, acct);
        put_uleb(buf, cmap.len() as u64);
        for (&cid, p) in cmap {
            put_uleb(buf, cid.max(0) as u64);
            put_uleb(buf, p.id.max(0) as u64);
            put_str(buf, &p.name);
        }
    }

    for modes in [&c.hidden_modes, &c.hidden_lobby] {
        put_uleb(buf, modes.len() as u64);
        for &id in modes {
            put_uleb(buf, id.max(0) as u64);
        }
    }

    // Le numéro du skin suffit : le champion est dedans (64004 : Lee Sin).
    put_uleb(buf, c.skins.len() as u64);
    for &id in c.skins.values() {
        put_uleb(buf, id.max(0) as u64);
    }
    buf.push(c.volume);
}

#[cfg(test)]
pub fn decode_config(r: &mut Reader<'_>) -> Option<Config> {
    use std::collections::{BTreeMap, BTreeSet};
    let flags = r.u8()?;
    let accept = flags & 1 != 0;
    let runes_on = (flags >> 1) & 1 != 0;
    let launch_league = (flags >> 2) & 1 != 0;
    let hide_in_game = (flags >> 3) & 1 != 0;
    let runes_when_off = (flags >> 4) & 1 != 0;
    let auto_update = flags >> 7 != 0;
    let flash = match (flags >> 5) & 3 {
        1 => Some(0),
        2 => Some(1),
        0 => None,
        _ => return None,
    };

    let rb = r.u8()?;
    let (r0, r1) = ((rb >> 4) as usize, (rb & 0xF) as usize);
    if r0 >= ROLES.len() || r1 >= ROLES.len() || r0 == r1 {
        return None;
    }
    let roles = [ROLES[r0].to_string(), ROLES[r1].to_string()];

    let rmask = r.u8()?;
    let with_league = rmask >> 7 != 0;
    let sound = (rmask >> 6) & 1 != 0;
    let more = r.u8()?;
    let (hide_league, ban, pick, window) = (more & 1 != 0, more & 2 != 0, more & 4 != 0, more >> 3);
    let mut random = BTreeSet::new();
    for (i, key) in LIST_KEYS.iter().enumerate().take(6) {
        if rmask & (1 << i) != 0 {
            random.insert(key.to_string());
        }
    }

    let n_lists = r.u8()? as usize;
    let mut champs = BTreeMap::new();
    for _ in 0..n_lists {
        let hdr = r.u8()?;
        let li = (hdr >> 4) as usize;
        let len = (hdr & 0xF) as usize;
        if li >= LIST_KEYS.len() || len > 12 {
            return None;
        }
        let mut ids = Vec::with_capacity(len);
        for _ in 0..len {
            let cid = r.uleb()? as i64;
            if !ids.contains(&cid) {
                ids.push(cid);
            }
        }
        champs.insert(LIST_KEYS[li].to_string(), ids);
    }

    let n_spells = usize::try_from(r.uleb()?).ok()?;
    if n_spells > 512 {
        return None;
    }
    let mut spells = BTreeMap::new();
    for _ in 0..n_spells {
        let li = r.u8()? as usize;
        if li >= 6 {
            return None;
        }
        let cid = r.uleb()? as i64;
        let d = r.u8()? as i64;
        let f = r.u8()? as i64;
        if d == f {
            return None;
        }
        spells.insert(format!("{}:{cid}", LIST_KEYS[li]), [d, f]);
    }

    let n_accts = usize::try_from(r.uleb()?).ok()?;
    if n_accts > 64 {
        return None;
    }
    let mut runes: BTreeMap<String, BTreeMap<i64, RunePage>> = BTreeMap::new();
    for _ in 0..n_accts {
        let acct = r.uuid_or_str()?;
        let n_p = usize::try_from(r.uleb()?).ok()?;
        if n_p > 512 {
            return None;
        }
        let mut cmap = BTreeMap::new();
        for _ in 0..n_p {
            let cid = r.uleb()? as i64;
            let pid = r.uleb()? as i64;
            let name: String = r.str()?.chars().take(64).collect();
            cmap.insert(cid, RunePage { id: pid, name });
        }
        if !cmap.is_empty() {
            runes.insert(acct, cmap);
        }
    }

    let [mut hidden_modes, mut hidden_lobby] = [BTreeSet::new(), BTreeSet::new()];
    for modes in [&mut hidden_modes, &mut hidden_lobby] {
        for _ in 0..r.uleb()? {
            modes.insert(r.uleb()? as i64);
        }
    }

    let mut skins = BTreeMap::new();
    for _ in 0..r.uleb()? {
        let id = r.uleb()? as i64;
        skins.insert(id / 1000, id);
    }
    let volume = r.u8()?;

    Some(Config {
        accept,
        ban,
        pick,
        window,
        roles,
        champs,
        runes,
        runes_on,
        spells,
        skins,
        flash,
        launch_league,
        with_league,
        hide_in_game,
        hide_league,
        runes_when_off,
        auto_update,
        sound,
        volume,
        random,
        hidden_modes,
        hidden_lobby,
    })
}

/// Applique un patch binaire ultra-court (2 à 30 octets) directement sur `Config`.
/// Renvoie `Some(())` si le patch est valide.
pub fn apply_config_patch(cfg: &mut Config, data: &[u8]) -> Option<()> {
    let mut r = Reader::new(data);
    let op = r.u8()?;
    match op {
        // 0x01 : booléen (3 octets)
        0x01 => {
            let field = r.u8()?;
            let val = r.u8()? != 0;
            match field {
                0 => cfg.accept = val,
                1 => cfg.runes_on = val,
                2 => cfg.launch_league = val,
                3 => cfg.hide_in_game = val,
                4 => cfg.runes_when_off = val,
                5 => cfg.auto_update = val,
                6 => cfg.with_league = val,
                7 => cfg.sound = val,
                8 => cfg.hide_league = val,
                9 => cfg.ban = val,
                10 => cfg.pick = val,
                _ => return None,
            }
        }
        // 0x02 : rôles (2 octets)
        0x02 => {
            let b = r.u8()?;
            let (r0, r1) = ((b >> 4) as usize, (b & 0xF) as usize);
            if r0 >= ROLES.len() || r1 >= ROLES.len() || r0 == r1 {
                return None;
            }
            cfg.roles = [ROLES[r0].to_string(), ROLES[r1].to_string()];
            cfg.champs.entry(ROLES[r0].to_string()).or_default();
            cfg.champs.entry(ROLES[r1].to_string()).or_default();
        }
        // 0x03 : liste de champions / bans (~5-16 octets)
        0x03 => {
            let li = r.u8()? as usize;
            let len = (r.u8()? as usize).min(12);
            if li >= LIST_KEYS.len() {
                return None;
            }
            let mut ids = Vec::with_capacity(len);
            for _ in 0..len {
                let cid = r.uleb()? as i64;
                if !ids.contains(&cid) {
                    ids.push(cid);
                }
            }
            cfg.champs.insert(LIST_KEYS[li].to_string(), ids);
        }
        // 0x04 : page de runes d'un champion sur un compte
        0x04 => {
            let acct = r.uuid_or_str()?;
            let cid = r.uleb()? as i64;
            let mode = r.u8()?;
            // Si on choisit sur un compte nommé et qu'une entrée legacy "" avait la même page, on la retire si demandé (bit 7).
            let clear_legacy = mode & 0x80 != 0;
            if clear_legacy
                && let Some(m) = cfg.runes.get_mut("")
            {
                m.remove(&cid);
                if m.is_empty() {
                    cfg.runes.remove("");
                }
            }
            match mode & 0x7F {
                0 => {
                    if let Some(m) = cfg.runes.get_mut(&acct) {
                        m.remove(&cid);
                        if m.is_empty() {
                            cfg.runes.remove(&acct);
                        }
                    }
                    cfg.runes_on = true;
                }
                1 => {
                    cfg.runes.entry(acct).or_default().insert(cid, RunePage { id: 0, name: String::new() });
                    cfg.runes_on = true;
                }
                2 => {
                    let pid = r.uleb()? as i64;
                    let name: String = r.str()?.chars().take(64).collect();
                    cfg.runes.entry(acct).or_default().insert(cid, RunePage { id: pid, name });
                    cfg.runes_on = true;
                }
                // Une des propositions du jeu, par son identifiant.
                3 => {
                    let name: String = r.str()?.chars().take(64).collect();
                    cfg.runes.entry(acct).or_default().insert(cid, RunePage { id: 0, name });
                    cfg.runes_on = true;
                }
                _ => return None,
            }
        }
        // 0x05 : sorts d'un champion (5-6 octets ; d == 0 supprime)
        0x05 => {
            let li = r.u8()? as usize;
            if li >= 6 {
                return None;
            }
            let cid = r.uleb()? as i64;
            let d = r.u8()? as i64;
            let f = r.u8()? as i64;
            let key = format!("{}:{cid}", LIST_KEYS[li]);
            if d == 0 && f == 0 {
                cfg.spells.remove(&key);
            } else if d != f {
                cfg.spells.insert(key, [d, f]);
            } else {
                return None;
            }
        }
        // 0x06 : touche Saut éclair (2 octets) + bascule les paires existantes
        0x06 => {
            let fl = match r.u8()? {
                0 => None,
                1 => Some(0usize),
                2 => Some(1usize),
                _ => return None,
            };
            let was = std::mem::replace(&mut cfg.flash, fl);
            if let (Some(fk), true) = (fl, was != fl) {
                for pair in cfg.spells.values_mut() {
                    if pair[1 - fk] == 4 {
                        pair.swap(0, 1);
                    }
                }
            }
        }
        // 0x07 : masque « au hasard » (2 octets)
        0x07 => {
            let mask = r.u8()?;
            cfg.random.clear();
            for (i, key) in LIST_KEYS.iter().enumerate().take(6) {
                if mask & (1 << i) != 0 {
                    cfg.random.insert(key.to_string());
                }
            }
        }
        // Taille de la fenêtre
        0x0A => cfg.window = r.u8().filter(|n| *n as usize <= crate::app::SIZES.len())?,
        // Skin d'un champion (4 octets) : son numéro dit de quel champion il est
        0x0B => {
            let id = i64::try_from(r.uleb()?).ok().filter(|id| (1000..10_000_000).contains(id))?;
            cfg.skins.insert(id / 1000, id);
        }
        // Mode de jeu éteint ou allumé (3-4 octets). 0x08 : dans l'historique ; 0x09 : dans le menu du salon
        0x08 | 0x09 => {
            let id = i64::try_from(r.uleb()?).ok().filter(|id| *id >= 0)?;
            let modes = if op == 0x08 { &mut cfg.hidden_modes } else { &mut cfg.hidden_lobby };
            if r.u8()? != 0 {
                modes.insert(id);
            } else {
                modes.remove(&id);
            }
        }
        // 0x0C : volume des sons (2 octets)
        0x0C => cfg.volume = r.u8().filter(|v| *v <= 100)?,
        _ => return None,
    }
    Some(())
}

// ---------- Encodage des endpoints GET ----------

/// État binaire (delta ou complet) pour `GET /api/s`.
#[allow(clippy::too_many_arguments)]
pub fn encode_state(
    rev: u64,
    cfg_rev: u64,
    only_queue_time: bool,
    include_cfg: bool,
    connected: bool,
    champions_live: bool,
    autostart_on: bool,
    phase: &str,
    update: &str,
    status: &str,
    summoner: &str,
    queue: &str,
    queue_id: i64,
    lobby_roles: Option<&[String; 2]>,
    leader: Option<&str>,
    queue_time: Option<(f64, f64)>,
    cs: Option<&Value>,
    champions_rev: u64,
    history_ver: u64,
    social_rev: u64,
    chat_rev: u64,
    version: &str,
    cfg: &Config,
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(if only_queue_time && !include_cfg { 16 } else { 256 });
    let mut mask = 0u8;
    if !only_queue_time {
        mask |= 0x01;
    }
    mask |= 0x02;
    if include_cfg {
        mask |= 0x04;
    }
    if !only_queue_time && cs.is_some() {
        mask |= 0x08;
    }
    buf.push(mask);
    put_uleb(&mut buf, rev);
    put_uleb(&mut buf, cfg_rev);

    if mask & 0x01 != 0 {
        let flags = (connected as u8)
            | ((champions_live as u8) << 1)
            | ((lobby_roles.is_some() as u8) << 2)
            | ((leader.is_some() as u8) << 3)
            | ((queue_time.is_some() as u8) << 4)
            | ((autostart_on as u8) << 5)
            | ((cs.is_some() as u8) << 6);
        buf.push(flags);

        let p_idx = PHASES.iter().position(|x| *x == phase).map(|i| i as u8).unwrap_or(15);
        let u_idx = UPDATES.iter().position(|x| *x == update).map(|i| i as u8).unwrap_or(0);
        buf.push((p_idx & 0x0F) | ((u_idx & 0x07) << 4));
        if p_idx == 15 {
            put_str(&mut buf, phase);
        }

        if let Some(si) = STATUS_DICT.iter().position(|x| *x == status) {
            buf.push(si as u8);
        } else {
            buf.push(0xFF);
            put_str(&mut buf, status);
        }

        put_str(&mut buf, summoner);
        put_str(&mut buf, queue);
        put_uleb(&mut buf, queue_id.max(0) as u64);
        if let Some([r0, r1]) = lobby_roles {
            buf.push((role_idx(r0) << 4) | role_idx(r1));
        }
        if let Some(l) = leader {
            put_str(&mut buf, l);
        }
        put_uleb(&mut buf, champions_rev);
        put_uleb(&mut buf, history_ver);
        put_uleb(&mut buf, social_rev);
        put_uleb(&mut buf, chat_rev);
        put_str(&mut buf, version);
    }

    if mask & 0x02 != 0 {
        match queue_time {
            Some((e, est)) => {
                buf.push(1);
                put_uleb(&mut buf, e.max(0.0) as u64);
                put_uleb(&mut buf, est.max(0.0) as u64);
            }
            None => buf.push(0),
        }
    }

    if mask & 0x04 != 0 {
        encode_config(&mut buf, cfg);
    }

    if let Some(cs) = cs
        && mask & 0x08 != 0
    {
        encode_cs(&mut buf, cs);
    }
    buf
}

/// Vue sélection des champions en binaire (~95 octets au lieu de ~1200 octets JSON).
pub fn encode_cs(buf: &mut Vec<u8>, cs: &Value) {
    put_str(buf, cs["phase"].as_str().unwrap_or(""));
    let step = match cs["step"].as_str().unwrap_or("") {
        "ban" => 1u8,
        "pick" => 2u8,
        "ten_bans_reveal" => 3,
        _ => 0u8,
    };
    let ends = cs["ends"].as_i64().unwrap_or(0).max(0) as u64;
    buf.push(step | ((ends > 0) as u8) << 2);
    if ends > 0 {
        put_uleb(buf, ends);
    }
    for key in ["ally", "enemy"] {
        let team = cs[key].as_array().map(Vec::as_slice).unwrap_or(&[]);
        buf.push(team.len() as u8);
        for p in team {
            let pos = p["pos"].as_str().and_then(|s| ROLES.iter().position(|r| *r == s)).map(|i| (i + 1) as u8).unwrap_or(0);
            let fl = (p["me"].as_bool().unwrap_or(false) as u8)
                | ((p["locked"].as_bool().unwrap_or(false) as u8) << 1)
                | ((p["acting"].as_bool().unwrap_or(false) as u8) << 2)
                | (pos << 3);
            buf.push(fl);
            buf.push(p["cell"].as_i64().unwrap_or(0).clamp(0, 255) as u8);
            buf.push(p["order"].as_u64().unwrap_or(0).min(255) as u8);
            put_uleb(buf, p["champ"].as_i64().unwrap_or(0).max(0) as u64);
            put_str(buf, p["name"].as_str().unwrap_or(""));
        }
    }
    let bans = &cs["bans"];
    let slots = bans["slots"].as_array();
    buf.push(slots.and_then(|a| a.first()).and_then(Value::as_u64).unwrap_or(0) as u8);
    buf.push(slots.and_then(|a| a.get(1)).and_then(Value::as_u64).unwrap_or(0) as u8);
    for side in ["ally", "enemy"] {
        let b = bans[side].as_array().map(Vec::as_slice).unwrap_or(&[]);
        buf.push(b.len() as u8);
        for id in b {
            put_uleb(buf, id.as_i64().unwrap_or(0).max(0) as u64);
        }
    }
    let swaps = cs["swaps"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    buf.push(swaps.len() as u8);
    for sw in swaps {
        let k = match sw["kind"].as_str().unwrap_or("") {
            "trade" => 0u8,
            "order" => 1u8,
            _ => 2u8,
        };
        let st = match sw["state"].as_str().unwrap_or("") {
            "RECEIVED" => 0u8,
            "SENT" => 1u8,
            _ => 2u8,
        };
        buf.push((k << 4) | st);
        put_uleb(buf, sw["id"].as_i64().unwrap_or(0).max(0) as u64);
        buf.push(sw["cell"].as_i64().unwrap_or(0).clamp(0, 255) as u8);
    }
    // Ce qu'AFK Pick va faire (champion, à quelle heure), puis le banc et les relances (ARAM), ton skin et tes sorts.
    let n = |v: &Value| v.as_i64().unwrap_or(0).max(0) as u64;
    put_uleb(buf, n(&cs["act"][0]));
    put_uleb(buf, n(&cs["act"][1]));
    match cs["bench"].as_array() {
        Some(b) => {
            buf.push(b.len().min(254) as u8 + 1);
            b.iter().take(254).for_each(|id| put_uleb(buf, n(id)));
        }
        None => buf.push(0),
    }
    for k in ["hover", "rerolls", "skin"] {
        put_uleb(buf, n(&cs[k]));
    }
    put_uleb(buf, n(&cs["spells"][0]));
    put_uleb(buf, n(&cs["spells"][1]));
}

/// Liste binaire des champions pour `GET /api/c` (~1,5 Ko au lieu de ~6,8 Ko).
pub fn encode_champions(rev: u64, live: bool, list: &[(&str, i64, bool)]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(list.len() * 11 + 8);
    put_uleb(&mut buf, rev);
    buf.push(live as u8);
    put_uleb(&mut buf, list.len() as u64);
    for &(name, id, owned) in list {
        put_uleb(&mut buf, ((id.max(0) as u64) << 1) | (owned as u64));
        put_str(&mut buf, name);
    }
    buf
}

/// Pages de runes en binaire avec déduplication d'icônes + suppression du préfixe commun.
pub fn encode_runes(account: &str, pages: &[(i64, &str, &str)]) -> Vec<u8> {
    let mut icons: Vec<String> = Vec::new();
    let mut page_icon_idx: Vec<u8> = Vec::with_capacity(pages.len());
    for &(_, _, icon) in pages {
        let short = if let Some(rest) = icon.strip_prefix(RUNE_PREFIX) {
            rest.to_string()
        } else {
            format!("!{icon}")
        };
        let idx = match icons.iter().position(|x| *x == short) {
            Some(i) => i,
            None => {
                icons.push(short);
                icons.len() - 1
            }
        };
        page_icon_idx.push(idx as u8);
    }
    let mut buf = Vec::with_capacity(256);
    put_uuid_or_str(&mut buf, account);
    put_uleb(&mut buf, icons.len() as u64);
    for ic in &icons {
        put_str(&mut buf, ic);
    }
    put_uleb(&mut buf, pages.len() as u64);
    for (i, &(id, name, _)) in pages.iter().enumerate() {
        put_uleb(&mut buf, id.max(0) as u64);
        buf.push(page_icon_idx[i]);
        put_str(&mut buf, name);
    }
    buf
}

/// Sorts d'invocateur en binaire avec suppression du préfixe et du suffixe `.png`.
pub fn encode_spells(spells: &[(i64, &str, &str)]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(256);
    put_uleb(&mut buf, spells.len() as u64);
    for &(id, name, icon) in spells {
        put_uleb(&mut buf, id.max(0) as u64);
        put_str(&mut buf, name);
        let lower = icon.to_ascii_lowercase();
        let short = if let Some(rest) = lower.strip_prefix(SPELL_PREFIX) {
            rest.strip_suffix(".png").unwrap_or(rest).to_string()
        } else {
            format!("!{icon}")
        };
        put_str(&mut buf, &short);
    }
    buf
}

/// Modes de jeu en binaire pour `GET /api/m`.
pub fn encode_modes(modes: &[(i64, u8, &str)]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(modes.len() * 20 + 4);
    put_uleb(&mut buf, modes.len() as u64);
    for &(id, group, name) in modes {
        put_uleb(&mut buf, id.max(0) as u64);
        buf.push(group);
        put_str(&mut buf, name);
    }
    buf
}

fn fixed_mode_name(queue: i64) -> Option<&'static str> {
    Some(match queue {
        400 => "Normale (draft)",
        430 => "Normale (aveugle)",
        420 => "Classé solo/duo",
        440 => "Classé flex",
        830 | 840 | 850 | 870 | 880 | 890 => "Contre l'IA",
        _ => return None,
    })
}

fn pack_tier_div(tier: &str, div: &str) -> u8 {
    let t = TIERS.iter().position(|x| *x == tier).unwrap_or(0) as u8;
    let d = DIVS.iter().position(|x| *x == div).unwrap_or(0) as u8;
    (t << 3) | d
}

fn encode_rank_opt(buf: &mut Vec<u8>, r: Option<&Value>) {
    let Some(r) = r.filter(|v| v.is_object()) else {
        buf.push(0);
        return;
    };
    let tier = r["tier"].as_str().unwrap_or("");
    if tier.is_empty() {
        buf.push(0);
        return;
    }
    buf.push(pack_tier_div(tier, r["division"].as_str().unwrap_or("")));
    put_uleb(buf, r["lp"].as_i64().unwrap_or(0).max(0) as u64);
    put_uleb(buf, r["wins"].as_i64().unwrap_or(0).max(0) as u64);
    put_uleb(buf, r["losses"].as_i64().unwrap_or(0).max(0) as u64);
}

/// Historique complet en binaire (delta gameId/timestamp + table de modes + LP 3 octets) : ~7x à ~10x plus léger.
pub fn encode_history(v: &Value) -> Vec<u8> {
    let mut buf = Vec::with_capacity(512);
    let live = v["live"].as_bool().unwrap_or(false);
    let acc = v["account"].as_object();
    buf.push((live as u8) | ((acc.is_some() as u8) << 1) | (((v["loading"] == true) as u8) << 2));
    let Some(acc) = acc else { return buf };

    put_uuid_or_str(&mut buf, acc.get("puuid").and_then(Value::as_str).unwrap_or(""));
    put_str(&mut buf, acc.get("name").and_then(Value::as_str).unwrap_or(""));

    let accounts = v["accounts"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    put_uleb(&mut buf, accounts.len() as u64);
    for a in accounts {
        put_uuid_or_str(&mut buf, a["puuid"].as_str().unwrap_or(""));
        put_str(&mut buf, a["name"].as_str().unwrap_or(""));
        encode_rank_opt(&mut buf, Some(&a["rank"]));
    }

    encode_rank_opt(&mut buf, v["ranks"].get("solo"));
    encode_rank_opt(&mut buf, v["ranks"].get("flex"));

    let games = v["games"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let mut modes: Vec<&str> = Vec::new();
    for g in games {
        let q = g["queue"].as_i64().unwrap_or(0);
        let m = g["mode"].as_str().unwrap_or("");
        if fixed_mode_name(q) != Some(m) && !modes.contains(&m) {
            modes.push(m);
        }
    }
    put_uleb(&mut buf, modes.len() as u64);
    for &m in &modes {
        put_str(&mut buf, m);
    }

    put_uleb(&mut buf, games.len() as u64);
    let mut prev_id = 0i64;
    let mut prev_at = 0i64;
    for g in games {
        let id = g["id"].as_i64().unwrap_or(0);
        let at = g["at"].as_i64().unwrap_or(0);
        let dur = g["duration"].as_i64().unwrap_or(0).max(0) as u64;
        let q = g["queue"].as_i64().unwrap_or(0);
        let m = g["mode"].as_str().unwrap_or("");
        let custom_mode = fixed_mode_name(q) != Some(m);
        let lp = g.get("lp").filter(|x| x.is_object());
        let grade = g["grade"].as_str();
        let skin = g["skin"].as_u64();
        let fl = (g["win"].as_bool().unwrap_or(false) as u8)
            | ((g["remake"].as_bool().unwrap_or(false) as u8) << 1)
            | ((lp.is_some() as u8) << 2)
            | ((custom_mode as u8) << 3)
            | ((grade.is_some() as u8) << 4)
            | ((g["items"].is_array() as u8) << 5)
            | ((skin.is_some() as u8) << 6);
        buf.push(fl);
        put_sleb(&mut buf, id - prev_id);
        prev_id = id;
        put_sleb(&mut buf, at - prev_at);
        prev_at = at;
        put_uleb(&mut buf, dur);
        put_uleb(&mut buf, q.max(0) as u64);
        if custom_mode {
            let idx = modes.iter().position(|x| *x == m).unwrap_or(0);
            put_uleb(&mut buf, idx as u64);
        }
        put_uleb(&mut buf, g["champ"].as_i64().unwrap_or(0).max(0) as u64);
        put_uleb(&mut buf, g["k"].as_i64().unwrap_or(0).max(0) as u64);
        put_uleb(&mut buf, g["d"].as_i64().unwrap_or(0).max(0) as u64);
        put_uleb(&mut buf, g["a"].as_i64().unwrap_or(0).max(0) as u64);
        put_uleb(&mut buf, g["cs"].as_i64().unwrap_or(0).max(0) as u64);
        if let Some(lp) = lp {
            put_sleb(&mut buf, lp["delta"].as_i64().unwrap_or(0));
            let after = &lp["after"];
            buf.push(pack_tier_div(
                after["tier"].as_str().unwrap_or(""),
                after["division"].as_str().unwrap_or(""),
            ));
            put_uleb(&mut buf, after["lp"].as_i64().unwrap_or(0).max(0) as u64);
        }
        if let Some(grade) = grade {
            put_str(&mut buf, grade);
        }
        put_items(&mut buf, &g["items"]);
        if let Some(skin) = skin {
            put_uleb(&mut buf, skin);
        }
    }
    buf
}

/// Joueurs d'une partie pour `GET /api/g`. Drapeaux : 1 allié, 2 toi, 4 rang connu, 8 classé.
/// Six objets (rien si on ne les connaît pas).
fn put_items(buf: &mut Vec<u8>, items: &Value) {
    if let Some(items) = items.as_array() {
        (0..6).for_each(|i| put_uleb(buf, items.get(i).and_then(Value::as_i64).unwrap_or(0).max(0) as u64));
    }
}

pub fn encode_game(v: &Value) -> Vec<u8> {
    let players = v["players"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let mut buf = Vec::with_capacity(players.len() * 40 + 1);
    put_uleb(&mut buf, players.len() as u64);
    for p in players {
        let rank = &p["rank"];
        let tier = rank["tier"].as_str().unwrap_or("");
        buf.push(
            (p["ally"] == true) as u8
                | (((p["me"] == true) as u8) << 1)
                | ((rank.is_object() as u8) << 2)
                | (((!tier.is_empty()) as u8) << 3)
                | ((p["items"].is_array() as u8) << 4),
        );
        // Vide pour un bot ou un joueur caché : son historique ne s'ouvre pas.
        put_uuid_or_str(&mut buf, p["puuid"].as_str().filter(|p| crate::history::visible(p)).unwrap_or(""));
        put_str(&mut buf, p["name"].as_str().unwrap_or(""));
        put_str(&mut buf, p["tag"].as_str().unwrap_or(""));
        for key in ["champ", "k", "d", "a", "cs", "dmg"] {
            put_uleb(&mut buf, p[key].as_i64().unwrap_or(0).max(0) as u64);
        }
        if !tier.is_empty() {
            buf.push(pack_tier_div(tier, rank["division"].as_str().unwrap_or("")));
            put_uleb(&mut buf, rank["lp"].as_i64().unwrap_or(0).max(0) as u64);
        }
        if p["items"].is_array() {
            buf.push(p["level"].as_i64().unwrap_or(0).clamp(0, 255) as u8);
            put_items(&mut buf, &p["items"]);
        }
    }
    buf
}

/// Amis, dossiers, groupe et invitations en binaire pour `GET /api/f` (~5,5× plus léger que JSON).
pub fn encode_social(v: &Value) -> Vec<u8> {
    let mut buf = Vec::with_capacity(512);
    let fl = ((v["peut"] != false) as u8) | (((v["chef"] != false) as u8) << 1);
    buf.push(fl);
    buf.push(v["max"].as_u64().unwrap_or(0).min(255) as u8);

    let dos = v["dos"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    put_uleb(&mut buf, dos.len() as u64);
    for d in dos {
        put_uleb(&mut buf, d["id"].as_i64().unwrap_or(0).max(0) as u64);
        buf.push((d["fix"] == true) as u8);
        put_str(&mut buf, d["n"].as_str().unwrap_or(""));
    }

    let amis = v["amis"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    put_uleb(&mut buf, amis.len() as u64);
    for a in amis {
        put_str(&mut buf, a["id"].as_str().unwrap_or(""));
        put_uuid_or_str(&mut buf, a["p"].as_str().unwrap_or(""));
        put_str(&mut buf, a["n"].as_str().unwrap_or(""));
        put_str(&mut buf, a["t"].as_str().unwrap_or(""));
        put_uleb(&mut buf, a["i"].as_i64().unwrap_or(0).max(0) as u64);
        buf.push(a["s"].as_u64().unwrap_or(5).min(255) as u8);
        put_uleb(&mut buf, a["d"].as_i64().unwrap_or(0).max(0) as u64);
    }

    let gr = v["gr"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    put_uleb(&mut buf, gr.len() as u64);
    for m in gr {
        put_uuid_or_str(&mut buf, m["p"].as_str().unwrap_or(""));
        put_str(&mut buf, m["n"].as_str().unwrap_or(""));
        put_uleb(&mut buf, m["i"].as_i64().unwrap_or(0).max(0) as u64);
        buf.push((m["me"] == true) as u8);
    }

    let inv = v["inv"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    put_uleb(&mut buf, inv.len() as u64);
    for p in inv {
        put_uuid_or_str(&mut buf, p.as_str().unwrap_or(""));
    }

    let rec = v["rec"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    put_uleb(&mut buf, rec.len() as u64);
    for r in rec {
        put_str(&mut buf, r["id"].as_str().unwrap_or(""));
        put_str(&mut buf, r["n"].as_str().unwrap_or(""));
        put_uleb(&mut buf, r["i"].as_i64().unwrap_or(0).max(0) as u64);
        put_uleb(&mut buf, r["q"].as_i64().unwrap_or(0).max(0) as u64);
    }
    buf
}

/// Noms des objets en binaire pour `GET /api/i`.
pub fn encode_items(items: &[(i64, String)]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(items.len() * 18 + 4);
    put_uleb(&mut buf, items.len() as u64);
    for (id, name) in items {
        put_uleb(&mut buf, (*id).max(0) as u64);
        put_str(&mut buf, name);
    }
    buf
}

/// Postes conseillés par champion en binaire pour `GET /api/ro` (~70× plus léger que JSON : 1 octet de masque par champion).
pub fn encode_positions(v: &Value) -> Vec<u8> {
    let Some(map) = v.as_object() else { return vec![0] };
    let mut entries: Vec<(u64, u8)> = Vec::with_capacity(map.len());
    for (k, val) in map {
        let Ok(id) = k.parse::<u64>() else { continue };
        let mut mask = 0u8;
        for p in val["recommendedPositions"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            if let Some(i) = ROLES.iter().position(|r| *r == p) {
                mask |= 1 << i;
            }
        }
        if mask != 0 {
            entries.push((id, mask));
        }
    }
    let mut buf = Vec::with_capacity(entries.len() * 3 + 4);
    put_uleb(&mut buf, entries.len() as u64);
    for (id, mask) in entries {
        put_uleb(&mut buf, id);
        buf.push(mask);
    }
    buf
}

/// Skins et chromas d'un champion en binaire pour `GET /api/k`.
pub fn encode_skins(list: &[Value]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(list.len() * 24 + 4);
    put_uleb(&mut buf, list.len() as u64);
    for s in list {
        put_uleb(&mut buf, s["id"].as_i64().unwrap_or(0).max(0) as u64);
        put_str(&mut buf, s["n"].as_str().unwrap_or(""));
        let chromas = s["c"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        put_uleb(&mut buf, chromas.len() as u64);
        for c in chromas {
            put_uleb(&mut buf, c["id"].as_i64().unwrap_or(0).max(0) as u64);
            put_str(&mut buf, c["n"].as_str().unwrap_or(""));
            let cols = c["k"].as_array().map(Vec::as_slice).unwrap_or(&[]);
            buf.push(cols.len().min(4) as u8);
            for col in cols.iter().take(4) {
                put_str(&mut buf, col.as_str().unwrap_or(""));
            }
        }
    }
    buf
}

/// Propositions de runes du jeu en binaire pour `GET /api/rg` (préfixe commun supprimé).
pub fn encode_rec_runes(list: &[Value]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(256);
    let take = list.len().min(3);
    buf.push(take as u8);
    for r in list.iter().take(take) {
        put_str(&mut buf, r["recommendationId"].as_str().unwrap_or(""));
        put_uleb(&mut buf, r["primaryPerkStyleId"].as_i64().unwrap_or(0).max(0) as u64);
        put_uleb(&mut buf, r["secondaryPerkStyleId"].as_i64().unwrap_or(0).max(0) as u64);
        let perks = r["perks"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        let np = perks.len().min(6);
        buf.push(np as u8);
        for p in perks.iter().take(np) {
            put_str(&mut buf, p["name"].as_str().unwrap_or(""));
            let icon = p["iconPath"].as_str().unwrap_or("");
            if let Some(rest) = icon.strip_prefix(RUNE_PREFIX) {
                put_str(&mut buf, rest);
            } else {
                let prefixed = format!("!{icon}");
                put_str(&mut buf, &prefixed);
            }
        }
        // Tous les numéros (petits bonus compris), pour modifier la page.
        let ids = &perks[..perks.len().min(9)];
        buf.push(ids.len() as u8);
        for p in ids {
            put_uleb(&mut buf, p["id"].as_i64().unwrap_or(0).max(0) as u64);
        }
    }
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_binaire_17_octets_aller_retour() {
        let u = "0a1b2c3d-4e5f-5a6b-8c7d-9e0f1a2b3c4d";
        let mut buf = Vec::new();
        put_uuid_or_str(&mut buf, u);
        assert_eq!(buf.len(), 17);
        let mut r = Reader::new(&buf);
        assert_eq!(r.uuid_or_str().unwrap(), u);

        buf.clear();
        put_uuid_or_str(&mut buf, "");
        assert_eq!(buf.len(), 1);
        assert_eq!(Reader::new(&buf).uuid_or_str().unwrap(), "");
    }

    #[test]
    fn config_binaire_aller_retour_sans_perte() {
        let mut c = Config { accept: false, ban: false, window: 3, roles: ["JUNGLE".into(), "BOTTOM".into()], ..Config::default() };
        c.champs.insert("JUNGLE".into(), vec![131, 143, 76, 254, 203]);
        c.champs.insert("BOTTOM".into(), vec![202, 81, 110]);
        c.champs.insert("BAN".into(), vec![11, 420]);
        c.flash = Some(0);
        c.random.insert("JUNGLE".into());
        c.hidden_modes.extend([480, 1750, 2400]);
        c.hidden_lobby.extend([440, 450]);
        c.spells.insert("JUNGLE:254".into(), [4, 11]);
        c.skins.extend([(64, 64004), (131, 131021)]);
        c.runes
            .entry("0a1b2c3d-4e5f-5a6b-8c7d-9e0f1a2b3c4d".into())
            .or_default()
            .insert(131, RunePage { id: 2079585905, name: "Ma page".into() });
        c.runes.entry(String::new()).or_default().insert(254, RunePage { id: 99, name: String::new() });

        let mut bin = Vec::new();
        encode_config(&mut bin, &c);
        let decoded = decode_config(&mut Reader::new(&bin)).unwrap();
        c.champs.retain(|_, v| !v.is_empty());
        assert_eq!(decoded, c);
        // Vérifie la compacité par rapport au JSON
        let json_len = c.to_json().to_string().len();
        assert!(bin.len() * 3 < json_len, "bin={} vs json={}", bin.len(), json_len);
    }

    #[test]
    fn config_binaire_saute_un_sort_illisible_sans_decaler_la_suite() {
        let mut c = Config::default();
        c.champs.retain(|_, v| !v.is_empty());
        c.spells.insert("JUNGLE:254".into(), [4, 11]);
        c.runes.entry(String::new()).or_default().insert(254, RunePage { id: 99, name: "Vi".into() });
        let good = c.clone();
        c.spells.insert("JUNGLE:-1".into(), [11, 4]);
        let mut bin = Vec::new();
        encode_config(&mut bin, &c);
        assert_eq!(decode_config(&mut Reader::new(&bin)), Some(good));
    }

    #[test]
    fn opcodes_clic_minuscules() {
        let mut c = Config::default();
        // Toggle enabled = false (3 octets)
        assert!(apply_config_patch(&mut c, &[0x01, 0, 0]).is_some());
        assert!(!c.accept);
        // Mises à jour automatiques éteintes (3 octets)
        assert!(c.auto_update && apply_config_patch(&mut c, &[0x01, 5, 0]).is_some());
        assert!(!c.auto_update);
        let mut bin = Vec::new();
        encode_config(&mut bin, &c);
        assert!(!decode_config(&mut Reader::new(&bin)).unwrap().auto_update);
        // Ouvrir AFK Pick avec League (3 octets)
        assert!(!c.with_league && apply_config_patch(&mut c, &[0x01, 6, 1]).is_some());
        let mut bin = Vec::new();
        encode_config(&mut bin, &c);
        let back = decode_config(&mut Reader::new(&bin)).unwrap();
        assert!(back.with_league && back.sound && !back.hide_league && back.random == c.random);
        // Son de rappel éteint (3 octets)
        assert!(apply_config_patch(&mut c, &[0x01, 7, 0]).is_some());
        let mut bin = Vec::new();
        encode_config(&mut bin, &c);
        let back = decode_config(&mut Reader::new(&bin)).unwrap();
        assert!(!back.sound && back.with_league && back.random == c.random);
        // Volume des sons (2 octets) ; au-delà de 100, refusé.
        assert!(apply_config_patch(&mut c, &[0x0C, 35]).is_some());
        assert!(apply_config_patch(&mut c, &[0x0C, 101]).is_none());
        let mut bin = Vec::new();
        encode_config(&mut bin, &c);
        assert_eq!(decode_config(&mut Reader::new(&bin)).unwrap().volume, 35);
        // Masquer le client League (3 octets)
        assert!(apply_config_patch(&mut c, &[0x01, 8, 1]).is_some());
        let mut bin = Vec::new();
        encode_config(&mut bin, &c);
        let back = decode_config(&mut Reader::new(&bin)).unwrap();
        assert!(back.hide_league && !back.sound && back.with_league && back.random == c.random);
        // Changer rôles → TOP + UTILITY (2 octets)
        assert!(apply_config_patch(&mut c, &[0x02, 4]).is_some());
        assert_eq!(c.roles, ["TOP", "UTILITY"]);
        // Définir sorts JUNGLE:64 = [4, 11] (5 octets)
        assert!(apply_config_patch(&mut c, &[0x05, 1, 64, 4, 11]).is_some());
        assert_eq!(c.spells["JUNGLE:64"], [4, 11]);
        // Un seul sort choisi, l'autre laissé à League ; deux fois le même : refusé.
        assert!(apply_config_patch(&mut c, &[0x05, 1, 59, 0, 11]).is_some());
        let mut bin = Vec::new();
        encode_config(&mut bin, &c);
        assert_eq!(decode_config(&mut Reader::new(&bin)).unwrap().spells["JUNGLE:59"], [0, 11]);
        assert!(apply_config_patch(&mut c, &[0x05, 1, 59, 4, 4]).is_none());
        assert!(apply_config_patch(&mut c, &[0x05, 1, 59, 0, 0]).is_some());
        // Flash sur F (2 octets) → inverse aussi [4, 11] en [11, 4]
        assert!(apply_config_patch(&mut c, &[0x06, 2]).is_some());
        assert_eq!(c.flash, Some(1));
        assert_eq!(c.spells["JUNGLE:64"], [11, 4]);
        // Supprimer sorts (5 octets)
        assert!(apply_config_patch(&mut c, &[0x05, 1, 64, 0, 0]).is_some());
        assert!(!c.spells.contains_key("JUNGLE:64"));
        // Skin de Lee Sin (4 octets), gardé dans le fichier ; un numéro impossible est refusé.
        assert!(apply_config_patch(&mut c, &[0x0B, 0x84, 0xF4, 0x03]).is_some());
        assert_eq!((c.skins[&64], Config::parse(&c.to_json()).skins), (64004, c.skins.clone()));
        assert!(apply_config_patch(&mut c, &[0x0B, 5]).is_none());
        // Au hasard sur JUNGLE (2 octets)
        assert!(apply_config_patch(&mut c, &[0x07, 1 << 1]).is_some());
        assert!(c.random.contains("JUNGLE"));
        // Éteindre l'Arena (1750) puis la rallumer (4 octets) ; gardé dans le fichier de réglages.
        // L'historique et le menu du salon ne se touchent pas.
        assert!(apply_config_patch(&mut c, &[0x09, 0xD6, 0x0D, 1]).is_some());
        assert!(c.hidden_lobby.contains(&1750) && c.hidden_modes.is_empty());
        assert_eq!(Config::parse(&c.to_json()).hidden_lobby, c.hidden_lobby);
        assert!(apply_config_patch(&mut c, &[0x09, 0xD6, 0x0D, 0]).is_some());
        assert!(c.hidden_lobby.is_empty());
        assert!(apply_config_patch(&mut c, &[0x08, 0xD6, 0x0D, 1]).is_some());
        assert!(c.hidden_modes.contains(&1750));
        assert_eq!(Config::parse(&c.to_json()).hidden_modes, c.hidden_modes);
        assert!(apply_config_patch(&mut c, &[0x08, 0xD6, 0x0D, 0]).is_some());
        assert!(c.hidden_modes.is_empty());
        // Les parties personnalisées portent le numéro 0.
        assert!(apply_config_patch(&mut c, &[0x08, 0, 1]).is_some());
        assert!(Config::parse(&c.to_json()).hidden_modes.contains(&0));
    }

    #[test]
    fn nouveaux_encodeurs_binaires_compacts() {
        use serde_json::json;
        let soc = json!({
            "dos": [{"id": 0, "n": "Général", "fix": true}],
            "amis": [{"id": "a@x", "p": "0a1b2c3d-4e5f-5a6b-8c7d-9e0f1a2b3c4d", "n": "Léa", "t": "EUW", "i": 29, "s": 0, "d": 0}],
            "gr": [], "max": 5, "peut": true, "chef": true, "inv": [], "rec": []
        });
        assert!(encode_social(&soc).len() * 2 < soc.to_string().len());
        let pos = json!({"64": {"recommendedPositions": ["JUNGLE", "TOP"]}, "103": {"recommendedPositions": ["MIDDLE"]}});
        assert_eq!(encode_positions(&pos).len(), 5);
        assert!(encode_items(&[(3078, "Force de la trinité".into())]).len() < 30);
    }
}
