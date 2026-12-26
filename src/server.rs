//! Serveur HTTP/1.1 keep-alive natif (zéro dépendance externe) sur http://127.0.0.1:8777.
//! Optimisations : TCP_NODELAY, connexions persistantes keep-alive, en-têtes minimaux,
//! zéro copie sur les ressources statiques/en cache, ETag/304, 204 No Content, HTML pré-gzippé,
//! et protocole binaire compact + long-poll Condvar (< 1 ms de latence).

use crate::lcu::{Api, Lcu};
use crate::state::Shared;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

const UI_GZ: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/ui.html.gz"));
const SETUP_GZ: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/setup.html.gz"));
/// Logo vectoriel embarqué (829 octets vs 12,5 Ko en PNG, net à toute taille).
const LOGO_SVG: &[u8] = include_bytes!("../assets/logo.svg");
const INTER: &[u8] = include_bytes!("../assets/inter.woff2");
const CINZEL: &[u8] = include_bytes!("../assets/cinzel.woff2");
const BARLOW7: &[u8] = include_bytes!("../assets/barlow-condensed-700.woff2");
const BARLOW8: &[u8] = include_bytes!("../assets/barlow-condensed-800.woff2");
/// ETag des fichiers rangés dans le .exe : il change à chaque version.
const EMBEDDED: &str = concat!("\"v", env!("CARGO_PKG_VERSION"), "\"");
const MAX_BODY: usize = 64 * 1024;
/// L'image d'une journée, le seul gros envoi de la page (~1 Mo en pratique).
const MAX_IMAGE: usize = 16 * 1024 * 1024;
/// Bornes larges (un navigateur envoie ses cookies des autres pages en 127.0.0.1), mais des bornes.
const MAX_LINE: u64 = 64 * 1024;
const MAX_HEADERS: usize = 128;
const IDLE_TIMEOUT: Duration = Duration::from_secs(65);

struct Req {
    method: String,
    url: String,
    if_none_match: String,
    host: String,
    origin: Option<String>,
    /// La demande vient d'un autre site (`Sec-Fetch-Site`, rempli par le navigateur, pas par la page).
    foreign: bool,
    close: bool,
    body: Vec<u8>,
}

impl Req {
    /// Notre page (ou un autre AFK Pick), pas un site ouvert dans le navigateur : sans ça, n'importe
    /// quelle page web pourrait changer les réglages ou lancer une file. `Origin` arrête les requêtes
    /// d'un autre site, `Host` un nom de domaine qu'on aurait fait pointer vers 127.0.0.1, et
    /// `Sec-Fetch-Site` les simples lectures (une image, un lien), envoyées sans `Origin`.
    fn is_local(&self) -> bool {
        let ours = |h: &str| {
            h.rsplit_once(':').is_some_and(|(name, port)| {
                matches!(name, "127.0.0.1" | "localhost") && port.parse() == Ok(crate::PORT)
            })
        };
        // Sans port : l'AFK Pick qu'on relance demande ainsi à celui déjà ouvert de se montrer.
        !self.foreign
            && (ours(&self.host) || self.host == "127.0.0.1")
            && self.origin.as_deref().is_none_or(|o| o.strip_prefix("http://").is_some_and(ours))
    }

    fn path(&self) -> &str {
        self.url.split('?').next().unwrap_or("")
    }

    fn query(&self, key: &str) -> Option<&str> {
        let q = self.url.split_once('?')?.1;
        for part in q.split('&') {
            if let Some((k, v)) = part.split_once('=')
                && k == key
            {
                return Some(v);
            }
        }
        None
    }

    fn etag_matches(&self, etag: &str) -> bool {
        !self.if_none_match.is_empty() && self.if_none_match.split(',').any(|s| s.trim() == etag)
    }
}

pub fn spawn(listener: Arc<TcpListener>, sh: Arc<Shared>, lcu: Arc<Lcu>) {
    let _ = std::thread::Builder::new().stack_size(128 * 1024).spawn(move || {
        for stream in listener.incoming().flatten() {
            let (sh, lcu) = (sh.clone(), lcu.clone());
            let _ = std::thread::Builder::new().stack_size(192 * 1024).spawn(move || {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    serve_conn(stream, |rq, out| handle(rq, out, &sh, &lcu));
                }));
            });
        }
    });
}

/// Écran d'installation (premier lancement) : rien d'autre ne tourne.
pub fn spawn_setup(listener: Arc<TcpListener>) {
    let _ = std::thread::Builder::new().stack_size(128 * 1024).spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = std::thread::Builder::new().stack_size(192 * 1024).spawn(move || {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    serve_conn(stream, handle_setup);
                }));
            });
        }
    });
}

fn serve_conn(stream: TcpStream, mut on_req: impl FnMut(&Req, &mut TcpStream) -> std::io::Result<bool>) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(IDLE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let Ok(mut writer) = stream.try_clone() else { return };
    let mut reader = BufReader::with_capacity(4096, stream);
    while let Some(req) = read_req(&mut reader) {
        if !req.is_local() {
            let _ = write_resp(&mut writer, 403, "text/plain", &[], "", true);
            break;
        }
        let keep = !req.close;
        match on_req(&req, &mut writer) {
            Ok(true) if keep => {}
            _ => break,
        }
    }
}

/// Une ligne d'en-tête, bornée : une requête sans fin de ligne ne remplit pas la mémoire.
fn read_line(r: &mut BufReader<TcpStream>, line: &mut String) -> Option<usize> {
    line.clear();
    let n = r.by_ref().take(MAX_LINE).read_line(line).ok()?;
    (n > 0 && (line.ends_with('\n') || (n as u64) < MAX_LINE)).then_some(n)
}

fn read_req(r: &mut BufReader<TcpStream>) -> Option<Req> {
    let mut line = String::new();
    read_line(r, &mut line)?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_string();
    let url = parts.next()?.to_string();
    let http10 = parts.next().is_some_and(|v| v == "HTTP/1.0");
    let mut clen: usize = 0;
    let mut close = http10;
    let mut if_none_match = String::new();
    let mut host = String::new();
    let mut origin = None;
    let mut foreign = false;

    let mut headers = 0;
    loop {
        read_line(r, &mut line)?;
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        headers += 1;
        if headers > MAX_HEADERS {
            return None;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let v = v.trim();
            if k.eq_ignore_ascii_case("content-length") {
                clen = v.parse().unwrap_or(0);
            } else if k.eq_ignore_ascii_case("connection") {
                if v.eq_ignore_ascii_case("close") {
                    close = true;
                } else if v.eq_ignore_ascii_case("keep-alive") {
                    close = false;
                }
            } else if k.eq_ignore_ascii_case("if-none-match") {
                if_none_match = v.to_string();
            } else if k.eq_ignore_ascii_case("host") {
                host = v.to_ascii_lowercase();
            } else if k.eq_ignore_ascii_case("origin") {
                origin = Some(v.to_ascii_lowercase());
            } else if k.eq_ignore_ascii_case("sec-fetch-site") {
                // « none » : adresse tapée à la main, ou page ouverte par la fenêtre d'AFK Pick.
                foreign = !matches!(v, "same-origin" | "none");
            }
        }
    }
    let mut req = Req { method, url, if_none_match, host, origin, foreign, close, body: Vec::new() };
    // La grande limite ne vaut que pour l'image, et seulement si elle vient de notre page.
    let image = req.method == "POST" && req.path() == "/api/image" && req.is_local();
    if clen > if image { MAX_IMAGE } else { MAX_BODY } {
        return None;
    }
    if clen > 0 {
        req.body = vec![0u8; clen];
        r.read_exact(&mut req.body).ok()?;
    }
    Some(req)
}

// ---------- Réponses HTTP/1.1 minimales, zéro-copie ----------

fn write_resp(
    out: &mut TcpStream,
    status: u16,
    ctype: &str,
    body: &[u8],
    extra: &str,
    close: bool,
) -> std::io::Result<bool> {
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        304 => "Not Modified",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        500 => "Error",
        503 => "Unavailable",
        _ => "",
    };
    let mut hdr = String::with_capacity(128);
    use std::fmt::Write as _;
    let _ = write!(hdr, "HTTP/1.1 {status} {reason}\r\n");
    if status != 204 && status != 304 {
        if !ctype.is_empty() {
            let _ = write!(hdr, "Content-Type:{ctype}\r\n");
        }
        let _ = write!(hdr, "Content-Length:{}\r\n", body.len());
    }
    if !extra.is_empty() {
        hdr.push_str(extra);
    }
    if close {
        hdr.push_str("Connection:close\r\n");
    }
    hdr.push_str("\r\n");
    out.write_all(hdr.as_bytes())?;
    if !body.is_empty() && status != 204 && status != 304 {
        out.write_all(body)?;
    }
    Ok(!close)
}

fn send_204(out: &mut TcpStream, rq: &Req) -> std::io::Result<bool> {
    write_resp(out, 204, "", &[], "", rq.close)
}

fn send_304(out: &mut TcpStream, rq: &Req, etag: &str) -> std::io::Result<bool> {
    let extra = if etag.is_empty() { String::new() } else { format!("ETag:{etag}\r\n") };
    write_resp(out, 304, "", &[], &extra, rq.close)
}

fn send_bin(out: &mut TcpStream, rq: &Req, body: &[u8], etag: Option<&str>) -> std::io::Result<bool> {
    if let Some(et) = etag {
        if rq.etag_matches(et) {
            return send_304(out, rq, et);
        }
        let extra = format!("ETag:{et}\r\nCache-Control:no-cache\r\n");
        write_resp(out, 200, "application/octet-stream", body, &extra, rq.close)
    } else {
        write_resp(out, 200, "application/octet-stream", body, "Cache-Control:no-store\r\n", rq.close)
    }
}

fn send_static(out: &mut TcpStream, rq: &Req, body: &[u8], ctype: &str, etag: &str) -> std::io::Result<bool> {
    if rq.etag_matches(etag) {
        return send_304(out, rq, etag);
    }
    // Un jour en cache, puis le navigateur redemande : 304 si rien n'a changé (une icône refaite
    // par Riot ou une nouvelle version d'AFK Pick finit toujours par arriver).
    let extra = format!("ETag:{etag}\r\nCache-Control:max-age=86400\r\n");
    write_resp(out, 200, ctype, body, &extra, rq.close)
}

fn send_html_gz(out: &mut TcpStream, rq: &Req, gz: &[u8]) -> std::io::Result<bool> {
    write_resp(
        out,
        200,
        "text/html;charset=utf-8",
        gz,
        "Content-Encoding:gzip\r\nCache-Control:no-store\r\nX-Frame-Options:DENY\r\n",
        rq.close,
    )
}

fn send_json(out: &mut TcpStream, rq: &Req, code: u16, v: &Value) -> std::io::Result<bool> {
    let bytes = v.to_string();
    write_resp(out, code, "application/json", bytes.as_bytes(), "Cache-Control:no-store\r\n", rq.close)
}

/// Réponse d'erreur JSON sans allouer de serde_json::Value ni de Map (allège beaucoup le binaire).
fn send_err(out: &mut TcpStream, rq: &Req, code: u16, msg: &str) -> std::io::Result<bool> {
    let mut body = String::with_capacity(msg.len() + 14);
    body.push_str("{\"error\":\"");
    for c in msg.chars() {
        match c {
            '"' => body.push_str("\\\""),
            '\\' => body.push_str("\\\\"),
            '\n' => body.push_str("\\n"),
            '\r' => body.push_str("\\r"),
            _ => body.push(c),
        }
    }
    body.push_str("\"}");
    write_resp(out, code, "application/json", body.as_bytes(), "Cache-Control:no-store\r\n", rq.close)
}

// ---------- Routes d'installation ----------

fn handle_setup(rq: &Req, out: &mut TcpStream) -> std::io::Result<bool> {
    use crate::install;
    let body: Value = serde_json::from_slice(&rq.body).unwrap_or(Value::Null);
    let dir = |v: &Value| v["dir"].as_str().filter(|d| !d.is_empty()).map(std::path::PathBuf::from);
    match (rq.method.as_str(), rq.path()) {
        ("GET", "/") => send_html_gz(out, rq, SETUP_GZ),
        ("GET", "/logo.svg") => send_static(out, rq, LOGO_SVG, "image/svg+xml", EMBEDDED),
        ("GET", "/inter.woff2") => send_static(out, rq, INTER, "font/woff2", EMBEDDED),
        ("GET", "/cinzel.woff2") => send_static(out, rq, CINZEL, "font/woff2", EMBEDDED),
        ("GET", "/api/setup") => {
            let d = install::default_dir().map(|d| d.to_string_lossy().into_owned());
            send_json(out, rq, 200, &json!({ "dir": d }))
        }
        ("POST", "/api/show") => {
            crate::app::show();
            send_json(out, rq, 200, &json!({ "ok": true }))
        }
        ("POST", "/api/pickdir") => {
            let start = dir(&body).or_else(install::default_dir).unwrap_or_default();
            let picked = crate::app::pick_folder(start).map(|d| install::target_dir(&d).to_string_lossy().into_owned());
            send_json(out, rq, 200, &json!({ "dir": picked }))
        }
        ("POST", "/api/install") => {
            let Some(d) = dir(&body) else { return send_err(out, rq, 400, "Choisis un dossier") };
            let (menu, desk) = (body["start_menu"].as_bool() == Some(true), body["desktop"].as_bool() == Some(true));
            match install::install(&d, menu, desk) {
                Ok(exe) => {
                    if std::process::Command::new(&exe).arg("--installed").spawn().is_err() {
                        return send_err(out, rq, 500, "Installé, mais impossible de le lancer");
                    }
                    let _ = write_resp(out, 200, "application/json", b"{\"ok\":true}", "Cache-Control:no-store\r\n", rq.close);
                    std::thread::sleep(Duration::from_millis(120));
                    std::process::exit(0);
                }
                Err(e) => send_err(out, rq, 500, &e),
            }
        }
        _ => send_err(out, rq, 404, "not found"),
    }
}

// ---------- Routes principales ----------

fn handle(rq: &Req, out: &mut TcpStream, sh: &Shared, lcu: &Lcu) -> std::io::Result<bool> {
    match (rq.method.as_str(), rq.path()) {
        ("GET", "/") => send_html_gz(out, rq, UI_GZ),
        ("GET", "/logo.svg") => send_static(out, rq, LOGO_SVG, "image/svg+xml", EMBEDDED),
        ("GET", "/inter.woff2") => send_static(out, rq, INTER, "font/woff2", EMBEDDED),
        ("GET", "/cinzel.woff2") => send_static(out, rq, CINZEL, "font/woff2", EMBEDDED),
        ("GET", "/barlow7.woff2") => send_static(out, rq, BARLOW7, "font/woff2", EMBEDDED),
        ("GET", "/barlow8.woff2") => send_static(out, rq, BARLOW8, "font/woff2", EMBEDDED),

        // ---- Protocole binaire ultra-compact ----
        // État delta/complet + long-poll Condvar (< 1 ms de latence, 0 octet au repos).
        ("GET", "/api/s") => {
            let r = rq.query("r").and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
            let c = rq.query("c").and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
            let wait_ms = if rq.query("w") == Some("1") { 55_000 } else { 0 };
            match sh.state_binary(r, c, wait_ms) {
                Some(bin) => send_bin(out, rq, &bin, None),
                None => send_304(out, rq, ""),
            }
        }
        // Champions en binaire (pré-encodé en RAM, zéro allocation, ETag).
        ("GET", "/api/c") => {
            let (rev, bin) = sh.champions_binary();
            let etag = format!("\"c{rev}\"");
            send_bin(out, rq, &bin, Some(&etag))
        }
        ("POST", "/api/c") => {
            if !sh.connected() {
                return send_err(out, rq, 409, "Lance League pour relire tes champions");
            }
            match crate::bot::load_champions(lcu, sh) {
                Ok(()) => {
                    let (_, bin) = sh.champions_binary();
                    send_bin(out, rq, &bin, None)
                }
                Err(_) => send_err(out, rq, 503, "Le client n'a pas répondu"),
            }
        }
        // Historique en binaire (~7x à ~10x plus léger).
        ("GET", "/api/h") => {
            let bin = crate::wire::encode_history(&crate::history::get(sh, rq.query("account")));
            send_bin(out, rq, &bin, None)
        }
        // Joueurs d'une partie de l'historique (r=1 : avec leurs rangs, plus lents à venir).
        ("GET", "/api/g") => {
            let id = rq.query("id").and_then(|v| v.parse::<i64>().ok()).filter(|id| *id > 0);
            let api = sh.connected().then_some(lcu as &(dyn Api + Sync));
            let game = id.and_then(|id| crate::history::detail(sh, api, id, rq.query("account"), rq.query("r") == Some("1")));
            match game {
                Some(g) => send_bin(out, rq, &crate::wire::encode_game(&g), None),
                None if api.is_none() => send_err(out, rq, 503, "Lance League pour voir les joueurs de cette partie"),
                None => send_err(out, rq, 503, "League n'a pas donné cette partie"),
            }
        }
        // L'historique d'un autre joueur, ouvert depuis une partie.
        ("GET", "/api/v") => {
            let api = sh.connected().then_some(lcu as &dyn Api);
            match rq.query("p").and_then(|p| crate::history::visit(sh, api, p)) {
                Some(v) => send_bin(out, rq, &crate::wire::encode_history(&v), None),
                None if api.is_none() => send_err(out, rq, 503, "Lance League pour voir son historique"),
                None => send_err(out, rq, 503, "League n'a pas donné son historique"),
            }
        }
        // Runes en binaire (table d'icônes dédupliquée + UUID 16 octets).
        ("GET", "/api/r") => match fetch_runes(sh, lcu) {
            Some(runes) => {
                let acct = runes["account"].as_str().unwrap_or("");
                let pages: Vec<(i64, &str, &str)> = runes["pages"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or(&[])
                    .iter()
                    .map(|p| {
                        (
                            p["id"].as_i64().unwrap_or(0),
                            p["name"].as_str().unwrap_or(""),
                            p["icon"].as_str().unwrap_or(""),
                        )
                    })
                    .collect();
                let bin = crate::wire::encode_runes(acct, &pages);
                send_bin(out, rq, &bin, None)
            }
            None => send_err(out, rq, 503, "Lance League pour voir tes pages"),
        },
        // Les trois propositions de runes du jeu en binaire (~4× plus léger).
        ("GET", "/api/rg") => {
            let champ = rq.query("c").and_then(|v| v.parse::<i64>().ok()).filter(|c| (1..10000).contains(c));
            let pos = rq.query("p").filter(|p| matches!(*p, "top" | "jungle" | "middle" | "bottom" | "utility"));
            let list = champ.zip(pos).and_then(|(c, p)| {
                lcu.get(&format!("/lol-perks/v1/recommended-pages/champion/{c}/position/{p}/map/11")).ok().flatten()
            });
            match list.as_ref().and_then(Value::as_array) {
                Some(l) => send_bin(out, rq, &crate::wire::encode_rec_runes(l), None),
                None => send_err(out, rq, 503, "Lance League pour voir les runes du jeu"),
            }
        }
        // Toutes les runes du jeu et tes pages, pour les modifier, et tes changements de cette sélection.
        ("GET", "/api/ru") => {
            let read = |path: &str| lcu.get(path).ok().flatten().filter(Value::is_array);
            match read("/lol-perks/v1/styles").zip(read("/lol-perks/v1/perks")) {
                Some((styles, perks)) => {
                    let edit = sh.lock().rune_edit.as_ref().map(crate::state::RuneEdit::to_json);
                    let mine: Vec<Value> = read("/lol-perks/v1/pages")
                        .as_ref()
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter(|p| crate::lcu::is_user_page(p) && p["isEditable"] != false)
                        .map(|p| json!({ "id": p["id"], "name": p["name"], "a": p["primaryStyleId"], "b": p["subStyleId"], "ids": p["selectedPerkIds"] }))
                        .collect();
                    send_json(out, rq, 200, &json!({ "styles": styles, "perks": perks, "edit": edit, "pages": mine }))
                }
                None => send_err(out, rq, 503, "League n'a pas donné ses runes"),
            }
        }
        // Une de tes pages (`page`) : enregistrée dans League. Sinon une proposition du jeu, pour cette
        // sélection (sans runes : celles du jeu reviennent) : le robot refait la page aussitôt.
        ("POST", "/api/ru") => {
            let v = serde_json::from_slice::<Value>(&rq.body).unwrap_or(Value::Null);
            if !v["page"].is_null() {
                return match crate::bot::save_rune_page(lcu, &v) {
                    Ok(()) => send_204(out, rq),
                    Err(e) => send_err(out, rq, 409, e),
                };
            }
            let edit = crate::state::RuneEdit::parse(&v);
            if edit.is_none() && !v["p"].is_null() {
                return send_err(out, rq, 400, "Page de runes incomplète");
            }
            {
                let mut l = sh.lock();
                if l.phase != "ChampSelect" {
                    drop(l);
                    return send_err(out, rq, 409, "La sélection est terminée");
                }
                l.rune_edit = edit;
            }
            crate::live::wake();
            send_204(out, rq)
        }
        // Sorts d'invocateur en binaire (mis en cache en RAM → 0,05 ms).
        ("GET", "/api/sp") => match cached_spells(lcu) {
            Some(sp) => send_bin(out, rq, &sp, Some(EMBEDDED)),
            None => send_err(out, rq, 503, "Sorts indisponibles"),
        },
        // Modes de jeu en binaire (utilise le cache de files LCU).
        ("GET", "/api/m") => {
            if !sh.connected() {
                return send_err(out, rq, 503, "Lance League pour voir les modes");
            }
            let queues = crate::history::cached_queues(sh, lcu);
            let modes = crate::lcu::modes(&queues);
            let tuples: Vec<(i64, u8, &str)> = modes
                .iter()
                .map(|m| {
                    (
                        m["id"].as_i64().unwrap_or(0),
                        m["group"].as_u64().unwrap_or(0) as u8,
                        m["name"].as_str().unwrap_or(""),
                    )
                })
                .collect();
            let bin = crate::wire::encode_modes(&tuples);
            send_bin(out, rq, &bin, None)
        }
        // Patch binaire d'un clic sur la config (2 à 30 octets → réponse 204 0 octet !).
        ("POST", "/api/cfg") => match sh.patch_config(&rq.body) {
            Some(_) => {
                // « Ouvrir AFK Pick quand League se lance » : il faut aussi prévenir Windows.
                if let [1, 6, on, ..] = rq.body[..]
                    && !crate::autostart::set(crate::autostart::is_on(), on != 0)
                {
                    sh.patch_config(&[1, 6, (on == 0) as u8]);
                    return send_err(out, rq, 500, "Windows a refusé ce réglage");
                }
                if rq.body.first() == Some(&0x0A) {
                    crate::app::resize(sh.config().0.window);
                }
                // Les sons : les allumer en fait entendre un, les éteindre coupe ceux en cours.
                match rq.body[..] {
                    [1, 7, 0, ..] => (0..3).for_each(crate::alert::stop),
                    [1, 7, ..] => {
                        crate::alert::prepare();
                        crate::alert::test(sh.config().0.volume, true);
                    }
                    [1, 8, on, ..] if on != 0 => crate::alert::prepare(),
                    [12, volume, ..] => crate::alert::set_volume(volume),
                    _ => {}
                }
                send_204(out, rq)
            }
            None => send_err(out, rq, 400, "réglages invalides"),
        },
        // Lancer / quitter la file en binaire (1 octet → 204).
        // [1, mode u16 LE] : ouvre d'abord le salon de ce mode s'il le faut.
        ("POST", "/api/q") => {
            let start = rq.body.first().copied().unwrap_or(1) != 0;
            if let [1, lo, hi, ..] = rq.body[..] {
                let id = u16::from_le_bytes([lo, hi]) as i64;
                let (phase, open) = {
                    let s = sh.lock();
                    (s.phase.clone(), s.queue_id)
                };
                if (matches!(phase.as_str(), "None" | "WaitingForStats" | "PreEndOfGame" | "EndOfGame") || (phase == "Lobby" && open != id))
                    && let Err(e) = open_lobby(lcu, sh, id)
                {
                    return send_err(out, rq, 409, e);
                }
            }
            do_queue(out, rq, sh, lcu, start)
        }
        // Partie trouvée : accepter (1) ou refuser (0) ; 2 : revenir dans une partie coupée.
        ("POST", "/api/rc") => {
            let path = match rq.body.first() {
                Some(1) => "/lol-matchmaking/v1/ready-check/accept",
                Some(2) => "/lol-gameflow/v1/reconnect",
                _ => "/lol-matchmaking/v1/ready-check/decline",
            };
            match lcu.call("POST", path, None) {
                Ok(_) => {
                    crate::live::wake();
                    send_204(out, rq)
                }
                Err(_) => send_err(out, rq, 409, "Trop tard, League n'a pas répondu"),
            }
        }
        // Sélection : montrer, valider, prendre la main, skin, banc, relance.
        ("POST", "/api/cs") => {
            let v = serde_json::from_slice::<Value>(&rq.body).unwrap_or(Value::Null);
            if sh.lock().phase != "ChampSelect" {
                return send_err(out, rq, 409, "La sélection est terminée");
            }
            let done = crate::bot::cs_action(lcu, sh, &v);
            crate::live::wake();
            match done {
                Ok(()) => send_204(out, rq),
                Err(e) => send_err(out, rq, 409, e),
            }
        }
        // Amis, dossiers, groupe et invitations en binaire (~5,5× plus léger + ETag/304).
        ("GET", "/api/f") => match sh.connected().then(|| crate::social::view(lcu, sh)).flatten() {
            Some(v) => {
                let bin = crate::wire::encode_social(&v);
                let mut h: u64 = 0xcbf29ce484222325;
                for &b in &bin {
                    h = (h ^ b as u64).wrapping_mul(0x100000001b3);
                }
                let etag = format!("\"f{h:016x}\"");
                send_bin(out, rq, &bin, Some(&etag))
            }
            None => send_err(out, rq, 503, "Lance League pour voir tes amis"),
        },
        ("POST", "/api/f") => {
            let v = serde_json::from_slice::<Value>(&rq.body).unwrap_or(Value::Null);
            match crate::social::act(lcu, sh, &v) {
                Ok(()) => send_204(out, rq),
                Err(e) => send_err(out, rq, 409, e),
            }
        }
        // Messages : les conversations, ou une seule (`?id=`), puis chaque geste.
        ("GET", "/api/ch") => {
            let v = sh.connected().then(|| match rq.query("id") {
                Some(id) => crate::chat::thread(lcu, id),
                None => crate::chat::view(lcu),
            });
            match v.flatten() {
                Some(v) => send_json(out, rq, 200, &v),
                None => send_err(out, rq, 503, "Ouvre League pour voir tes messages"),
            }
        }
        ("POST", "/api/ch") => {
            let v = serde_json::from_slice::<Value>(&rq.body).unwrap_or(Value::Null);
            match crate::chat::act(lcu, &v) {
                Ok(()) => send_204(out, rq),
                Err(e) => send_err(out, rq, 409, e),
            }
        }
        // Honneurs de fin de partie : le vote ouvert (204 : aucun), puis chaque geste.
        ("GET", "/api/hn") => match crate::honor::view(lcu, |id| crate::history::detail(sh, Some(lcu), id, None, false)) {
            Some(v) => send_json(out, rq, 200, &v),
            None => send_204(out, rq),
        },
        ("POST", "/api/hn") => {
            let v = serde_json::from_slice::<Value>(&rq.body).unwrap_or(Value::Null);
            let done = crate::honor::act(lcu, sh, &v);
            crate::live::wake();
            match done {
                Ok(()) => send_204(out, rq),
                Err(e) => send_err(out, rq, 409, e),
            }
        }
        // Skins d'un champion en binaire (~3,5× plus léger).
        ("GET", "/api/k") => {
            let champ = rq.query("c").and_then(|v| v.parse::<i64>().ok()).filter(|c| (1..10000).contains(c));
            let which = match rq.query("m") {
                Some("1") => crate::images::Skins::Playable,
                Some("2") => crate::images::Skins::Owned,
                _ => crate::images::Skins::All,
            };
            match champ.and_then(|c| crate::images::skin_list(c, which, lcu)) {
                Some(v) => send_bin(out, rq, &crate::wire::encode_skins(v.as_array().map(Vec::as_slice).unwrap_or(&[])), None),
                None => send_err(out, rq, 503, "Skins indisponibles"),
            }
        }
        // Noms des objets et postes conseillés en binaire + cache RAM + ETag (70× plus léger pour /api/ro).
        ("GET", "/api/i") => match cached_items(lcu) {
            Some(bin) => send_static(out, rq, &bin, "application/octet-stream", EMBEDDED),
            None => send_err(out, rq, 503, "Objets indisponibles"),
        },
        ("GET", "/api/ro") => match cached_positions(lcu) {
            Some(bin) => send_static(out, rq, &bin, "application/octet-stream", EMBEDDED),
            None => send_err(out, rq, 503, "Lance League"),
        },
        // Essai d'un son dans les réglages : [volume, recommencer] → 204.
        ("POST", "/api/son") => match rq.body[..] {
            [volume @ 0..=100, again] => {
                crate::alert::test(volume, again != 0);
                send_204(out, rq)
            }
            _ => send_err(out, rq, 400, "volume invalide"),
        },
        // Ouvrir un salon en binaire (u16 LE → 204).
        ("POST", "/api/l") => {
            if rq.body.len() < 2 {
                return send_err(out, rq, 400, "Mode inconnu");
            }
            let id = u16::from_le_bytes([rq.body[0], rq.body[1]]) as i64;
            do_lobby(out, rq, sh, lcu, id)
        }
        // Démarrage avec Windows : relu à l'ouverture des réglages (1 octet).
        ("GET", "/api/a") => {
            let on = crate::autostart::is_on();
            sh.set_autostart_cached(on);
            send_bin(out, rq, &[on as u8], None)
        }
        // Autostart en binaire (1 octet → 1 octet).
        ("POST", "/api/a") => {
            let Some(&b) = rq.body.first() else {
                return send_err(out, rq, 400, "réglage invalide");
            };
            if crate::autostart::set(b != 0, sh.config().0.with_league) {
                let on = crate::autostart::is_on();
                sh.set_autostart_cached(on);
                send_bin(out, rq, &[on as u8], None)
            } else {
                send_err(out, rq, 500, "Windows a refusé ce réglage")
            }
        }

        // ---- Images optimisées (WIC + cache RAM/disque + ETag) ----
        ("GET", p) if p.starts_with("/logo/") => match crate::images::logo(p["/logo/".len()..].trim_end_matches(".svg")) {
            Some(img) => send_static(out, rq, &img.bytes, img.ctype, &img.etag),
            // L'absence n'est pas gardée par la page : le logo revient avec le réseau.
            None => write_resp(out, 404, "text/plain", &[], "Cache-Control:no-store\r\n", rq.close),
        },
        ("GET", p) if p.starts_with("/icon/") => {
            let id = p["/icon/".len()..].split('.').next().and_then(|x| x.parse::<i64>().ok());
            match id.and_then(|id| crate::images::champion_icon(id, lcu)) {
                Some(img) => send_static(out, rq, &img.bytes, img.ctype, &img.etag),
                None => write_resp(out, 404, "text/plain", &[], "Cache-Control:no-store\r\n", rq.close),
            }
        }
        // Illustrations : /splash/ID, /tile/ID, /chroma/ID (numéros de skin) et /item/ID.
        ("GET", p) if ["/splash/", "/tile/", "/chroma/", "/item/"].iter().any(|k| p.starts_with(k)) => {
            let (kind, id) = p[1..].split_once('/').unwrap_or(("", ""));
            let found = id.parse::<i64>().ok().filter(|id| *id > 0).and_then(|id| match kind {
                "splash" => crate::images::skin_image(id, "splashPath", lcu),
                "tile" => crate::images::skin_image(id, "tilePath", lcu),
                "chroma" => crate::images::chroma_image(id, lcu),
                _ => crate::images::item_icon(id, lcu),
            });
            match found {
                Some(img) => send_static(out, rq, &img.bytes, img.ctype, &img.etag),
                None => write_resp(out, 404, "text/plain", &[], "Cache-Control:no-store\r\n", rq.close),
            }
        }
        ("GET", p) if p.starts_with("/lol-game-data/assets/") => {
            let safe = p.bytes().all(|c| c.is_ascii_alphanumeric() || b"/_-.".contains(&c)) && !p.contains("..");
            match safe.then(|| crate::images::game_asset(p, lcu)).flatten() {
                Some(img) => send_static(out, rq, &img.bytes, img.ctype, &img.etag),
                None => write_resp(out, 404, "text/plain", &[], "Cache-Control:no-store\r\n", rq.close),
            }
        }

        // Image d'une journée (PNG dessiné par la page) → dossier Images de Windows.
        ("POST", "/api/image") => match crate::images::save_day(rq.query("day").unwrap_or(""), &rq.body) {
            Ok(()) => send_204(out, rq),
            Err(e) => send_err(out, rq, 500, e),
        },

        // ---- Actions communes ----
        ("POST", "/api/update") => {
            // Version déjà prête, qui attend la fin de la partie : le bouton est « Installer maintenant ».
            let ready = sh.lock().update == "waiting";
            sh.set_update(if ready { "installing" } else { "checking" });
            crate::update::check_now();
            send_204(out, rq)
        }
        ("POST", "/api/show") => {
            crate::app::show();
            write_resp(out, 200, "application/json", b"{\"ok\":true}", "Cache-Control:no-store\r\n", rq.close)
        }
        // Formulaire de bug sur GitHub, avec la version déjà remplie.
        ("POST", "/api/bug") => {
            crate::tray::open_link(concat!("https://github.com/Frybex/afk-pick/issues/new?template=bug.yml&version=", env!("CARGO_PKG_VERSION")));
            send_204(out, rq)
        }
        // League tourne sans sa fenêtre (« Masquer le client League ») : on la lui rend.
        ("POST", "/api/launch") if crate::hide::show_league() => send_204(out, rq),
        ("POST", "/api/launch") => match crate::riot::launch_league() {
            Ok(()) => {
                sh.log("Lancement de League");
                send_204(out, rq)
            }
            Err(e) => send_err(out, rq, 500, &e),
        },
        // Fenêtre du Riot Client : AFK Pick la ferme quand League s'ouvre, on peut la redemander.
        ("POST", "/api/riot") => match crate::riot::show_riot_client() {
            Ok(()) => send_204(out, rq),
            Err(e) => send_err(out, rq, 500, &e),
        },
        // Changer de compte : répond une fois League fermé et la page de connexion affichée.
        ("POST", "/api/account") => {
            let free = matches!(sh.lock().phase.as_str(), "" | "None" | "Lobby" | "EndOfGame");
            // League peut fermer sa fenêtre pendant une partie : on regarde aussi le jeu lui-même.
            if !free || crate::lcu::process_running("League of Legends.exe") {
                return send_err(out, rq, 409, "Pas maintenant : tu es en file ou en partie");
            }
            match crate::riot::switch_account(|| {
                let _ = lcu.call("POST", "/process-control/v1/process/quit", None);
            }) {
                Ok(()) => {
                    sh.log("Compte déconnecté");
                    send_204(out, rq)
                }
                Err(e) => send_err(out, rq, 500, &e),
            }
        }
        // Sélection : répondre à une demande d'échange d'un allié, en faire une, ou l'annuler.
        ("POST", "/api/swap") => {
            let v = serde_json::from_slice::<Value>(&rq.body).unwrap_or(Value::Null);
            let seg = crate::bot::SWAPS.iter().find(|s| v["kind"] == s.1).map(|s| s.2);
            let action = v["action"].as_str().filter(|a| ["accept", "decline", "request", "cancel"].contains(a));
            let (Some(seg), Some(action), Some(id)) = (seg, action, v["id"].as_i64()) else {
                return send_err(out, rq, 400, "Demande inconnue");
            };
            if sh.lock().phase != "ChampSelect" {
                return send_err(out, rq, 409, "La sélection est terminée");
            }
            match lcu.call("POST", &format!("/lol-champ-select/v1/session/{seg}/{id}/{action}"), None) {
                Ok(_) => {
                    let what = match (v["kind"].as_str(), action) {
                        (_, "decline") => "Échange refusé",
                        (_, "cancel") => "Demande d'échange annulée",
                        (_, "request") => "Demande d'échange envoyée",
                        (Some("trade"), _) => "Échange de champion accepté",
                        (Some("order"), _) => "Échange d'ordre de pick accepté",
                        _ => "Échange de rôle accepté",
                    };
                    sh.log(what);
                    send_204(out, rq)
                }
                Err(_) => send_err(out, rq, 409, "Le client a refusé : la demande a sans doute expiré"),
            }
        }

        _ => send_err(out, rq, 404, "not found"),
    }
}

fn do_lobby(out: &mut TcpStream, rq: &Req, sh: &Shared, lcu: &Lcu, id: i64) -> std::io::Result<bool> {
    match open_lobby(lcu, sh, id) {
        Ok(()) => send_204(out, rq),
        Err(e) => send_err(out, rq, 409, e),
    }
}

pub const PLAY_AGAIN: &str = "/lol-lobby/v2/play-again";

/// Fin de partie : revient dans le groupe avec lequel on vient de jouer. Rien : il n'y en a plus, il faut un salon neuf
/// (en créer un alors que le groupe existe encore ferait perdre l'équipe).
fn rejoin(api: &dyn Api) -> Result<Option<Value>, &'static str> {
    let read = |path: &str| api.call("GET", path, None).ok().flatten();
    let phase = || read("/lol-gameflow/v1/gameflow-phase").unwrap_or_default();
    // Jusqu'à deux secondes : League passe d'un écran à l'autre un peu après avoir répondu.
    let wait = |ready: &dyn Fn() -> bool| (0..20).any(|_| ready() || { std::thread::sleep(Duration::from_millis(100)); false });
    if phase() == "PreEndOfGame" {
        // Une étape à la fois : vote, défis, missions, rang.
        wait(&|| phase() != "PreEndOfGame" || { crate::honor::pass(api, true); false });
    }
    // Déjà revenu dans le groupe entre-temps : rien à demander.
    if phase() == "Lobby" || api.call("POST", PLAY_AGAIN, None).is_ok() {
        wait(&|| phase() == "Lobby");
        if let Some(lobby) = read("/lol-lobby/v2/lobby") {
            return Ok(Some(lobby));
        }
    }
    let team = read("/lol-lobby/v2/party/eog-status").and_then(|s| s["partySize"].as_i64()).unwrap_or(0);
    if team > 1 { Err("League termine la partie, réessaie dans un instant") } else { Ok(None) }
}

/// Ouvre un salon dans ce mode, avec tes deux rôles si le mode en a. L'erreur est montrée telle quelle.
pub fn open_lobby(api: &dyn Api, sh: &Shared, id: i64) -> Result<(), &'static str> {
    let (phase, chef) = {
        let s = sh.lock();
        (s.phase.clone(), s.leader.is_none())
    };
    if !matches!(phase.as_str(), "None" | "Lobby" | "WaitingForStats" | "PreEndOfGame" | "EndOfGame") {
        return Err("Pas maintenant : une partie est en cours");
    }
    if phase == "Lobby" && !chef {
        return Err("Seul le chef du groupe peut changer de mode");
    }
    let group = if matches!(phase.as_str(), "None" | "Lobby") { None } else { rejoin(api)? };
    if group.as_ref().is_some_and(|l| l["localMember"]["isLeader"] == false) {
        sh.wake();
        return Err("Te revoilà dans le groupe : c'est au chef de lancer la file");
    }
    let lobby = match group {
        Some(l) if l["gameConfig"]["queueId"] == id => Some(l),
        _ => api.call("POST", "/lol-lobby/v2/lobby", Some(&json!({ "queueId": id }))).map_err(|_| "Le client a refusé ce mode")?,
    };
    // Tout de suite, sans attendre le robot : la file peut partir juste après.
    if lobby.is_some_and(|l| l["gameConfig"]["showPositionSelector"] == true) {
        let [r1, r2] = sh.config().0.roles;
        let body = json!({ "firstPreference": r1, "secondPreference": r2 });
        let _ = api.call("PUT", "/lol-lobby/v2/lobby/members/localMember/position-preferences", Some(&body));
    }
    {
        let mut s = sh.lock();
        s.phase = "Lobby".into();
        s.status = "Dans le salon".into();
        s.queue_id = id;
        s.state_rev += 1;
        s.core_rev = s.state_rev;
    }
    sh.wake();
    Ok(())
}

fn do_queue(out: &mut TcpStream, rq: &Req, sh: &Shared, lcu: &Lcu, start: bool) -> std::io::Result<bool> {
    let (method, what) = if start { ("POST", "Recherche de partie lancée") } else { ("DELETE", "File quittée") };
    let (phase, chef) = {
        let s = sh.lock();
        (s.phase.clone(), s.leader.is_none())
    };
    // Lancer est réservé au chef ; annuler est permis à tout le groupe, comme dans le client.
    if start && !chef {
        return send_json(out, rq, 409, &json!({ "error": "Seul le chef du groupe peut lancer la file" }));
    }
    let allowed = if start { phase == "Lobby" } else { phase == "Matchmaking" };
    match allowed.then(|| lcu.call(method, "/lol-lobby/v2/lobby/matchmaking/search", None)) {
        Some(Ok(_)) => {
            sh.log(what);
            {
                let mut s = sh.lock();
                s.phase = if start { "Matchmaking" } else { "Lobby" }.into();
                s.status = if start { "En file" } else { "Dans le salon" }.into();
                if !start {
                    s.queue_time = None;
                }
                s.state_rev += 1;
                s.core_rev = s.state_rev;
            }
            sh.wake();
            send_204(out, rq)
        }
        _ => {
            let error = if start { "League refuse de lancer la file dans ce mode" } else { "Le client n'a pas annulé la file" };
            send_err(out, rq, 409, error)
        }
    }
}

fn fetch_runes(sh: &Shared, lcu: &Lcu) -> Option<Value> {
    let saved = sh.file("runes.json");
    match lcu.get("/lol-perks/v1/pages") {
        Ok(Some(Value::Array(pages))) => {
            // Réutilise le puuid déjà connu dans Shared (évite un appel LCU /current-summoner).
            let cached_acct = sh.lock().account.clone();
            let account = if !cached_acct.is_empty() {
                cached_acct
            } else {
                lcu.get("/lol-summoner/v1/current-summoner")
                    .ok()
                    .flatten()
                    .and_then(|me| me["puuid"].as_str().map(String::from))
                    .unwrap_or_default()
            };
            let list: Vec<Value> = pages
                .iter()
                .filter(|p| crate::lcu::is_user_page(p))
                .map(|p| json!({ "id": p["id"], "name": p["name"], "icon": p["pageKeystone"]["iconPath"] }))
                .collect();
            let runes = json!({ "account": account, "pages": list });
            if let Ok(text) = serde_json::to_vec(&runes) {
                let _ = std::fs::write(&saved, text);
            }
            Some(runes)
        }
        _ => match std::fs::read(&saved).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) {
            Some(list @ Value::Array(_)) => Some(json!({ "account": "", "pages": list })),
            Some(runes @ Value::Object(_)) => Some(runes),
            _ => None,
        },
    }
}

/// Sorts d'invocateur déjà encodés pour la page (ne changent pas pendant une session).
fn cached_spells(lcu: &Lcu) -> Option<Arc<[u8]>> {
    static CACHE: OnceLock<Mutex<Option<Arc<[u8]>>>> = OnceLock::new();
    let lock = CACHE.get_or_init(|| Mutex::new(None));
    if let Some(hit) = lock.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        return Some(hit);
    }
    let list = lcu.get("/lol-game-data/assets/v1/summoner-spells.json").ok().flatten().or_else(|| {
        let url = "https://raw.communitydragon.org/latest/plugins/rcp-be-lol-game-data/global/fr_fr/v1/summoner-spells.json";
        crate::http::get_url(url, "application/json", 512 * 1024).and_then(|b| serde_json::from_slice(&b).ok())
    })?;
    let arr = list.as_array()?;
    let mut tuples: Vec<(i64, String, String)> = Vec::new();
    for s in arr {
        if s["gameModes"].as_array().is_some_and(|m| m.iter().any(|x| x == "CLASSIC")) || matches!(s["id"].as_i64(), Some(13 | 32)) {
            let id = s["id"].as_i64().unwrap_or(0);
            let name = s["name"].as_str().unwrap_or("").to_string();
            let icon = s["iconPath"].as_str().unwrap_or("").to_string();
            tuples.push((id, name, icon));
        }
    }
    if tuples.is_empty() {
        return None;
    }
    let refs: Vec<(i64, &str, &str)> = tuples.iter().map(|(i, n, ic)| (*i, n.as_str(), ic.as_str())).collect();
    let entry: Arc<[u8]> = crate::wire::encode_spells(&refs).into();
    *lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(entry.clone());
    Some(entry)
}

/// Noms des objets déjà encodés en binaire (ne changent pas pendant une session).
fn cached_items(lcu: &Lcu) -> Option<Arc<[u8]>> {
    static CACHE: OnceLock<Mutex<Option<Arc<[u8]>>>> = OnceLock::new();
    let lock = CACHE.get_or_init(|| Mutex::new(None));
    if let Some(hit) = lock.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        return Some(hit);
    }
    let list = crate::images::item_names(lcu)?;
    let entry: Arc<[u8]> = crate::wire::encode_items(&list).into();
    *lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(entry.clone());
    Some(entry)
}

/// Postes conseillés de chaque champion déjà encodés en binaire (~360 octets).
fn cached_positions(lcu: &Lcu) -> Option<Arc<[u8]>> {
    static CACHE: OnceLock<Mutex<Option<Arc<[u8]>>>> = OnceLock::new();
    let lock = CACHE.get_or_init(|| Mutex::new(None));
    if let Some(hit) = lock.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        return Some(hit);
    }
    let v = lcu.get("/lol-perks/v1/recommended-champion-positions").ok().flatten()?;
    let entry: Arc<[u8]> = crate::wire::encode_positions(&v).into();
    *lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(entry.clone());
    Some(entry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lcu::ApiError;
    use std::cell::RefCell;

    /// League à la fin d'une partie en flex : `chef` du groupe ou non, `again` : « Rejouer » marche.
    struct End {
        phase: RefCell<&'static str>,
        chef: bool,
        again: bool,
        team: i64,
        sent: RefCell<Vec<String>>,
    }

    impl Api for End {
        fn call(&self, method: &str, path: &str, _: Option<&Value>) -> Result<Option<Value>, ApiError> {
            if method == "GET" {
                return Ok(match path {
                    "/lol-gameflow/v1/gameflow-phase" => Some(json!(*self.phase.borrow())),
                    "/lol-lobby/v2/lobby" if *self.phase.borrow() == "Lobby" => {
                        Some(json!({ "gameConfig": { "queueId": 440 }, "localMember": { "isLeader": self.chef } }))
                    }
                    "/lol-pre-end-of-game/v1/currentSequenceEvent" => Some(json!({ "name": "honor-vote" })),
                    "/lol-lobby/v2/party/eog-status" => Some(json!({ "partySize": self.team })),
                    _ => None,
                });
            }
            self.sent.borrow_mut().push(path.rsplit('/').next().unwrap().into());
            if path.ends_with("complete/honor-vote") {
                *self.phase.borrow_mut() = "EndOfGame";
            } else if path == PLAY_AGAIN {
                if !self.again || *self.phase.borrow() != "EndOfGame" {
                    return Err(ApiError::Http(400));
                }
                *self.phase.borrow_mut() = "Lobby";
            }
            Ok(None)
        }
    }

    #[test]
    fn relancer_apres_une_partie_garde_le_groupe() {
        let run = |phase: &'static str, chef, again, team, id| {
            let sh = Shared::new(std::env::temp_dir().join("afk-pick-test-inexistant.json"));
            sh.lock().phase = phase.into();
            let api = End { phase: RefCell::new(phase), chef, again, team, sent: Default::default() };
            let ok = open_lobby(&api, &sh, id).is_ok();
            (ok, api.sent.into_inner().join(" "))
        };
        // Même mode : aucun salon neuf.
        assert_eq!(run("EndOfGame", true, true, 3, 440), (true, "play-again".into()));
        assert_eq!(run("PreEndOfGame", true, true, 3, 440), (true, "honor-vote play-again".into()));
        // Autre mode : changé dans le groupe retrouvé, sauf si on n'en est pas le chef.
        assert_eq!(run("EndOfGame", true, true, 3, 400), (true, "play-again lobby".into()));
        assert_eq!(run("EndOfGame", false, true, 3, 440), (false, "play-again".into()));
        // League refuse : on ne quitte jamais un groupe ; seul, un salon neuf suffit.
        assert_eq!(run("EndOfGame", true, false, 3, 440), (false, "play-again".into()));
        assert_eq!(run("EndOfGame", true, false, 1, 440), (true, "play-again lobby".into()));
        // Hors fin de partie, rien ne change.
        assert_eq!(run("None", true, true, 0, 440), (true, "lobby".into()));
    }

    /// Envoie une vraie requête au serveur : (première ligne de la réponse, la route a-t-elle été appelée).
    fn send(headers: &str) -> (String, bool) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mut called = false;
            serve_conn(listener.accept().unwrap().0, |rq, out| {
                called = true;
                send_204(out, rq)
            });
            called
        });
        let mut s = TcpStream::connect(addr).unwrap();
        write!(s, "POST /api/cfg HTTP/1.1\r\n{headers}Connection: close\r\nContent-Length: 3\r\n\r\n\x01\0\0").unwrap();
        let mut reply = String::new();
        s.read_to_string(&mut reply).unwrap();
        (reply.lines().next().unwrap_or("").to_string(), server.join().unwrap())
    }

    #[test]
    fn notre_page_et_un_autre_afk_pick_passent() {
        for h in [
            "Host: 127.0.0.1:8777\r\nOrigin: http://127.0.0.1:8777\r\n",
            "Host: localhost:8777\r\nOrigin: http://localhost:8777\r\n",
            "Host: 127.0.0.1:8777\r\n",
            "Host: 127.0.0.1\r\n",
            "Host: 127.0.0.1:8777\r\nSec-Fetch-Site: same-origin\r\n",
            "Host: 127.0.0.1:8777\r\nSec-Fetch-Site: none\r\n",
        ] {
            assert_eq!(send(h), ("HTTP/1.1 204 No Content".into(), true), "{h}");
        }
    }

    #[test]
    fn un_autre_site_est_refuse() {
        for h in [
            "Host: 127.0.0.1:8777\r\nOrigin: https://evil.example\r\n",
            "Host: 127.0.0.1:8777\r\nOrigin: null\r\n",
            "Host: 127.0.0.1:8777\r\nOrigin: http://localhost:3000\r\n",
            "Host: 127.0.0.1:8777\r\nOrigin: http://127.0.0.1:8777.evil.example\r\n",
            "Host: evil.example:8777\r\nOrigin: http://evil.example:8777\r\n",
            "Host: evil.example:8777\r\n",
            "Host: 127.0.0.1:8777\r\nSec-Fetch-Site: cross-site\r\n",
            "Host: 127.0.0.1:8777\r\nSec-Fetch-Site: same-site\r\n",
            "",
        ] {
            assert_eq!(send(h), ("HTTP/1.1 403 Forbidden".into(), false), "{h}");
        }
    }
}
