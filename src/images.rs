//! Cache d'images sur le disque (la page garde aussi les siennes : rien en mémoire ici) + transcodage natif Windows (WIC, zéro crate image).
//! - Icônes de rôles : SVG officiels embarqués (0 requête réseau, ~1,5 Ko total).
//! - Icônes de champions (PNG ~27 Ko) → JPEG à la même taille, 120 px au plus (~4× plus léger).
//! - Icônes de runes (256×256 RGBA PNG ~46 Ko) → PNG 64×64 (~7,5 Ko, ~6× plus léger).
//! - Icônes de sorts (64×64 PNG ~4,5 Ko) → JPEG 48×48 (~1,5 Ko, ~3× plus léger).

use crate::lcu::Lcu;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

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

/// Logos officiels des 5 rôles (CommunityDragon, minifiés, sans lien CSS mort) : 0 requête HTTPS, marche hors-ligne.
pub fn role_svg(name: &str) -> Option<&'static [u8]> {
    Some(match name {
        "top" => br##"<svg xmlns="http://www.w3.org/2000/svg" width="34" height="34" viewBox="0 0 34 34"><path opacity=".5" fill="#785a28" fill-rule="evenodd" d="M21,14H14v7h7V14Zm5-3V26L11.014,26l-4,4H30V7.016Z"/><polygon fill="#c8aa6e" points="4 4 4.003 28.045 9 23 9 9 23 9 28.045 4.003 4 4"/></svg>"##,
        "jungle" => br##"<svg xmlns="http://www.w3.org/2000/svg" width="34" height="34" viewBox="0 0 34 34"><path fill="#c8aa6e" fill-rule="evenodd" d="M25,3c-2.128,3.3-5.147,6.851-6.966,11.469A42.373,42.373,0,0,1,20,20a27.7,27.7,0,0,1,1-3C21,12.023,22.856,8.277,25,3ZM13,20c-1.488-4.487-4.76-6.966-9-9,3.868,3.136,4.422,7.52,5,12l3.743,3.312C14.215,27.917,16.527,30.451,17,31c4.555-9.445-3.366-20.8-8-28C11.67,9.573,13.717,13.342,13,20Zm8,5a15.271,15.271,0,0,1,0,2l4-4c0.578-4.48,1.132-8.864,5-12C24.712,13.537,22.134,18.854,21,25Z"/></svg>"##,
        "middle" => br##"<svg xmlns="http://www.w3.org/2000/svg" width="34" height="34" viewBox="0 0 34 34"><path opacity=".5" fill="#785a28" fill-rule="evenodd" d="M30,12.968l-4.008,4L26,26H17l-4,4H30ZM16.979,8L21,4H4V20.977L8,17,8,8h8.981Z"/><polygon fill="#c8aa6e" points="25 4 4 25 4 30 9 30 30 9 30 4 25 4"/></svg>"##,
        "bottom" => br##"<svg xmlns="http://www.w3.org/2000/svg" width="34" height="34" viewBox="0 0 34 34"><path opacity=".5" fill="#785a28" fill-rule="evenodd" d="M13,20h7V13H13v7ZM4,4V26.984l3.955-4L8,8,22.986,8l4-4H4Z"/><polygon fill="#c8aa6e" points="29.997 5.955 25 11 25 25 11 25 5.955 29.997 30 30 29.997 5.955"/></svg>"##,
        "utility" => br##"<svg xmlns="http://www.w3.org/2000/svg" width="34" height="34" viewBox="0 0 34 34"><path fill="#c8aa6e" fill-rule="evenodd" d="M26,13c3.535,0,8-4,8-4H23l-3,3,2,7,5-2-3-4h2ZM22,5L20.827,3H13.062L12,5l5,6Zm-5,9-1-1L13,28l4,3,4-3L18,13ZM11,9H0s4.465,4,8,4h2L7,17l5,2,2-7Z"/></svg>"##,
        _ => return None,
    })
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
    let (bytes, ctype) = match transcode_wic(&raw, target_px, as_jpeg) {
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

/// Image du jeu (`/lol-game-data/assets/...` : runes 256×256 → 64×64 PNG, sorts 64×64 → 48×48 JPEG).
pub fn game_asset(path: &str, lcu: &Lcu) -> Option<CachedImg> {
    let lower = path.to_ascii_lowercase();
    let (target_px, as_jpeg) = if lower.contains("spells/icons2d/") {
        (48, true)
    } else if lower.contains("perk-images/") {
        (64, false)
    } else {
        (96, false)
    };
    get_or_fetch(&lower, target_px, as_jpeg, || {
        lcu.raw(path).or_else(|| {
            let rest = &lower["/lol-game-data/assets/".len()..];
            let url = format!("https://raw.communitydragon.org/latest/plugins/rcp-be-lol-game-data/global/default/{rest}");
            crate::http::get_url(&url, "image/png", 512 * 1024)
        })
    })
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
    fn role_svgs_embarques() {
        for r in ["top", "jungle", "middle", "bottom", "utility"] {
            let s = role_svg(r).unwrap();
            assert!(s.starts_with(b"<svg "));
            assert!(s.ends_with(b"</svg>"));
        }
        assert!(role_svg("unknown").is_none());
    }
}
