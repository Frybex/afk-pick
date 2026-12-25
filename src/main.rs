//! AFK Pick : accepte la file et choisit ton champion tout seul dans League of Legends.
//! Une fenêtre pour les réglages (page servie sur http://127.0.0.1:8777), icône à côté de l'horloge.

#![windows_subsystem = "windows"]

mod alert;
mod app;
mod autostart;
mod bot;
mod chat;
mod hide;
mod history;
mod honor;
mod http;
mod images;
mod install;
mod journal;
mod lcu;
mod live;
mod mem;
mod riot;
mod server;
mod slim;
mod social;
mod state;
mod tray;
mod update;
mod watch;
mod wire;
#[cfg(all(test, local_bench))]
#[path = "../bench/bench.rs"]
mod bench;

use std::sync::Arc;
use std::time::{Duration, Instant};

const PORT: u16 = 8777;
pub const URL: &str = "http://127.0.0.1:8777";

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let has = |flag: &str| args.iter().any(|a| a == flag);

    if has(watch::ARG) {
        return watch::wait(&args);
    }

    // Déjà installé ailleurs (on a relancé le fichier téléchargé) : on ouvre la copie installée.
    let start = install::start(&args);
    if let install::Start::Open(exe) = &start
        && std::process::Command::new(exe).spawn().is_ok()
    {
        return;
    }

    // Après une mise à jour ou l'installation, l'ancienne copie libère le port juste après nous avoir lancés.
    let patience = if has("--updated") || has("--installed") { Duration::from_secs(15) } else { Duration::ZERO };
    let t0 = Instant::now();
    let server = loop {
        match std::net::TcpListener::bind(("127.0.0.1", PORT)) {
            Ok(s) => break Arc::new(s),
            Err(_) if t0.elapsed() < patience => std::thread::sleep(Duration::from_millis(25)),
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

    if start == install::Start::Setup {
        server::spawn_setup(server);
        app::run_setup();
    }

    let dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
        .unwrap_or_else(|| ".".into());
    let config = config_path(&dir);
    journal::start(config.parent().unwrap_or(&dir));
    let shared = Arc::new(state::Shared::new(config));
    let lcu = Arc::new(lcu::Lcu::new());
    // Serveur HTTP lancé tout de suite : la fenêtre charge la page sans attendre le registre ni le disque.
    server::spawn(server, shared.clone(), lcu.clone());
    // Mode EcoQoS Windows : le processus en arrière-plan utilise les cœurs basse consommation.
    mem::enable_eco_qos();
    alert::init(shared.clone(), lcu.clone());
    app::resize(shared.config().0.window);

    if has("--updated") {
        shared.log(format!("Mis à jour en version {}", update::VERSION));
    }
    if has("--installed") {
        shared.log("Installé : tape « AFK Pick » dans Windows pour le rouvrir");
    }
    // Copie de test (--here) : on ne touche pas au démarrage de Windows de la vraie copie.
    let here = has("--here");
    let guard = (!here).then(watch::start);
    if !here {
        let wl = shared.config().0.with_league;
        let _ = std::thread::Builder::new().stack_size(128 * 1024).spawn(move || {
            autostart::refresh(wl);
            update::cleanup();
        });
    } else {
        update::cleanup();
    }
    // « Ouvrir League quand AFK Pick se lance » (pas après une mise à jour ou l'installation).
    if shared.config().0.launch_league && !has("--updated") && !has("--installed") && !lcu::league_running() {
        match riot::launch_league() {
            Ok(()) => shared.log("Lancement de League"),
            Err(e) => shared.log(e),
        }
    }
    update::spawn(shared.clone());
    {
        let shared = shared.clone();
        let _ = std::thread::Builder::new().stack_size(256 * 1024).spawn(move || bot::preload_names(&shared));
    }
    {
        let (shared, lcu) = (shared.clone(), lcu.clone());
        let _ = std::thread::Builder::new().stack_size(512 * 1024).spawn(move || bot::run(&lcu, &shared, guard));
    }
    history::spawn(shared.clone(), lcu.clone());
    app::run(has("--show") || (!has("--no-browser") && !has("--updated")), Some((shared, lcu)));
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

/// Demande à l'AFK Pick déjà lancé d'ouvrir sa fenêtre.
fn ask_running_to_show() -> bool {
    use std::io::{Read, Write};
    let Ok(mut s) = std::net::TcpStream::connect(("127.0.0.1", PORT)) else { return false };
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    let sent = s.write_all(b"POST /api/show HTTP/1.0\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\n\r\n").is_ok();
    let mut reply = [0u8; 16];
    sent && s.read(&mut reply).is_ok_and(|n| reply[..n].starts_with(b"HTTP/1.") && reply[..n].windows(3).any(|w| w == b"200" || w == b"204"))
}

