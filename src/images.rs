//! Cache d'images compact en fichier pack unique (`imgcache-v2.pak`, zéro perte de clusters NTFS 4 Ko)
//! + transcodage natif Windows WIC (qualité JPEG 4:2:0 réglée + filtre PNG adaptatif, zéro crate image).
//! - Icônes de rôles : SVG officiels minifiés embarqués (0 requête réseau, ~1,2 Ko total).
//! - Icônes de champions (PNG ~27 Ko) → JPEG à la même taille, 120 px au plus (~4× plus léger).
//! - Vignettes et illustrations de skins : déjà en JPEG, gardées telles quelles.
//! - Icônes de runes (256×256 PNG ~46 Ko) → PNG 128×128 adaptatif (net même en plein écran).
//! - Icônes d'objets / profil / sorts → JPEG 48–96 px.

use crate::lcu::{Api, Lcu};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// Durée de vie d'une image gardée sur le disque (30 jours).
const DISK_KEEP_SECS: u64 = 30 * 24 * 3600;
const PAK_MAGIC: &[u8; 4] = b"AFKI";
const PAK_MAX_BYTES: u64 = 24 * 1024 * 1024;
/// Ce qui reste après un ménage : assez de place libre pour ne pas recommencer à chaque image.
const PAK_KEEP_BYTES: u64 = 18 * 1024 * 1024;
/// Réglage par défaut de Windows : les icônes sont petites, plus bas la perte se voit.
const JPEG_QUALITY: f32 = 0.9;

pub struct CachedImg {
    pub bytes: Vec<u8>,
    pub ctype: &'static str,
    pub etag: String,
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

impl CachedImg {
    fn new(bytes: Vec<u8>, ctype: &'static str) -> CachedImg {
        let etag = format!("\"{:016x}\"", fnv1a(&bytes));
        CachedImg { bytes, ctype, etag }
    }
}

/// Logos officiels des 5 rôles (CommunityDragon, minifiés) : 0 requête HTTPS, marche hors-ligne.
pub fn role_svg(name: &str) -> Option<&'static [u8]> {
    Some(match name {
        "top" => br##"<svg xmlns="http://www.w3.org/2000/svg" width="34" height="34" viewBox="0 0 34 34"><path opacity=".5" fill="#785a28" fill-rule="evenodd" d="M21 14h-7v7h7zm5-3v15H11l-4 4h23V7z"/><polygon fill="#c8aa6e" points="4 4 4 28 9 23 9 9 23 9 28 4"/></svg>"##,
        "jungle" => br##"<svg xmlns="http://www.w3.org/2000/svg" width="34" height="34" viewBox="0 0 34 34"><path fill="#c8aa6e" fill-rule="evenodd" d="M25 3c-2.1 3.3-5.1 6.9-7 11.5a42 42 0 0 1 2 5.5 28 28 0 0 1 1-3c0-5 1.9-8.7 4-14zM13 20c-1.5-4.5-4.8-7-9-9 3.9 3.1 4.4 7.5 5 12l3.7 3.3C14.2 27.9 16.5 30.5 17 31c4.6-9.4-3.4-20.8-8-28 2.7 6.6 4.7 10.3 4 17zm8 5a15 15 0 0 1 0 2l4-4c.6-4.5 1.1-8.9 5-12-5.3 2.5-7.9 7.9-9 14z"/></svg>"##,
        "middle" => br##"<svg xmlns="http://www.w3.org/2000/svg" width="34" height="34" viewBox="0 0 34 34"><path opacity=".5" fill="#785a28" fill-rule="evenodd" d="M30 13l-4 4v9h-9l-4 4h17zM17 8l4-4H4v17l4-4V8z"/><polygon fill="#c8aa6e" points="25 4 4 25 4 30 9 30 30 9 30 4"/></svg>"##,
        "bottom" => br##"<svg xmlns="http://www.w3.org/2000/svg" width="34" height="34" viewBox="0 0 34 34"><path opacity=".5" fill="#785a28" fill-rule="evenodd" d="M13 20h7v-7h-7zM4 4v23l4-4V8h15l4-4z"/><polygon fill="#c8aa6e" points="30 6 25 11 25 25 11 25 6 30 30 30"/></svg>"##,
        "utility" => br##"<svg xmlns="http://www.w3.org/2000/svg" width="34" height="34" viewBox="0 0 34 34"><path fill="#c8aa6e" fill-rule="evenodd" d="M26 13c3.5 0 8-4 8-4H23l-3 3 2 7 5-2-3-4zm-4-8-1.2-2H13.1L12 5l5 6zm-5 9-1-1-3 15 4 3 4-3-3-15zM11 9H0s4.5 4 8 4h2l-3 4 5 2 2-7z"/></svg>"##,
        _ => return None,
    })
}

fn ctype_from_magic(b: &[u8]) -> &'static str {
    if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else {
        "image/png"
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

// ---------- Pack binaire unique `imgcache-v2.pak` (zéro perte NTFS, un seul descripteur) ----------

struct Pack {
    path: PathBuf,
    file: File,
    /// hash(clé) -> (offset payload, taille, mtime_secs)
    index: HashMap<u64, (u64, u32, u64)>,
    end: u64,
}

impl Pack {
    fn open(base: &Path) -> Option<Pack> {
        let _ = std::fs::create_dir_all(base);
        let path = base.join("imgcache-v2.pak");
        let mut file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&path).ok()?;
        let len = file.metadata().ok()?.len();
        let mut index = HashMap::new();
        let mut pos = 0u64;
        let mut hdr = [0u8; 24];
        while pos + 24 <= len {
            if file.seek(SeekFrom::Start(pos)).is_err() || file.read_exact(&mut hdr).is_err() {
                break;
            }
            if &hdr[..4] != PAK_MAGIC {
                break;
            }
            let key = u64::from_le_bytes(hdr[4..12].try_into().unwrap());
            let mtime = u64::from_le_bytes(hdr[12..20].try_into().unwrap());
            let sz = u32::from_le_bytes(hdr[20..24].try_into().unwrap());
            let next = pos + 24 + sz as u64;
            if next > len || sz > 4 * 1024 * 1024 {
                break;
            }
            index.insert(key, (pos + 24, sz, mtime));
            pos = next;
        }
        if pos < len {
            let _ = file.set_len(pos);
        }
        Some(Pack { path, file, index, end: pos })
    }

    fn get(&mut self, key: u64) -> Option<(Vec<u8>, bool)> {
        let &(off, sz, mtime) = self.index.get(&key)?;
        let fresh = now_secs().saturating_sub(mtime) < DISK_KEEP_SECS;
        if self.file.seek(SeekFrom::Start(off)).is_err() {
            return None;
        }
        let mut buf = vec![0u8; sz as usize];
        self.file.read_exact(&mut buf).ok()?;
        Some((buf, fresh))
    }

    fn put(&mut self, key: u64, data: &[u8]) {
        if data.len() > 4 * 1024 * 1024 {
            return;
        }
        let mtime = now_secs();
        let mut hdr = [0u8; 24];
        hdr[..4].copy_from_slice(PAK_MAGIC);
        hdr[4..12].copy_from_slice(&key.to_le_bytes());
        hdr[12..20].copy_from_slice(&mtime.to_le_bytes());
        hdr[20..24].copy_from_slice(&(data.len() as u32).to_le_bytes());
        if self.file.seek(SeekFrom::Start(self.end)).is_ok()
            && self.file.write_all(&hdr).is_ok()
            && self.file.write_all(data).is_ok()
        {
            self.index.insert(key, (self.end + 24, data.len() as u32, mtime));
            self.end += 24 + data.len() as u64;
            if self.end > PAK_MAX_BYTES {
                self.compact();
            }
        }
    }

    /// Réécrit le pack avec les images les plus récentes, au plus `PAK_KEEP_BYTES`.
    fn compact(&mut self) {
        let tmp_path = self.path.with_extension("pak.tmp");
        let Ok(mut out) = File::create(&tmp_path) else { return };
        let now = now_secs();
        let mut new_idx = HashMap::with_capacity(self.index.len());
        let mut pos = 0u64;
        // La plus récente d'abord : à date égale, la dernière rangée est la plus loin dans le fichier.
        let mut all: Vec<_> = self.index.iter().map(|(&key, &(off, sz, mtime))| (mtime, off, sz, key)).collect();
        all.sort_unstable_by(|a, b| b.cmp(a));
        for (mtime, off, sz, key) in all {
            if now.saturating_sub(mtime) >= DISK_KEEP_SECS || pos + 24 + sz as u64 > PAK_KEEP_BYTES {
                break;
            }
            if self.file.seek(SeekFrom::Start(off)).is_err() {
                continue;
            }
            let mut buf = vec![0u8; sz as usize];
            if self.file.read_exact(&mut buf).is_err() {
                continue;
            }
            let mut hdr = [0u8; 24];
            hdr[..4].copy_from_slice(PAK_MAGIC);
            hdr[4..12].copy_from_slice(&key.to_le_bytes());
            hdr[12..20].copy_from_slice(&mtime.to_le_bytes());
            hdr[20..24].copy_from_slice(&sz.to_le_bytes());
            if out.write_all(&hdr).is_err() || out.write_all(&buf).is_err() {
                drop(out);
                let _ = std::fs::remove_file(&tmp_path);
                return;
            }
            new_idx.insert(key, (pos + 24, sz, mtime));
            pos += 24 + sz as u64;
        }
        drop(out);
        if let Ok(reopened) = OpenOptions::new().read(true).write(true).open(&tmp_path) {
            drop(reopened);
            if std::fs::rename(&tmp_path, &self.path).is_ok()
                && let Ok(f) = OpenOptions::new().read(true).write(true).open(&self.path)
            {
                self.file = f;
                self.index = new_idx;
                self.end = pos;
            }
        }
    }
}

fn pack() -> Option<&'static Mutex<Pack>> {
    static PAK: OnceLock<Option<Mutex<Pack>>> = OnceLock::new();
    PAK.get_or_init(|| {
        let base = std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("AFK Pick"))?;
        // Le cache des versions d'avant (une image par fichier) ne sert plus.
        let old = base.join("imgcache-v1");
        if old.is_dir() {
            std::thread::spawn(move || std::fs::remove_dir_all(old));
        }
        Pack::open(&base).map(Mutex::new)
    })
    .as_ref()
}

fn get_or_fetch(key: &str, target_px: u32, as_jpeg: bool, fetch: impl FnOnce() -> Option<Vec<u8>>) -> Option<CachedImg> {
    let keep = |bytes: Vec<u8>, ctype: &'static str| Some(CachedImg::new(bytes, ctype));
    let kh = fnv1a(key.as_bytes());
    let saved = pack().and_then(|m| m.lock().unwrap_or_else(|e| e.into_inner()).get(kh));
    if let Some((bytes, true)) = saved {
        let ctype = ctype_from_magic(&bytes);
        return keep(bytes, ctype);
    }
    let Some(raw) = fetch() else {
        let (bytes, _) = saved?;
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
    if let Some(m) = pack() {
        m.lock().unwrap_or_else(|e| e.into_inner()).put(kh, &bytes);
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

/// Image du jeu (`/lol-game-data/assets/...` : runes 128 px PNG, sorts 48 px, objets 64 px et profil 96 px JPEG).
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
    get_or_fetch(&format!("{target_px}:{lower}"), target_px, as_jpeg, || {
        lcu.raw(path).or_else(|| {
            let rest = &lower["/lol-game-data/assets/".len()..];
            let url = format!("https://raw.communitydragon.org/latest/plugins/rcp-be-lol-game-data/global/default/{rest}");
            crate::http::get_url(&url, "image/png", 512 * 1024)
        })
    })
}

/// Une image du jeu telle quelle (grande illustration, vignette, chroma), par son adresse dans le client.
fn untouched(path: &str, accept: &str, lcu: &Lcu) -> Option<CachedImg> {
    let lower = path.to_ascii_lowercase();
    // Déjà à la bonne taille : la réencoder l'abîmerait.
    get_or_fetch(&lower, 0, false, || lcu.raw(path).or_else(|| public(&lower, accept, 3 * 1024 * 1024)))
}

/// La copie publique d'un fichier du jeu (CommunityDragon), quand League est fermé.
fn public(lower: &str, accept: &str, max: usize) -> Option<Vec<u8>> {
    let rest = lower.strip_prefix("/lol-game-data/assets/")?;
    crate::http::get_url(&format!("https://raw.communitydragon.org/latest/plugins/rcp-be-lol-game-data/global/default/{rest}"), accept, max)
}

static SEEN: Mutex<Vec<(String, Arc<Value>)>> = Mutex::new(Vec::new());

/// Libère les JSON de champions/objets en RAM quand la fenêtre est fermée.
pub fn clear_cache() {
    let mut list = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if !list.is_empty() {
        list.clear();
        list.shrink_to_fit();
        crate::mem::soil();
    }
}

/// Un fichier de données du jeu en français : le client, sinon la copie publique. Gardé tant que la fenêtre sert.
fn data(name: &str, lcu: &Lcu) -> Option<Arc<Value>> {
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
    if list.len() >= 8 {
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
    let owns = |s: &&Value| s["id"] == id || s["chromas"].as_array().is_some_and(|c| c.iter().any(|c| c["id"] == id));
    // Un chroma n'a pas d'illustration à lui : celle de son skin.
    untouched(list.iter().find(owns).or(list.first())?[key].as_str()?, "image/jpeg", lcu)
}

/// Le champion avec ce chroma (272 × 304).
pub fn chroma_image(id: i64, lcu: &Lcu) -> Option<CachedImg> {
    let champ = skins(id / 1000, lcu)?;
    let found = champ["skins"].as_array()?.iter().filter_map(|s| s["chromas"].as_array()).flatten().find(|c| c["id"] == id)?["chromaPath"].as_str()?;
    untouched(found, "image/png", lcu)
}

/// Icône d'un objet du jeu.
pub fn item_icon(id: i64, lcu: &Lcu) -> Option<CachedImg> {
    let items = data("items.json", lcu)?;
    game_asset(items.as_array()?.iter().find(|i| i["id"] == id)?["iconPath"].as_str()?, lcu)
}

/// Noms des objets : `[(id, nom)]`.
pub fn item_names(lcu: &Lcu) -> Option<Vec<(i64, String)>> {
    let items = data("items.json", lcu)?;
    Some(
        items
            .as_array()?
            .iter()
            .filter_map(|i| Some((i["id"].as_i64()?, i["name"].as_str()?.to_string())))
            .collect(),
    )
}

/// Skins d'un champion et leurs chromas : `[{ "id", "n", "c": [{ "id", "n", "k": ["#…"] }] }]`.
/// Pendant ta sélection, seulement ceux que tu peux jouer, donnés par le client ; sur l'accueil, ceux de ton compte.
pub fn skin_list(champ: i64, which: Skins, lcu: &Lcu) -> Option<Value> {
    let all = skins(champ, lcu)?;
    let live = match which {
        Skins::All => None,
        Skins::Playable => lcu.get("/lol-champ-select/v1/skin-carousel-skins").ok().flatten(),
        Skins::Owned => Some(owned(&lcu.get(&format!("/lol-champions/v1/inventories/{}/champions/{champ}/skins", summoner(lcu)?)).ok()??)),
    };
    let list = playable(&all, live.as_ref().and_then(Value::as_array).map(Vec::as_slice), champ);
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
                    let _ = std::fs::remove_file(&path);
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(std::io::ErrorKind::AlreadyExists.into())
}

/// Redimensionne et ré-encode une image en mémoire via Windows Imaging Component (WIC).
/// JPEG 4:2:0, ou PNG avec filtre adaptatif (sans perte, plus léger).
pub fn transcode_wic(raw: &[u8], max_px: u32, as_jpeg: bool) -> Option<(Vec<u8>, &'static str)> {
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::StructuredStorage::{CreateStreamOnHGlobal, PROPBAG2};
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, IStream, STATFLAG_NONAME,
        STREAM_SEEK_SET,
    };
    use windows::Win32::System::Variant::VARIANT;
    use windows::core::{Interface, PWSTR, w};

    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let in_stream = factory.CreateStream().ok()?;
        in_stream.InitializeFromMemory(raw).ok()?;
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
        if let Some(bag) = props.as_ref() {
            if as_jpeg {
                let names = [w!("ImageQuality"), w!("JpegYCrCbSubsampling")];
                let bags = [
                    PROPBAG2 { pstrName: PWSTR(names[0].as_ptr() as *mut _), ..Default::default() },
                    PROPBAG2 { pstrName: PWSTR(names[1].as_ptr() as *mut _), ..Default::default() },
                ];
                // WICJpegYCrCbSubsampling420 = 3
                let vals = [VARIANT::from(JPEG_QUALITY), VARIANT::from(3u8)];
                let _ = bag.Write(2, bags.as_ptr(), vals.as_ptr());
            } else {
                let name = w!("FilterOption");
                let b = PROPBAG2 { pstrName: PWSTR(name.as_ptr() as *mut _), ..Default::default() };
                // WICPngFilterAdaptive = 6
                let v = VARIANT::from(6u8);
                let _ = bag.Write(1, &b, &v);
            }
        }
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
        assert!(save_day("..\\..\\x.png", b"\x89PNG\r\n\x1a\n").is_err());
        assert!(save_day("2026-12-22", b"MZ").is_err());
    }

    #[test]
    fn pack_binaire_aller_retour() {
        let dir = std::env::temp_dir().join(format!("afk-pick-pak-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        {
            let mut p = Pack::open(&dir).unwrap();
            p.put(fnv1a(b"k1"), b"hello-jpeg");
            p.put(fnv1a(b"k2"), b"world-png");
        }
        let mut p = Pack::open(&dir).unwrap();
        assert_eq!(p.get(fnv1a(b"k1")).unwrap().0, b"hello-jpeg");
        assert_eq!(p.get(fnv1a(b"k2")).unwrap().0, b"world-png");
        assert!(p.get(fnv1a(b"missing")).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pack_plein_garde_les_dernieres_et_ne_se_reecrit_pas_a_chaque_image() {
        let dir = std::env::temp_dir().join(format!("afk-pick-plein-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut p = Pack::open(&dir).unwrap();
        let mut rewrites = 0;
        for i in 0..400u64 {
            let before = p.end;
            p.put(i, &vec![i as u8; 100 * 1024]);
            rewrites += (p.end < before) as u32;
            assert!(p.end <= PAK_MAX_BYTES);
        }
        // 40 Mo d'images : le ménage passe trois fois, pas à chacune des 160 qui dépassent.
        assert!((1..=4).contains(&rewrites), "{rewrites} réécritures");
        drop(p);
        let mut p = Pack::open(&dir).unwrap();
        assert!(std::fs::metadata(dir.join("imgcache-v2.pak")).unwrap().len() <= PAK_MAX_BYTES);
        assert_eq!(p.get(399).unwrap().0, vec![399u64 as u8; 100 * 1024]);
        assert!(p.get(0).is_none());
        let _ = std::fs::remove_dir_all(&dir);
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
    fn role_svgs_embarques() {
        for r in ["top", "jungle", "middle", "bottom", "utility"] {
            let s = role_svg(r).unwrap();
            assert!(s.starts_with(b"<svg "));
            assert!(s.ends_with(b"</svg>"));
        }
        assert!(role_svg("unknown").is_none());
    }
}
