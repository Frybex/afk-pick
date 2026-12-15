//! AFK Pick : accepte la file et choisit ton champion tout seul dans League of Legends.
//! Réglages sur http://127.0.0.1:8777, icône à côté de l'horloge.

#![windows_subsystem = "windows"]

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
const URL: &str = "http://127.0.0.1:8777";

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
                // Déjà lancé : on montre simplement la page (jamais après une mise à jour,
                // qui peut arriver en pleine partie).
                if !has("--updated") {
                    tray::open(URL);
                }
                return;
            }
        }
    };

    let dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
        .unwrap_or_else(|| ".".into());
    let shared = Arc::new(state::Shared::new(dir.join("config.json")));
    let lcu = Arc::new(lcu::Lcu::new());

    if has("--updated") {
        shared.log(format!("Mis à jour en version {}", update::VERSION));
    }
    update::cleanup();
    update::spawn(shared.clone());
    server::spawn(server, shared.clone(), lcu.clone());
    {
        let (shared, lcu) = (shared.clone(), lcu.clone());
        std::thread::spawn(move || bot::run(&lcu, &shared));
    }
    if !has("--no-browser") && !has("--updated") {
        tray::open(URL);
    }
    tray::run(URL);
}
