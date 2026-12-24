//! La fenêtre d'AFK Pick : sans barre Windows, la barre du haut est dessinée par la page.
//! La fenêtre n'existe que quand elle est ouverte : fermée, elle ne coûte plus rien. Réduite (pendant
//! une partie par exemple), elle garde sa place dans la barre des tâches mais la page est fermée, et
//! rouverte sur le même onglet quand elle revient.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tao::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget};
use tao::platform::windows::{IconExtWindows, WindowBuilderExtWindows};
use tao::window::{Icon, Window, WindowBuilder};
use wry::{WebContext, WebView, WebViewBuilder, WebViewBuilderExtWindows};

/// Réglages de WebView2 : la page est simple, elle se dessine sans la carte graphique (moitié moins de
/// mémoire, et rien de pris au jeu), avec moins de processus et sans les services de Microsoft Edge
/// qui vont sur internet. La première ligne vient de `wry`.
const LIGHT: &str = "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection,StorageServiceOutOfProcess \
    --enable-features=NetworkServiceInProcess2 --disable-gpu --in-process-gpu --disable-background-networking \
    --disable-component-update --disable-domain-reliability --disable-sync --no-pings --disable-extensions --disable-default-apps";
/// Une version de WebView2 qui n'aimerait pas ces réglages : page pas prête à temps, on la rouvre sans.
const READY_WITHIN: Duration = Duration::from_secs(20);
/// Fenêtre réduite à la main : on garde la page un moment, au cas où elle revient tout de suite.
const KEEP_MINIMIZED: Duration = Duration::from_secs(30);

/// Tailles de la fenêtre au choix (pixels de l'écran). La page est dessinée en 1600 × 900 puis agrandie.
pub const SIZES: [(u32, u32); 5] = [(1024, 576), (1280, 720), (1600, 900), (1920, 1080), (2560, 1440)];

/// La taille choisie (son numéro, 0 : automatique) sur cet écran. Automatique : la plus grande qui ne dépasse
/// pas les trois quarts de la hauteur. Une taille plus grande que l'écran redevient automatique.
fn size_for(choice: u8, (w, h): (u32, u32)) -> (u32, u32) {
    let fits = || SIZES.iter().copied().filter(|s| s.0 <= w && s.1 < h);
    let chosen = (choice as usize).checked_sub(1).and_then(|i| SIZES.get(i)).copied().filter(|c| fits().any(|s| s == *c));
    chosen.or_else(|| fits().rfind(|s| s.1 * 4 <= h * 3)).or_else(|| fits().next()).unwrap_or(SIZES[0])
}

/// Taille choisie dans les réglages.
static SIZE: AtomicU8 = AtomicU8::new(0);

/// Change la taille de la fenêtre (tout de suite si elle est ouverte).
pub fn resize(choice: u8) {
    SIZE.store(choice, Ordering::Relaxed);
    if let Some(p) = PROXY.get() {
        let _ = p.lock().unwrap_or_else(|e| e.into_inner()).send_event(Msg::Size);
    }
}

pub enum Msg {
    Show,
    Size,
    Page(String),
    /// La partie commence (true) ou se termine (false).
    Game(bool),
    /// La partie de ce numéro est finie (0 : numéro inconnu).
    Ended(i64),
    /// Installation : la fenêtre « choisir un dossier », ouverte sur ce dossier.
    PickFolder(PathBuf, std::sync::mpsc::Sender<Option<PathBuf>>),
}

static PROXY: OnceLock<Mutex<EventLoopProxy<Msg>>> = OnceLock::new();
static OPEN: AtomicBool = AtomicBool::new(false);
/// Écran d'installation : petite fenêtre, et la fermer quitte (rien ne tourne encore).
static SETUP: AtomicBool = AtomicBool::new(false);

/// La fenêtre est-elle ouverte en ce moment ?
pub fn is_open() -> bool {
    OPEN.load(Ordering::Relaxed)
}

/// Ouvre la fenêtre (ou la ramène devant si elle est déjà ouverte).
pub fn show() {
    crate::update::check_soon();
    match PROXY.get() {
        Some(p) => {
            let _ = p.lock().unwrap_or_else(|e| e.into_inner()).send_event(Msg::Show);
        }
        None => crate::tray::open_browser(crate::URL),
    }
}

/// Partie lancée : la fenêtre se réduit ; partie finie : elle revient (si c'est nous qui l'avions réduite).
pub fn game(started: bool) {
    if let Some(p) = PROXY.get() {
        let _ = p.lock().unwrap_or_else(|e| e.into_inner()).send_event(Msg::Game(started));
    }
}

/// Partie finie : la fenêtre revient, même fermée, sur l'historique avec cette partie ouverte.
pub fn ended(game: i64) {
    if let Some(p) = PROXY.get() {
        let _ = p.lock().unwrap_or_else(|e| e.into_inner()).send_event(Msg::Ended(game));
    }
}

/// Demande un dossier à l'utilisateur (fenêtre Windows, devant celle d'AFK Pick). `None` : annulé.
pub fn pick_folder(start: PathBuf) -> Option<PathBuf> {
    let (tx, rx) = std::sync::mpsc::channel();
    PROXY.get()?.lock().ok()?.send_event(Msg::PickFolder(start, tx)).ok()?;
    rx.recv().ok().flatten()
}

/// L'écran d'installation, seul. Ne revient jamais.
pub fn run_setup() -> ! {
    SETUP.store(true, Ordering::Relaxed);
    run(true)
}

fn quit_if_setup() {
    if SETUP.load(Ordering::Relaxed) {
        std::process::exit(0);
    }
}

/// Fait tourner la fenêtre sur ce fil. Ne revient jamais.
pub fn run(open_now: bool) -> ! {
    let event_loop = EventLoopBuilder::<Msg>::with_user_event().build();
    let _ = PROXY.set(Mutex::new(event_loop.create_proxy()));
    let context = WebContext::new(data_dir());
    let mut open: Option<Open> = None;
    let mut view = View { context, light: true, tab: String::new() };
    // Fenêtre déplacée : sa place est notée une fois posée.
    let mut moved: Option<Instant> = None;
    // Fenêtre réduite par nous au début de la partie (à rouvrir à la fin).
    let mut hidden_for_game = false;

    event_loop.run(move |event, target, flow| {
        *flow = ControlFlow::Wait;
        match event {
            Event::NewEvents(StartCause::Init) if open_now => show_window(&mut open, target, &mut view),
            Event::UserEvent(Msg::Show) => show_window(&mut open, target, &mut view),
            Event::UserEvent(Msg::Size) => {
                if let Some(o) = &open {
                    fit(&o.window);
                }
            }
            Event::UserEvent(Msg::Game(true)) => {
                if let Some(o) = &open
                    && !o.window.is_minimized()
                {
                    o.window.set_minimized(true);
                    hidden_for_game = true;
                }
            }
            Event::UserEvent(Msg::Game(false)) => {
                if std::mem::take(&mut hidden_for_game)
                    && let Some(o) = &open
                {
                    o.window.set_minimized(false);
                }
            }
            Event::UserEvent(Msg::Ended(game)) => {
                hidden_for_game = false;
                // Page encore là : on la prévient. Sinon elle s'ouvrira directement au bon endroit.
                view.tab = match open.as_ref().and_then(|o| o.web.as_ref()) {
                    Some(web) => {
                        let _ = web.evaluate_script(&format!("gameOver({game})"));
                        "#hist".into()
                    }
                    None => format!("#fin={game}"),
                };
                show_window(&mut open, target, &mut view);
            }
            Event::UserEvent(Msg::PickFolder(start, reply)) => {
                use tao::platform::windows::WindowExtWindows;
                let owner = open.as_ref().map(|o| windows::Win32::Foundation::HWND(o.window.hwnd() as _));
                let _ = reply.send(crate::install::pick_folder(owner, &start));
            }
            Event::UserEvent(Msg::Page(m)) => {
                if let Some(o) = &mut open {
                    let w = &o.window;
                    match m.as_str() {
                        "ready" => o.ready_by = None,
                        "tab-play" | "tab-cs" => view.tab.clear(),
                        "tab-hist" => view.tab = "#hist".into(),
                        "drag" => {
                            let _ = w.drag_window();
                        }
                        "min" => w.set_minimized(true),
                        "close" => {
                            quit_if_setup();
                            open = None;
                        }
                        _ => {}
                    }
                }
            }
            Event::WindowEvent { event: WindowEvent::Moved(_), .. } if !SETUP.load(Ordering::Relaxed) => {
                moved = Some(Instant::now() + Duration::from_millis(400));
            }
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => {
                quit_if_setup();
                open = None;
            }
            // On ne s'arrête jamais par là nous-mêmes : Windows s'éteint, ou la fenêtre a été coupée.
            Event::LoopDestroyed => crate::journal::note("fermé par Windows (boucle de la fenêtre terminée)"),
            _ => {}
        }
        if let Some(o) = &mut open
            && let Some(next) = o.settle(&mut view, hidden_for_game)
        {
            *flow = ControlFlow::WaitUntil(next);
        }
        if let Some(at) = moved {
            if Instant::now() >= at {
                moved = None;
                if let Some(o) = &open {
                    keep_place(&o.window);
                }
            } else {
                *flow = match *flow {
                    ControlFlow::WaitUntil(next) => ControlFlow::WaitUntil(next.min(at)),
                    _ => ControlFlow::WaitUntil(at),
                };
            }
        }
        OPEN.store(open.is_some(), Ordering::Relaxed);
    })
}

/// Ce qu'il faut pour (r)ouvrir la page.
struct View {
    context: WebContext,
    light: bool,
    /// Onglet à remontrer (« #hist », ou rien pour le premier).
    tab: String,
}

/// La fenêtre, et sa page quand elle n'est pas réduite.
struct Open {
    // Ordre voulu : la page se ferme avant la fenêtre.
    web: Option<WebView>,
    window: Window,
    /// La page doit avoir répondu avant ce moment.
    ready_by: Option<Instant>,
    minimized: Option<Instant>,
}

impl Open {
    /// Ferme la page d'une fenêtre réduite, la rouvre quand la fenêtre revient. Renvoie quand repasser.
    fn settle(&mut self, view: &mut View, game: bool) -> Option<Instant> {
        if self.window.is_minimized() {
            let since = *self.minimized.get_or_insert_with(Instant::now);
            self.web.as_ref()?;
            let close_at = if game { since } else { since + KEEP_MINIMIZED };
            if Instant::now() < close_at {
                return Some(close_at);
            }
            (self.web, self.ready_by) = (None, None);
            return None;
        }
        self.minimized = None;
        if self.ready_by.is_some_and(|t| Instant::now() >= t) {
            view.light = false;
            self.web = None;
            // Le temps que l'ancien WebView2 s'arrête : deux réglages différents ne peuvent pas cohabiter.
            std::thread::sleep(Duration::from_secs(1));
        }
        if self.web.is_none() {
            (self.web, self.ready_by) = page(&self.window, view);
        }
        self.ready_by
    }
}

fn show_window(open: &mut Option<Open>, target: &EventLoopWindowTarget<Msg>, view: &mut View) {
    if let Some(o) = open {
        let w = &o.window;
        w.set_minimized(false);
        w.set_visible(true);
        w.set_focus();
        return;
    }
    match build(target, view) {
        Some(o) => *open = Some(o),
        // Pas de WebView2 sur ce PC : on se rabat sur une fenêtre Edge ou le navigateur.
        None => crate::tray::open_browser(crate::URL),
    }
}

fn build(target: &EventLoopWindowTarget<Msg>, view: &mut View) -> Option<Open> {
    let icon = |s: u32| Icon::from_resource(1, Some(PhysicalSize::new(s, s))).ok();
    let setup = SETUP.load(Ordering::Relaxed);
    let window = WindowBuilder::new()
        .with_title("AFK Pick")
        .with_decorations(false)
        .with_undecorated_shadow(true)
        .with_resizable(false)
        .with_inner_size(LogicalSize::new(540.0, 500.0))
        .with_window_icon(icon(32))
        .with_taskbar_icon(icon(256))
        .with_visible(false)
        .with_background_color(BACKGROUND)
        .build(target)
        .ok()?;
    put_back(&window, if setup { None } else { place() });
    if !setup {
        fit(&window);
    }
    let (web, ready_by) = page(&window, view);
    web.as_ref()?;
    window.set_visible(true);
    window.set_focus();
    Some(Open { web, window, ready_by, minimized: None })
}

fn place_file() -> Option<PathBuf> {
    data_dir().map(|d| d.join("place.txt"))
}

/// Le milieu de la fenêtre la dernière fois.
fn place() -> Option<(i32, i32)> {
    parse_place(&std::fs::read_to_string(place_file()?).ok()?)
}

fn parse_place(text: &str) -> Option<(i32, i32)> {
    let (x, y) = text.trim().split_once(' ')?;
    Some((x.parse().ok()?, y.parse().ok()?))
}

fn keep_place(window: &Window) {
    // Réduite, Windows la dit très loin hors de l'écran.
    if window.is_minimized() || !window.is_visible() {
        return;
    }
    let (Ok(at), size, Some(file)) = (window.outer_position(), window.outer_size(), place_file()) else { return };
    let _ = std::fs::write(file, format!("{} {}", at.x + size.width as i32 / 2, at.y + size.height as i32 / 2));
}

/// Pose la fenêtre là où elle était, ou au milieu de l'écran principal (première fois, écran débranché).
fn put_back(window: &Window, last: Option<(i32, i32)>) {
    let screens: Vec<_> = window.available_monitors().map(|m| (m.position(), m.size())).collect();
    let on_a_screen = |&(x, y): &(i32, i32)| {
        screens.iter().any(|(at, s)| (at.x..at.x + s.width as i32).contains(&x) && (at.y..at.y + s.height as i32).contains(&y))
    };
    let middle = || {
        let m = window.primary_monitor().or_else(|| window.current_monitor())?;
        Some((m.position().x + m.size().width as i32 / 2, m.position().y + m.size().height as i32 / 2))
    };
    let Some((x, y)) = last.filter(on_a_screen).or_else(middle) else { return };
    let size = window.outer_size();
    window.set_outer_position(PhysicalPosition::new(x - size.width as i32 / 2, y - size.height as i32 / 2));
}

/// Met la fenêtre à la taille choisie, au même centre, sans sortir de l'écran.
fn fit(window: &Window) {
    let Some(screen) = window.current_monitor().or_else(|| window.primary_monitor()) else { return };
    let (area, at) = (screen.size(), screen.position());
    let (w, h) = size_for(SIZE.load(Ordering::Relaxed), (area.width, area.height));
    let inner = window.inner_size();
    if (inner.width, inner.height) == (w, h) {
        return;
    }
    let old = window.outer_size();
    let pos = window.outer_position().unwrap_or(at);
    let place = |p: i32, was: u32, now: u32, start: i32, room: u32| {
        (p + (was as i32 - now as i32) / 2).clamp(start, start + (room as i32 - now as i32).max(0))
    };
    window.set_inner_size(PhysicalSize::new(w, h));
    // Avec ses bords invisibles : sinon elle glisserait un peu à chaque ouverture.
    let new = window.outer_size();
    window.set_outer_position(PhysicalPosition::new(
        place(pos.x, old.width, new.width, at.x, area.width),
        place(pos.y, old.height, new.height, at.y, area.height),
    ));
}

const BACKGROUND: (u8, u8, u8, u8) = (16, 14, 16, 255);

/// Ouvre la page dans la fenêtre, et dit quand elle doit être prête (avec les réglages légers).
fn page(window: &Window, view: &mut View) -> (Option<WebView>, Option<Instant>) {
    let url = format!("{}/?app=1{}", crate::URL, view.tab);
    let mut open = |light: bool| {
        let proxy = PROXY.get()?.lock().ok()?.clone();
        let mut b = WebViewBuilder::new_with_web_context(&mut view.context)
            .with_url(&url)
            .with_background_color(BACKGROUND)
            .with_ipc_handler(move |req| {
                let _ = proxy.send_event(Msg::Page(req.body().clone()));
            });
        if light {
            b = b.with_additional_browser_args(LIGHT);
        }
        b.build(window).ok()
    };
    if view.light {
        if let Some(web) = open(true) {
            return (Some(web), Some(Instant::now() + READY_WITHIN));
        }
        view.light = false;
    }
    (open(false), None)
}

/// Dossier des données de la fenêtre (cache…), hors du dossier où l'on a posé le .exe.
fn data_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("AFK Pick"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn place_de_la_fenetre() {
        assert_eq!(parse_place("3980 -120\n"), Some((3980, -120)));
        assert_eq!((parse_place(""), parse_place("12"), parse_place("a b")), (None, None, None));
    }

    #[test]
    fn taille_de_la_fenetre() {
        assert_eq!(size_for(0, (1920, 1080)), (1280, 720));
        assert_eq!(size_for(0, (2560, 1440)), (1920, 1080));
        assert_eq!(size_for(0, (3440, 1440)), (1920, 1080));
        assert_eq!(size_for(0, (1366, 768)), (1024, 576));
        assert_eq!(size_for(3, (1920, 1080)), (1600, 900), "choisie");
        assert_eq!(size_for(5, (1920, 1080)), (1280, 720), "plus grande que l'écran");
        assert_eq!(size_for(0, (800, 600)), (1024, 576), "jamais plus petite");
    }
}
