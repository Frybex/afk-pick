//! Client HTTPS minimal vers le client League, via WinHTTP (fourni par Windows) :
//! aucune bibliothèque TLS embarquée, l'exécutable reste petit.
//! Optimisations : pool de connexions keep-alive par hôte, HTTP/2, décompression gzip/deflate
//! matérielle WinHTTP, et pré-allocation par Content-Length.

use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use windows_sys::Win32::Networking::WinHttp::*;

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Poignée WinHTTP fermée automatiquement.
struct Handle(*mut c_void);

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: poignée ouverte par WinHTTP et fermée une seule fois.
            unsafe { WinHttpCloseHandle(self.0) };
        }
    }
}

// SAFETY: les poignées de session et de connexion WinHTTP peuvent servir depuis
// plusieurs fils ; chaque requête a sa propre poignée.
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

pub struct Client {
    // Ordre voulu : Rust ferme les champs dans l'ordre, la connexion avant la session.
    connect: Handle,
    session: Handle,
    port: u16,
    headers: Vec<u16>,
    /// Certificat maison du client League : accepté (connexion locale uniquement).
    ignore_cert: bool,
}

impl Client {
    /// Client local de Riot (client League ou Riot Client) sur https://127.0.0.1:<port>.
    pub fn lcu(port: u16, password: &str) -> Option<Client> {
        let token = base64(format!("riot:{password}").as_bytes());
        let headers =
            format!("Authorization: Basic {token}\r\nAccept: application/json\r\nContent-Type: application/json\r\n");
        Client::new("127.0.0.1", port, &headers, true)
    }

    /// Prépare la connexion HTTPS vers un hôte (aucun réseau n'est touché ici).
    pub fn new(host: &str, port: u16, headers: &str, ignore_cert: bool) -> Option<Client> {
        let agent = wide(concat!("AFK-Pick/", env!("CARGO_PKG_VERSION")));
        let host = wide(host);
        // SAFETY: chaînes terminées par zéro, valides pendant l'appel.
        let session = Handle(unsafe {
            // Le client League est local : jamais de proxy. GitHub : le proxy de Windows, s'il y en a un.
            let access = if ignore_cert { WINHTTP_ACCESS_TYPE_NO_PROXY } else { WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY };
            WinHttpOpen(agent.as_ptr(), access, null(), null(), 0)
        });
        if session.0.is_null() {
            return None;
        }
        unsafe {
            // Délais : résolution, connexion, envoi, réception (ms).
            WinHttpSetTimeouts(session.0, 2000, 2000, 5000, 10000);
            // Décompression gzip/deflate transparente (divise par ~4x les JSON CommunityDragon / GitHub).
            let decomp: u32 = WINHTTP_DECOMPRESSION_FLAG_GZIP | WINHTTP_DECOMPRESSION_FLAG_DEFLATE;
            WinHttpSetOption(
                session.0,
                WINHTTP_OPTION_DECOMPRESSION,
                &decomp as *const u32 as *const c_void,
                4,
            );
            // HTTP/2 pour les hôtes publics (multiplexage sur une seule connexion TLS).
            if !ignore_cert {
                let h2: u32 = WINHTTP_PROTOCOL_FLAG_HTTP2;
                WinHttpSetOption(
                    session.0,
                    WINHTTP_OPTION_ENABLE_HTTP_PROTOCOL,
                    &h2 as *const u32 as *const c_void,
                    4,
                );
            }
        }
        let connect = Handle(unsafe { WinHttpConnect(session.0, host.as_ptr(), port, 0) });
        if connect.0.is_null() {
            return None;
        }
        Some(Client { connect, session, port, headers: wide(headers), ignore_cert })
    }

    /// Envoie une requête. Ok((code HTTP, corps)) ; Err si le client ne répond pas
    /// ou si la réponse dépasse `max_bytes`.
    pub fn request(&self, method: &str, path: &str, body: Option<&[u8]>, max_bytes: usize) -> Result<(u32, Vec<u8>), ()> {
        self.request_hdr(method, path, &self.headers, body, max_bytes, None)
    }

    /// GET dont la réponse peut se faire attendre (délai de réception en ms, au lieu de 10 s).
    pub fn get_patient(&self, path: &str, max_bytes: usize, wait_ms: u32) -> Result<(u32, Vec<u8>), ()> {
        self.request_hdr("GET", path, &self.headers, None, max_bytes, Some(wait_ms))
    }

    /// Ouvre un WebSocket (sous-protocole WAMP du client League). Bloquant : à utiliser sur son propre fil.
    ///
    /// Le client League répond 404 sur une connexion qui a déjà servi, et Windows réutilise celles
    /// ouvertes vers la même adresse, même d'une autre session : on passe par « localhost », que rien
    /// d'autre n'utilise ici, et une connexion refusée est jetée.
    pub fn websocket(self: &Arc<Self>, path: &str) -> Option<WebSocket> {
        let (host, verb, object) = (wide("localhost"), wide("GET"), wide(path));
        let headers = wide(&format!("Sec-WebSocket-Protocol: wamp\r\nHost: 127.0.0.1:{}\r\n", self.port));
        // SAFETY: chaînes terminées par zéro ; chaque poignée est fermée par Handle.
        unsafe {
            let connect = Handle(WinHttpConnect(self.session.0, host.as_ptr(), self.port, 0));
            if connect.0.is_null() {
                return None;
            }
            let req = Handle(WinHttpOpenRequest(connect.0, verb.as_ptr(), object.as_ptr(), null(), null(), null(), WINHTTP_FLAG_SECURE));
            if req.0.is_null() {
                return None;
            }
            self.trust_local(&req);
            // Le client peut rester des heures sans rien dire.
            let never = u32::MAX;
            WinHttpSetOption(req.0, WINHTTP_OPTION_RECEIVE_TIMEOUT, &never as *const u32 as *const c_void, 4);
            if WinHttpSetOption(req.0, WINHTTP_OPTION_UPGRADE_TO_WEB_SOCKET, null(), 0) == 0
                || WinHttpAddRequestHeaders(req.0, headers.as_ptr(), u32::MAX, WINHTTP_ADDREQ_FLAG_ADD) == 0
                || WinHttpSendRequest(req.0, self.headers.as_ptr(), u32::MAX, null(), 0, 0, 0) == 0
                || WinHttpReceiveResponse(req.0, null_mut()) == 0
            {
                return None;
            }
            let ws = Handle(WinHttpWebSocketCompleteUpgrade(req.0, 0));
            if ws.0.is_null() {
                let yes = 1i32;
                WinHttpSetOption(req.0, WINHTTP_OPTION_EXPIRE_CONNECTION, &yes as *const i32 as *const c_void, 4);
                return None;
            }
            Some(WebSocket { ws, _connect: connect, _client: self.clone() })
        }
    }

    /// Le client League a un certificat maison : accepté, en local uniquement.
    unsafe fn trust_local(&self, req: &Handle) {
        if self.ignore_cert {
            let flags: u32 = SECURITY_FLAG_IGNORE_UNKNOWN_CA
                | SECURITY_FLAG_IGNORE_CERT_CN_INVALID
                | SECURITY_FLAG_IGNORE_CERT_DATE_INVALID
                | SECURITY_FLAG_IGNORE_CERT_WRONG_USAGE;
            // SAFETY: poignée de requête ouverte, option de 4 octets.
            unsafe { WinHttpSetOption(req.0, WINHTTP_OPTION_SECURITY_FLAGS, &flags as *const u32 as *const c_void, 4) };
        }
    }

    fn request_hdr(
        &self,
        method: &str,
        path: &str,
        headers_w: &[u16],
        body: Option<&[u8]>,
        max_bytes: usize,
        wait_ms: Option<u32>,
    ) -> Result<(u32, Vec<u8>), ()> {
        let verb = wide(method);
        let object = wide(path);
        // SAFETY: toutes les chaînes et tampons restent vivants pendant les appels ;
        // la poignée de requête est fermée par Handle.
        unsafe {
            let req = Handle(WinHttpOpenRequest(
                self.connect.0,
                verb.as_ptr(),
                object.as_ptr(),
                null(),
                null(),
                null(),
                WINHTTP_FLAG_SECURE,
            ));
            if req.0.is_null() {
                return Err(());
            }
            self.trust_local(&req);
            if let Some(ms) = wait_ms {
                for option in [WINHTTP_OPTION_RECEIVE_TIMEOUT, WINHTTP_OPTION_RECEIVE_RESPONSE_TIMEOUT] {
                    WinHttpSetOption(req.0, option, &ms as *const u32 as *const c_void, 4);
                }
            }
            let (ptr, len) = match body {
                Some(b) => (b.as_ptr() as *const c_void, b.len() as u32),
                None => (null(), 0),
            };
            let hdr_ptr = if headers_w.len() > 1 { headers_w.as_ptr() } else { null() };
            let hdr_len = if headers_w.len() > 1 { u32::MAX } else { 0 };
            if WinHttpSendRequest(req.0, hdr_ptr, hdr_len, ptr, len, len, 0) == 0
                || WinHttpReceiveResponse(req.0, null_mut()) == 0
            {
                return Err(());
            }
            let mut status: u32 = 0;
            let mut size: u32 = 4;
            if WinHttpQueryHeaders(
                req.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                null(),
                &mut status as *mut u32 as *mut c_void,
                &mut size,
                null_mut(),
            ) == 0
            {
                return Err(());
            }
            // Pré-allocation exacte si Content-Length est connu (évite les réallocations sur les gros payloads).
            let mut clen: u32 = 0;
            let mut clen_sz: u32 = 4;
            let cap = if WinHttpQueryHeaders(
                req.0,
                WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER,
                null(),
                &mut clen as *mut u32 as *mut c_void,
                &mut clen_sz,
                null_mut(),
            ) != 0
            {
                let c = clen as usize;
                if c > max_bytes {
                    return Err(());
                }
                c.min(2 * 1024 * 1024)
            } else {
                0
            };
            let mut out = Vec::with_capacity(cap);
            loop {
                let mut available: u32 = 0;
                if WinHttpQueryDataAvailable(req.0, &mut available) == 0 {
                    return Err(());
                }
                if available == 0 {
                    break;
                }
                if out.len().saturating_add(available as usize) > max_bytes {
                    return Err(());
                }
                let start = out.len();
                out.resize(start + available as usize, 0);
                let mut read: u32 = 0;
                if WinHttpReadData(req.0, out[start..].as_mut_ptr() as *mut c_void, available, &mut read) == 0 {
                    return Err(());
                }
                out.truncate(start + read as usize);
                if read == 0 {
                    break;
                }
            }
            Ok((status, out))
        }
    }
}

/// Connexion ouverte sur laquelle le client League envoie ses événements.
pub struct WebSocket {
    ws: Handle,
    /// La connexion et sa session doivent vivre aussi longtemps que le WebSocket (fermé avant elles).
    _connect: Handle,
    _client: Arc<Client>,
}

impl WebSocket {
    pub fn send(&self, text: &str) -> bool {
        // SAFETY: tampon valide pendant l'appel (bloquant).
        unsafe {
            WinHttpWebSocketSend(self.ws.0, WINHTTP_WEB_SOCKET_UTF8_MESSAGE_BUFFER_TYPE, text.as_ptr().cast(), text.len() as u32) == 0
        }
    }

    /// Attend le prochain message entier et l'ajoute à `out`. Faux : connexion finie, ou message trop gros.
    pub fn receive(&self, out: &mut Vec<u8>) -> bool {
        const MAX: usize = 16 * 1024 * 1024;
        loop {
            let start = out.len();
            out.resize(start + 4096.max(start.min(256 * 1024)), 0);
            let (mut read, mut kind) = (0u32, 0);
            // SAFETY: on écrit dans la partie qu'on vient d'ajouter au tampon, sa taille est passée à Windows.
            let r = unsafe {
                WinHttpWebSocketReceive(self.ws.0, out[start..].as_mut_ptr().cast(), (out.len() - start) as u32, &mut read, &mut kind)
            };
            out.truncate(start + read as usize);
            if r != 0 || kind == WINHTTP_WEB_SOCKET_CLOSE_BUFFER_TYPE || out.len() > MAX {
                return false;
            }
            if matches!(kind, WINHTTP_WEB_SOCKET_UTF8_MESSAGE_BUFFER_TYPE | WINHTTP_WEB_SOCKET_BINARY_MESSAGE_BUFFER_TYPE) {
                return true;
            }
        }
    }
}

/// Clients HTTPS réutilisables par hôte (évite un handshake TLS à chaque image/JSON), et leur dernier usage.
static POOL: Mutex<Vec<(String, Arc<Client>, Instant)>> = Mutex::new(Vec::new());

fn pooled_client(host: &str) -> Option<Arc<Client>> {
    let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, c, used)) = pool.iter_mut().find(|e| e.0 == host) {
        *used = Instant::now();
        return Some(c.clone());
    }
    let c = Arc::new(Client::new(host, 443, "", false)?);
    pool.push((host.to_string(), c.clone(), Instant::now()));
    Some(c)
}

/// Ferme les connexions internet qui ne servent plus : elles gardaient 1 Mo pour rien.
pub fn close_idle() {
    let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    let before = pool.len();
    pool.retain(|(_, c, used)| Arc::strong_count(c) > 1 || used.elapsed().as_secs() < 20);
    if pool.len() < before {
        pool.shrink_to_fit();
        crate::mem::soil();
    }
}

/// Découpe une adresse https:// en hôte et chemin.
fn split_url(url: &str) -> Option<(&str, String)> {
    let rest = url.strip_prefix("https://")?;
    Some(rest.split_once('/').map(|(h, p)| (h, format!("/{p}"))).unwrap_or((rest, "/".into())))
}

/// Où mène cette adresse https:// ? Demande juste la redirection, sans la suivre ni rien télécharger.
pub fn redirect_of(url: &str) -> Option<String> {
    let (host, path) = split_url(url)?;
    let client = pooled_client(host)?;
    let (verb, object) = (wide("HEAD"), wide(&path));
    // SAFETY: chaînes terminées par zéro, tampon de taille connue ; poignée fermée par Handle.
    unsafe {
        let req = Handle(WinHttpOpenRequest(client.connect.0, verb.as_ptr(), object.as_ptr(), null(), null(), null(), WINHTTP_FLAG_SECURE));
        if req.0.is_null() {
            return None;
        }
        let off: u32 = WINHTTP_DISABLE_REDIRECTS | WINHTTP_DISABLE_COOKIES;
        WinHttpSetOption(req.0, WINHTTP_OPTION_DISABLE_FEATURE, &off as *const u32 as *const c_void, 4);
        if WinHttpSendRequest(req.0, null(), 0, null(), 0, 0, 0) == 0 || WinHttpReceiveResponse(req.0, null_mut()) == 0 {
            return None;
        }
        let mut buf = [0u16; 2048];
        let mut size = size_of_val(&buf) as u32;
        let ok = WinHttpQueryHeaders(req.0, WINHTTP_QUERY_LOCATION, null(), buf.as_mut_ptr().cast(), &mut size, null_mut());
        (ok != 0).then(|| String::from_utf16_lossy(&buf[..size as usize / 2]))
    }
}

/// GET sur une adresse https:// publique (certificat vérifié, redirections suivies, keep-alive + HTTP/2 + gzip).
/// Abandonne dès que la réponse dépasse `max_bytes`.
pub fn get_url(url: &str, accept: &str, max_bytes: usize) -> Option<Vec<u8>> {
    let (host, path) = split_url(url)?;
    let client = pooled_client(host)?;
    let hdr = wide(&format!("Accept: {accept}\r\n"));
    match client.request_hdr("GET", &path, &hdr, None, max_bytes, None) {
        Ok((200, body)) => Some(body),
        _ => None,
    }
}

fn base64(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn base64_standard() {
        assert_eq!(super::base64(b"riot:abc"), "cmlvdDphYmM=");
        assert_eq!(super::base64(b"riot:ab"), "cmlvdDphYg==");
        assert_eq!(super::base64(b"riot:a"), "cmlvdDph");
        assert_eq!(super::base64(b""), "");
    }
}
