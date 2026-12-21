use crate::error::{Error, Result};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use url::Url;

/// Static client configuration.
#[derive(Debug, Clone)]
pub struct Config {
    /// Publishable key (`t3k_pub_...`). Safe to ship; the secret key must never be.
    pub client_id: String,
    /// Must be registered in the TONE3000 account settings. Loopback with a fixed port.
    pub redirect_uri: String,
    /// API root, normally `https://www.tone3000.com/api/v1`.
    pub api_base: String,
}

impl Config {
    pub const API_BASE: &'static str = "https://www.tone3000.com/api/v1";

    /// Lightningbeam's registered client.
    pub fn lightningbeam() -> Self {
        Self {
            client_id: "t3k_pub_f0LjIdyc_8ElcYa3QHO8sA3rrJTQhY1O".to_string(),
            redirect_uri: "http://127.0.0.1:2549/callback".to_string(),
            api_base: Self::API_BASE.to_string(),
        }
    }

    /// `host:port` to listen on, taken from `redirect_uri`.
    pub fn loopback_addr(&self) -> Result<SocketAddr> {
        let u = Url::parse(&self.redirect_uri).map_err(|e| Error::OAuth(format!("bad redirect_uri: {e}")))?;
        if u.scheme() != "http" {
            return Err(Error::OAuth("redirect_uri must be an http loopback URL".into()));
        }
        let ip: std::net::IpAddr = match u.host_str() {
            Some("localhost") => [127, 0, 0, 1].into(),
            Some(h) => h.parse().map_err(|_| Error::OAuth("redirect_uri host must be a loopback IP".into()))?,
            None => return Err(Error::OAuth("redirect_uri has no host".into())),
        };
        if !ip.is_loopback() {
            return Err(Error::OAuth("redirect_uri must be a loopback address".into()));
        }
        let port = u.port().ok_or_else(|| Error::OAuth("redirect_uri needs an explicit port".into()))?;
        Ok(SocketAddr::new(ip, port))
    }

    fn redirect_path(&self) -> String {
        Url::parse(&self.redirect_uri).map(|u| u.path().to_string()).unwrap_or_else(|_| "/".into())
    }
}

/// Filters for the TONE3000 browse UI (`prompt=select_tone`).
#[derive(Debug, Clone, Default)]
pub struct SelectOptions {
    /// `amp`, `amp-cab`, `pedal`, `outboard`, `cab`, `space`, `experimental`.
    pub gears: Vec<String>,
    /// `nam`, `ir`, ...
    pub format: Option<String>,
    /// `1`, `2` or `custom`. TONE3000 defaults to `2` (A2) when omitted.
    pub architecture: Option<String>,
    pub calibrated: bool,
    /// Show the menubar with a close button (reports `canceled=true`).
    pub menubar: bool,
    /// Let the user audition tones in the browser.
    pub preview: bool,
}

#[derive(Debug, Clone)]
pub enum Prompt {
    /// Plain sign-in, no tone selection.
    SignIn,
    /// Sign in (if needed), then let the user browse and pick a tone.
    SelectTone(SelectOptions),
    /// Sign in (if needed), then confirm access to a specific tone.
    LoadTone { tone_id: u64, options: SelectOptions },
}

/// Build the URL to open in the user's browser.
pub fn authorize_url(cfg: &Config, prompt: &Prompt, state: &str, code_challenge: &str) -> String {
    let mut u = Url::parse(&format!("{}/oauth/authorize", cfg.api_base)).expect("api_base is a valid URL");
    {
        let mut q = u.query_pairs_mut();
        q.append_pair("client_id", &cfg.client_id)
            .append_pair("redirect_uri", &cfg.redirect_uri)
            .append_pair("response_type", "code")
            .append_pair("code_challenge", code_challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", state);
        let opts = match prompt {
            Prompt::SignIn => None,
            Prompt::SelectTone(o) => {
                q.append_pair("prompt", "select_tone");
                Some(o)
            }
            Prompt::LoadTone { tone_id, options } => {
                q.append_pair("prompt", "load_tone").append_pair("tone_id", &tone_id.to_string());
                Some(options)
            }
        };
        if let Some(o) = opts {
            if !o.gears.is_empty() {
                q.append_pair("gears", &o.gears.join("_"));
            }
            if let Some(f) = &o.format {
                q.append_pair("format", f);
            }
            if let Some(a) = &o.architecture {
                q.append_pair("architecture", a);
            }
            if o.calibrated {
                q.append_pair("calibrated", "true");
            }
            if o.menubar {
                q.append_pair("menubar", "true");
            }
            if o.preview && matches!(prompt, Prompt::SelectTone(_)) {
                q.append_pair("preview", "true");
            }
        }
    }
    u.into()
}

/// What the browser redirect delivered.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Callback {
    pub code: Option<String>,
    /// The tone the user chose (select/load flows). May differ from the requested id.
    pub tone_id: Option<u64>,
    /// The user closed the TONE3000 window with the menubar close button.
    pub canceled: bool,
    pub error: Option<String>,
}

/// Parse the request target of the redirect (`/callback?code=...&state=...`).
/// Returns `Err` if `state` doesn't match, which must be checked before anything else.
pub fn parse_callback(target: &str, expected_state: &str) -> Result<Callback> {
    let u = Url::parse(&format!("http://localhost{target}")).map_err(|e| Error::Parse(e.to_string()))?;
    let mut cb = Callback::default();
    let mut state = None;
    for (k, v) in u.query_pairs() {
        match k.as_ref() {
            "state" => state = Some(v.into_owned()),
            "code" => cb.code = Some(v.into_owned()),
            "tone_id" => cb.tone_id = v.parse().ok(),
            "canceled" => cb.canceled = v == "true",
            "error" => cb.error = Some(v.into_owned()),
            _ => {}
        }
    }
    if state.as_deref() != Some(expected_state) {
        return Err(Error::OAuth("state mismatch".into()));
    }
    Ok(cb)
}

const PAGE: &str = "<!doctype html><meta charset=utf-8><title>Lightningbeam</title>\
<body style=\"font:16px system-ui;text-align:center;margin-top:20vh\">\
<h2>You're connected to TONE3000.</h2><p>You can close this tab and return to Lightningbeam.</p>";

/// One-shot HTTP listener on the registered loopback redirect.
pub struct LoopbackServer {
    /// Only `None` while listening again
    listener: Option<TcpListener>,
    path: String,
    addr: SocketAddr,
}

impl LoopbackServer {
    /// Bind the address from `cfg.redirect_uri`. Fails if the port is taken.
    pub fn bind(cfg: &Config) -> Result<Self> {
        let listener = Self::listen(cfg.loopback_addr()?)?;
        let addr = listener.local_addr()?;
        Ok(Self { listener: Some(listener), path: cfg.redirect_path(), addr })
    }

    fn listen(addr: SocketAddr) -> Result<TcpListener> {
        let listener = TcpListener::bind(addr).map_err(|e| {
            Error::OAuth(format!("could not listen on {addr} for the TONE3000 redirect: {e}"))
        })?;
        listener.set_nonblocking(true)?;
        Ok(listener)
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    /// Wait for the redirect. Requests for other paths, with a foreign `Host`, or with the
    /// wrong `state` are rejected and ignored. Polls `cancel` so the UI can abort.
    pub fn wait(&mut self, expected_state: &str, timeout: Duration, cancel: &AtomicBool) -> Result<Callback> {
        let deadline = Instant::now() + timeout;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Canceled);
            }
            if Instant::now() >= deadline {
                return Err(Error::Timeout);
            }
            let Some(listener) = &self.listener else {
                self.listener = Some(Self::listen(self.addr)?);
                continue;
            };
            match listener.accept() {
                Ok((stream, _)) => {
                    if let Some(cb) = self.handle(stream, expected_state) {
                        return Ok(cb);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(_) => {
                    // iOS takes sockets away from an app that's suspended, such as while the person
                    // gets a code from another app. So close this one and listen again.
                    self.listener = None;
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }

    /// Returns the callback if this request was the genuine redirect.
    fn handle(&self, mut stream: TcpStream, expected_state: &str) -> Option<Callback> {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        while buf.len() < 8192 && !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        let text = String::from_utf8_lossy(&buf);
        let mut lines = text.split("\r\n");
        let request_line = lines.next().unwrap_or("");
        let mut parts = request_line.split(' ');
        let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));

        // Defend against DNS rebinding: only accept requests addressed to loopback.
        let host_ok = lines
            .filter_map(|l| l.split_once(':'))
            .find(|(k, _)| k.eq_ignore_ascii_case("host"))
            .map(|(_, v)| {
                let host = v.trim();
                let name = host.rsplit_once(':').map(|(h, _)| h).unwrap_or(host);
                matches!(name, "127.0.0.1" | "localhost" | "[::1]")
            })
            .unwrap_or(false);

        let path_ok = target.split('?').next() == Some(self.path.as_str());
        if method != "GET" || !host_ok || !path_ok {
            respond(&mut stream, "404 Not Found", "Not found");
            return None;
        }
        match parse_callback(target, expected_state) {
            Ok(cb) => {
                respond(&mut stream, "200 OK", PAGE);
                Some(cb)
            }
            Err(_) => {
                respond(&mut stream, "400 Bad Request", "Invalid sign-in response.");
                None
            }
        }
    }
}

fn respond(stream: &mut TcpStream, status: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_on(port: u16) -> Config {
        Config { redirect_uri: format!("http://127.0.0.1:{port}/callback"), ..Config::lightningbeam() }
    }

    #[test]
    fn authorize_url_has_required_params() {
        let cfg = Config::lightningbeam();
        let opts = SelectOptions { gears: vec!["amp".into(), "amp-cab".into()], format: Some("nam".into()), menubar: true, preview: true, ..Default::default() };
        let url = Url::parse(&authorize_url(&cfg, &Prompt::SelectTone(opts), "st", "ch")).unwrap();
        let q: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(url.path(), "/api/v1/oauth/authorize");
        assert_eq!(q["client_id"], cfg.client_id);
        assert_eq!(q["redirect_uri"], "http://127.0.0.1:2549/callback");
        assert_eq!(q["response_type"], "code");
        assert_eq!(q["code_challenge_method"], "S256");
        assert_eq!(q["code_challenge"], "ch");
        assert_eq!(q["state"], "st");
        assert_eq!(q["prompt"], "select_tone");
        assert_eq!(q["gears"], "amp_amp-cab");
        assert_eq!(q["format"], "nam");
        assert_eq!(q["menubar"], "true");
        assert_eq!(q["preview"], "true");
        assert!(!q.contains_key("architecture"), "leave default (A2) to the server");
    }

    #[test]
    fn plain_sign_in_has_no_prompt_and_load_tone_has_id() {
        let cfg = Config::lightningbeam();
        let q = |p: &Prompt| -> std::collections::HashMap<String, String> {
            Url::parse(&authorize_url(&cfg, p, "s", "c")).unwrap().query_pairs().into_owned().collect()
        };
        assert!(!q(&Prompt::SignIn).contains_key("prompt"));
        let l = q(&Prompt::LoadTone { tone_id: 99, options: SelectOptions { preview: true, ..Default::default() } });
        assert_eq!(l["prompt"], "load_tone");
        assert_eq!(l["tone_id"], "99");
        assert!(!l.contains_key("preview"), "preview is select_tone only");
    }

    #[test]
    fn callback_parsing() {
        let cb = parse_callback("/callback?code=abc&state=S&tone_id=123", "S").unwrap();
        assert_eq!(cb.code.as_deref(), Some("abc"));
        assert_eq!(cb.tone_id, Some(123));
        assert!(!cb.canceled);

        let cb = parse_callback("/callback?state=S&canceled=true", "S").unwrap();
        assert!(cb.canceled && cb.code.is_none());

        let cb = parse_callback("/callback?state=S&error=access_denied", "S").unwrap();
        assert_eq!(cb.error.as_deref(), Some("access_denied"));

        assert!(parse_callback("/callback?code=abc&state=WRONG", "S").is_err());
        assert!(parse_callback("/callback?code=abc", "S").is_err());
    }

    #[test]
    fn loopback_addr_must_be_loopback() {
        assert!(Config::lightningbeam().loopback_addr().is_ok());
        let bad = Config { redirect_uri: "http://evil.example:80/cb".into(), ..Config::lightningbeam() };
        assert!(bad.loopback_addr().is_err());
        let https = Config { redirect_uri: "https://127.0.0.1:2549/cb".into(), ..Config::lightningbeam() };
        assert!(https.loopback_addr().is_err());
        let noport = Config { redirect_uri: "http://127.0.0.1/cb".into(), ..Config::lightningbeam() };
        assert!(noport.loopback_addr().is_err());
    }

    fn get(port: u16, target: &str, host: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(s, "GET {target} HTTP/1.1\r\nHost: {host}\r\n\r\n").unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    }

    #[test]
    fn loopback_server_ignores_junk_and_returns_genuine_callback() {
        let mut server = LoopbackServer::bind(&cfg_on(0)).unwrap();
        let port = server.port();
        let client = std::thread::spawn(move || {
            assert!(get(port, "/favicon.ico", "127.0.0.1").contains("404"));
            assert!(get(port, "/callback?code=x&state=WRONG", "127.0.0.1").contains("400"));
            assert!(get(port, "/callback?code=x&state=S", "attacker.example").contains("404"));
            assert!(get(port, "/callback?code=good&state=S&tone_id=5", &format!("127.0.0.1:{port}")).contains("200"));
        });
        let cb = server.wait("S", Duration::from_secs(10), &AtomicBool::new(false)).unwrap();
        client.join().unwrap();
        assert_eq!(cb.code.as_deref(), Some("good"));
        assert_eq!(cb.tone_id, Some(5));
    }

    #[test]
    fn loopback_server_times_out_and_cancels() {
        let mut server = LoopbackServer::bind(&cfg_on(0)).unwrap();
        let r = server.wait("S", Duration::from_millis(150), &AtomicBool::new(false));
        assert!(matches!(r, Err(Error::Timeout)));
        let r = server.wait("S", Duration::from_secs(5), &AtomicBool::new(true));
        assert!(matches!(r, Err(Error::Canceled)));
    }
}
