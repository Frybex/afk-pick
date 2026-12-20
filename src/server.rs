//! Page de réglages sur http://127.0.0.1:8777 (accessible seulement depuis ce PC).

use crate::lcu::{Api, Lcu};
use crate::state::{Config, Shared};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Read;
use std::sync::{Arc, Mutex};
use tiny_http::{Header, Method, Request, Response, Server};

const UI: &str = include_str!("../ui.html");
const SETUP: &str = include_str!("../setup.html");
const FAVICON: &[u8] = include_bytes!("../assets/favicon.png");
const INTER: &[u8] = include_bytes!("../assets/inter.woff2");
const CINZEL: &[u8] = include_bytes!("../assets/cinzel.woff2");
const MAX_BODY: u64 = 64 * 1024;
const WORKERS: usize = 2;

type Icons = Arc<Mutex<HashMap<i64, Arc<Vec<u8>>>>>;

pub fn spawn(server: Arc<Server>, sh: Arc<Shared>, lcu: Arc<Lcu>) {
    let icons: Icons = Arc::default();
    for _ in 0..WORKERS {
        let (server, sh, lcu, icons) = (server.clone(), sh.clone(), lcu.clone(), icons.clone());
        std::thread::spawn(move || {
            loop {
                match server.recv() {
                    Ok(rq) => {
                        // Une requête qui plante ne fait pas tomber le serveur.
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            handle(rq, &sh, &lcu, &icons)
                        }));
                    }
                    Err(_) => std::thread::sleep(std::time::Duration::from_millis(200)),
                }
            }
        });
    }
}

/// Écran d'installation (premier lancement) : rien d'autre ne tourne.
pub fn spawn_setup(server: Arc<Server>) {
    std::thread::spawn(move || {
        loop {
            match server.recv() {
                Ok(rq) => {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle_setup(rq)));
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(200)),
            }
        }
    });
}

fn handle_setup(mut rq: Request) {
    use crate::install;
    let path = rq.url().split('?').next().unwrap_or("").to_string();
    let mut body = Vec::new();
    let _ = rq.as_reader().take(MAX_BODY).read_to_end(&mut body);
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let dir = |v: &Value| v["dir"].as_str().filter(|d| !d.is_empty()).map(std::path::PathBuf::from);
    match (rq.method(), path.as_str()) {
        (Method::Get, "/") => send(rq, 200, SETUP.as_bytes().to_vec(), "text/html; charset=utf-8", false),
        (Method::Get, "/favicon.png") => send(rq, 200, FAVICON.to_vec(), "image/png", true),
        (Method::Get, "/inter.woff2") => send(rq, 200, INTER.to_vec(), "font/woff2", true),
        (Method::Get, "/cinzel.woff2") => send(rq, 200, CINZEL.to_vec(), "font/woff2", true),
        (Method::Get, "/api/setup") => {
            let d = install::default_dir().map(|d| d.to_string_lossy().into_owned());
            send_json(rq, 200, &json!({ "dir": d }))
        }
        (Method::Post, "/api/show") => {
            crate::app::show();
            send_json(rq, 200, &json!({ "ok": true }))
        }
        // Le dossier choisi reçoit un sous-dossier « AFK Pick ».
        (Method::Post, "/api/pickdir") => {
            let start = dir(&body).or_else(install::default_dir).unwrap_or_default();
            let picked = crate::app::pick_folder(start).map(|d| install::target_dir(&d).to_string_lossy().into_owned());
            send_json(rq, 200, &json!({ "dir": picked }))
        }
        (Method::Post, "/api/install") => {
            let Some(d) = dir(&body) else { return send_json(rq, 400, &json!({ "error": "Choisis un dossier" })) };
            let (menu, desk) = (body["start_menu"].as_bool() == Some(true), body["desktop"].as_bool() == Some(true));
            match install::install(&d, menu, desk) {
                Ok(exe) => {
                    // La copie installée prend le relais (elle attend que ce port se libère).
                    if std::process::Command::new(&exe).arg("--installed").spawn().is_err() {
                        return send_json(rq, 500, &json!({ "error": "Installé, mais impossible de le lancer" }));
                    }
                    send_json(rq, 200, &json!({ "ok": true }));
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    std::process::exit(0);
                }
                Err(e) => send_json(rq, 500, &json!({ "error": e })),
            }
        }
        _ => send_json(rq, 404, &json!({ "error": "not found" })),
    }
}

fn handle(mut rq: Request, sh: &Shared, lcu: &Lcu, icons: &Icons) {
    let path = rq.url().split('?').next().unwrap_or("").to_string();
    match (rq.method(), path.as_str()) {
        (Method::Get, "/") => send(rq, 200, UI.as_bytes().to_vec(), "text/html; charset=utf-8", false),
        (Method::Post, "/api/update") => {
            sh.lock().update = "checking".into();
            crate::update::check_now();
            send_json(rq, 200, &serde_json::json!({ "ok": true }))
        }
        (Method::Post, "/api/show") => {
            crate::app::show();
            send_json(rq, 200, &serde_json::json!({ "ok": true }))
        }
        (Method::Get, "/favicon.png") => send(rq, 200, FAVICON.to_vec(), "image/png", true),
        (Method::Get, "/inter.woff2") => send(rq, 200, INTER.to_vec(), "font/woff2", true),
        (Method::Get, "/cinzel.woff2") => send(rq, 200, CINZEL.to_vec(), "font/woff2", true),
        (Method::Get, "/api/state") => send_json(rq, 200, &sh.state_json()),
        (Method::Get, "/api/champions") => send_json(rq, 200, &sh.champions_json()),
        // Relit tout de suite tes champions possédés (un champion que tu viens d'acheter).
        (Method::Post, "/api/champions") => {
            if !sh.connected() {
                return send_json(rq, 409, &json!({ "error": "Lance League pour relire tes champions" }));
            }
            match crate::bot::load_champions(lcu, sh) {
                Ok(()) => send_json(rq, 200, &sh.champions_json()),
                Err(_) => send_json(rq, 503, &json!({ "error": "Le client n'a pas répondu" })),
            }
        }
        // Tes parties : celles du compte connecté, sinon celles gardées (?account=… pour un autre compte).
        (Method::Get, "/api/history") => {
            let wanted = rq.url().split_once("account=").map(|(_, a)| a.split('&').next().unwrap_or("").to_string());
            let api: Option<&dyn Api> = sh.connected().then_some(lcu as &dyn Api);
            send_json(rq, 200, &crate::history::get(sh, api, wanted.as_deref()))
        }
        // Tes pages de runes (nom et rune principale), pour le menu à côté de chaque champion, avec
        // le compte à qui elles sont (les runes choisies sont rangées par compte).
        // Gardées sur le PC : League fermé, on montre celles de la dernière fois.
        (Method::Get, "/api/runes") => {
            let saved = sh.file("runes.json");
            match lcu.get("/lol-perks/v1/pages") {
                Ok(Some(Value::Array(pages))) => {
                    let account = lcu
                        .get("/lol-summoner/v1/current-summoner")
                        .ok()
                        .flatten()
                        .and_then(|me| me["puuid"].as_str().map(String::from))
                        .unwrap_or_else(|| sh.lock().account.clone());
                    let list: Vec<Value> = pages
                        .iter()
                        .filter(|p| crate::lcu::is_user_page(p))
                        .map(|p| json!({ "id": p["id"], "name": p["name"], "icon": p["pageKeystone"]["iconPath"] }))
                        .collect();
                    let runes = json!({ "account": account, "pages": list });
                    if let Ok(text) = serde_json::to_vec(&runes) {
                        let _ = std::fs::write(&saved, text);
                    }
                    send_json(rq, 200, &runes)
                }
                _ => match std::fs::read(&saved).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) {
                    // Fichier d'avant les comptes : une simple liste de pages, compte inconnu.
                    Some(list @ Value::Array(_)) => send_json(rq, 200, &json!({ "account": "", "pages": list })),
                    Some(runes @ Value::Object(_)) => send_json(rq, 200, &runes),
                    _ => send_json(rq, 503, &json!({ "error": "Lance League pour voir tes pages" })),
                },
            }
        }
        // Sorts d'invocateur de la Faille (client, sinon CommunityDragon).
        (Method::Get, "/api/spells") => {
            let list = lcu.get("/lol-game-data/assets/v1/summoner-spells.json").ok().flatten().or_else(|| {
                let url = "https://raw.communitydragon.org/latest/plugins/rcp-be-lol-game-data/global/fr_fr/v1/summoner-spells.json";
                crate::http::get_url(url, "application/json", 512 * 1024).and_then(|b| serde_json::from_slice(&b).ok())
            });
            let spells: Vec<Value> = list
                .as_ref()
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter(|s| s["gameModes"].as_array().is_some_and(|m| m.iter().any(|x| x == "CLASSIC")))
                        .map(|s| json!({ "id": s["id"], "name": s["name"], "icon": s["iconPath"] }))
                        .collect()
                })
                .unwrap_or_default();
            send_json(rq, if spells.is_empty() { 503 } else { 200 }, &Value::Array(spells))
        }
        // Images du jeu (runes, sorts) lues dans le client, sinon sur CommunityDragon (League fermé).
        (Method::Get, p) if p.starts_with("/lol-game-data/assets/") => {
            let safe = p.bytes().all(|c| c.is_ascii_alphanumeric() || b"/_-.".contains(&c)) && !p.contains("..");
            let cdragon = |p: &str| {
                let rest = p["/lol-game-data/assets/".len()..].to_ascii_lowercase();
                let url = format!("https://raw.communitydragon.org/latest/plugins/rcp-be-lol-game-data/global/default/{rest}");
                crate::http::get_url(&url, "image/png", 512 * 1024)
            };
            match safe.then(|| lcu.raw(p).or_else(|| cdragon(p))).flatten() {
                Some(png) => send(rq, 200, png, "image/png", true),
                None => send(rq, 404, Vec::new(), "text/plain", false),
            }
        }
        (Method::Get, p) if p.starts_with("/role/") => {
            let name = p["/role/".len()..].trim_end_matches(".svg");
            match role_icon(name) {
                Some(svg) => send(rq, 200, svg.to_vec(), "image/svg+xml", true),
                None => send(rq, 404, Vec::new(), "text/plain", false),
            }
        }
        (Method::Get, p) if p.starts_with("/icon/") => {
            let id = p["/icon/".len()..].split('.').next().and_then(|x| x.parse::<i64>().ok());
            match id.and_then(|id| icon(id, lcu, icons)) {
                Some(png) => send(rq, 200, png.to_vec(), "image/png", true),
                None => send(rq, 404, Vec::new(), "text/plain", false),
            }
        }
        // Réglages : lancer AFK Pick avec Windows.
        (Method::Get, "/api/autostart") => send_json(rq, 200, &json!({ "on": crate::autostart::is_on() })),
        (Method::Post, "/api/autostart") => {
            let mut body = String::new();
            let _ = rq.as_reader().take(MAX_BODY).read_to_string(&mut body);
            let on = serde_json::from_str::<Value>(&body).ok().and_then(|v| v["on"].as_bool());
            let Some(on) = on else { return send_json(rq, 400, &json!({ "error": "réglage invalide" })) };
            if crate::autostart::set(on) {
                send_json(rq, 200, &json!({ "on": crate::autostart::is_on() }))
            } else {
                send_json(rq, 500, &json!({ "error": "Windows a refusé ce réglage" }))
            }
        }
        // League fermé : on l'ouvre par le Riot Client.
        (Method::Post, "/api/launch") => match crate::riot::launch_league() {
            Ok(()) => {
                sh.log("Lancement de League");
                send_json(rq, 200, &json!({ "ok": true }))
            }
            Err(e) => send_json(rq, 500, &json!({ "error": e })),
        },
        // Modes de jeu qu'on peut ouvrir, pour le menu « Ouvrir un salon ».
        (Method::Get, "/api/modes") => match lcu.get("/lol-game-queues/v1/queues") {
            Ok(Some(queues)) => send_json(rq, 200, &Value::Array(crate::lcu::modes(&queues))),
            _ => send_json(rq, 503, &json!({ "error": "Lance League pour voir les modes" })),
        },
        // Ouvre un salon dans ce mode (ou change le mode du salon, si tu es le chef).
        (Method::Post, "/api/lobby") => {
            let mut body = Vec::new();
            let _ = rq.as_reader().take(MAX_BODY).read_to_end(&mut body);
            let id = serde_json::from_slice::<Value>(&body).ok().and_then(|v| v["queueId"].as_i64());
            let Some(id) = id else { return send_json(rq, 400, &json!({ "error": "Mode inconnu" })) };
            let (phase, chef) = { let s = sh.lock(); (s.phase.clone(), s.leader.is_none()) };
            if !matches!(phase.as_str(), "None" | "Lobby" | "EndOfGame") {
                return send_json(rq, 409, &json!({ "error": "Pas maintenant : une partie est en cours" }));
            }
            if phase == "Lobby" && !chef {
                return send_json(rq, 409, &json!({ "error": "Seul le chef du groupe peut changer de mode" }));
            }
            match lcu.call("POST", "/lol-lobby/v2/lobby", Some(&json!({ "queueId": id }))) {
                Ok(_) => {
                    {
                        let mut s = sh.lock();
                        s.phase = "Lobby".into();
                        s.status = "Dans le salon".into();
                    }
                    send_json(rq, 200, &json!({ "ok": true }))
                }
                Err(_) => send_json(rq, 409, &json!({ "error": "Le client a refusé ce mode" })),
            }
        }
        // Le gros bouton : lance la recherche de partie dans le salon, ou quitte la file.
        (Method::Post, "/api/queue") => {
            let mut body = String::new();
            let _ = rq.as_reader().take(MAX_BODY).read_to_string(&mut body);
            let start = !body.contains("stop");
            let (method, what) = if start { ("POST", "Recherche de partie lancée") } else { ("DELETE", "File quittée") };
            // Le client répond 404 hors salon, ce que l'API lit comme « rien » : on vérifie la phase avant.
            let (phase, chef) = { let s = sh.lock(); (s.phase.clone(), s.leader.is_none()) };
            if !chef {
                return send_json(rq, 409, &json!({ "error": "Seul le chef du groupe peut lancer la file" }));
            }
            let allowed = if start { phase == "Lobby" } else { phase == "Matchmaking" };
            match allowed.then(|| lcu.call(method, "/lol-lobby/v2/lobby/matchmaking/search", None)) {
                Some(Ok(_)) => {
                    sh.log(what);
                    // Nouvelle phase tout de suite, sans attendre le prochain passage du robot :
                    // le bouton passe à « Annuler » dès le clic.
                    {
                        let mut s = sh.lock();
                        s.phase = if start { "Matchmaking" } else { "Lobby" }.into();
                        s.status = if start { "En file" } else { "Dans le salon" }.into();
                        if !start {
                            s.queue_time = None;
                        }
                    }
                    send_json(rq, 200, &json!({ "ok": true }))
                }
                _ => send_json(rq, 409, &json!({ "error": "Ouvre un salon dans League" })),
            }
        }
        (Method::Post, "/api/config") => {
            let mut body = Vec::new();
            let read = rq.as_reader().take(MAX_BODY).read_to_end(&mut body).is_ok();
            let config = read
                .then(|| serde_json::from_slice::<Value>(&body).ok())
                .flatten()
                .and_then(|v| Config::parse(&v, true));
            match config {
                Some(c) => {
                    let saved = sh.set_config(c);
                    send_json(rq, 200, &json!({ "ok": true, "saved": saved }))
                }
                None => send_json(rq, 400, &json!({ "error": "réglages invalides" })),
            }
        }
        _ => send_json(rq, 404, &json!({ "error": "not found" })),
    }
}

/// Icône d'un champion, demandée au client League puis gardée en mémoire.
/// Un échec n'est pas gardé : on réessaiera.
fn icon(id: i64, lcu: &Lcu, icons: &Icons) -> Option<Arc<Vec<u8>>> {
    if let Some(png) = icons.lock().unwrap_or_else(|e| e.into_inner()).get(&id) {
        return Some(png.clone());
    }
    // League fermé : la même icône sur CommunityDragon.
    let png = lcu.raw(&format!("/lol-game-data/assets/v1/champion-icons/{id}.png")).or_else(|| {
        let url = format!(
            "https://raw.communitydragon.org/latest/plugins/rcp-be-lol-game-data/global/default/v1/champion-icons/{id}.png"
        );
        crate::http::get_url(&url, "image/png", 512 * 1024)
    });
    let png = Arc::new(png?);
    icons.lock().unwrap_or_else(|e| e.into_inner()).insert(id, png.clone());
    Some(png)
}

fn send_json(rq: Request, code: u16, v: &Value) {
    send(rq, code, v.to_string().into_bytes(), "application/json", false);
}

fn send(rq: Request, code: u16, body: Vec<u8>, ctype: &str, cache: bool) {
    let mut resp = Response::from_data(body).with_status_code(code);
    if let Ok(h) = Header::from_bytes("Content-Type", ctype) {
        resp.add_header(h);
    }
    let cache = if cache { "max-age=86400" } else { "no-store" };
    if let Ok(h) = Header::from_bytes("Cache-Control", cache) {
        resp.add_header(h);
    }
    let _ = rq.respond(resp);
}

/// Logo officiel d'un rôle, pris sur CommunityDragon (copie publique des fichiers du jeu),
/// gardé en mémoire. Sans internet, la page affiche le nom du rôle à la place.
fn role_icon(name: &str) -> Option<Arc<Vec<u8>>> {
    static CACHE: Mutex<Vec<(String, Arc<Vec<u8>>)>> = Mutex::new(Vec::new());
    if !["top", "jungle", "middle", "bottom", "utility"].contains(&name) {
        return None;
    }
    if let Some((_, svg)) = CACHE.lock().ok()?.iter().find(|(n, _)| n == name) {
        return Some(svg.clone());
    }
    let url = format!(
        "https://raw.communitydragon.org/latest/plugins/rcp-fe-lol-static-assets/global/default/svg/position-{name}.svg"
    );
    let svg = Arc::new(crate::http::get_url(&url, "image/svg+xml", 64 * 1024)?);
    CACHE.lock().ok()?.push((name.to_string(), svg.clone()));
    Some(svg)
}
