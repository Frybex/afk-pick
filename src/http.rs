//! Client HTTPS minimal vers le client League, via WinHTTP (fourni par Windows) :
//! aucune bibliothèque TLS embarquée, l'exécutable reste petit.

use std::ffi::c_void;
use std::ptr::{null, null_mut};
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
    _session: Handle,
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
        // Délais : résolution, connexion, envoi, réception (ms).
        unsafe { WinHttpSetTimeouts(session.0, 2000, 2000, 5000, 5000) };
        let connect = Handle(unsafe { WinHttpConnect(session.0, host.as_ptr(), port, 0) });
        if connect.0.is_null() {
            return None;
        }
        Some(Client { connect, _session: session, headers: wide(headers), ignore_cert })
    }

    /// Envoie une requête. Ok((code HTTP, corps)) ; Err si le client ne répond pas
    /// ou si la réponse dépasse `max_bytes`.
    pub fn request(&self, method: &str, path: &str, body: Option<&[u8]>, max_bytes: usize) -> Result<(u32, Vec<u8>), ()> {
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
            if self.ignore_cert {
                let flags: u32 = SECURITY_FLAG_IGNORE_UNKNOWN_CA
                    | SECURITY_FLAG_IGNORE_CERT_CN_INVALID
                    | SECURITY_FLAG_IGNORE_CERT_DATE_INVALID
                    | SECURITY_FLAG_IGNORE_CERT_WRONG_USAGE;
                WinHttpSetOption(req.0, WINHTTP_OPTION_SECURITY_FLAGS, &flags as *const u32 as *const c_void, 4);
            }
            let (ptr, len) = match body {
                Some(b) => (b.as_ptr() as *const c_void, b.len() as u32),
                None => (null(), 0),
            };
            if WinHttpSendRequest(req.0, self.headers.as_ptr(), u32::MAX, ptr, len, len, 0) == 0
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
            let mut out = Vec::new();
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

/// GET sur une adresse https:// publique (certificat vérifié normalement, redirections suivies).
/// Abandonne dès que la réponse dépasse `max_bytes`.
pub fn get_url(url: &str, accept: &str, max_bytes: usize) -> Option<Vec<u8>> {
    let rest = url.strip_prefix("https://")?;
    let (host, path) = rest.split_once('/').map(|(h, p)| (h, format!("/{p}"))).unwrap_or((rest, "/".into()));
    let client = Client::new(host, 443, &format!("Accept: {accept}\r\n"), false)?;
    match client.request("GET", &path, None, max_bytes) {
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
