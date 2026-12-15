//! AFK Pick : accepte la file et choisit ton champion tout seul dans League of Legends.
//! Une fenêtre pour les réglages (page servie sur http://127.0.0.1:8777), icône à côté de l'horloge.

#![windows_subsystem = "windows"]

mod app;
mod bot;
mod http;
mod lcu;
mod server;
mod state;
mod tray;
mod update;

use std::sync::Arc;
use std::time::{Duration, Instant};

const PORT: u16 = 8777;
pub const URL: &str = "http://127.0.0.1:8777";

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let has = |flag: &str| args.iter().any(|a| a == flag);

    // Après une mise à jour, l'ancienne version libère le port juste après nous avoir lancés.
    let patience = if has("--updated") { Duration::from_secs(15) } else { Duration::ZERO };
    let start = Instant::now();
    let server = loop {
        match tiny_http::Server::http(("127.0.0.1", PORT)) {
            Ok(s) => break Arc::new(s),
            Err(_) if start.elapsed() < patience => std::thread::sleep(Duration::from_millis(250)),
            Err(_) => {
                // Déjà lancé : on lui demande d'ouvrir sa fenêtre (jamais après une mise à jour,
                // qui peut arriver en pleine partie).
                if !has("--updated") && !ask_running_to_show() {
                    tray::open_browser(URL);
                }
                return;
            }
        }
    };

    let dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
        .unwrap_or_else(|| ".".into());
    let shared = Arc::new(state::Shared::new(config_path(&dir)));
    let lcu = Arc::new(lcu::Lcu::new());

    if has("--updated") {
        shared.log(format!("Mis à jour en version {}", update::VERSION));
    }
    update::cleanup();
    update::spawn(shared.clone());
    server::spawn(server, shared.clone(), lcu.clone());
    {
        let shared = shared.clone();
        std::thread::spawn(move || bot::preload_names(&shared));
    }
    {
        let (shared, lcu) = (shared.clone(), lcu.clone());
        std::thread::spawn(move || bot::run(&lcu, &shared));
    }
    if let Ok(exe) = std::env::current_exe() {
        std::thread::spawn(move || start_menu(&exe));
    }
    std::thread::spawn(tray::run);
    app::run(has("--show") || (!has("--no-browser") && !has("--updated")));
}

/// Réglages dans %APPDATA%\AFK Pick, pas à côté du .exe (souvent posé sur le bureau).
/// Un config.json laissé à côté du .exe par une ancienne version y est déplacé.
fn config_path(exe_dir: &std::path::Path) -> std::path::PathBuf {
    let beside = exe_dir.join("config.json");
    let Some(appdata) = std::env::var_os("APPDATA") else { return beside };
    let dir = std::path::PathBuf::from(appdata).join("AFK Pick");
    if std::fs::create_dir_all(&dir).is_err() {
        return beside;
    }
    let path = dir.join("config.json");
    if !path.exists() && beside.exists() && std::fs::copy(&beside, &path).is_ok() {
        let _ = std::fs::remove_file(&beside);
    }
    let _ = std::fs::remove_file(exe_dir.join("config.json.tmp"));
    path
}

/// Raccourci « AFK Pick » dans le menu Démarrer, pour le retrouver avec la recherche Windows.
/// On le crée s'il manque, ou si la copie vers laquelle il pointait a disparu (déplacée,
/// supprimée). Sinon on n'y touche pas : une autre copie lancée ne le détourne pas.
fn start_menu(exe: &std::path::Path) {
    let Some(appdata) = std::env::var_os("APPDATA").map(std::path::PathBuf::from) else { return };
    let lnk = appdata.join(r"Microsoft\Windows\Start Menu\Programs\AFK Pick.lnk");
    let marker = appdata.join("AFK Pick").join("shortcut.txt");
    let _ = ensure_shortcut(&lnk, &marker, exe);
}

/// Crée `lnk` vers `exe` si besoin (voir `start_menu`). `marker` retient la cible posée.
fn ensure_shortcut(lnk: &std::path::Path, marker: &std::path::Path, exe: &std::path::Path) -> Result<bool, String> {
    let stale = std::fs::read_to_string(marker).is_ok_and(|t| !std::path::Path::new(t.trim()).exists());
    if lnk.exists() && !stale {
        return Ok(false);
    }
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let dir = exe.parent().unwrap_or(exe);
    // Les chemins passent par l'environnement : aucun souci de guillemets ou d'accents.
    let ok = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command"])
        .arg(
            "$s=(New-Object -ComObject WScript.Shell).CreateShortcut($env:AFK_LNK);\
             $s.TargetPath=$env:AFK_EXE;$s.WorkingDirectory=$env:AFK_DIR;\
             $s.IconLocation=$env:AFK_EXE+',0';$s.Save()",
        )
        .env("AFK_LNK", lnk)
        .env("AFK_EXE", exe)
        .env("AFK_DIR", dir)
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map_err(|e| e.to_string())?
        .success();
    if !ok || !lnk.exists() {
        return Err("raccourci non créé".into());
    }
    if let Some(d) = marker.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    std::fs::write(marker, exe.to_string_lossy().as_bytes()).map_err(|e| e.to_string())?;
    Ok(true)
}

/// Demande à l'AFK Pick déjà lancé d'ouvrir sa fenêtre.
fn ask_running_to_show() -> bool {
    use std::io::{Read, Write};
    let Ok(mut s) = std::net::TcpStream::connect(("127.0.0.1", PORT)) else { return false };
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    let sent = s.write_all(b"POST /api/show HTTP/1.0\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\n\r\n").is_ok();
    let mut reply = [0u8; 12];
    sent && s.read(&mut reply).is_ok_and(|n| reply[..n].starts_with(b"HTTP/1.") && reply[..n].ends_with(b"200"))
}

#[cfg(test)]
mod tests {
    use super::ensure_shortcut;

    #[test]
    fn raccourci_menu_demarrer() {
        let dir = std::env::temp_dir().join(format!("afk-pick-lnk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (lnk, marker) = (dir.join("AFK Pick.lnk"), dir.join("shortcut.txt"));
        let exe = std::env::current_exe().unwrap();
        // Absent : créé.
        assert_eq!(ensure_shortcut(&lnk, &marker, &exe), Ok(true));
        assert!(lnk.exists());
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), exe.to_string_lossy());
        // Présent et sa cible existe : une autre copie n'y touche pas.
        assert_eq!(ensure_shortcut(&lnk, &marker, &dir.join("autre.exe")), Ok(false));
        // La copie visée a disparu : on le refait vers celle qu'on lance.
        std::fs::write(&marker, dir.join("partie.exe").to_string_lossy().as_bytes()).unwrap();
        assert_eq!(ensure_shortcut(&lnk, &marker, &exe), Ok(true));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
