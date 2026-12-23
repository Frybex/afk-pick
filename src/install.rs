//! Premier lancement : on demande où installer AFK Pick et s'il faut des raccourcis.
//! Il se copie dans ce dossier et c'est cette copie qui tourne ensuite. Relancer le fichier
//! téléchargé ouvre simplement la copie installée.

use std::path::{Path, PathBuf};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, IPersistFile,
};
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Programs, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog,
    IShellItem, IShellLinkW, KF_FLAG_DEFAULT, SHCreateItemFromParsingName, SHGetKnownFolderPath, SIGDN_FILESYSPATH,
    ShellLink,
};
use windows::core::{GUID, HSTRING, Interface, PWSTR};

const EXE: &str = "afk-pick.exe";
const NAME: &str = "AFK Pick";

#[derive(Debug, PartialEq)]
pub enum Start {
    /// C'est la copie installée : on tourne normalement.
    Run,
    /// Pas encore installé : on montre l'écran d'installation.
    Setup,
    /// Installé ailleurs : on lance cette copie-là.
    Open(PathBuf),
}

/// Que faire de ce lancement ?
pub fn start(args: &[String]) -> Start {
    // Relancé par une mise à jour ou par l'installation, ou copie de test : on tourne sur place.
    if args.iter().any(|a| matches!(a.as_str(), "--updated" | "--installed" | "--here")) {
        return Start::Run;
    }
    let Ok(cur) = std::env::current_exe() else { return Start::Run };
    let installed = marker().and_then(|m| std::fs::read_to_string(m).ok()).map(|s| PathBuf::from(s.trim()));
    let default = default_dir().map(|d| d.join(EXE));
    let (start, remember) = decide(&cur, installed.as_deref(), default.as_deref(), Path::exists);
    if remember {
        let _ = remember_exe(&cur);
    }
    start
}

/// `remember` : on tourne déjà depuis le dossier proposé par défaut, on le note comme installé.
fn decide(
    cur: &Path,
    installed: Option<&Path>,
    default: Option<&Path>,
    exists: impl Fn(&Path) -> bool,
) -> (Start, bool) {
    if installed.is_some_and(|p| same(p, cur)) {
        return (Start::Run, false);
    }
    if default.is_some_and(|d| same(d, cur)) {
        return (Start::Run, true);
    }
    match installed {
        Some(p) if exists(p) => (Start::Open(p.to_path_buf()), false),
        _ => (Start::Setup, false),
    }
}

/// Dossier proposé : %LOCALAPPDATA%\Programs\AFK Pick (comme Discord ou VS Code, sans droits administrateur).
pub fn default_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("Programs").join(NAME))
}

/// Le dossier choisi reçoit un sous-dossier « AFK Pick », sauf s'il s'appelle déjà comme ça.
pub fn target_dir(chosen: &Path) -> PathBuf {
    let named = chosen.file_name().is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(NAME));
    if named { chosen.to_path_buf() } else { chosen.join(NAME) }
}

/// Copie AFK Pick dans `dir`, pose les raccourcis demandés et retient l'emplacement.
/// Renvoie le chemin du programme installé.
pub fn install(dir: &Path, start_menu: bool, desktop: bool) -> Result<PathBuf, String> {
    let cur = std::env::current_exe().map_err(|e| e.to_string())?;
    let target = dir.join(EXE);
    std::fs::create_dir_all(dir).map_err(|_| "Impossible de créer ce dossier, choisis-en un autre")?;
    if !same(&cur, &target) {
        std::fs::copy(&cur, &target).map_err(|_| "Impossible d'écrire dans ce dossier, choisis-en un autre")?;
    }
    for (want, folder) in [(start_menu, FOLDERID_Programs), (desktop, FOLDERID_Desktop)] {
        if want && let Some(f) = known_folder(&folder) {
            shortcut(&f.join(format!("{NAME}.lnk")), &target).map_err(|_| "Raccourci impossible à créer")?;
        }
    }
    remember_exe(&target).map_err(|e| e.to_string())?;
    Ok(target)
}

/// Fenêtre Windows « choisir un dossier », ouverte sur `start` (ou son parent le plus proche qui existe).
/// À appeler depuis le fil de la fenêtre. `None` : annulé.
pub fn pick_folder(owner: Option<windows::Win32::Foundation::HWND>, start: &Path) -> Option<PathBuf> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let d: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        d.SetOptions(d.GetOptions().ok()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM).ok()?;
        let _ = d.SetTitle(&HSTRING::from("Où installer AFK Pick ?"));
        if let Some(open) = start.ancestors().find(|p| p.is_dir())
            && let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(open), None)
        {
            let _ = d.SetFolder(&item);
        }
        d.Show(owner).ok()?;
        let p = d.GetResult().ok()?.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        take_pwstr(p).map(PathBuf::from)
    }
}

fn shortcut(lnk: &Path, exe: &Path) -> windows::core::Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(exe))?;
        if let Some(dir) = exe.parent() {
            link.SetWorkingDirectory(&HSTRING::from(dir))?;
        }
        link.SetIconLocation(&HSTRING::from(exe), 0)?;
        link.cast::<IPersistFile>()?.Save(&HSTRING::from(lnk), true)
    }
}

pub fn known_folder(id: &GUID) -> Option<PathBuf> {
    unsafe { take_pwstr(SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?).map(PathBuf::from) }
}

/// Lit une chaîne rendue par Windows, puis la libère.
unsafe fn take_pwstr(p: PWSTR) -> Option<String> {
    unsafe {
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

/// %APPDATA%\AFK Pick\install.txt : chemin du programme installé.
fn marker() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|d| PathBuf::from(d).join(NAME).join("install.txt"))
}

fn remember_exe(exe: &Path) -> std::io::Result<()> {
    let m = marker().ok_or(std::io::ErrorKind::NotFound)?;
    if let Some(d) = m.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(m, exe.to_string_lossy().as_bytes())
}

/// Même fichier ? (Windows ne tient pas compte des majuscules.)
fn same(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        let p = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let s = p.to_string_lossy().to_lowercase();
        s.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(s)
    };
    norm(a) == norm(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn premier_lancement_et_relances() {
        let dl = Path::new(r"C:\Users\x\Downloads\afk-pick.exe");
        let def = Path::new(r"C:\Users\x\AppData\Local\Programs\AFK Pick\afk-pick.exe");
        let other = Path::new(r"D:\Jeux\AFK Pick\afk-pick.exe");
        let yes = |_: &Path| true;
        let no = |_: &Path| false;
        // Rien d'installé : on demande.
        assert_eq!(decide(dl, None, Some(def), yes), (Start::Setup, false));
        // Le fichier téléchargé, relancé après l'installation : il ouvre la copie installée.
        assert_eq!(decide(dl, Some(other), Some(def), yes), (Start::Open(other.into()), false));
        // La copie installée elle-même (majuscules différentes) : elle tourne.
        let upper = PathBuf::from(other.to_string_lossy().to_uppercase());
        assert_eq!(decide(&upper, Some(other), Some(def), yes), (Start::Run, false));
        // La copie installée a été supprimée : on redemande.
        assert_eq!(decide(dl, Some(other), Some(def), no), (Start::Setup, false));
        // Déjà dans le dossier par défaut (installé avant cet écran) : on tourne et on le retient.
        assert_eq!(decide(def, None, Some(def), yes), (Start::Run, true));
    }

    #[test]
    fn sous_dossier_afk_pick() {
        assert_eq!(target_dir(Path::new(r"D:\Jeux")), Path::new(r"D:\Jeux\AFK Pick"));
        assert_eq!(target_dir(Path::new(r"D:\Jeux\afk pick")), Path::new(r"D:\Jeux\afk pick"));
    }

    #[test]
    fn raccourci() {
        let dir = std::env::temp_dir().join(format!("afk-pick-lnk-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let lnk = dir.join("AFK Pick.lnk");
        shortcut(&lnk, &std::env::current_exe().unwrap()).unwrap();
        assert!(lnk.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
