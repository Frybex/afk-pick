//! La fenêtre d'AFK Pick : Win32 natif + WebView2 direct (zéro crate `tao`/`wry`).
//! La fenêtre n'existe que quand elle est ouverte : fermée, elle ne coûte plus rien. Réduite (pendant
//! une partie par exemple), elle garde sa place dans la barre des tâches mais la page est fermée, et
//! rouverte sur le même onglet quand elle revient.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use webview2_com::{Microsoft::Web::WebView2::Win32::*, *};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmExtendFrameIntoClientArea, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{CreateSolidBrush, EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::OleInitialize;
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, SetProcessDpiAwarenessContext};
use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, HSTRING, Interface, PCWSTR, PWSTR, w};

/// Réglages de WebView2 : rendu logiciel (0 VRAM / rien pris au jeu), cache disque plafonné à 2 Mo
/// (nos images sont déjà dans `imgcache`), sans composants/télémétrie/extensions Microsoft Edge.
const LIGHT: &str = "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection,StorageServiceOutOfProcess,\
    OptimizationHints,MediaRouter,Translate,AutofillServerCommunication,HeavyAdIntervention,SubresourceFilter \
    --enable-features=NetworkServiceInProcess2 --disable-gpu --in-process-gpu --disable-gpu-shader-disk-cache \
    --disk-cache-size=2097152 --media-cache-size=1048576 --renderer-process-limit=1 \
    --js-flags=--max-old-space-size=64 --disable-background-networking --disable-component-update \
    --disable-domain-reliability --disable-sync --no-pings --disable-extensions --disable-default-apps \
    --disable-speech-api --disable-breakpad --disable-crash-reporter --disable-metrics-reporting";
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

const WM_WAKE: u32 = WM_APP + 21;
const TIMER_ID: usize = 1;
const BG_RGB: u32 = 0x0010_0E10; // RGB(16, 14, 16) en COLORREF (0x00BBGGRR)

static SIZE: AtomicU8 = AtomicU8::new(0);
static OPEN: AtomicBool = AtomicBool::new(false);
static SETUP: AtomicBool = AtomicBool::new(false);
static MAIN_TID: AtomicU32 = AtomicU32::new(0);
static QUEUE: Mutex<VecDeque<Msg>> = Mutex::new(VecDeque::new());

pub enum Msg {
    Show,
    Size,
    Page(String),
    Game(bool),
    Ended(i64),
    PickFolder(PathBuf, mpsc::Sender<Option<PathBuf>>),
    Moved,
    Closed,
    SizeChanged,
    Activated(bool),
}

fn send(msg: Msg) -> bool {
    let tid = MAIN_TID.load(Ordering::Acquire);
    if tid == 0 {
        return false;
    }
    QUEUE.lock().unwrap_or_else(|e| e.into_inner()).push_back(msg);
    unsafe { PostThreadMessageW(tid, WM_WAKE, WPARAM(0), LPARAM(0)).is_ok() }
}

/// Change la taille de la fenêtre (tout de suite si elle est ouverte).
pub fn resize(choice: u8) {
    SIZE.store(choice, Ordering::Relaxed);
    send(Msg::Size);
}

/// La fenêtre est-elle ouverte en ce moment ?
pub fn is_open() -> bool {
    OPEN.load(Ordering::Relaxed)
}

/// Ouvre la fenêtre (ou la ramène devant si elle est déjà ouverte).
pub fn show() {
    crate::update::check_soon();
    if !send(Msg::Show) {
        crate::tray::open_browser(crate::URL);
    }
}

/// Partie lancée : la fenêtre se réduit ; partie finie : elle revient (si c'est nous qui l'avions réduite).
pub fn game(started: bool) {
    send(Msg::Game(started));
}

/// Partie finie : la fenêtre revient, même fermée, sur l'historique avec cette partie ouverte.
pub fn ended(game: i64) {
    send(Msg::Ended(game));
}

/// Demande un dossier à l'utilisateur (fenêtre Windows, devant celle d'AFK Pick). `None` : annulé.
pub fn pick_folder(start: PathBuf) -> Option<PathBuf> {
    let (tx, rx) = mpsc::channel();
    if !send(Msg::PickFolder(start, tx)) {
        return None;
    }
    rx.recv().ok().flatten()
}

/// L'écran d'installation, seul. Ne revient jamais.
pub fn run_setup() -> ! {
    SETUP.store(true, Ordering::Relaxed);
    run(true, None)
}

fn quit_if_setup() {
    if SETUP.load(Ordering::Relaxed) {
        std::process::exit(0);
    }
}

thread_local! {
    static ACTIVE_WEB: RefCell<Option<ICoreWebView2Controller>> = const { RefCell::new(None) };
}

/// Fait tourner la fenêtre, l'icône près de l'horloge et l'écoute de League sur ce seul fil Win32.
pub fn run(open_now: bool, extra: Option<(Arc<crate::state::Shared>, Arc<crate::lcu::Lcu>)>) -> ! {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = OleInitialize(None);
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        // Crée la file de messages avant de publier l'identifiant du fil.
        let mut msg = MSG::default();
        let _ = PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE);
        MAIN_TID.store(windows_sys::Win32::System::Threading::GetCurrentThreadId(), Ordering::Release);
    }

    register_class();
    if let Some(dir) = data_dir() {
        prune_webview_junk(&dir);
    }

    let mut hide_hook = if let Some((sh, lcu)) = extra {
        crate::tray::init_on_current_thread();
        Some(crate::hide::init_on_current_thread(sh, lcu))
    } else {
        None
    };

    let mut open: Option<Open> = None;
    let mut view = View { light: true, tab: String::new(), env: None, env_light: true };
    let mut moved: Option<Instant> = None;
    let mut hidden_for_game = false;

    if open_now {
        show_window(&mut open, &mut view);
    }
    if let Some(h) = &mut hide_hook {
        h.apply();
    }

    let mut msg = MSG::default();
    loop {
        let next = settle_all(&mut open, &mut view, &mut moved, hidden_for_game);
        OPEN.store(open.is_some(), Ordering::Relaxed);
        schedule_timer(open.as_ref().map(|o| o.hwnd), next);

        let r = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if r.0 <= 0 {
            crate::journal::note("fermé par Windows (boucle de la fenêtre terminée)");
            std::process::exit(0);
        }
        if msg.hwnd.0.is_null() && msg.message == crate::hide::APPLY {
            if let Some(h) = &mut hide_hook {
                h.apply();
            }
            continue;
        }
        if msg.hwnd.0.is_null() && msg.message == WM_WAKE {
            drain_messages(&mut open, &mut view, &mut moved, &mut hidden_for_game);
            continue;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        drain_messages(&mut open, &mut view, &mut moved, &mut hidden_for_game);
    }
}

fn drain_messages(open: &mut Option<Open>, view: &mut View, moved: &mut Option<Instant>, hidden_for_game: &mut bool) {
    loop {
        let item = QUEUE.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
        let Some(m) = item else { break };
        match m {
            Msg::Show => show_window(open, view),
            Msg::Size => {
                if let Some(o) = open {
                    fit(o.hwnd);
                }
            }
            Msg::Game(true) => {
                if let Some(o) = open
                    && !is_minimized(o.hwnd)
                {
                    unsafe {
                        let _ = ShowWindow(o.hwnd, SW_MINIMIZE);
                    }
                    *hidden_for_game = true;
                }
            }
            Msg::Game(false) => {
                if std::mem::take(hidden_for_game)
                    && let Some(o) = open
                {
                    unsafe {
                        let _ = ShowWindow(o.hwnd, SW_RESTORE);
                    }
                }
            }
            Msg::Ended(game) => {
                *hidden_for_game = false;
                view.tab = match open.as_ref().and_then(|o| o.web.as_ref()) {
                    Some(web) => {
                        let script = HSTRING::from(format!("gameOver({game})"));
                        let _ = unsafe { web.webview.ExecuteScript(&script, None) };
                        "#hist".into()
                    }
                    None => format!("#fin={game}"),
                };
                show_window(open, view);
            }
            Msg::PickFolder(start, reply) => {
                let owner = open.as_ref().map(|o| o.hwnd);
                let _ = reply.send(crate::install::pick_folder(owner, &start));
            }
            Msg::Page(text) => {
                if let Some(o) = open {
                    match text.as_str() {
                        "ready" => o.ready_by = None,
                        "tab-play" | "tab-cs" => view.tab.clear(),
                        "tab-hist" => view.tab = "#hist".into(),
                        "drag" => unsafe {
                            let _ = ReleaseCapture();
                            SendMessageW(o.hwnd, WM_NCLBUTTONDOWN, Some(WPARAM(HTCAPTION as usize)), Some(LPARAM(0)));
                        },
                        "min" => unsafe {
                            let _ = ShowWindow(o.hwnd, SW_MINIMIZE);
                        },
                        "close" => {
                            quit_if_setup();
                            close_open(open);
                        }
                        _ => {}
                    }
                }
            }
            Msg::Moved => {
                if !SETUP.load(Ordering::Relaxed) {
                    *moved = Some(Instant::now() + Duration::from_millis(400));
                }
            }
            Msg::Closed => {
                quit_if_setup();
                close_open(open);
            }
            Msg::SizeChanged => {}
            Msg::Activated(active) => {
                if let Some(web) = open.as_ref().and_then(|o| o.web.as_ref()) {
                    set_memory_level(&web.webview, active);
                }
            }
        }
    }
}

fn settle_all(open: &mut Option<Open>, view: &mut View, moved: &mut Option<Instant>, hidden_for_game: bool) -> Option<Instant> {
    let mut next = open.as_mut().and_then(|o| o.settle(view, hidden_for_game));
    if let Some(at) = *moved {
        if Instant::now() >= at {
            *moved = None;
            if let Some(o) = open {
                keep_place(o.hwnd);
            }
        } else {
            next = Some(next.map_or(at, |n| n.min(at)));
        }
    }
    next
}

fn schedule_timer(hwnd: Option<HWND>, next: Option<Instant>) {
    unsafe {
        if let Some(h) = hwnd {
            if let Some(at) = next {
                let ms = at.saturating_duration_since(Instant::now()).as_millis().clamp(15, 60_000) as u32;
                SetTimer(Some(h), TIMER_ID, ms, None);
            } else {
                let _ = KillTimer(Some(h), TIMER_ID);
            }
        }
    }
}

fn close_open(open: &mut Option<Open>) {
    ACTIVE_WEB.with(|c| *c.borrow_mut() = None);
    *open = None;
    crate::mem::soil();
}

struct View {
    light: bool,
    tab: String,
    env: Option<ICoreWebView2Environment>,
    env_light: bool,
}

struct Web {
    controller: ICoreWebView2Controller,
    webview: ICoreWebView2,
}

impl Drop for Web {
    fn drop(&mut self) {
        ACTIVE_WEB.with(|c| *c.borrow_mut() = None);
        let _ = unsafe { self.controller.Close() };
    }
}

struct Open {
    // Ordre voulu : WebView2 fermé avant la fenêtre Win32.
    web: Option<Web>,
    hwnd: HWND,
    ready_by: Option<Instant>,
    minimized: Option<Instant>,
}

impl Drop for Open {
    fn drop(&mut self) {
        self.web = None;
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

impl Open {
    fn settle(&mut self, view: &mut View, game: bool) -> Option<Instant> {
        if is_minimized(self.hwnd) {
            let since = *self.minimized.get_or_insert_with(Instant::now);
            self.web.as_ref()?;
            let close_at = if game { since } else { since + KEEP_MINIMIZED };
            if Instant::now() < close_at {
                return Some(close_at);
            }
            (self.web, self.ready_by) = (None, None);
            crate::mem::soil();
            return None;
        }
        self.minimized = None;
        if self.ready_by.is_some_and(|t| Instant::now() >= t) {
            view.light = false;
            view.env = None;
            self.web = None;
            std::thread::sleep(Duration::from_secs(1));
        }
        if self.web.is_none() {
            (self.web, self.ready_by) = create_web(self.hwnd, view);
        }
        self.ready_by
    }
}

fn show_window(open: &mut Option<Open>, view: &mut View) {
    if let Some(o) = open {
        unsafe {
            if is_minimized(o.hwnd) {
                let _ = ShowWindow(o.hwnd, SW_RESTORE);
            }
            let _ = ShowWindow(o.hwnd, SW_SHOW);
            let _ = SetForegroundWindow(o.hwnd);
        }
        return;
    }
    match build_window(view) {
        Some(o) => *open = Some(o),
        None => crate::tray::open_browser(crate::URL),
    }
}

fn register_class() {
    unsafe {
        let inst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            hInstance: inst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: CreateSolidBrush(COLORREF(BG_RGB)),
            lpszClassName: w!("AfkPickWindow"),
            ..Default::default()
        };
        RegisterClassW(&wc);
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CLOSE => {
            send(Msg::Closed);
            return LRESULT(0);
        }
        WM_MOVE => {
            send(Msg::Moved);
        }
        WM_SIZE => {
            let mut rc = RECT::default();
            if unsafe { GetClientRect(hwnd, &mut rc) }.is_ok() {
                ACTIVE_WEB.with(|c| {
                    if let Some(ctrl) = c.borrow().as_ref() {
                        let _ = unsafe { ctrl.SetBounds(rc) };
                    }
                });
            }
            send(Msg::SizeChanged);
        }
        WM_ACTIVATE => {
            let active = (wparam.0 & 0xFFFF) != 0;
            send(Msg::Activated(active));
        }
        WM_SETFOCUS => {
            ACTIVE_WEB.with(|c| {
                if let Some(ctrl) = c.borrow().as_ref() {
                    let _ = unsafe { ctrl.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC) };
                }
            });
        }
        WM_TIMER => {
            send(Msg::SizeChanged);
            return LRESULT(0);
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn build_window(view: &mut View) -> Option<Open> {
    let setup = SETUP.load(Ordering::Relaxed);
    let hwnd = unsafe {
        let inst = GetModuleHandleW(None).ok()?;
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("AfkPickWindow"),
            w!("AFK Pick"),
            WS_POPUP | WS_MINIMIZEBOX | WS_SYSMENU | WS_CLIPCHILDREN,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            540,
            500,
            None,
            None,
            Some(inst.into()),
            None,
        )
        .ok()?;
        let dpi = GetDpiForWindow(hwnd).max(96);
        if setup {
            let w = (540 * dpi / 96) as i32;
            let h = (500 * dpi / 96) as i32;
            let _ = SetWindowPos(hwnd, None, 0, 0, w, h, SWP_NOMOVE | SWP_NOZORDER);
        }
        // Ombre portée DWM et coins arrondis (Windows 11) sur fenêtre sans barre de titre.
        let margins = MARGINS { cxLeftWidth: 1, cxRightWidth: 1, cyTopHeight: 1, cyBottomHeight: 1 };
        let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
        let round = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, (&raw const round).cast(), size_of_val(&round) as u32);
        // Icônes de fenêtre et barre des tâches (ressource 1, voir build.rs).
        for (kind, px) in [(ICON_SMALL, 32), (ICON_BIG, 256)] {
            if let Ok(ic) = LoadImageW(Some(inst.into()), PCWSTR(1 as _), IMAGE_ICON, px, px, LR_DEFAULTCOLOR) {
                SendMessageW(hwnd, WM_SETICON, Some(WPARAM(kind as usize)), Some(LPARAM(ic.0 as isize)));
            }
        }
        hwnd
    };
    put_back(hwnd, if setup { None } else { place() });
    if !setup {
        fit(hwnd);
    }
    let (web, ready_by) = create_web(hwnd, view);
    if web.is_none() {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        return None;
    }
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }
    Some(Open { web, hwnd, ready_by, minimized: None })
}

fn create_env(light: bool) -> Option<ICoreWebView2Environment> {
    let dir = data_dir().map(|d| HSTRING::from(d.as_os_str())).unwrap_or_default();
    let opts = CoreWebView2EnvironmentOptions::default();
    if light {
        unsafe { opts.set_additional_browser_arguments(LIGHT.to_string()) };
    }
    let env_opts: ICoreWebView2EnvironmentOptions = opts.into();
    // Désactive les listes de suivi Edge (évite le téléchargement et le stockage de Trust Protection Lists).
    if let Ok(o5) = env_opts.cast::<ICoreWebView2EnvironmentOptions5>() {
        let _ = unsafe { o5.SetEnableTrackingPrevention(false) };
    }
    let (tx, rx) = mpsc::channel();
    let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(move |err, env| {
        let _ = tx.send(err.and_then(|_| env.ok_or_else(|| windows::core::Error::from_hresult(windows::Win32::Foundation::E_POINTER))));
        Ok(())
    }));
    unsafe { CreateCoreWebView2EnvironmentWithOptions(PCWSTR::null(), &dir, &env_opts, &handler).ok()? };
    webview2_com::wait_with_pump(rx).ok()?.ok()
}

fn create_web(hwnd: HWND, view: &mut View) -> (Option<Web>, Option<Instant>) {
    let url = format!("{}/?app=1{}", crate::URL, view.tab);
    let mut try_open = |light: bool| -> Option<Web> {
        if view.env.is_none() || view.env_light != light {
            view.env = create_env(light);
            view.env_light = light;
        }
        let env = view.env.as_ref()?;
        let (tx, rx) = mpsc::channel();
        let handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |err, ctrl| {
            let _ = tx.send(err.and_then(|_| ctrl.ok_or_else(|| windows::core::Error::from_hresult(windows::Win32::Foundation::E_POINTER))));
            Ok(())
        }));
        unsafe { env.CreateCoreWebView2Controller(hwnd, &handler).ok()? };
        let controller = webview2_com::wait_with_pump(rx).ok()?.ok()?;
        let webview = unsafe { controller.CoreWebView2().ok()? };
        unsafe {
            if let Ok(c2) = controller.cast::<ICoreWebView2Controller2>() {
                let _ = c2.SetDefaultBackgroundColor(COREWEBVIEW2_COLOR { R: 16, G: 14, B: 16, A: 255 });
            }
            if let Ok(settings) = webview.Settings() {
                let _ = settings.SetIsStatusBarEnabled(false);
                let _ = settings.SetAreDefaultContextMenusEnabled(false);
                let _ = settings.SetIsZoomControlEnabled(false);
                let _ = settings.SetAreDevToolsEnabled(false);
                let _ = settings.SetIsScriptEnabled(true);
                if let Ok(s3) = settings.cast::<ICoreWebView2Settings3>() {
                    let _ = s3.SetAreBrowserAcceleratorKeysEnabled(false);
                }
                if let Ok(s4) = settings.cast::<ICoreWebView2Settings4>() {
                    let _ = s4.SetIsGeneralAutofillEnabled(false);
                    let _ = s4.SetIsPasswordAutosaveEnabled(false);
                }
                if let Ok(s5) = settings.cast::<ICoreWebView2Settings5>() {
                    let _ = s5.SetIsPinchZoomEnabled(false);
                }
                if let Ok(s6) = settings.cast::<ICoreWebView2Settings6>() {
                    let _ = s6.SetIsSwipeNavigationEnabled(false);
                }
            }
            let mut tok = 0i64;
            let _ = webview.add_NewWindowRequested(
                &NewWindowRequestedEventHandler::create(Box::new(|_, args| {
                    if let Some(a) = args {
                        let _ = a.SetHandled(true);
                    }
                    Ok(())
                })),
                &mut tok,
            );
            let _ = webview.add_WebMessageReceived(
                &WebMessageReceivedEventHandler::create(Box::new(|_, args| {
                    if let Some(a) = args {
                        let mut p = PWSTR::null();
                        if a.TryGetWebMessageAsString(&mut p).is_ok() {
                            let s = take_pwstr(p);
                            send(Msg::Page(s));
                        }
                    }
                    Ok(())
                })),
                &mut tok,
            );
            let shim = w!("Object.defineProperty(window,'ipc',{value:Object.freeze({postMessage:s=>window.chrome.webview.postMessage(s)})})");
            let _ = webview.AddScriptToExecuteOnDocumentCreated(shim, None);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let _ = controller.SetBounds(rc);
            let _ = controller.SetIsVisible(true);
            let _ = webview.Navigate(&HSTRING::from(&url));
            let _ = controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
        }
        ACTIVE_WEB.with(|c| *c.borrow_mut() = Some(controller.clone()));
        Some(Web { controller, webview })
    };
    if view.light {
        if let Some(w) = try_open(true) {
            return (Some(w), Some(Instant::now() + READY_WITHIN));
        }
        view.light = false;
    }
    (try_open(false), None)
}

fn set_memory_level(webview: &ICoreWebView2, active: bool) {
    if let Ok(w19) = webview.cast::<ICoreWebView2_19>() {
        let lvl = if active {
            COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL
        } else {
            COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW
        };
        let _ = unsafe { w19.SetMemoryUsageTargetLevel(lvl) };
    }
}

/// Nettoie au démarrage les composants Microsoft Edge inutiles accumulés dans EBWebView
/// (filtres pub, reconnaissance vocale, cache GPU inutilisé, télémétrie…), sans jamais toucher
/// à `Local Storage` ni aux préférences de la page.
fn prune_webview_junk(base: &Path) {
    let eb = base.join("EBWebView");
    if !eb.is_dir() {
        return;
    }
    for name in [
        "Subresource Filter",
        "Speech Recognition",
        "hyphen-data",
        "GPUPersistentCache",
        "ShaderCache",
        "GrShaderCache",
        "component_crx_cache",
        "extensions_crx_cache",
        "Trust Protection Lists",
        "OriginTrials",
        "MEIPreload",
        "WidevineCdm",
        "BrowserMetrics-spare.pma",
        "Default\\GPUCache",
        "Default\\DawnWebGPUCache",
        "Default\\DawnGraphiteCache",
    ] {
        let p = eb.join(name);
        if p.is_dir() {
            let _ = std::fs::remove_dir_all(&p);
        } else if p.is_file() {
            let _ = std::fs::remove_file(&p);
        }
    }
}

fn is_minimized(hwnd: HWND) -> bool {
    unsafe { IsIconic(hwnd).as_bool() }
}

fn rect_of(hwnd: HWND) -> Option<RECT> {
    let mut rc = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rc).ok()? };
    Some(rc)
}

fn monitors() -> Vec<RECT> {
    unsafe extern "system" fn cb(m: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if unsafe { GetMonitorInfoW(m, &mut info).as_bool() } {
            let list = unsafe { &mut *(data.0 as *mut Vec<RECT>) };
            list.push(info.rcMonitor);
        }
        BOOL(1)
    }
    let mut list = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(cb), LPARAM(&raw mut list as isize));
    }
    list
}

fn monitor_rect(hwnd: HWND) -> Option<RECT> {
    let m = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    unsafe { GetMonitorInfoW(m, &mut info).as_bool() }.then_some(info.rcMonitor)
}

fn primary_monitor_rect() -> Option<RECT> {
    let m = unsafe { windows::Win32::Graphics::Gdi::MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    unsafe { GetMonitorInfoW(m, &mut info).as_bool() }.then_some(info.rcMonitor)
}

fn place_file() -> Option<PathBuf> {
    data_dir().map(|d| d.join("place.txt"))
}

fn place() -> Option<(i32, i32)> {
    parse_place(&std::fs::read_to_string(place_file()?).ok()?)
}

fn parse_place(text: &str) -> Option<(i32, i32)> {
    let (x, y) = text.trim().split_once(' ')?;
    Some((x.parse().ok()?, y.parse().ok()?))
}

fn keep_place(hwnd: HWND) {
    if is_minimized(hwnd) || !unsafe { IsWindowVisible(hwnd).as_bool() } {
        return;
    }
    let (Some(rc), Some(file)) = (rect_of(hwnd), place_file()) else { return };
    let _ = std::fs::write(file, format!("{} {}", (rc.left + rc.right) / 2, (rc.top + rc.bottom) / 2));
}

fn put_back(hwnd: HWND, last: Option<(i32, i32)>) {
    let screens = monitors();
    let on_screen = |&(x, y): &(i32, i32)| screens.iter().any(|r| (r.left..r.right).contains(&x) && (r.top..r.bottom).contains(&y));
    let middle = || primary_monitor_rect().map(|r| ((r.left + r.right) / 2, (r.top + r.bottom) / 2));
    let (Some((x, y)), Some(rc)) = (last.filter(on_screen).or_else(middle), rect_of(hwnd)) else { return };
    let (w, h) = (rc.right - rc.left, rc.bottom - rc.top);
    unsafe {
        let _ = SetWindowPos(hwnd, None, x - w / 2, y - h / 2, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

fn fit(hwnd: HWND) {
    let (Some(area), Some(old)) = (monitor_rect(hwnd), rect_of(hwnd)) else { return };
    let (aw, ah) = ((area.right - area.left) as u32, (area.bottom - area.top) as u32);
    let (w, h) = size_for(SIZE.load(Ordering::Relaxed), (aw, ah));
    let (ow, oh) = (old.right - old.left, old.bottom - old.top);
    if (ow as u32, oh as u32) == (w, h) {
        return;
    }
    let place_axis = |p: i32, was: i32, now: i32, start: i32, room: i32| {
        (p + (was - now) / 2).clamp(start, start + (room - now).max(0))
    };
    let nx = place_axis(old.left, ow, w as i32, area.left, aw as i32);
    let ny = place_axis(old.top, oh, h as i32, area.top, ah as i32);
    unsafe {
        let _ = SetWindowPos(hwnd, None, nx, ny, w as i32, h as i32, SWP_NOZORDER | SWP_NOACTIVATE);
    }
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
