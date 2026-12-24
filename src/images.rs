//! Cache d'images sur le disque (la page garde aussi les siennes : rien en mémoire ici) + transcodage natif Windows (WIC, zéro crate image).
//! - Logos des rôles et des runes : SVG de CommunityDragon (~0,5 Ko chacun). Sans eux, la page écrit le nom.
//! - Icônes de champions (PNG ~27 Ko) → JPEG à la même taille, 120 px au plus (~4× plus léger).
//! - Icônes de runes (256×256 RGBA PNG ~46 Ko) → PNG 128×128 (net même en plein écran, ~3× plus léger).
//! - Icônes de sorts (64×64 PNG ~4,5 Ko) → JPEG 48×48 (~1,5 Ko, ~3× plus léger).

use crate::lcu::{Api, Lcu};
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// Durée de vie d'une image gardée sur le disque.
const DISK_KEEP: std::time::Duration = std::time::Duration::from_secs(30 * 24 * 3600);

pub struct CachedImg {
    pub bytes: Vec<u8>,
    pub ctype: &'static str,
    pub etag: String,
}

impl CachedImg {
    fn new(bytes: Vec<u8>, ctype: &'static str) -> CachedImg {
        // Empreinte FNV-1a 64 bits rapide pour ETag / 304 Not Modified.
        let mut h: u64 = 0xcbf29ce484222325;
        for &b in &bytes {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        let etag = format!("\"{h:016x}\"");
        CachedImg { bytes, ctype, etag }
    }
}

/// Logo officiel d'un rôle (`top`, `jungle`, `middle`, `bottom`, `utility`) ou des runes (`runes`).
/// Aucun n'est rangé dans le programme, et le client League ne les donne pas : la copie publique,
/// comme pour les sons du launcher. `None` : nom inconnu, ou ni réseau ni copie sur le disque.
pub fn logo(name: &str) -> Option<CachedImg> {
    /// Sans réseau, la page redemande : on n'attend pas la connexion à chaque fois.
    const RETRY: std::time::Duration = std::time::Duration::from_secs(30);
    static FAILED: Mutex<Vec<(String, std::time::Instant)>> = Mutex::new(Vec::new());
    let path = match name {
        "top" | "jungle" | "middle" | "bottom" | "utility" => format!("rcp-fe-lol-static-assets/global/default/svg/position-{name}.svg"),
        "runes" => "rcp-fe-lol-collections/global/default/perks/images/runes.svg".to_string(),
        _ => return None,
    };
    let failed = || FAILED.lock().unwrap_or_else(|e| e.into_inner());
    get_or_fetch(&format!("logo:{name}"), 0, false, || {
        if failed().iter().any(|(n, at)| n == name && at.elapsed() < RETRY) {
            return None;
        }
        let url = format!("https://raw.communitydragon.org/latest/plugins/{path}");
        let svg = crate::http::get_url(&url, "image/svg+xml", 64 * 1024).filter(|b| is_svg(b));
        let mut failed = failed();
        failed.retain(|(n, _)| n != name);
        if svg.is_none() {
            failed.push((name.to_string(), std::time::Instant::now()));
        }
        svg.map(|b| if name == "runes" { gold_runes(b) } else { b })
    })
}

/// Le logo des runes arrive noir et sans taille : l'or des logos de rôles, et le cadrage de l'interface.
fn gold_runes(svg: Vec<u8>) -> Vec<u8> {
    match String::from_utf8(svg) {
        Ok(s) => s
            .replacen("<svg ", "<svg fill=\"#c6aa6b\" width=\"96\" height=\"116\" ", 1)
            .replacen("viewBox=\"0 0 24 30\"", "viewBox=\"0 .5 24 29\"", 1)
            .into_bytes(),
        Err(e) => e.into_bytes(),
    }
}

/// Un dessin SVG entier (pas une page d'erreur, ni un fichier coupé).
fn is_svg(b: &[u8]) -> bool {
    let b = b.trim_ascii();
    b.starts_with(b"<") && b.ends_with(b"</svg>")
}

fn cache_dir() -> Option<PathBuf> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("AFK Pick").join("imgcache-v1"))?;
        let _ = std::fs::create_dir_all(&dir);
        Some(dir)
    })
    .clone()
}

fn ctype_from_magic(b: &[u8]) -> &'static str {
    if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else if is_svg(b) {
        "image/svg+xml"
    } else {
        "image/png"
    }
}

fn disk_key(key: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in key.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}.img")
}

fn get_or_fetch(key: &str, target_px: u32, as_jpeg: bool, fetch: impl FnOnce() -> Option<Vec<u8>>) -> Option<CachedImg> {
    let keep = |bytes: Vec<u8>, ctype: &'static str| Some(CachedImg::new(bytes, ctype));
    let disk = cache_dir().map(|d| d.join(disk_key(key)));
    let saved = disk.as_ref().and_then(|path| std::fs::read(path).ok()).filter(|b| b.len() > 16);
    // Copie trop vieille : on la redemande (Riot refait parfois une icône).
    let fresh = disk.as_ref().is_some_and(|path| {
        std::fs::metadata(path).and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|age| age < DISK_KEEP))
    });
    if fresh && let Some(bytes) = saved {
        let ctype = ctype_from_magic(&bytes);
        return keep(bytes, ctype);
    }
    let Some(raw) = fetch() else {
        // Ni client ni internet : la vieille copie vaut mieux que rien.
        let bytes = saved?;
        let ctype = ctype_from_magic(&bytes);
        return keep(bytes, ctype);
    };
    let (bytes, ctype) = match (target_px > 0).then(|| transcode_wic(&raw, target_px, as_jpeg)).flatten() {
        Some((opt, ct)) if opt.len() < raw.len() => (opt, ct),
        _ => {
            let ctype = ctype_from_magic(&raw);
            (raw, ctype)
        }
    };
    if let Some(path) = &disk {
        let _ = std::fs::write(path, &bytes);
    }
    keep(bytes, ctype)
}

/// Icône d'un champion : sa taille d'origine (120 px, l'écran de sélection l'affiche en 60 px,
/// donc 120 sur un écran haute densité), en JPEG plutôt qu'en PNG.
pub fn champion_icon(id: i64, lcu: &Lcu) -> Option<CachedImg> {
    let key = format!("c120:{id}");
    get_or_fetch(&key, 120, true, || {
        lcu.raw(&format!("/lol-game-data/assets/v1/champion-icons/{id}.png")).or_else(|| {
            let url = format!(
                "https://raw.communitydragon.org/latest/plugins/rcp-be-lol-game-data/global/default/v1/champion-icons/{id}.png"
            );
            crate::http::get_url(&url, "image/png", 512 * 1024)
        })
    })
}

/// Image du jeu (`/lol-game-data/assets/...` : runes 256×256 → 128×128 PNG, sorts 64×64 → 48×48 JPEG).
pub fn game_asset(path: &str, lcu: &Lcu) -> Option<CachedImg> {
    let lower = path.to_ascii_lowercase();
    let (target_px, as_jpeg) = if lower.contains("spells/icons2d/") {
        (48, true)
    } else if lower.contains("perk-images/") {
        (128, false)
    } else if lower.contains("profile-icons/") {
        (96, true)
    } else if lower.contains("items/icons2d/") {
        (64, true)
    } else {
        (96, false)
    };
    // La taille fait partie de la clé : une copie gardée en plus petit n'est pas resservie.
    get_or_fetch(&format!("{target_px}:{lower}"), target_px, as_jpeg, || {
        lcu.raw(path).or_else(|| {
            let rest = &lower["/lol-game-data/assets/".len()..];
            let url = format!("https://raw.communitydragon.org/latest/plugins/rcp-be-lol-game-data/global/default/{rest}");
            crate::http::get_url(&url, "image/png", 512 * 1024)
        })
    })
}

/// Une image du jeu telle quelle (grande illustration, vignette, chroma), par son adresse dans le client.
fn untouched(path: &str, lcu: &Lcu) -> Option<CachedImg> {
    let lower = path.to_ascii_lowercase();
    // Déjà en JPEG à la bonne taille : aucun réglage ne la rendrait plus légère sans l'abîmer.
    get_or_fetch(&lower, 0, false, || lcu.raw(path).or_else(|| public(&lower, "image/jpeg", 3 * 1024 * 1024)))
}

/// La copie publique d'un fichier du jeu (CommunityDragon), quand League est fermé.
fn public(lower: &str, accept: &str, max: usize) -> Option<Vec<u8>> {
    let rest = lower.strip_prefix("/lol-game-data/assets/")?;
    crate::http::get_url(&format!("https://raw.communitydragon.org/latest/plugins/rcp-be-lol-game-data/global/default/{rest}"), accept, max)
}

/// Un fichier de données du jeu en français : le client, sinon la copie publique. Gardé tant qu'AFK Pick tourne.
fn data(name: &str, lcu: &Lcu) -> Option<Arc<Value>> {
    static SEEN: Mutex<Vec<(String, Arc<Value>)>> = Mutex::new(Vec::new());
    let seen = || SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(hit) = seen().iter().find(|(n, _)| n == name) {
        return Some(hit.1.clone());
    }
    let path = format!("/lol-game-data/assets/v1/{name}");
    let v = lcu.get(&path).ok().flatten().filter(|v| !v.is_null()).or_else(|| {
        let url = format!("https://raw.communitydragon.org/latest/plugins/rcp-be-lol-game-data/global/fr_fr/v1/{name}");
        crate::slim::parse(&path, &crate::http::get_url(&url, "application/json", 4 * 1024 * 1024)?)
    })?;
    let v = Arc::new(v);
    let mut list = seen();
    if let Some(hit) = list.iter().find(|(n, _)| n == name) {
        return Some(hit.1.clone());
    }
    // Une vingtaine de champions suffit : une journée ou une sélection n'en montre pas plus.
    if list.len() >= 24 {
        list.remove(0);
    }
    list.push((name.into(), v.clone()));
    Some(v)
}

fn skins(champ: i64, lcu: &Lcu) -> Option<Arc<Value>> {
    data(&format!("champions/{champ}.json"), lcu)
}

/// Grande illustration (`splashPath`, 1280 × 720) ou vignette (`tilePath`, 380 px) d'un skin.
pub fn skin_image(id: i64, key: &str, lcu: &Lcu) -> Option<CachedImg> {
    let champ = skins(id / 1000, lcu)?;
    let list = champ["skins"].as_array()?;
    // Un chroma n'a pas d'illustration à lui : celle de son skin.
    let owns = |s: &&Value| s["id"] == id || s["chromas"].as_array().is_some_and(|c| c.iter().any(|c| c["id"] == id));
    untouched(list.iter().find(owns).or(list.first())?[key].as_str()?, lcu)
}

/// Le champion avec ce chroma (272 × 304).
pub fn chroma_image(id: i64, lcu: &Lcu) -> Option<CachedImg> {
    let champ = skins(id / 1000, lcu)?;
    let found = champ["skins"].as_array()?.iter().filter_map(|s| s["chromas"].as_array()).flatten().find(|c| c["id"] == id)?["chromaPath"].as_str()?;
    untouched(found, lcu)
}

/// Icône d'un objet du jeu.
pub fn item_icon(id: i64, lcu: &Lcu) -> Option<CachedImg> {
    let items = data("items.json", lcu)?;
    game_asset(items.as_array()?.iter().find(|i| i["id"] == id)?["iconPath"].as_str()?, lcu)
}

/// Noms des objets : { "3078": "Force de la trinité" }.
pub fn item_names(lcu: &Lcu) -> Option<Value> {
    let items = data("items.json", lcu)?;
    Some(items.as_array()?.iter().filter_map(|i| Some((i["id"].as_i64()?.to_string(), i["name"].clone()))).collect::<serde_json::Map<_, _>>().into())
}

/// Skins d'un champion et leurs chromas : `[{ "id", "n", "c": [{ "id", "n", "k": ["#…"] }] }]`.
/// Pendant ta sélection, seulement ceux que tu peux jouer, donnés par le client ; sur l'accueil, ceux de ton compte.
pub fn skin_list(champ: i64, which: Skins, lcu: &Lcu) -> Option<Value> {
    let all = skins(champ, lcu)?;
    let live = match which {
        Skins::All => None,
        Skins::Playable => lcu.get("/lol-champ-select/v1/skin-carousel-skins").ok().flatten(),
        // Sans réponse du client, on ne montre pas des skins que tu n'as peut-être pas.
        Skins::Owned => Some(owned(&lcu.get(&format!("/lol-champions/v1/inventories/{}/champions/{champ}/skins", summoner(lcu)?)).ok()??)),
    };
    let list = playable(&all, live.as_ref().and_then(Value::as_array).map(Vec::as_slice), champ);
    // Vide juste après le verrouillage : le client montre encore le champion d'avant, la page redemande.
    (list.as_array().is_some_and(|l| !l.is_empty())).then_some(list)
}

#[derive(Clone, Copy, PartialEq)]
pub enum Skins {
    All,
    Playable,
    Owned,
}

fn summoner(lcu: &Lcu) -> Option<u64> {
    lcu.get("/lol-summoner/v1/current-summoner").ok()??["summonerId"].as_u64().filter(|id| *id > 0)
}

/// L'inventaire du compte, dans la forme de la liste donnée pendant la sélection.
fn owned(list: &Value) -> Value {
    let has = |s: &Value| s["ownership"]["owned"] == true || s["ownership"]["rental"]["rented"] == true;
    let one = |s: &Value| json!({ "id": s["id"], "unlocked": has(s), "disabled": s["disabled"] });
    list.as_array()
        .into_iter()
        .flatten()
        .map(|s| {
            let mut skin = one(s);
            skin["childSkins"] = s["chromas"].as_array().into_iter().flatten().map(one).collect();
            skin
        })
        .collect()
}

fn playable(all: &Value, live: Option<&[Value]>, champ: i64) -> Value {
    let live = live.map(|l| l.iter().filter(|s| s["id"].as_i64().is_some_and(|id| id / 1000 == champ)).collect::<Vec<_>>());
    let ok = |s: &Value| s["unlocked"] == true && s["disabled"] != true;
    let chroma = |c: &Value| json!({ "id": c["id"], "n": c["name"], "k": c["colors"] });
    let list = all["skins"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    list.iter()
        .filter_map(|s| {
            let chromas = s["chromas"].as_array().map(Vec::as_slice).unwrap_or(&[]);
            let mine = match &live {
                None => chromas.iter().map(chroma).collect::<Vec<_>>(),
                Some(live) => {
                    let me = live.iter().find(|x| x["id"] == s["id"])?;
                    let kids = me["childSkins"].as_array().map(Vec::as_slice).unwrap_or(&[]);
                    let has = |id: &Value| kids.iter().any(|k| k["id"] == *id && ok(k));
                    let mine: Vec<Value> = chromas.iter().filter(|c| has(&c["id"])).map(chroma).collect();
                    if !ok(me) && mine.is_empty() {
                        return None;
                    }
                    mine
                }
            };
            Some(json!({ "id": s["id"], "n": s["name"], "c": mine }))
        })
        .collect()
}

/// Range l'image d'une journée (`day` : 2026-12-22) dans Images\AFK Pick. L'erreur est montrée telle quelle.
pub fn save_day(day: &str, png: &[u8]) -> Result<(), &'static str> {
    let valid = day.len() == 10 && day.bytes().enumerate().all(|(i, c)| if i == 4 || i == 7 { c == b'-' } else { c.is_ascii_digit() });
    if !valid || !png.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err("Image invalide");
    }
    let dir = crate::install::known_folder(&windows::Win32::UI::Shell::FOLDERID_Pictures)
        .ok_or("Windows n'a pas donné ton dossier Images")?
        .join("AFK Pick");
    write_new(&dir, day, png).map_err(|_| "Impossible d'écrire dans ton dossier Images")
}

/// Écrit sans jamais remplacer une image déjà là : « jour.png », puis « jour (2).png »…
fn write_new(dir: &Path, day: &str, png: &[u8]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    for n in 1..1000 {
        let path = dir.join(if n == 1 { format!("{day}.png") } else { format!("{day} ({n}).png") });
        match std::fs::File::create_new(&path) {
            Ok(mut f) => {
                return f.write_all(png).inspect_err(|_| {
                    // Disque plein : pas de moitié d'image derrière nous.
                    let _ = std::fs::remove_file(&path);
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(std::io::ErrorKind::AlreadyExists.into())
}

/// Redimensionne et ré-encode un PNG en mémoire via Windows Imaging Component (WIC).
/// Aucune bibliothèque d'image embarquée dans le .exe.
pub fn transcode_wic(png: &[u8], max_px: u32, as_jpeg: bool) -> Option<(Vec<u8>, &'static str)> {
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, IStream, STATFLAG_NONAME,
        STREAM_SEEK_SET,
    };
    use windows::core::Interface;

    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let in_stream = factory.CreateStream().ok()?;
        in_stream.InitializeFromMemory(png).ok()?;
        let decoder = factory
            .CreateDecoderFromStream(&in_stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
            .ok()?;
        let frame = decoder.GetFrame(0).ok()?;
        let (mut w, mut h) = (0u32, 0u32);
        frame.GetSize(&mut w, &mut h).ok()?;
        if w == 0 || h == 0 {
            return None;
        }
        let source: IWICBitmapSource = if w > max_px || h > max_px {
            let (nw, nh) = if w >= h {
                (max_px, (h * max_px / w).max(1))
            } else {
                ((w * max_px / h).max(1), max_px)
            };
            let scaler = factory.CreateBitmapScaler().ok()?;
            scaler.Initialize(&frame, nw, nh, WICBitmapInterpolationModeFant).ok()?;
            scaler.cast().ok()?
        } else {
            frame.cast().ok()?
        };

        let out_stream: IStream = CreateStreamOnHGlobal(Default::default(), true).ok()?;
        let container = if as_jpeg { &GUID_ContainerFormatJpeg } else { &GUID_ContainerFormatPng };
        let encoder = factory.CreateEncoder(container, std::ptr::null()).ok()?;
        encoder.Initialize(&out_stream, WICBitmapEncoderNoCache).ok()?;
        let mut frame_enc = None;
        let mut props = None;
        encoder.CreateNewFrame(&mut frame_enc, &mut props).ok()?;
        let frame_enc = frame_enc?;
        frame_enc.Initialize(props.as_ref()).ok()?;
        frame_enc.WriteSource(&source, std::ptr::null()).ok()?;
        frame_enc.Commit().ok()?;
        encoder.Commit().ok()?;

        let mut stat = Default::default();
        out_stream.Stat(&mut stat, STATFLAG_NONAME).ok()?;
        let size = usize::try_from(stat.cbSize).ok()?;
        if size == 0 || size > 4 * 1024 * 1024 {
            return None;
        }
        out_stream.Seek(0, STREAM_SEEK_SET, None).ok()?;
        let mut buf = vec![0u8; size];
        let mut read = 0u32;
        out_stream.Read(buf.as_mut_ptr().cast(), size as u32, Some(&mut read)).ok().ok()?;
        buf.truncate(read as usize);
        if buf.is_empty() {
            return None;
        }
        Some((buf, if as_jpeg { "image/jpeg" } else { "image/png" }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn une_image_n_en_remplace_pas_une_autre() {
        let dir = std::env::temp_dir().join(format!("afk-pick-img-{}", std::process::id()));
        write_new(&dir, "2026-12-22", b"a").unwrap();
        write_new(&dir, "2026-12-22", b"b").unwrap();
        assert_eq!(std::fs::read(dir.join("2026-12-22.png")).unwrap(), b"a");
        assert_eq!(std::fs::read(dir.join("2026-12-22 (2).png")).unwrap(), b"b");
        let _ = std::fs::remove_dir_all(&dir);
        // Ni un autre chemin, ni autre chose qu'un PNG.
        assert!(save_day("..\\..\\x.png", b"\x89PNG\r\n\x1a\n").is_err());
        assert!(save_day("2026-12-22", b"MZ").is_err());
    }

    #[test]
    fn skins_que_tu_peux_jouer() {
        let all = json!({ "skins": [
            { "id": 64000, "name": "Lee Sin" },
            { "id": 64004, "name": "Muay thaï", "chromas": [{ "id": 64060, "name": "rubis", "colors": ["#D33528"] }, { "id": 64061, "name": "x", "colors": [] }] },
            { "id": 64005, "name": "Pas à toi" },
        ] });
        assert_eq!(playable(&all, None, 64).as_array().unwrap().len(), 3);
        let live = json!([
            { "id": 64000, "unlocked": true },
            { "id": 64004, "unlocked": true, "childSkins": [{ "id": 64060, "unlocked": true }, { "id": 64061, "unlocked": false }] },
            { "id": 64005, "unlocked": false },
        ]);
        let mine = playable(&all, live.as_array().map(Vec::as_slice), 64);
        assert_eq!(mine, json!([{ "id": 64000, "n": "Lee Sin", "c": [] }, { "id": 64004, "n": "Muay thaï", "c": [{ "id": 64060, "n": "rubis", "k": ["#D33528"] }] }]));
    }

    #[test]
    fn skins_de_ton_compte() {
        let own = |id: i64, owned: bool| json!({ "id": id, "disabled": false, "ownership": { "owned": owned, "rental": { "rented": false } } });
        let mut dragon = own(131018, true);
        dragon["chromas"] = json!([own(131019, false), own(131021, true)]);
        let all = json!({ "skins": [
            { "id": 131000, "name": "Diana" }, { "id": 131001, "name": "Pas à toi" },
            { "id": 131018, "name": "Tueuse", "chromas": [{ "id": 131019, "name": "a", "colors": [] }, { "id": 131021, "name": "b", "colors": [] }] },
        ] });
        let live = owned(&json!([own(131000, true), own(131001, false), dragon]));
        let mine = playable(&all, live.as_array().map(Vec::as_slice), 131);
        assert_eq!(mine, json!([{ "id": 131000, "n": "Diana", "c": [] }, { "id": 131018, "n": "Tueuse", "c": [{ "id": 131021, "n": "b", "k": [] }] }]));
    }

    #[test]
    fn logos_telecharges() {
        // Les deux formes de CommunityDragon : une feuille de style d'abord, ou une déclaration XML et un commentaire.
        let role = b"<?xml-stylesheet type=\"text/css\" href=\"./glow.css\"?>\n<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>\n";
        let runes = b"<?xml version=\"1.0\" encoding=\"utf-8\"?>\r\n<!-- Generator: Adobe -->\r\n<svg version=\"1.1\" xmlns=\"http://www.w3.org/2000/svg\"\r\n\t viewBox=\"0 0 24 30\"><path d=\"M1 1h9\"/></svg>\r\n";
        for svg in [&role[..], &runes[..]] {
            assert!(is_svg(svg));
            assert!(!is_svg(&svg[..svg.len() - 4]));
            assert_eq!(ctype_from_magic(svg), "image/svg+xml");
        }
        assert_eq!(ctype_from_magic(b"\x89PNG\r\n\x1a\n"), "image/png");
        assert!(!is_svg(b"<html><body>404 Not Found</body></html>"));

        let gold = String::from_utf8(gold_runes(runes.to_vec())).unwrap();
        assert!(gold.contains("<svg fill=\"#c6aa6b\" width=\"96\" height=\"116\" version") && gold.contains("viewBox=\"0 .5 24 29\""), "{gold}");
        assert_eq!(ctype_from_magic(gold.as_bytes()), "image/svg+xml");
    }

    #[test]
    fn logo_inconnu() {
        assert!(logo("unknown").is_none() && logo("../runes").is_none());
    }
}
