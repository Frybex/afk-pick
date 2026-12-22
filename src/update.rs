//! Mises à jour automatiques depuis les « Releases » GitHub du projet.
//!
//! Chaque version publiée contient `afk-pick.exe` et `afk-pick-manifest.json`. Le manifeste
//! est signé (RSA-2048, PKCS#1 v1.5 / SHA-256) avec une clé qui ne quitte jamais le PC qui
//! publie (`..\afk-pick-secrets\update_key.pem`). Le programme ne fait confiance qu'au
//! contenu signé : version, nom, taille et empreinte SHA-256 du .exe. Prendre le contrôle
//! du dépôt GitHub ne suffit donc pas pour faire exécuter autre chose aux utilisateurs.
//!
//! La vérification passe par la cryptographie de Windows (CNG) : rien à embarquer.

use crate::http::{get_url, redirect_of};
use crate::state::Shared;
use crate::tray;
use serde_json::Value;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::Duration;

const REPO: &str = "Frybex/afk-pick";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const MANIFEST_ASSET: &str = "afk-pick-manifest.json";
/// Ce qui est signé commence par ce préfixe : une signature faite pour autre chose ne passe pas.
const CONTEXT: &[u8] = b"afk-pick-update-v1.";
const FIRST_CHECK: Duration = Duration::from_secs(5);
const CHECK_EVERY: Duration = Duration::from_secs(4 * 3600);
const MAX_EXE: usize = 50 * 1024 * 1024;
/// Taille maximale de la fiche de version GitHub et du manifeste signé.
const SMALL: usize = 512 * 1024;

/// Clé publique de signature des mises à jour (exposant 65537).
const UPDATE_MODULUS_HEX: &str = concat!(
    "9DED1DBF94C280F66364ADC6C0A43A0C54AA34E0294F76065A21833CB9982619",
    "202E7F9B4DA2DCCE6E25AB83B7787574D08FB8FD20190E12D598F5136FFD700B",
    "CDD202E6853860E05240F745C6BEA86A6ECFB4A515258BBB012ED09B3AACE9C8",
    "335CB3237727E3D79BD546D3F3CA8202E4A135B1108BCB48443C4AAF7C658A5A",
    "337DAE79A7CA48804A263E4617B3F51D72304E2706DAB28204B170D61DB89804",
    "AC7131AC522F6E1863B6D2B7D6ABF9C26C282AF9ADF5FFC679CA54D5C5099AB6",
    "606A5BB1CF004AF98FA52D25999DE03831778E1067CA25683FCA537CE6F34F04",
    "1A544CB0FC6B98DC0BB38F20187F28D7E252661BC1D22F4E8A238031EF57AD1F",
);

/// Demande de vérification : `true` si elle vient du bouton.
static NOW: OnceLock<Mutex<mpsc::Sender<bool>>> = OnceLock::new();

/// Bouton « Chercher une mise à jour » : vérifie tout de suite.
pub fn check_now() {
    ask(true);
}

fn ask(button: bool) {
    if let Some(tx) = NOW.get() {
        let _ = tx.lock().unwrap_or_else(|e| e.into_inner()).send(button);
    }
}

/// Fenêtre rouverte (raccourci du bureau, icône près de l'horloge) : fermer la fenêtre ne quitte pas
/// AFK Pick, donc on vérifie ici aussi. Au plus une fois toutes les 10 minutes (limite de GitHub).
pub fn check_soon() {
    static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last.is_some_and(|t| t.elapsed() < Duration::from_secs(600)) {
        return;
    }
    *last = Some(std::time::Instant::now());
    ask(false);
}

pub fn spawn(sh: Arc<Shared>) {
    let (tx, rx) = mpsc::channel::<bool>();
    let _ = NOW.set(Mutex::new(tx));
    std::thread::spawn(move || {
        let mut wait = FIRST_CHECK;
        loop {
            // Réveil à l'heure prévue, ou tout de suite si on clique sur le bouton.
            let (manual, button) = match rx.recv_timeout(wait) {
                Ok(button) => (true, button),
                Err(mpsc::RecvTimeoutError::Timeout) => (false, false),
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            };
            wait = CHECK_EVERY;
            cleanup();
            // « Mises à jour automatiques » éteint : on ne cherche que si on clique sur le bouton.
            if !button && !sh.config().0.auto_update {
                continue;
            }
            sh.set_update("checking");
            let (version, exe) = match check() {
                Ok(Some(found)) => found,
                Ok(None) => {
                    sh.set_update(if manual { "uptodate" } else { "" });
                    continue;
                }
                Err(why) => {
                    // Visible dans « Ce qui s'est passé » : sinon on ne sait jamais pourquoi rien n'arrive.
                    sh.set_update("error");
                    sh.log(format!("Mise à jour : {why}, on réessaie plus tard"));
                    wait = Duration::from_secs(600);
                    continue;
                }
            };
            // On n'interrompt jamais une file, une partie trouvée, une sélection ni une partie en cours.
            let busy = |sh: &Shared| {
                matches!(
                    sh.lock().phase.as_str(),
                    "Matchmaking" | "ReadyCheck" | "ChampSelect" | "GameStart" | "InProgress" | "Reconnect"
                )
            };
            if busy(&sh) {
                sh.set_update("waiting");
            }
            while busy(&sh) {
                std::thread::sleep(Duration::from_secs(5));
            }
            sh.set_update("installing");
            sh.log(format!("Mise à jour vers la version {version}"));
            // La page est réveillée en <1 ms via Condvar : 400 ms suffisent largement pour afficher la bannière.
            std::thread::sleep(Duration::from_millis(400));
            // Fenêtre ouverte : la nouvelle version la rouvre (sinon elle semble se fermer toute seule).
            if let Err(e) = install(&exe, manual || crate::app::is_open()) {
                sh.set_update("error");
                sh.log(format!("Mise à jour {version} impossible : {e}"));
            }
        }
    });
}

/// Supprime les restes de la dernière mise à jour (ancienne version, téléchargement raté).
pub fn cleanup() {
    if let Some(exe) = exe_path() {
        let _ = std::fs::remove_file(exe.with_extension("old.exe"));
        let _ = std::fs::remove_file(exe.with_extension("new.exe"));
    }
}

fn exe_path() -> Option<PathBuf> {
    std::env::current_exe().ok()
}

/// Cherche une version plus récente, la télécharge et la vérifie.
/// `Ok(None)` : déjà à jour. `Err` : impossible de vérifier (raison lisible).
/// Passe par les liens de téléchargement directs de GitHub, pas par son API
/// (limitée à 60 requêtes par heure et par connexion internet).
fn check() -> Result<Option<(String, Vec<u8>)>, &'static str> {
    let base = format!("https://github.com/{REPO}/releases");
    let latest = format!("{base}/latest/download/{MANIFEST_ASSET}");
    // Ce lien mène à la dernière version, dont le numéro est dans l'adresse : presque toujours la nôtre,
    // et on s'arrête là sans rien télécharger.
    if redirect_of(&latest).and_then(|to| version_in(&to)).is_some_and(|v| !newer(&v, VERSION)) {
        return Ok(None);
    }
    let raw = get_url(&latest, "application/octet-stream", SMALL)
        .ok_or("GitHub ne répond pas")?;
    let manifest: Value = serde_json::from_slice(&raw).map_err(|_| "fiche de version illisible")?;
    let key = modulus(UPDATE_MODULUS_HEX).ok_or("clé invalide")?;
    let m = verify_manifest(&manifest, &key).ok_or("signature refusée")?;
    if !newer(&m.version, VERSION) {
        return Ok(None);
    }
    let get = |f: &File| {
        let url = format!("{base}/download/v{}/{}", m.version, f.name);
        get_url(&url, "application/octet-stream", f.size).filter(|b| f.matches(b))
    };
    // Du plus léger au plus lourd : ce qui change depuis cette version-ci (~200 Ko), le programme
    // compressé (~700 Ko), le programme entier. Le résultat est vérifié à chaque fois.
    let from_patch = || patched(&std::fs::read(exe_path()?).ok()?, &get(m.patch.as_ref()?)?);
    let from_packed = || unpacked(&get(m.packed.as_ref()?)?, m.exe.size);
    let exe = from_patch()
        .filter(|b| m.exe.matches(b))
        .or_else(|| from_packed().filter(|b| m.exe.matches(b)))
        .or_else(|| get(&m.exe))
        .ok_or("téléchargement raté")?;
    Ok(Some((m.version, exe)))
}

/// Numéro de version dans l'adresse d'un fichier publié (« …/releases/download/v1.2.3/… »).
fn version_in(url: &str) -> Option<String> {
    let (version, _) = url.split_once("/releases/download/v")?.1.split_once('/')?;
    Some(version.to_string())
}

/// Fonction d'une bibliothèque de Windows, chargée seulement ici : rien n'est gardé en mémoire le reste du temps.
fn system_fn(dll: &str, name: &std::ffi::CStr) -> Option<unsafe extern "system" fn() -> isize> {
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
    let dll = crate::http::wide(dll);
    // SAFETY: chaînes terminées par zéro ; seulement les bibliothèques du dossier de Windows.
    unsafe {
        let h = LoadLibraryExW(dll.as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if h.is_null() { None } else { GetProcAddress(h, name.as_ptr().cast()) }
    }
}

/// Le nouveau programme, reconstruit à partir de l'actuel et de ce qui change (MSDelta, fourni par Windows).
fn patched(old: &[u8], delta: &[u8]) -> Option<Vec<u8>> {
    #[repr(C)]
    struct Input(*const u8, usize, i32);
    #[repr(C)]
    struct Output(*mut u8, usize);
    type Apply = unsafe extern "system" fn(i64, Input, Input, *mut Output) -> i32;
    type Free = unsafe extern "system" fn(*mut u8) -> i32;
    // SAFETY: signatures de msdelta.h ; tampons valides pendant l'appel, résultat copié puis rendu à Windows.
    unsafe {
        let apply: Apply = std::mem::transmute(system_fn("msdelta.dll", c"ApplyDeltaB")?);
        let free: Free = std::mem::transmute(system_fn("msdelta.dll", c"DeltaFree")?);
        let mut out = Output(null_mut(), 0);
        if apply(0, Input(old.as_ptr(), old.len(), 0), Input(delta.as_ptr(), delta.len(), 0), &mut out) == 0 || out.0.is_null() {
            return None;
        }
        let new = std::slice::from_raw_parts(out.0, out.1).to_vec();
        free(out.0);
        Some(new)
    }
}

/// Décompresse un fichier LZMS (API de compression de Windows) dont on connaît la taille.
fn unpacked(data: &[u8], size: usize) -> Option<Vec<u8>> {
    const LZMS: u32 = 5;
    type Create = unsafe extern "system" fn(u32, *const c_void, *mut *mut c_void) -> i32;
    type Decompress = unsafe extern "system" fn(*mut c_void, *const u8, usize, *mut u8, usize, *mut usize) -> i32;
    type Close = unsafe extern "system" fn(*mut c_void) -> i32;
    // SAFETY: signatures de compressapi.h ; Windows n'écrit pas au-delà de la taille donnée.
    unsafe {
        let create: Create = std::mem::transmute(system_fn("cabinet.dll", c"CreateDecompressor")?);
        let decompress: Decompress = std::mem::transmute(system_fn("cabinet.dll", c"Decompress")?);
        let close: Close = std::mem::transmute(system_fn("cabinet.dll", c"CloseDecompressor")?);
        let mut h = null_mut();
        if create(LZMS, null(), &mut h) == 0 {
            return None;
        }
        let (mut out, mut written) = (vec![0u8; size], 0);
        let ok = decompress(h, data.as_ptr(), data.len(), out.as_mut_ptr(), size, &mut written);
        close(h);
        (ok != 0 && written == size).then_some(out)
    }
}

/// Remplace le .exe en cours puis relance la nouvelle version.
fn install(exe: &[u8], reopen: bool) -> Result<(), String> {
    let current = exe_path().ok_or("dossier introuvable")?;
    let new = current.with_extension("new.exe");
    let old = current.with_extension("old.exe");
    std::fs::write(&new, exe).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(&old);
    // Windows permet de renommer un programme en cours d'exécution.
    if let Err(e) = std::fs::rename(&current, &old) {
        let _ = std::fs::remove_file(&new);
        return Err(e.to_string());
    }
    if let Err(e) = std::fs::rename(&new, &current) {
        let _ = std::fs::rename(&old, &current);
        return Err(e.to_string());
    }
    if let Err(e) = relaunch(&current, reopen) {
        let _ = std::fs::rename(&current, &new);
        let _ = std::fs::rename(&old, &current);
        return Err(e);
    }
    // La nouvelle version attend que le port se libère.
    tray::quit();
}

/// `reopen` : la fenêtre était ouverte pour la mise à jour, la nouvelle version la rouvre.
fn relaunch(exe: &Path, reopen: bool) -> Result<(), String> {
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--updated");
    if reopen {
        cmd.arg("--show");
    }
    cmd.spawn().map(|_| ()).map_err(|e| e.to_string())
}

/// Compare deux numéros « 1.2.3 ».
fn newer(candidate: &str, current: &str) -> bool {
    let parse = |v: &str| v.split('.').map(|p| p.parse::<u64>().ok()).collect::<Option<Vec<u64>>>();
    match (parse(candidate), parse(current)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

/// Un fichier publié : nom, taille et empreinte, tous signés.
struct File {
    name: String,
    size: usize,
    sha256: String,
}

impl File {
    fn from(name: &Value, size: &Value, sha256: &Value, end: &str) -> Option<File> {
        let sha256 = sha256.as_str()?.to_ascii_lowercase();
        let name = name.as_str()?.to_string();
        let valid_name = name.ends_with(end) && name.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c));
        if sha256.len() != 64 || !sha256.bytes().all(|c| c.is_ascii_hexdigit()) || !valid_name {
            return None;
        }
        Some(File { name, size: usize::try_from(size.as_u64()?).ok().filter(|s| *s <= MAX_EXE)?, sha256 })
    }

    fn matches(&self, bytes: &[u8]) -> bool {
        bytes.len() == self.size && sha256(bytes).is_some_and(|h| hex(&h) == self.sha256)
    }
}

struct Manifest {
    version: String,
    exe: File,
    /// Le même programme compressé (absent des anciennes versions).
    packed: Option<File>,
    /// Ce qui change depuis la version qui tourne ici.
    patch: Option<File>,
}

/// Vérifie la signature et renvoie le contenu signé. `None` si quoi que ce soit cloche.
fn verify_manifest(manifest: &Value, modulus: &[u8]) -> Option<Manifest> {
    let payload_b64 = manifest["payload"].as_str()?;
    let signature = b64url_decode(manifest["signature"].as_str()?)?;
    let signed = [CONTEXT, payload_b64.as_bytes()].concat();
    if !rsa_verify(modulus, &signed, &signature) {
        return None;
    }
    let p: Value = serde_json::from_slice(&b64url_decode(payload_b64)?).ok()?;
    let light = |f: &Value, end| File::from(&f["name"], &f["size"], &f["sha256"], end);
    Some(Manifest {
        version: p["version"].as_str()?.to_string(),
        exe: File::from(&p["asset_name"], &p["asset_size"], &p["sha256"], ".exe")?,
        packed: light(&p["packed"], ".lzms"),
        patch: light(&p["patches"][VERSION], ".delta"),
    })
}

fn modulus(hex: &str) -> Option<Vec<u8>> {
    (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok()).collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn b64url_decode(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        } as u32)
    };
    let bytes: Vec<u8> = s.bytes().filter(|&c| c != b'=').collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        if chunk.len() == 1 {
            return None;
        }
        let mut n = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            n |= val(c)? << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Some(out)
}

fn sha256(data: &[u8]) -> Option<[u8; 32]> {
    use windows_sys::Win32::Security::Cryptography::*;
    let mut out = [0u8; 32];
    // SAFETY: pseudo-poignée SHA-256 de Windows ; tampons de la bonne taille.
    let status =
        unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, null(), 0, data.as_ptr(), data.len() as u32, out.as_mut_ptr(), 32) };
    (status == 0).then_some(out)
}

/// Signature RSA PKCS#1 v1.5 / SHA-256, vérifiée par Windows.
fn rsa_verify(modulus: &[u8], message: &[u8], signature: &[u8]) -> bool {
    use windows_sys::Win32::Security::Cryptography::*;
    let Some(hash) = sha256(message) else { return false };
    let exponent = [1u8, 0, 1];
    let mut blob = Vec::with_capacity(24 + exponent.len() + modulus.len());
    for field in [
        BCRYPT_RSAPUBLIC_MAGIC,
        (modulus.len() * 8) as u32,
        exponent.len() as u32,
        modulus.len() as u32,
        0,
        0,
    ] {
        blob.extend_from_slice(&field.to_le_bytes());
    }
    blob.extend_from_slice(&exponent);
    blob.extend_from_slice(modulus);
    // SAFETY: poignées ouvertes puis fermées ici ; tampons valides pendant les appels.
    unsafe {
        let mut alg = null_mut();
        if BCryptOpenAlgorithmProvider(&mut alg, BCRYPT_RSA_ALGORITHM, null(), 0) != 0 {
            return false;
        }
        let mut key = null_mut();
        let mut ok =
            BCryptImportKeyPair(alg, null_mut(), BCRYPT_RSAPUBLIC_BLOB, &mut key, blob.as_ptr(), blob.len() as u32, 0)
                == 0;
        if ok {
            let padding = BCRYPT_PKCS1_PADDING_INFO { pszAlgId: BCRYPT_SHA256_ALGORITHM };
            ok = BCryptVerifySignature(
                key,
                &padding as *const BCRYPT_PKCS1_PADDING_INFO as *const c_void,
                hash.as_ptr(),
                hash.len() as u32,
                signature.as_ptr(),
                signature.len() as u32,
                BCRYPT_PAD_PKCS1,
            ) == 0;
            BCryptDestroyKey(key);
        }
        BCryptCloseAlgorithmProvider(alg, 0);
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Clé de test jetable (pas la vraie clé) et manifeste signé avec elle par openssl.
    const TEST_MODULUS: &str = "AA9914C72F380014AF3480214AF2265231B4CED159E213AF107A2CF7168E1CF14E34531A2655663F0144100EE2129C80BD24DC062BF95C73A2DF87368FFFDA2CE5CC36D523C603AF7E0D91E941FA487A7EF5FB6D2B1EBBC7316533A7999684548EF57FFDD07ADC2236C0C82B15EBCB2EE2DC6C417377232CBB93A9D5C052F153327F9E807591C2B8AB90A10C848BDB141591B8515D039494C2B5A9523A696F90004AE30B6E1C11A1402A8BA6033152980385F8C70BAF9E2DB0081049EC6EF61701BF6836738B687F4FD4AE7B3AD37BD9A95247289C9E2E33CBBECAD0653D1DCC4DD0479CB11C320C0C3C9F86C20BCF49C7A93B3D619C759DB278137326323319";
    const PAYLOAD: &str = "eyJ2ZXJzaW9uIjogIjEuMC4xIiwgImFzc2V0X25hbWUiOiAiYWZrLXBpY2suZXhlIiwgImFzc2V0X3NpemUiOiAzLCAic2hhMjU2IjogImJhNzgxNmJmOGYwMWNmZWE0MTQxNDBkZTVkYWUyMjIzYjAwMzYxYTM5NjE3N2E5Y2I0MTBmZjYxZjIwMDE1YWQifQ";
    const SIG: &str = "fjEpvZMoKj0luas55mzdPrxe4FOSmrvfQ8rW7WtT115oWTxmSFqCE_Q0ZCcJMPs8R2-a4lEJq1iDlbLw5aUBKGRzo6th9b_8sKJOafeOWqJhrYx6_rfexYcBQIyaSaB08---iqTNhCIYihdghtrAbecS6R-oK0E9niHgNoz5OCYedOWj81JGHkKzti_HSZ-hBTTfeffunD4uaajbnq1zuOgq-6xqCq43nEX9tn795cTIPpni67pQymPdf_rzs0GDfbsO55BDmRmju8IMy_ByP7YnOBpltyLX14ZA3y4VrOrwmPX-o1Qrp-GACe-W9moE4TAwmSiYJdRs9R-VxmQUUA";

    #[test]
    fn manifeste_signe_accepte() {
        let m = verify_manifest(&json!({"payload": PAYLOAD, "signature": SIG}), &modulus(TEST_MODULUS).unwrap()).unwrap();
        assert_eq!((m.version.as_str(), m.exe.name.as_str(), m.exe.size), ("1.0.1", "afk-pick.exe", 3));
        // Fiche d'avant les fichiers légers : on prend le programme entier.
        assert!(m.packed.is_none() && m.patch.is_none());
        // SHA-256 de « abc », calculé par Windows.
        assert!(m.exe.matches(b"abc") && !m.exe.matches(b"abd"));
    }

    #[test]
    fn manifeste_modifie_refuse() {
        let key = modulus(TEST_MODULUS).unwrap();
        let mut forged = PAYLOAD.to_string();
        forged.replace_range(10..11, "A");
        assert!(verify_manifest(&json!({"payload": forged, "signature": SIG}), &key).is_none());
        // La vraie clé de mise à jour ne valide pas une signature faite avec une autre clé.
        let real = modulus(UPDATE_MODULUS_HEX).unwrap();
        assert!(verify_manifest(&json!({"payload": PAYLOAD, "signature": SIG}), &real).is_none());
        assert!(verify_manifest(&json!({"payload": PAYLOAD}), &key).is_none());
    }

    /// Fichiers fabriqués par les mêmes fonctions de Windows que tools/release.py.
    #[test]
    fn mise_a_jour_legere_reconstruit_le_meme_fichier() {
        let old = "AFK Pick accepte la file et choisit ton champion tout seul. ".repeat(8);
        let new = old.replace("champion", "perso") + "fin";
        let delta = modulus("5041333030510c0d2192dd01182370394200011fb1038109bda64c1b7f9100271faa31").unwrap();
        let packed = modulus("0a51e5c01800d505cb01000000000000cb01000000000000460000004200b97ec473c0dd0000006e153d991080b8b0d595cd55de7556f6db9c5c191c88db1b5d953697f6863606425756d56c696620616c2065747065636361206b636950204b4641").unwrap();
        assert_eq!(patched(old.as_bytes(), &delta).unwrap(), new.as_bytes());
        assert_eq!(unpacked(&packed, new.len()).unwrap(), new.as_bytes());
        // Abîmé, ou fait pour un autre programme : refusé, on passe au fichier suivant.
        assert_ne!(patched(b"autre", &delta).as_deref(), Some(new.as_bytes()));
        assert!(patched(old.as_bytes(), b"n'importe quoi").is_none());
        assert!(unpacked(&packed, new.len() - 1).is_none());
        assert!(unpacked(b"n'importe quoi", 10).is_none());
    }

    #[test]
    fn numero_de_version_dans_la_redirection() {
        let to = "https://github.com/Frybex/afk-pick/releases/download/v1.0.24/afk-pick-manifest.json";
        assert_eq!(version_in(to).as_deref(), Some("1.0.24"));
        assert_eq!(version_in("https://github.com/login"), None);
    }

    #[test]
    fn comparaison_des_versions() {
        assert!(newer("1.0.1", "1.0.0"));
        assert!(newer("1.10.0", "1.9.9"));
        assert!(!newer("1.0.0", "1.0.0"));
        assert!(!newer("0.9.9", "1.0.0"));
        assert!(!newer("1.0.x", "1.0.0"));
    }

    #[test]
    fn base64url() {
        assert_eq!(b64url_decode("cmlvdDphYmM").unwrap(), b"riot:abc");
        assert_eq!(b64url_decode("cmlvdDphYg==").unwrap(), b"riot:ab");
        assert!(b64url_decode("c").is_none());
        assert!(b64url_decode("c$==").is_none());
    }
}
