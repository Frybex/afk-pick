//! Icône à côté de l'horloge : un clic ouvre la page, clic droit pour « Quitter ».

use crate::http::wide;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const WM_TRAY: u32 = WM_APP + 1;
const CMD_OPEN: usize = 1;
const CMD_QUIT: usize = 2;

static WINDOW: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static ICON: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

/// Ouvre la page dans sa propre fenêtre (Edge en mode application : pas d'onglets ni de barre
/// d'adresse). Sans Edge, on se rabat sur le navigateur par défaut.
pub fn open_browser(url: &str) {
    let edge = [r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe", r"C:\Program Files\Microsoft\Edge\Application\msedge.exe"]
        .into_iter()
        .find(|p| std::path::Path::new(p).exists());
    let verb = wide("open");
    let (file, params) = match edge {
        Some(exe) => (wide(exe), Some(wide(&format!("--app={url} --window-size=1120,900")))),
        None => (wide(url), None),
    };
    let params = params.as_ref().map_or(null(), |p| p.as_ptr());
    // SAFETY: chaînes terminées par zéro, valides pendant l'appel.
    unsafe { ShellExecuteW(null_mut(), verb.as_ptr(), file.as_ptr(), params, null(), SW_SHOWNORMAL) };
}

/// Ouvre une page web dans le navigateur par défaut (celui où l'on est connecté à ses comptes).
pub fn open_link(url: &str) {
    let (verb, file) = (wide("open"), wide(url));
    // SAFETY: chaînes terminées par zéro, valides pendant l'appel.
    unsafe { ShellExecuteW(null_mut(), verb.as_ptr(), file.as_ptr(), null(), null(), SW_SHOWNORMAL) };
}

/// Retire l'icône (avant de quitter ou de redémarrer après une mise à jour).
pub fn remove() {
    let hwnd = WINDOW.load(Ordering::SeqCst);
    if !hwnd.is_null() {
        let nid = data(hwnd);
        // SAFETY: structure complète, fenêtre encore valide.
        unsafe { Shell_NotifyIconW(NIM_DELETE, &nid) };
    }
}

fn data(hwnd: HWND) -> NOTIFYICONDATAW {
    // SAFETY: structure C simple, valide une fois mise à zéro.
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY;
    nid.hIcon = ICON.load(Ordering::SeqCst);
    let tip = wide("AFK Pick");
    nid.szTip[..tip.len()].copy_from_slice(&tip);
    nid
}

fn add(hwnd: HWND) {
    let nid = data(hwnd);
    // SAFETY: structure complète.
    unsafe { Shell_NotifyIconW(NIM_ADD, &nid) };
}

/// Crée l'icône et traite ses messages, sur son propre fil.
pub fn run() {
    // SAFETY: appels Win32 classiques sur ce seul fil ; chaînes valides pendant les appels.
    unsafe {
        let instance = GetModuleHandleW(null());
        let class = wide("AfkPickTray");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);
        // Fenêtre jamais affichée : elle reçoit les clics sur l'icône.
        let hwnd = CreateWindowExW(0, class.as_ptr(), class.as_ptr(), 0, 0, 0, 0, 0, null_mut(), null_mut(), instance, null());
        if hwnd.is_null() {
            return;
        }
        WINDOW.store(hwnd, Ordering::SeqCst);
        ICON.store(load_icon(instance), Ordering::SeqCst);
        // Si l'Explorateur Windows redémarre, il faut remettre l'icône.
        TASKBAR_CREATED.store(RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()), Ordering::SeqCst);
        add(hwnd);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

pub fn quit() -> ! {
    remove();
    crate::journal::note("fermé normalement (« Quitter » ou mise à jour)");
    std::process::exit(0);
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_TRAY {
        match (lparam as u32) & 0xFFFF {
            WM_LBUTTONUP => crate::app::show(),
            WM_RBUTTONUP | WM_CONTEXTMENU => match show_menu(hwnd) {
                CMD_OPEN => crate::app::show(),
                CMD_QUIT => {
                    crate::hide::leave();
                    crate::watch::leave_waiter();
                    quit()
                }
                _ => {}
            },
            _ => {}
        }
        return 0;
    }
    if msg != 0 && msg == TASKBAR_CREATED.load(Ordering::SeqCst) {
        add(hwnd);
        return 0;
    }
    // SAFETY: traitement par défaut de Windows.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn show_menu(hwnd: HWND) -> usize {
    let (open_txt, quit_txt) = (wide("Ouvrir AFK Pick"), wide("Quitter"));
    // SAFETY: menu créé, affiché puis détruit ici ; chaînes valides pendant les appels.
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return 0;
        }
        AppendMenuW(menu, MF_STRING, CMD_OPEN, open_txt.as_ptr());
        AppendMenuW(menu, MF_STRING, CMD_QUIT, quit_txt.as_ptr());
        SetMenuDefaultItem(menu, CMD_OPEN as u32, 0);
        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        // Sans ça, le menu ne se ferme pas quand on clique ailleurs.
        SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY, pt.x, pt.y, 0, hwnd, null());
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
        cmd.max(0) as usize
    }
}

/// Icône du .exe (ressource 1, voir build.rs), à la taille des icônes près de l'horloge.
fn load_icon(instance: *mut c_void) -> *mut c_void {
    // SAFETY: appels Win32 simples ; un identifiant de ressource numérique se passe comme pointeur.
    unsafe {
        let (w, h) = (GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON));
        let icon = LoadImageW(instance, 1 as _, IMAGE_ICON, w, h, LR_DEFAULTCOLOR);
        if icon.is_null() { LoadIconW(null_mut(), IDI_APPLICATION) } else { icon }
    }
}
