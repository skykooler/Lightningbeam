use crate::error::{Error, Result};
use crate::oauth::{authorize_url, Config, LoopbackServer, Prompt};
use crate::pkce::{new_pkce, random_state};
use crate::store::{now_secs, TokenStore, Tokens};
use crate::types::{Feed, Model, Page, Tone};
use serde::Deserialize;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;
use std::time::Duration;
use url::Url;

/// NAM models are a few MB at most; refuse anything absurd.
const MAX_MODEL_BYTES: u64 = 64 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
/// Tone images are ~100-300 KB JPEGs; refuse anything absurd.
const MAX_IMAGE_BYTES: u64 = 8 * 1024 * 1024;

/// Outcome of a completed browser sign-in.
#[derive(Debug, Clone)]
pub struct SignIn {
    /// The tone the user picked (Select / Load flows), if any.
    pub tone_id: Option<u64>,
    /// The user closed the TONE3000 window after signing in, without choosing.
    pub canceled: bool,
}

pub struct Client {
    cfg: Config,
    agent: ureq::Agent,
    /// Never follows redirects on its own, so credentials can't leak to another host.
    download_agent: ureq::Agent,
    store: TokenStore,
    tokens: Mutex<Option<Tokens>>,
}

fn agent(redirects: u32) -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(redirects)
        .max_redirects_will_error(false)
        .timeout_global(Some(Duration::from_secs(60)))
        .user_agent("Lightningbeam")
        .build()
        .into()
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: String,
    #[serde(default)]
    expires_in: u64,
    #[serde(default)]
    scope: String,
}

#[derive(Deserialize)]
struct OAuthError {
    error: String,
    #[serde(default)]
    error_description: Option<String>,
}

impl Client {
    pub fn new(cfg: Config, store: TokenStore) -> Self {
        let tokens = store.load();
        Self { cfg, agent: agent(5), download_agent: agent(0), store, tokens: Mutex::new(tokens) }
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn is_signed_in(&self) -> bool {
        self.tokens.lock().unwrap().is_some()
    }

    /// Forget the signed-in user. (Callers should also offer to delete downloaded models,
    /// since the API terms ask apps to delete a user's data when they revoke access.)
    pub fn sign_out(&self) -> Result<()> {
        *self.tokens.lock().unwrap() = None;
        self.store.clear()
    }

    // ---------------------------------------------------------------- sign-in

    /// Run the browser sign-in. Blocks until the browser returns, `timeout` passes or
    /// `cancel` is set, so run it on a worker thread.
    ///
    /// `open_url` is called once with the URL the user must visit (open it in their browser).
    pub fn sign_in(
        &self,
        prompt: Prompt,
        open_url: impl FnOnce(&str),
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<SignIn> {
        // Bind first so a busy port is reported before the user is sent to the browser.
        let mut server = LoopbackServer::bind(&self.cfg)?;
        let pkce = new_pkce();
        let state = random_state();
        open_url(&authorize_url(&self.cfg, &prompt, &state, &pkce.challenge));

        let cb = server.wait(&state, timeout, cancel)?;
        if let Some(e) = cb.error {
            return Err(Error::OAuth(e));
        }
        let Some(code) = cb.code else {
            // Closed the window before signing in.
            return if cb.canceled { Err(Error::Canceled) } else { Err(Error::OAuth("no authorization code returned".into())) };
        };
        let tokens = self.token_request(&[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("code_verifier", &pkce.verifier),
            ("redirect_uri", &self.cfg.redirect_uri),
            ("client_id", &self.cfg.client_id),
        ])?;
        self.store.save(&tokens)?;
        *self.tokens.lock().unwrap() = Some(tokens);
        Ok(SignIn { tone_id: cb.tone_id, canceled: cb.canceled })
    }

    fn token_request(&self, form: &[(&str, &str)]) -> Result<Tokens> {
        let mut resp = self
            .agent
            .post(&format!("{}/oauth/token", self.cfg.api_base))
            .send_form(form.iter().copied())?;
        let status = resp.status().as_u16();
        let body = resp.body_mut().read_to_string()?;
        if !(200..300).contains(&status) {
            return Err(match serde_json::from_str::<OAuthError>(&body) {
                Ok(e) if e.error == "invalid_grant" => Error::Unauthenticated,
                Ok(e) => Error::OAuth(e.error_description.unwrap_or(e.error)),
                Err(_) => Error::Status { code: status, body },
            });
        }
        let t: TokenResponse = serde_json::from_str(&body)?;
        Ok(Tokens {
            access_token: t.access_token,
            refresh_token: t.refresh_token,
            expires_at: now_secs() + t.expires_in,
            scope: t.scope,
        })
    }

    /// A valid access token, refreshing it first if it is (nearly) expired. The lock is held
    /// across the refresh because refresh tokens are single-use.
    fn access_token(&self) -> Result<String> {
        let mut guard = self.tokens.lock().unwrap();
        let current = guard.clone().ok_or(Error::Unauthenticated)?;
        if !current.needs_refresh() {
            return Ok(current.access_token);
        }
        match self.token_request(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", &current.refresh_token),
            ("client_id", &self.cfg.client_id),
        ]) {
            Ok(mut fresh) => {
                if fresh.refresh_token.is_empty() {
                    fresh.refresh_token = current.refresh_token;
                }
                self.store.save(&fresh)?;
                let token = fresh.access_token.clone();
                *guard = Some(fresh);
                Ok(token)
            }
            Err(Error::Unauthenticated) => {
                // Refresh token expired or revoked: require a fresh sign-in.
                *guard = None;
                let _ = self.store.clear();
                Err(Error::Unauthenticated)
            }
            Err(e) => Err(e),
        }
    }

    /// Treat the current access token as expired so the next call refreshes it.
    fn expire_access_token(&self) {
        if let Some(t) = self.tokens.lock().unwrap().as_mut() {
            t.expires_at = 0;
        }
    }

    // ------------------------------------------------------------------- API

    fn url(&self, path: &str, query: &[(&str, String)]) -> String {
        let mut u = Url::parse(&format!("{}{}", self.cfg.api_base, path)).expect("api_base is a valid URL");
        if !query.is_empty() {
            u.query_pairs_mut().extend_pairs(query.iter().map(|(k, v)| (*k, v.as_str())));
        }
        u.into()
    }

    fn get_text(&self, url: &str) -> Result<String> {
        for attempt in 0..2 {
            let token = self.access_token()?;
            let mut resp = self.agent.get(url).header("Authorization", &format!("Bearer {token}")).call()?;
            let status = resp.status().as_u16();
            let retry_after = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok());
            let body = resp.body_mut().read_to_string()?;
            match status {
                200..=299 => return Ok(body),
                401 if attempt == 0 => self.expire_access_token(),
                401 => return Err(Error::Unauthenticated),
                403 => return Err(Error::Forbidden),
                404 => return Err(Error::NotFound),
                429 => return Err(Error::RateLimited { retry_after }),
                code => return Err(Error::Status { code, body }),
            }
        }
        Err(Error::Unauthenticated)
    }

    fn get_json<T: serde::de::DeserializeOwned>(&self, path: &str, query: &[(&str, String)]) -> Result<T> {
        Ok(serde_json::from_str(&self.get_text(&self.url(path, query))?)?)
    }

    /// Currently trending tones (max 10). `gear` filters to one gear type, e.g. `"amp"`.
    pub fn trending(&self, gear: Option<&str>) -> Result<Vec<Tone>> {
        let q: Vec<_> = gear.map(|g| ("gear", g.to_string())).into_iter().collect();
        Ok(self.get_json::<Feed<Tone>>("/tones/trending", &q)?.data)
    }

    /// The 10 most recently published tones.
    pub fn latest(&self) -> Result<Vec<Tone>> {
        Ok(self.get_json::<Feed<Tone>>("/tones/latest", &[])?.data)
    }

    pub fn favorited(&self, page: u32, page_size: u32, gear: Option<&str>) -> Result<Page<Tone>> {
        self.get_json("/tones/favorited", &list_query(page, page_size, gear))
    }

    pub fn downloaded(&self, page: u32, page_size: u32, gear: Option<&str>) -> Result<Page<Tone>> {
        self.get_json("/tones/downloaded", &list_query(page, page_size, gear))
    }

    /// Details of one tone (title, creator, license, images).
    pub fn tone(&self, tone_id: u64) -> Result<Tone> {
        self.get_json(&format!("/tones/{tone_id}"), &[])
    }

    /// Models in a tone for an architecture (`"1"`, `"2"` or `"custom"`; TONE3000's default is A2).
    pub fn models(&self, tone_id: u64, architecture: &str) -> Result<Vec<Model>> {
        let q = [
            ("tone_id", tone_id.to_string()),
            ("architecture", architecture.to_string()),
            ("page_size", "300".to_string()),
        ];
        Ok(self.get_json::<Page<Model>>("/models", &q)?.data)
    }

    // ---------------------------------------------------------------- images

    /// Fetch a tone image (public, no credentials sent). Only https URLs on tone3000.com
    /// hosts are accepted, so a hostile response can't make the app fetch arbitrary URLs.
    pub fn fetch_image(&self, url: &str) -> Result<Vec<u8>> {
        let parsed = Url::parse(url).map_err(|e| Error::Parse(format!("image url: {e}")))?;
        check_image_url(&parsed)?;
        let mut resp = self.agent.get(parsed.as_str()).call()?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(Error::Status { code: status, body: String::new() });
        }
        Ok(resp.body_mut().with_config().limit(MAX_IMAGE_BYTES).read_to_vec()?)
    }

    // -------------------------------------------------------------- download

    /// Download one model to `dest` (atomically: written to a temp file, validated, renamed).
    /// Only call this for a model the user asked for. Returns the size in bytes.
    ///
    /// The bearer token is sent only to the host `model_url` names; redirects are followed by
    /// hand and the token is dropped if one leaves that host. Plain HTTP is refused except
    /// for loopback (tests).
    pub fn download_model(&self, model: &Model, dest: &Path) -> Result<u64> {
        let token = self.access_token()?;
        let mut url = Url::parse(&model.model_url).map_err(|e| Error::Parse(format!("model_url: {e}")))?;
        let origin_host = url.host_str().map(str::to_string);

        let mut resp = None;
        for _ in 0..=MAX_REDIRECTS {
            check_download_url(&url)?;
            let mut req = self.download_agent.get(url.as_str());
            if url.host_str().map(str::to_string) == origin_host {
                req = req.header("Authorization", &format!("Bearer {token}"));
            }
            let r = req.call()?;
            let status = r.status().as_u16();
            if (300..400).contains(&status) {
                let loc = r
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| Error::Parse("redirect without Location".into()))?;
                url = url.join(loc).map_err(|e| Error::Parse(format!("bad redirect: {e}")))?;
                continue;
            }
            match status {
                200..=299 => {
                    resp = Some(r);
                    break;
                }
                401 => return Err(Error::Unauthenticated),
                403 => return Err(Error::Forbidden),
                404 => return Err(Error::NotFound),
                429 => return Err(Error::RateLimited { retry_after: None }),
                code => return Err(Error::Status { code, body: String::new() }),
            }
        }
        let mut resp = resp.ok_or_else(|| Error::Http("too many redirects".into()))?;

        if let Some(dir) = dest.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = dest.with_extension("nam.part");
        let result = (|| -> Result<u64> {
            let mut reader = resp.body_mut().with_config().limit(MAX_MODEL_BYTES).reader();
            let mut file = std::fs::File::create(&tmp)?;
            let n = std::io::copy(&mut reader, &mut file)?;
            drop(file);
            validate_nam_file(&tmp)?;
            std::fs::rename(&tmp, dest)?;
            Ok(n)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }
}

fn list_query(page: u32, page_size: u32, gear: Option<&str>) -> Vec<(&'static str, String)> {
    let mut q = vec![("page", page.max(1).to_string()), ("page_size", page_size.clamp(1, 100).to_string())];
    if let Some(g) = gear {
        q.push(("gear", g.to_string()));
    }
    q
}

fn check_download_url(url: &Url) -> Result<()> {
    let loopback = matches!(url.host_str(), Some("127.0.0.1") | Some("localhost") | Some("[::1]"));
    match url.scheme() {
        "https" => Ok(()),
        "http" if loopback => Ok(()),
        s => Err(Error::Parse(format!("refusing to download over {s}"))),
    }
}

fn check_image_url(url: &Url) -> Result<()> {
    check_download_url(url)?;
    let host = url.host_str().unwrap_or("");
    let ok = host == "tone3000.com"
        || host.ends_with(".tone3000.com")
        || matches!(host, "127.0.0.1" | "localhost" | "[::1]"); // loopback: tests only reach here via http
    if ok {
        Ok(())
    } else {
        Err(Error::Parse(format!("refusing to fetch images from {host}")))
    }
}

/// A `.nam` file is a JSON object; reject HTML error pages and other junk before it
/// reaches the model loader.
fn validate_nam_file(path: &Path) -> Result<()> {
    let mut head = [0u8; 64];
    let n = std::fs::File::open(path)?.read(&mut head)?;
    let first = head[..n].iter().find(|b| !b.is_ascii_whitespace());
    if first == Some(&b'{') {
        Ok(())
    } else {
        Err(Error::Parse("downloaded file is not a NAM model".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;

    type Log = Arc<Mutex<Vec<String>>>;

    /// Tiny HTTP server: replies to every request with `handler(raw_request)`.
    fn mock(handler: impl Fn(&str) -> String + Send + 'static) -> (u16, Log) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let log: Log = Arc::default();
        let log2 = log.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                // Read the headers, then as much body as Content-Length promises.
                let mut data = Vec::new();
                let mut chunk = [0u8; 2048];
                loop {
                    let n = s.read(&mut chunk).unwrap_or(0);
                    data.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&data).to_string();
                    let Some(split) = text.find("\r\n\r\n") else {
                        if n == 0 { break } else { continue }
                    };
                    let want = text[..split]
                        .to_lowercase()
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:").and_then(|v| v.trim().parse::<usize>().ok()))
                        .unwrap_or(0);
                    if n == 0 || data.len() >= split + 4 + want {
                        break;
                    }
                }
                let req = String::from_utf8_lossy(&data).to_string();
                let resp = handler(&req);
                log2.lock().unwrap().push(req);
                let _ = s.write_all(resp.as_bytes());
            }
        });
        (port, log)
    }

    fn http(status: &str, extra: &str, body: &str) -> String {
        format!("HTTP/1.1 {status}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
    }

    fn client(api_port: u16, name: &str) -> (Client, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("t3k-client-{name}-{}", std::process::id()));
        let cfg = Config { api_base: format!("http://127.0.0.1:{api_port}/api/v1"), ..Config::lightningbeam() };
        let store = TokenStore::new(dir.join("tokens.json"));
        store
            .save(&Tokens { access_token: "tok1".into(), refresh_token: "ref1".into(), expires_at: now_secs() + 3600, scope: "read".into() })
            .unwrap();
        (Client::new(cfg, store), dir)
    }

    #[test]
    fn unauthenticated_without_tokens() {
        let c = Client::new(Config::lightningbeam(), TokenStore::new(std::env::temp_dir().join("t3k-none/none.json")));
        assert!(matches!(c.latest(), Err(Error::Unauthenticated)));
    }

    #[test]
    fn bearer_sent_and_feed_parsed() {
        let (port, log) = mock(|_| http("200 OK", "Content-Type: application/json\r\n", r#"{"data":[{"id":1,"title":"A"},{"id":2,"title":"B"}]}"#));
        let (c, dir) = client(port, "feed");
        let tones = c.trending(Some("amp")).unwrap();
        assert_eq!(tones.len(), 2);
        let req = log.lock().unwrap()[0].clone();
        assert!(req.starts_with("GET /api/v1/tones/trending?gear=amp "), "{req}");
        assert!(req.to_lowercase().contains("authorization: bearer tok1"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn status_codes_map_to_errors() {
        for (status, extra, check) in [
            ("403 Forbidden", "", "Forbidden"),
            ("404 Not Found", "", "NotFound"),
            ("429 Too Many Requests", "Retry-After: 7\r\n", "RateLimited"),
            ("500 Internal Server Error", "", "Status"),
        ] {
            let (port, _) = mock(move |_| http(status, extra, "{}"));
            let (c, dir) = client(port, "status");
            let err = c.tone(1).unwrap_err();
            match (check, &err) {
                ("Forbidden", Error::Forbidden) | ("NotFound", Error::NotFound) | ("Status", Error::Status { .. }) => {}
                ("RateLimited", Error::RateLimited { retry_after: Some(7) }) => {}
                _ => panic!("{status}: got {err:?}"),
            }
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn expired_token_is_refreshed_and_rotated_token_saved() {
        let (port, log) = mock(|req| {
            if req.starts_with("POST /api/v1/oauth/token") {
                http("200 OK", "", r#"{"access_token":"tok2","refresh_token":"ref2","token_type":"bearer","expires_in":3600,"scope":"read"}"#)
            } else {
                http("200 OK", "", r#"{"data":[]}"#)
            }
        });
        let (c, dir) = client(port, "refresh");
        c.expire_access_token();
        c.latest().unwrap();
        let log = log.lock().unwrap();
        assert!(log[0].contains("grant_type=refresh_token") && log[0].contains("refresh_token=ref1"));
        assert!(log[0].contains("client_id=t3k_pub_"));
        assert!(log[1].to_lowercase().contains("authorization: bearer tok2"));
        // Rotated refresh token was persisted.
        assert_eq!(TokenStore::new(dir.join("tokens.json")).load().unwrap().refresh_token, "ref2");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn invalid_grant_signs_the_user_out() {
        let (port, _) = mock(|_| http("400 Bad Request", "", r#"{"error":"invalid_grant"}"#));
        let (c, dir) = client(port, "revoked");
        c.expire_access_token();
        assert!(matches!(c.latest(), Err(Error::Unauthenticated)));
        assert!(!c.is_signed_in());
        assert!(TokenStore::new(dir.join("tokens.json")).load().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn download_writes_validated_file_atomically() {
        let (port, log) = mock(|_| http("200 OK", "", r#"{"version":"0.5.4","architecture":"WaveNet"}"#));
        let (c, dir) = client(port, "dl");
        let model = Model { id: 9, tone_id: 3, name: "m".into(), model_url: format!("http://127.0.0.1:{port}/files/m.nam"), size: None, architecture_version: None };
        let dest = dir.join("cache/3/9.nam");
        let n = c.download_model(&model, &dest).unwrap();
        assert!(n > 10);
        assert!(std::fs::read_to_string(&dest).unwrap().starts_with('{'));
        assert!(!dest.with_extension("nam.part").exists());
        assert!(log.lock().unwrap()[0].to_lowercase().contains("authorization: bearer tok1"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn download_rejects_non_nam_and_leaves_nothing_behind() {
        let (port, _) = mock(|_| http("200 OK", "", "<html>sign in</html>"));
        let (c, dir) = client(port, "html");
        let model = Model { id: 1, tone_id: 1, name: "m".into(), model_url: format!("http://127.0.0.1:{port}/x"), size: None, architecture_version: None };
        let dest = dir.join("cache/1/1.nam");
        assert!(c.download_model(&model, &dest).is_err());
        assert!(!dest.exists() && !dest.with_extension("nam.part").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn download_never_sends_token_to_a_redirect_target_on_another_host() {
        // Target reached via "localhost" while the original host is "127.0.0.1".
        let (target_port, target_log) = mock(|_| http("200 OK", "", r#"{"ok":true}"#));
        let (port, _) = mock(move |_| {
            http("302 Found", &format!("Location: http://localhost:{target_port}/signed\r\n"), "")
        });
        let (c, dir) = client(port, "redir");
        let model = Model { id: 1, tone_id: 1, name: "m".into(), model_url: format!("http://127.0.0.1:{port}/x"), size: None, architecture_version: None };
        c.download_model(&model, &dir.join("cache/1/1.nam")).unwrap();
        let req = target_log.lock().unwrap()[0].to_lowercase();
        assert!(req.starts_with("get /signed"), "{req}");
        assert!(!req.contains("authorization"), "token leaked to redirect target: {req}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn fetch_image_returns_bytes_without_credentials_and_checks_host() {
        let (port, log) = mock(|_| http("200 OK", "Content-Type: image/jpeg\r\n", "JPEGDATA"));
        let (c, dir) = client(port, "img");
        assert_eq!(c.fetch_image(&format!("http://127.0.0.1:{port}/a.jpg")).unwrap(), b"JPEGDATA");
        assert!(!log.lock().unwrap()[0].to_lowercase().contains("authorization"));
        for bad in ["https://evil.example/a.jpg", "https://tone3000.com.evil.example/a.jpg", "http://assets.tone3000.com/a.jpg", "file:///etc/passwd"] {
            assert!(c.fetch_image(bad).is_err(), "{bad}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn download_refuses_plain_http_to_remote_hosts() {
        let (c, dir) = client(1, "http");
        let model = Model { id: 1, tone_id: 1, name: "m".into(), model_url: "http://example.com/x.nam".into(), size: None, architecture_version: None };
        assert!(matches!(c.download_model(&model, &dir.join("a.nam")), Err(Error::Parse(_))));
        let _ = std::fs::remove_dir_all(dir);
    }
}
