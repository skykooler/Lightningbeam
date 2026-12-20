//! Manual end-to-end check against the real TONE3000 API.
//!
//!     cargo run -p tone3000 --example try_it
//!
//! Prints a URL to open in your browser to sign in and pick a tone, then lists that tone's A2 models and
//! downloads the first one into a temp directory. Tokens are stored in the normal location
//! (delete them with `cargo run -p tone3000 --example try_it -- signout`).

use std::sync::atomic::AtomicBool;
use std::time::Duration;
use tone3000::*;

fn main() {
    let cfg = Config::lightningbeam();
    let path = default_token_path().expect("no config dir");
    let client = Client::new(cfg, TokenStore::new(path.clone()));

    if std::env::args().nth(1).as_deref() == Some("signout") {
        client.sign_out().unwrap();
        println!("signed out ({} removed)", path.display());
        return;
    }

    println!("Starting sign-in (listening on {})...", client.config().redirect_uri);
    let opts = SelectOptions {
        gears: vec!["amp".into(), "amp-cab".into()],
        format: Some("nam".into()),
        menubar: true,
        ..Default::default()
    };
    let result = client
        .sign_in(
            Prompt::SelectTone(opts),
            |url| println!("Open this URL in your browser:\n\n{url}\n\nWaiting for sign-in..."),
            Duration::from_secs(300),
            &AtomicBool::new(false),
        )
        .unwrap_or_else(|e| panic!("sign-in failed: {e}"));
    println!("sign-in ok: {result:?}");

    match client.trending(Some("amp")) {
        Ok(t) => println!("trending amps: {}", t.iter().map(|t| t.title.as_str()).collect::<Vec<_>>().join(", ")),
        Err(e) => println!("trending failed: {e}"),
    }

    let Some(tone_id) = result.tone_id else { return println!("no tone chosen") };
    match client.tone(tone_id) {
        Ok(t) => println!("tone {}: {:?} by {:?} [{}]", t.id, t.title, t.creator(), t.license_label()),
        Err(e) => println!("tone details failed (maybe not available to indie clients): {e}"),
    }
    let models = client.models(tone_id, "2").unwrap_or_else(|e| panic!("models failed: {e}"));
    for m in &models {
        println!("  model {} {:?} size={:?} arch={:?}", m.id, m.name, m.size, m.architecture_version);
    }
    if let Some(m) = models.first() {
        let dest = std::env::temp_dir().join("tone3000-try-it").join(format!("{}.nam", m.id));
        let n = client.download_model(m, &dest).unwrap_or_else(|e| panic!("download failed: {e}"));
        println!("downloaded {n} bytes to {}", dest.display());
    }
}
