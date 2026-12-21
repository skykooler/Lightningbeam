//! The "Browse TONE3000" window: sign-in, browse tabs, tone details and model download.
//!
//! All network work runs on short-lived worker threads that report back through an mpsc channel;
//! the UI only ever reads state, so a slow or failing network never blocks a frame.

use super::{client, display_name, logo, thumbs, write_sidecar};
use crate::system;
use daw_backend::audio::node_graph::nam_cache;
use eframe::egui;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;
use tone3000::{CachedModelInfo, Error, Model, Prompt, SelectOptions, SignIn, Tone};

/// The amp node a model is being chosen for: (frontend node id, backend node id).
pub type Target = (egui_node_graph2::NodeId, u32);

/// Result handed back to the node graph pane once a model is downloaded and ready to load.
pub struct Chosen {
    pub target: Target,
    /// `tone3000:<tone>/<model>` reference to load and store in the project.
    pub reference: String,
    pub display_name: String,
}

const MAX_THUMBS_IN_FLIGHT: usize = 4;
const LIST_PAGE_SIZE: u32 = 30;
/// How long to wait for the browser. Where the page is part of the app, closing it is what ends the
/// wait, so this only has to be long enough to browse the whole catalog.
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(if system::SIGNS_IN_ON_THE_WEB { 3600 } else { 300 });

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Tab {
    Trending,
    Latest,
    Favorites,
    Downloaded,
}

impl Tab {
    const ALL: [Tab; 4] = [Tab::Trending, Tab::Latest, Tab::Favorites, Tab::Downloaded];
    fn label(self) -> &'static str {
        match self {
            Tab::Trending => "Trending",
            Tab::Latest => "Latest",
            Tab::Favorites => "Favorites",
            Tab::Downloaded => "Downloaded",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Gear {
    Amps,
    AmpCabs,
    Pedals,
    All,
}

impl Gear {
    const ALL: [Gear; 4] = [Gear::Amps, Gear::AmpCabs, Gear::Pedals, Gear::All];
    fn label(self) -> &'static str {
        match self {
            Gear::Amps => "Amps",
            Gear::AmpCabs => "Amp + cab",
            Gear::Pedals => "Pedals",
            Gear::All => "All gear",
        }
    }
    fn param(self) -> Option<&'static str> {
        match self {
            Gear::Amps => Some("amp"),
            Gear::AmpCabs => Some("amp-cab"),
            Gear::Pedals => Some("pedal"),
            Gear::All => None,
        }
    }
}

type ListKey = (Tab, Gear);

enum ListState {
    Loading,
    Loaded { tones: Vec<Tone>, page: u32, total_pages: u32 },
    Error(String),
}

#[derive(Clone, Copy)]
enum SignInPurpose {
    /// Plain sign-in from the splash.
    Plain,
    /// "Browse all on TONE3000": site UI picks a tone.
    Select,
    /// The tone a project referenced is gone: pick a replacement on the site.
    Replace { tone_id: u64 },
}

enum Phase {
    SignedOut,
    SigningIn { url: Option<String>, cancel: Arc<AtomicBool> },
    SignedIn,
}

enum ModelsState {
    Loading,
    Loaded(Vec<Model>),
    Error(String),
}

struct Selected {
    tone: Tone,
    models: ModelsState,
    /// Index into the model list chosen in the advanced dropdown; `None` = best.
    pick: Option<usize>,
}

#[derive(Clone, Copy)]
enum AutoPick {
    /// Download the best model as soon as the list arrives (the user already chose on the site).
    Best,
    /// Re-download one specific model (a project referenced it).
    Model(u64),
}

enum Dl {
    Running,
    Failed(String),
}

enum ThumbSlot {
    Loading,
    Ready(egui::TextureHandle),
    Failed,
}

enum Event {
    SignInUrl(String),
    SignedIn(Result<SignIn, Error>, SignInPurpose),
    List { key: ListKey, page: u32, result: Result<(Vec<Tone>, u32), Error> },
    ToneDetail { tone_id: u64, result: Result<Tone, Error> },
    Models { tone_id: u64, result: Result<Vec<Model>, Error> },
    Downloaded { model_id: u64, result: Result<CachedModelInfo, Error> },
    Thumb { url: String, result: Result<thumbs::Thumb, String> },
}

pub struct Tone3000Window {
    open: bool,
    target: Option<Target>,
    phase: Phase,
    tab: Tab,
    gear: Gear,
    /// Advanced options (becomes the app-wide "advanced" setting later): A1 models and a model-size
    /// picker. Off by default: A2 only, best size chosen automatically.
    advanced: bool,
    include_a1: bool,
    lists: HashMap<ListKey, ListState>,
    selected: Option<Selected>,
    auto: Option<(u64, AutoPick)>,
    dl: HashMap<u64, Dl>,
    thumbs: HashMap<String, ThumbSlot>,
    thumbs_in_flight: usize,
    error: Option<String>,
    /// A project's model that needs re-downloading: (tone id, model id).
    redownload: Option<(u64, u64)>,
    /// Sign-out confirmation: `Some(delete_downloads)`.
    confirm_sign_out: Option<bool>,
    result: Option<Chosen>,
    tx: mpsc::Sender<Event>,
    rx: mpsc::Receiver<Event>,
}

impl Default for Tone3000Window {
    fn default() -> Self {
        Self::new()
    }
}

/// Best model to auto-pick: the "standard" size, else the first.
fn best_model(models: &[Model]) -> Option<usize> {
    models.iter().position(|m| m.size.as_deref() == Some("standard")).or(if models.is_empty() { None } else { Some(0) })
}

fn info_for(tone: &Tone, model: &Model) -> CachedModelInfo {
    let mut info = CachedModelInfo::new(tone, model);
    // When tone details weren't available the title is the "Tone N" placeholder; the model name is better.
    if info.tone_title.is_empty() || info.tone_title == format!("Tone {}", tone.id) {
        info.tone_title = model.name.clone();
    }
    info
}

impl Tone3000Window {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            open: false,
            target: None,
            phase: Phase::SignedOut,
            tab: Tab::Trending,
            gear: Gear::Amps,
            advanced: false,
            include_a1: false,
            lists: HashMap::new(),
            selected: None,
            auto: None,
            dl: HashMap::new(),
            thumbs: HashMap::new(),
            thumbs_in_flight: 0,
            error: None,
            redownload: None,
            confirm_sign_out: None,
            result: None,
            tx,
            rx,
        }
    }

    // ------------------------------------------------------------------ opening

    fn reset_for_open(&mut self, target: Target) {
        self.open = true;
        self.target = Some(target);
        self.lists.clear();
        self.selected = None;
        self.auto = None;
        self.error = None;
        self.redownload = None;
        self.confirm_sign_out = None;
        if !matches!(self.phase, Phase::SigningIn { .. }) {
            self.phase = if client().is_signed_in() { Phase::SignedIn } else { Phase::SignedOut };
        }
    }

    /// Open the browse window for an amp node.
    pub fn open_browse(&mut self, target: Target) {
        self.reset_for_open(target);
    }

    /// Open the window to re-download the model a project references (`tone3000:<tone>/<model>`).
    pub fn open_redownload(&mut self, ctx: &egui::Context, target: Target, reference: &str) {
        self.reset_for_open(target);
        if let Some((tone, model)) = nam_cache::parse_ref(reference) {
            if let (Ok(t), Ok(m)) = (tone.parse::<u64>(), model.parse::<u64>()) {
                self.redownload = Some((t, m));
                if matches!(self.phase, Phase::SignedIn) {
                    self.start_redownload(ctx);
                }
            }
        }
    }

    fn close(&mut self) {
        if let Phase::SigningIn { cancel, .. } = &self.phase {
            cancel.store(true, Ordering::Relaxed);
        }
        if matches!(self.phase, Phase::SigningIn { .. }) {
            self.phase = if client().is_signed_in() { Phase::SignedIn } else { Phase::SignedOut };
        }
        self.open = false;
    }

    // ------------------------------------------------------------------ workers

    fn spawn(&self, ctx: &egui::Context, work: impl FnOnce(&tone3000::Client, &mpsc::Sender<Event>) + Send + 'static) {
        let (tx, ctx, client) = (self.tx.clone(), ctx.clone(), client());
        std::thread::spawn(move || {
            work(&client, &tx);
            ctx.request_repaint();
        });
    }

    fn start_sign_in(&mut self, ctx: &egui::Context, purpose: SignInPurpose) {
        self.error = None;
        let cancel = Arc::new(AtomicBool::new(false));
        self.phase = Phase::SigningIn { url: None, cancel: cancel.clone() };

        let options = SelectOptions {
            gears: vec!["amp".into(), "amp-cab".into()],
            format: Some("nam".into()),
            menubar: true,
            ..Default::default() // architecture omitted: TONE3000 defaults to A2
        };
        let prompt = match purpose {
            SignInPurpose::Plain => Prompt::SignIn,
            SignInPurpose::Select => Prompt::SelectTone(options),
            SignInPurpose::Replace { tone_id } => Prompt::LoadTone { tone_id, options },
        };
        let repaint = ctx.clone();
        self.spawn(ctx, move |c, tx| {
            let (url_tx, closed) = (tx.clone(), cancel.clone());
            let result = c.sign_in(
                prompt,
                move |url| {
                    if system::SIGNS_IN_ON_THE_WEB {
                        system::show_sign_in_page(url, closed);
                        return;
                    }
                    let _ = url_tx.send(Event::SignInUrl(url.to_string()));
                    repaint.request_repaint();
                },
                SIGN_IN_TIMEOUT,
                &cancel,
            );
            system::hide_sign_in_page();
            let _ = tx.send(Event::SignedIn(result, purpose));
        });
    }

    fn start_list(&mut self, ctx: &egui::Context, key: ListKey, page: u32) {
        if page == 1 {
            self.lists.insert(key, ListState::Loading);
        }
        self.spawn(ctx, move |c, tx| {
            let gear = key.1.param();
            let result = match key.0 {
                Tab::Trending => c.trending(gear).map(|t| (t, 1)),
                Tab::Latest => c.latest().map(|t| (t, 1)),
                Tab::Favorites => c.favorited(page, LIST_PAGE_SIZE, gear).map(|p| (p.data, p.total_pages.max(1))),
                Tab::Downloaded => c.downloaded(page, LIST_PAGE_SIZE, gear).map(|p| (p.data, p.total_pages.max(1))),
            };
            let _ = tx.send(Event::List { key, page, result });
        });
    }

    fn start_models(&mut self, ctx: &egui::Context, tone_id: u64) {
        let include_a1 = self.include_a1;
        self.spawn(ctx, move |c, tx| {
            let mut result = c.models(tone_id, "2");
            if include_a1 && matches!(&result, Ok(v) if v.is_empty()) {
                result = c.models(tone_id, "1");
            }
            let _ = tx.send(Event::Models { tone_id, result });
        });
    }

    /// Show a tone that is only known by id (picked on the site, or referenced by a project).
    fn open_tone_by_id(&mut self, ctx: &egui::Context, tone_id: u64, auto: AutoPick) {
        self.selected = Some(Selected { tone: Tone::placeholder(tone_id), models: ModelsState::Loading, pick: None });
        self.auto = Some((tone_id, auto));
        self.spawn(ctx, move |c, tx| {
            let _ = tx.send(Event::ToneDetail { tone_id, result: c.tone(tone_id) });
        });
        self.start_models(ctx, tone_id);
    }

    fn start_redownload(&mut self, ctx: &egui::Context) {
        if let Some((tone_id, model_id)) = self.redownload {
            self.open_tone_by_id(ctx, tone_id, AutoPick::Model(model_id));
        }
    }

    fn start_download(&mut self, ctx: &egui::Context, tone: Tone, model: Model) {
        self.dl.insert(model.id, Dl::Running);
        self.error = None;
        self.spawn(ctx, move |c, tx| {
            let model_id = model.id;
            let dest = nam_cache::path_for(&tone.id.to_string(), &model.id.to_string());
            let result = c.download_model(&model, &dest).and_then(|_| {
                let info = info_for(&tone, &model);
                write_sidecar(&info).map_err(Error::Io)?;
                Ok(info)
            });
            let _ = tx.send(Event::Downloaded { model_id, result });
        });
    }

    fn want_thumb(&mut self, ctx: &egui::Context, url: &str) {
        if self.thumbs.contains_key(url) || self.thumbs_in_flight >= MAX_THUMBS_IN_FLIGHT {
            return;
        }
        self.thumbs.insert(url.to_string(), ThumbSlot::Loading);
        self.thumbs_in_flight += 1;
        let url = url.to_string();
        self.spawn(ctx, move |c, tx| {
            let result = thumbs::load(c, &url);
            let _ = tx.send(Event::Thumb { url, result });
        });
    }

    // ------------------------------------------------------------------- events

    fn session_expired(&mut self) {
        self.phase = Phase::SignedOut;
        self.error = Some("Your TONE3000 session expired. Please sign in again.".into());
    }

    fn drain(&mut self, ctx: &egui::Context) {
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                Event::SignInUrl(url) => {
                    if let Phase::SigningIn { url: slot, .. } = &mut self.phase {
                        *slot = Some(url);
                    }
                }
                Event::SignedIn(result, purpose) => {
                    if !matches!(self.phase, Phase::SigningIn { .. }) {
                        continue; // cancelled or closed meanwhile
                    }
                    match result {
                        Ok(si) => {
                            self.phase = Phase::SignedIn;
                            match purpose {
                                SignInPurpose::Plain => {
                                    if self.redownload.is_some() {
                                        self.start_redownload(ctx);
                                    }
                                }
                                SignInPurpose::Select | SignInPurpose::Replace { .. } => {
                                    if let (Some(id), false) = (si.tone_id, si.canceled) {
                                        self.redownload = None;
                                        self.open_tone_by_id(ctx, id, AutoPick::Best);
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            self.phase = if client().is_signed_in() { Phase::SignedIn } else { Phase::SignedOut };
                            if !matches!(e, Error::Canceled) {
                                self.error = Some(e.to_string());
                            }
                        }
                    }
                }
                Event::List { key, page, result } => match result {
                    Ok((tones, total_pages)) => {
                        let mut all = match self.lists.remove(&key) {
                            Some(ListState::Loaded { tones, .. }) if page > 1 => tones,
                            _ => Vec::new(),
                        };
                        all.extend(tones);
                        self.lists.insert(key, ListState::Loaded { tones: all, page, total_pages });
                    }
                    Err(Error::Unauthenticated) => self.session_expired(),
                    Err(e) => {
                        self.lists.insert(key, ListState::Error(e.to_string()));
                    }
                },
                Event::ToneDetail { tone_id, result } => {
                    if let (Some(sel), Ok(tone)) = (&mut self.selected, result) {
                        if sel.tone.id == tone_id {
                            sel.tone = tone;
                        }
                    }
                    // Details can be unavailable to this client tier; the placeholder is fine.
                }
                Event::Models { tone_id, result } => {
                    let Some(sel) = self.selected.as_mut().filter(|s| s.tone.id == tone_id) else { continue };
                    match result {
                        Err(Error::Unauthenticated) => self.session_expired(),
                        Err(e) => {
                            let gone = matches!(e, Error::NotFound | Error::Forbidden);
                            sel.models = ModelsState::Error(if gone {
                                "This tone is no longer available (it may have been deleted or made private).".into()
                            } else {
                                e.to_string()
                            });
                        }
                        Ok(models) => {
                            let auto = self.auto.take().filter(|(id, _)| *id == tone_id).map(|(_, a)| a);
                            let tone = sel.tone.clone();
                            let chosen = auto.and_then(|a| match a {
                                AutoPick::Best => best_model(&models).map(|i| models[i].clone()),
                                AutoPick::Model(id) => models.iter().find(|m| m.id == id).cloned(),
                            });
                            if let (Some(AutoPick::Model(_)), None) = (auto, &chosen) {
                                self.error = Some("That exact model is no longer available. Choose a replacement below.".into());
                            }
                            sel.models = ModelsState::Loaded(models);
                            if let Some(model) = chosen {
                                self.start_download(ctx, tone, model);
                            }
                        }
                    }
                }
                Event::Downloaded { model_id, result } => match result {
                    Ok(info) => {
                        self.dl.remove(&model_id);
                        if let Some(target) = self.target {
                            self.result = Some(Chosen {
                                target,
                                reference: nam_cache::make_ref(&info.tone_id.to_string(), &info.model_id.to_string()),
                                display_name: display_name(&info),
                            });
                        }
                        self.open = false;
                    }
                    Err(Error::Unauthenticated) => {
                        self.dl.remove(&model_id);
                        self.session_expired();
                    }
                    Err(e) => {
                        self.dl.insert(model_id, Dl::Failed(e.to_string()));
                    }
                },
                Event::Thumb { url, result } => {
                    self.thumbs_in_flight = self.thumbs_in_flight.saturating_sub(1);
                    let slot = match result {
                        Ok(t) => {
                            let img = egui::ColorImage::from_rgba_unmultiplied(t.size, &t.rgba);
                            ThumbSlot::Ready(ctx.load_texture(format!("t3k-thumb-{url}"), img, egui::TextureOptions::LINEAR))
                        }
                        Err(_) => ThumbSlot::Failed,
                    };
                    self.thumbs.insert(url, slot);
                }
            }
        }
    }

    // ----------------------------------------------------------------------- UI

    /// Draw the window (if open) and return a model once its download finished.
    pub fn show(&mut self, ctx: &egui::Context, mobile: bool) -> Option<Chosen> {
        self.drain(ctx);
        if self.open {
            let mut open = true;
            let mut win = egui::Window::new("TONE3000").id(egui::Id::new("tone3000_window")).collapsible(false).open(&mut open);
            win = if mobile {
                win.fixed_rect(ctx.content_rect().shrink(4.0))
            } else {
                win.default_size([580.0, 660.0]).min_width(440.0).resizable(true)
            };
            win.show(ctx, |ui| self.ui(ui, mobile));
            if !open {
                self.close();
            }
        }
        self.result.take()
    }

    fn ui(&mut self, ui: &mut egui::Ui, mobile: bool) {
        if mobile {
            let s = ui.spacing_mut();
            s.interact_size.y = 40.0;
            s.item_spacing.y = 8.0;
            s.button_padding = egui::vec2(12.0, 8.0);
        }
        egui::TopBottomPanel::bottom("t3k_footer").show_inside(ui, |ui| self.footer(ui, mobile));

        let browsing = matches!(self.phase, Phase::SignedIn);
        if browsing && self.selected.is_some() {
            egui::TopBottomPanel::bottom("t3k_detail").show_inside(ui, |ui| self.detail(ui));
        }

        egui::CentralPanel::default().show_inside(ui, |ui| {
            if let Some(err) = self.error.clone() {
                ui.colored_label(ui.visuals().error_fg_color, err);
                ui.add_space(4.0);
            }
            match &self.phase {
                Phase::SignedOut => self.splash(ui),
                Phase::SigningIn { url, cancel, .. } => {
                    let (url, cancel) = (url.clone(), cancel.clone());
                    self.waiting(ui, url, cancel);
                }
                Phase::SignedIn => self.browser(ui, mobile),
            }
        });
    }

    fn splash(&mut self, ui: &mut egui::Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space(16.0);
            match logo::full_texture(ui.ctx()) {
                Some(tex) => {
                    let h = 44.0;
                    ui.add(egui::Image::new(&tex).fit_to_exact_size(egui::vec2(h * tex.size_vec2().x / tex.size_vec2().y, h)));
                }
                None => {
                    ui.heading("TONE3000");
                }
            }
            ui.add_space(12.0);
            ui.label(egui::RichText::new("Load amp captures from the community").strong().size(16.0));
            ui.add_space(6.0);
            ui.label(
                "TONE3000 hosts thousands of Neural Amp Modeler captures of real amps and pedals. \
                 Sign in to browse them here and load one straight into your amp node.",
            );
            ui.add_space(6.0);
            ui.label(
                egui::RichText::new(
                    "Models are downloaded only when you choose one and stay on this device. \
                     Lightningbeam never redistributes them; projects keep a reference and the creator's credit.",
                )
                .small()
                .weak(),
            );
            ui.add_space(14.0);
            if ui.add(egui::Button::new(egui::RichText::new("Sign in with TONE3000").size(15.0)).min_size(egui::vec2(220.0, 36.0))).clicked() {
                let ctx = ui.ctx().clone();
                self.start_sign_in(&ctx, SignInPurpose::Plain);
            }
        });
    }

    fn waiting(&mut self, ui: &mut egui::Ui, url: Option<String>, cancel: Arc<AtomicBool>) {
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(if system::SIGNS_IN_ON_THE_WEB {
                "Waiting for TONE3000…"
            } else {
                "Waiting for you to finish in your browser…"
            });
        });
        ui.add_space(6.0);
        match url {
            None if system::SIGNS_IN_ON_THE_WEB => {
                if ui.button("Cancel").clicked() {
                    cancel.store(true, Ordering::Relaxed);
                    self.phase = if client().is_signed_in() { Phase::SignedIn } else { Phase::SignedOut };
                }
            }
            None => {
                ui.label(egui::RichText::new("Preparing sign-in…").weak());
            }
            Some(url) => {
                ui.label("Open this link in the browser where you're signed in to TONE3000:");
                let mut shown = url.clone();
                ui.add(egui::TextEdit::singleline(&mut shown).desired_width(f32::INFINITY).interactive(true));
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("Copy link").clicked() {
                        ui.ctx().copy_text(url.clone());
                    }
                    if ui.button("Open in browser").clicked() {
                        ui.ctx().open_url(egui::OpenUrl::new_tab(url.clone()));
                    }
                    if ui.button("Cancel").clicked() {
                        cancel.store(true, Ordering::Relaxed);
                        self.phase = if client().is_signed_in() { Phase::SignedIn } else { Phase::SignedOut };
                    }
                });
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new("This window continues automatically once TONE3000 sends you back (this computer only).")
                        .small()
                        .weak(),
                );
            }
        }
    }

    fn footer(&mut self, ui: &mut egui::Ui, mobile: bool) {
        ui.add_space(4.0);
        if matches!(self.phase, Phase::SignedIn) {
            ui.horizontal_wrapped(|ui| {
                if ui.button("Browse all on TONE3000…").on_hover_text("Search the full catalog on tone3000.com").clicked() {
                    let ctx = ui.ctx().clone();
                    self.start_sign_in(&ctx, SignInPurpose::Select);
                }
                ui.label(egui::RichText::new("Search, filter and preview every capture on the site.").small().weak());
            });
            ui.add_space(4.0);
        }
        ui.horizontal(|ui| {
            logo::credit_link(ui, if mobile { 22.0 } else { 18.0 });
            if matches!(self.phase, Phase::SignedIn) {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if self.confirm_sign_out.is_none() && ui.small_button("Sign out").clicked() {
                        self.confirm_sign_out = Some(false);
                    }
                });
            }
        });
        if let Some(mut delete) = self.confirm_sign_out {
            ui.separator();
            ui.label("Sign out of TONE3000?");
            ui.checkbox(&mut delete, "Also delete downloaded models and cached thumbnails");
            if delete {
                ui.label(egui::RichText::new("Projects using those models will ask you to download them again.").small().weak());
            }
            ui.horizontal(|ui| {
                if ui.button("Sign out").clicked() {
                    let _ = client().sign_out();
                    if delete {
                        super::delete_downloads();
                    }
                    self.phase = Phase::SignedOut;
                    self.lists.clear();
                    self.selected = None;
                    self.thumbs.clear();
                    self.confirm_sign_out = None;
                } else if ui.button("Cancel").clicked() {
                    self.confirm_sign_out = None;
                } else {
                    self.confirm_sign_out = Some(delete);
                }
            });
        }
        ui.add_space(2.0);
    }

    fn visible(&self, key: ListKey, t: &Tone) -> bool {
        if t.format.as_deref().is_some_and(|f| f != "nam") {
            return false;
        }
        if key.0 == Tab::Latest {
            // `latest` has no server-side gear filter.
            if let Some(g) = key.1.param() {
                if t.gear.as_deref() != Some(g) {
                    return false;
                }
            }
        }
        // Hide tones that only have A1 models unless A1 is enabled.
        self.include_a1 || !(t.a1_models_count > 0 && t.a2_models_count == 0)
    }

    fn browser(&mut self, ui: &mut egui::Ui, mobile: bool) {
        let ctx = ui.ctx().clone();

        // Tabs wrap onto extra lines on narrow screens; the gear filter gets its own row so it can
        // never cover a tab (a right-aligned control inside a wrapping row does).
        ui.horizontal_wrapped(|ui| {
            for tab in Tab::ALL {
                if ui.selectable_label(self.tab == tab, tab.label()).clicked() {
                    self.tab = tab;
                }
            }
        });
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Show").small().weak());
            egui::ComboBox::from_id_salt("t3k_gear").selected_text(self.gear.label()).show_ui(ui, |ui| {
                for g in Gear::ALL {
                    ui.selectable_value(&mut self.gear, g, g.label());
                }
            });
        });

        let adv = egui::CollapsingHeader::new(egui::RichText::new("Advanced").small()).id_salt("t3k_advanced").show(ui, |ui| {
            ui.checkbox(&mut self.include_a1, "Include A1 models")
                .on_hover_text("Older NAM architecture. A2 is better and more efficient, so it is the default.");
            ui.label(egui::RichText::new("With advanced options on, tone details also offer a model-size picker.").small().weak());
        });
        self.advanced = adv.body_returned.is_some();
        ui.separator();

        let key: ListKey = (self.tab, self.gear);
        if !self.lists.contains_key(&key) {
            self.start_list(&ctx, key, 1);
        }

        let row_h = if mobile { 84.0 } else { 64.0 };
        let mut want: Vec<String> = Vec::new();
        let mut clicked: Option<Tone> = None;
        let mut load_more: Option<u32> = None;
        let selected_id = self.selected.as_ref().map(|s| s.tone.id);

        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| match self.lists.get(&key) {
            None | Some(ListState::Loading) => {
                ui.add_space(24.0);
                ui.vertical_centered(|ui| ui.spinner());
            }
            Some(ListState::Error(e)) => {
                ui.colored_label(ui.visuals().error_fg_color, e);
                if ui.button("Retry").clicked() {
                    self.lists.remove(&key);
                }
            }
            Some(ListState::Loaded { tones, page, total_pages }) => {
                let shown: Vec<&Tone> = tones.iter().filter(|t| self.visible(key, t)).collect();
                if shown.is_empty() {
                    ui.add_space(16.0);
                    ui.label(egui::RichText::new(match key.0 {
                        Tab::Favorites => "No favorites yet. Favorite tones on tone3000.com and they show up here.",
                        Tab::Downloaded => "Nothing downloaded from TONE3000 yet.",
                        _ => "Nothing to show for these filters.",
                    }).weak());
                }
                for tone in shown {
                    if tone_row(ui, tone, selected_id == Some(tone.id), row_h, &self.thumbs, &mut want) {
                        clicked = Some(tone.clone());
                    }
                    ui.add_space(2.0);
                }
                if page < total_pages && ui.button("Load more").clicked() {
                    load_more = Some(page + 1);
                }
            }
        });

        for url in want {
            self.want_thumb(&ctx, &url);
        }
        if let Some(p) = load_more {
            self.start_list(&ctx, key, p);
        }
        if let Some(tone) = clicked {
            let id = tone.id;
            self.selected = Some(Selected { tone, models: ModelsState::Loading, pick: None });
            self.auto = None;
            self.error = None;
            self.start_models(&ctx, id);
        }
    }

    fn detail(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let Some(sel) = self.selected.as_mut() else { return };
        let tone = sel.tone.clone();

        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(egui::RichText::new(&tone.title).strong().size(15.0));
            let by = tone.creator();
            if !by.is_empty() {
                ui.label(format!("by {by}"));
            }
            let lic = tone.license_label();
            if !lic.is_empty() {
                ui.label(egui::RichText::new(lic).small().weak());
            }
            if let Some(url) = tone.url.as_deref().filter(|u| u.starts_with("https://www.tone3000.com/") || u.starts_with("https://tone3000.com/")) {
                ui.hyperlink_to("View on TONE3000", url);
            }
        });

        let mut start: Option<Model> = None;
        match &sel.models {
            ModelsState::Loading => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Loading models…");
                });
            }
            ModelsState::Error(e) => {
                ui.colored_label(ui.visuals().error_fg_color, e);
                if ui.button("Choose a replacement on TONE3000…").clicked() {
                    let purpose = match self.redownload {
                        Some((tone_id, _)) => SignInPurpose::Replace { tone_id },
                        None => SignInPurpose::Select,
                    };
                    self.start_sign_in(&ctx, purpose);
                    return;
                }
            }
            ModelsState::Loaded(models) if models.is_empty() => {
                ui.label(egui::RichText::new("This tone has no A2 models. Turn on “Include A1 models” under Advanced to see older ones.").weak());
            }
            ModelsState::Loaded(models) => {
                let best = best_model(models).unwrap_or(0);
                if self.advanced && models.len() > 1 {
                    let cur = sel.pick.unwrap_or(best).min(models.len() - 1);
                    egui::ComboBox::from_label("Model size")
                        .selected_text(model_label(&models[cur]))
                        .show_ui(ui, |ui| {
                            for (i, m) in models.iter().enumerate() {
                                if ui.selectable_label(cur == i, model_label(m)).clicked() {
                                    sel.pick = Some(i);
                                }
                            }
                        });
                }
                let idx = sel.pick.unwrap_or(best).min(models.len() - 1);
                let model = &models[idx];
                match self.dl.get(&model.id) {
                    Some(Dl::Running) => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("Downloading…");
                        });
                    }
                    other => {
                        if let Some(Dl::Failed(e)) = other {
                            ui.colored_label(ui.visuals().error_fg_color, format!("Download failed: {e}"));
                        }
                        let label = if matches!(other, Some(Dl::Failed(_))) { "Try again" } else { "Use this model" };
                        if ui.add(egui::Button::new(label).min_size(egui::vec2(160.0, 0.0))).clicked() {
                            start = Some(model.clone());
                        }
                    }
                }
            }
        }
        ui.add_space(4.0);
        if let Some(model) = start {
            self.start_download(&ctx, tone, model);
        }
    }
}

fn model_label(m: &Model) -> String {
    let arch = match m.architecture_version.as_deref() {
        Some("1") => "A1",
        Some("2") => "A2",
        _ => "",
    };
    let size = m.size.as_deref().unwrap_or("");
    let parts: Vec<&str> = [m.name.as_str(), size, arch].into_iter().filter(|s| !s.is_empty()).collect();
    parts.join(" · ")
}

/// One tone in the list. Returns true if clicked. Visible rows add their image URL to `want`.
fn tone_row(
    ui: &mut egui::Ui,
    tone: &Tone,
    selected: bool,
    height: f32,
    thumbs: &HashMap<String, ThumbSlot>,
    want: &mut Vec<String>,
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), height), egui::Sense::click());
    if !ui.is_rect_visible(rect) {
        return false;
    }
    let vis = ui.visuals();
    let bg = if selected {
        vis.selection.bg_fill
    } else if resp.hovered() {
        vis.widgets.hovered.weak_bg_fill
    } else {
        vis.faint_bg_color
    };
    let (text_color, weak_color) = (vis.text_color(), vis.weak_text_color());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 4.0, bg);

    // Thumbnail.
    let side = height - 12.0;
    let thumb_rect = egui::Rect::from_min_size(rect.min + egui::vec2(6.0, 6.0), egui::vec2(side, side));
    painter.rect_filled(thumb_rect, 3.0, ui.visuals().extreme_bg_color);
    if let Some(url) = tone.images.first() {
        match thumbs.get(url) {
            Some(ThumbSlot::Ready(tex)) => {
                let ts = tex.size_vec2();
                let scale = (side / ts.x).min(side / ts.y);
                let fit = egui::Rect::from_center_size(thumb_rect.center(), ts * scale);
                painter.image(tex.id(), fit, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), egui::Color32::WHITE);
            }
            Some(_) => {}
            None => want.push(url.clone()),
        }
    }

    // Text.
    let x = thumb_rect.max.x + 10.0;
    let clip = egui::Rect::from_min_max(egui::pos2(x, rect.min.y), rect.max);
    let text_painter = painter.with_clip_rect(clip);
    let mut y = rect.min.y + 8.0;
    let title = text_painter.text(egui::pos2(x, y), egui::Align2::LEFT_TOP, &tone.title, egui::FontId::proportional(15.0), text_color);
    y += title.height() + 3.0;

    let arch = match (tone.a2_models_count > 0, tone.a1_models_count > 0) {
        (true, true) => "A2 + A1",
        (true, false) => "A2",
        (false, true) => "A1",
        _ => "",
    };
    let meta: Vec<String> = [tone.gear.clone().unwrap_or_default(), tone.format.clone().unwrap_or_default().to_uppercase(), arch.to_string()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
    let line = text_painter.text(egui::pos2(x, y), egui::Align2::LEFT_TOP, meta.join(" · "), egui::FontId::proportional(12.0), weak_color);
    y += line.height() + 2.0;

    let mut credit = String::new();
    if !tone.creator().is_empty() {
        credit = format!("by {}", tone.creator());
    }
    if !tone.license_label().is_empty() {
        credit = if credit.is_empty() { tone.license_label().to_string() } else { format!("{credit} · {}", tone.license_label()) };
    }
    text_painter.text(egui::pos2(x, y), egui::Align2::LEFT_TOP, credit, egui::FontId::proportional(12.0), weak_color);

    resp.clicked()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(id: u64, size: Option<&str>) -> Model {
        Model { id, tone_id: 1, name: format!("m{id}"), model_url: String::new(), size: size.map(str::to_string), architecture_version: Some("2".into()) }
    }

    #[test]
    fn best_model_prefers_standard_then_first() {
        assert_eq!(best_model(&[]), None);
        assert_eq!(best_model(&[model(1, Some("lite")), model(2, Some("nano"))]), Some(0));
        assert_eq!(best_model(&[model(1, Some("lite")), model(2, Some("standard")), model(3, Some("nano"))]), Some(1));
        assert_eq!(best_model(&[model(1, None)]), Some(0));
    }

    #[test]
    fn placeholder_titles_fall_back_to_model_name() {
        let m = model(9, Some("standard"));
        let placeholder = Tone::placeholder(5);
        assert_eq!(info_for(&placeholder, &m).tone_title, "m9");
        let mut real = Tone::placeholder(5);
        real.title = "Plexi".into();
        assert_eq!(info_for(&real, &m).tone_title, "Plexi");
    }

    #[test]
    fn a1_only_tones_hidden_unless_enabled() {
        let mut w = Tone3000Window::new();
        let mut t = Tone::placeholder(1);
        t.a1_models_count = 3;
        t.a2_models_count = 0;
        t.format = Some("nam".into());
        let key = (Tab::Trending, Gear::Amps);
        assert!(!w.visible(key, &t));
        w.include_a1 = true;
        assert!(w.visible(key, &t));
        t.format = Some("ir".into());
        assert!(!w.visible(key, &t), "IRs are never shown");
    }

    /// Run a few headless egui frames (no GPU) and return how many shapes were painted.
    fn run_frames(ctx: &egui::Context, w: &mut Tone3000Window, mobile: bool) -> usize {
        let mut shapes = 0;
        for _ in 0..3 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 800.0))),
                ..Default::default()
            };
            let out = ctx.run(input, |ctx| {
                let _ = w.show(ctx, mobile);
            });
            shapes = out.shapes.len();
        }
        shapes
    }

    fn sample_tone(id: u64, title: &str) -> Tone {
        let mut t = Tone::placeholder(id);
        t.title = title.into();
        t.gear = Some("amp".into());
        t.format = Some("nam".into());
        t.license = Some("cc-by".into());
        t.a2_models_count = 2;
        t.user = serde_json::from_str(r#"{"id":"u-1","username":"bob","display_name":"Bob Amps"}"#).ok();
        t
    }

    /// Every state of the window lays out and paints without panicking, on desktop and mobile
    /// layouts. (No network: lists are pre-filled and tones have no images.)
    #[test]
    fn window_renders_every_state() {
        let target: Target = (Default::default(), 0);
        for mobile in [false, true] {
            let ctx = egui::Context::default();
            let mut w = Tone3000Window::new();
            w.open_browse(target);

            // Splash (signed out).
            w.phase = Phase::SignedOut;
            assert!(run_frames(&ctx, &mut w, mobile) > 0, "splash painted nothing");

            // Waiting for the browser, with and without the link yet.
            for url in [None, Some("https://www.tone3000.com/api/v1/oauth/authorize?x=1".to_string())] {
                w.phase = Phase::SigningIn { url, cancel: Arc::new(AtomicBool::new(false)) };
                assert!(run_frames(&ctx, &mut w, mobile) > 0);
            }

            // Browsing: tones listed, nothing selected.
            w.phase = Phase::SignedIn;
            let key = (Tab::Trending, Gear::Amps);
            w.lists.insert(key, ListState::Loaded {
                tones: vec![sample_tone(1, "Plexi Crunch"), sample_tone(2, "A very long amp name that has to be clipped rather than overflow the row")],
                page: 1,
                total_pages: 2,
            });
            assert!(run_frames(&ctx, &mut w, mobile) > 0);

            // Empty and error lists.
            w.lists.insert(key, ListState::Loaded { tones: vec![], page: 1, total_pages: 1 });
            run_frames(&ctx, &mut w, mobile);
            w.lists.insert(key, ListState::Error("boom".into()));
            run_frames(&ctx, &mut w, mobile);
            w.lists.insert(key, ListState::Loaded { tones: vec![sample_tone(1, "Plexi Crunch")], page: 1, total_pages: 1 });

            // A tone selected: models loading, loaded (with advanced picker), empty, failed.
            let mut models = vec![model(10, Some("standard")), model(11, Some("lite"))];
            models[0].name = "Plexi standard".into();
            for state in [
                ModelsState::Loading,
                ModelsState::Loaded(models.clone()),
                ModelsState::Loaded(vec![]),
                ModelsState::Error("This tone is no longer available".into()),
            ] {
                w.selected = Some(Selected { tone: sample_tone(1, "Plexi Crunch"), models: state, pick: None });
                for advanced in [false, true] {
                    w.advanced = advanced;
                    run_frames(&ctx, &mut w, mobile);
                }
            }
            w.dl.insert(10, Dl::Running);
            run_frames(&ctx, &mut w, mobile);
            w.dl.insert(10, Dl::Failed("network error".into()));
            run_frames(&ctx, &mut w, mobile);

            // Error banner, sign-out confirmation.
            w.error = Some("Something went wrong".into());
            w.confirm_sign_out = Some(true);
            assert!(run_frames(&ctx, &mut w, mobile) > 0);

            // Closing hides it.
            w.close();
            assert!(!w.open);
        }
    }

    /// Panes that read raw pointer state (the virtual piano) detect a window above them with
    /// `layer_id_at`. That must report a layer other than the background for the open window,
    /// including the full-screen mobile layout that was letting clicks through.
    #[test]
    fn open_window_is_the_top_layer_over_its_area() {
        let target: Target = (Default::default(), 0);
        for mobile in [false, true] {
            let ctx = egui::Context::default();
            let mut w = Tone3000Window::new();
            w.open_browse(target);
            w.phase = Phase::SignedOut;
            run_frames(&ctx, &mut w, mobile);

            let probe = if mobile { egui::pos2(500.0, 700.0) } else { egui::pos2(400.0, 300.0) };
            let top = ctx.layer_id_at(probe);
            assert!(
                top.is_some_and(|l| l != egui::LayerId::background()),
                "mobile={mobile}: window should be the top layer at {probe:?}, got {top:?}"
            );

            // A pointer well outside the (desktop) window is not covered.
            if !mobile {
                assert!(ctx.layer_id_at(egui::pos2(5.0, 790.0)).map_or(true, |l| l == egui::LayerId::background()));
            }
        }
    }

    #[test]
    fn latest_filters_gear_client_side() {
        let w = Tone3000Window::new();
        let mut t = Tone::placeholder(1);
        t.format = Some("nam".into());
        t.gear = Some("pedal".into());
        assert!(!w.visible((Tab::Latest, Gear::Amps), &t));
        assert!(w.visible((Tab::Latest, Gear::Pedals), &t));
        assert!(w.visible((Tab::Latest, Gear::All), &t));
    }
}
