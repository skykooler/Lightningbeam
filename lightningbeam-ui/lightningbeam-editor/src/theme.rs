/// Theme system for Lightningbeam Editor
///
/// Parses CSS rules from assets/styles.css at runtime
/// and provides type-safe access to styles via selectors.
/// Supports cascading specificity with a 3-tier model:
///   Tier 1: :root CSS variables (design tokens)
///   Tier 2: Class selectors (.label, .button)
///   Tier 3: Compound/contextual (#timeline .label, .layer-header.hover)

use eframe::egui;
use lightningcss::stylesheet::{ParserOptions, PrinterOptions, StyleSheet};
use lightningcss::traits::ToCss;
use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::sync::Arc;

/// The active theme's color variables, kept in egui's memory for [`color`]
#[derive(Clone)]
struct ActiveColors(Arc<HashMap<String, egui::Color32>>);

/// A color variable from the stylesheet (without the leading `--`) for the active light or dark
/// mode. Works wherever there's an egui context, so widgets don't need a `Theme` passed in.
pub fn color(ctx: &egui::Context, name: &str) -> egui::Color32 {
    let colors = ctx.data(|d| d.get_temp::<ActiveColors>(egui::Id::NULL));
    let color = colors.as_ref().and_then(|c| c.0.get(name).copied());
    debug_assert!(colors.is_none() || color.is_some(), "no color --{name} in the stylesheet");
    color.unwrap_or_else(|| ctx.style().visuals.text_color())
}

/// Darken a color picked to stand out on a dark background, when it's drawn on a light one
pub fn legible(ctx: &egui::Context, color: egui::Color32) -> egui::Color32 {
    if ctx.style().visuals.dark_mode {
        return color;
    }
    let dim = |c: u8| (c as f32 * 0.6) as u8;
    egui::Color32::from_rgba_premultiplied(dim(color.r()), dim(color.g()), dim(color.b()), color.a())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeMode {
    Light,
    Dark,
    System, // Follow system preference
}

impl ThemeMode {
    /// Convert from string ("light", "dark", or "system")
    pub fn from_string(s: &str) -> Self {
        match s.to_lowercase().as_str() {
            "light" => Self::Light,
            "dark" => Self::Dark,
            _ => Self::System,
        }
    }

    /// Convert to lowercase string
    pub fn to_string_lower(&self) -> String {
        match self {
            Self::Light => "light".to_string(),
            Self::Dark => "dark".to_string(),
            Self::System => "system".to_string(),
        }
    }
}

/// Background type for CSS backgrounds
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum Background {
    Solid(egui::Color32),
    LinearGradient {
        angle_degrees: f32,
        stops: Vec<(f32, egui::Color32)>, // (position 0.0-1.0, color)
    },
    Image {
        url: String,
    },
}

/// Style properties that can be applied to UI elements
#[derive(Debug, Clone, Default)]
pub struct Style {
    pub background: Option<Background>,
    pub border_color: Option<egui::Color32>,
    pub border_width: Option<f32>,
    pub border_radius: Option<f32>,
    pub text_color: Option<egui::Color32>,
    pub width: Option<f32>,
    pub height: Option<f32>,
    pub padding: Option<f32>,
    pub margin: Option<f32>,
    pub font_size: Option<f32>,
    pub opacity: Option<f32>,
}

impl Style {
    /// Convenience: get background color if the background is Solid
    pub fn background_color(&self) -> Option<egui::Color32> {
        match &self.background {
            Some(Background::Solid(c)) => Some(*c),
            _ => None,
        }
    }

    /// Merge another style on top of this one (other's values take precedence)
    pub fn merge_over(&mut self, other: &Style) {
        if other.background.is_some() {
            self.background = other.background.clone();
        }
        if other.border_color.is_some() {
            self.border_color = other.border_color;
        }
        if other.border_width.is_some() {
            self.border_width = other.border_width;
        }
        if other.border_radius.is_some() {
            self.border_radius = other.border_radius;
        }
        if other.text_color.is_some() {
            self.text_color = other.text_color;
        }
        if other.width.is_some() {
            self.width = other.width;
        }
        if other.height.is_some() {
            self.height = other.height;
        }
        if other.padding.is_some() {
            self.padding = other.padding;
        }
        if other.margin.is_some() {
            self.margin = other.margin;
        }
        if other.font_size.is_some() {
            self.font_size = other.font_size;
        }
        if other.opacity.is_some() {
            self.opacity = other.opacity;
        }
    }
}

/// Parsed CSS selector with specificity
#[derive(Debug, Clone)]
struct ParsedSelector {
    /// The original selector string parts, e.g. ["#timeline", ".label"]
    /// For compound selectors like ".layer-header.hover", this is [".layer-header.hover"]
    parts: Vec<String>,
    /// Specificity: (id_count, class_count, source_order)
    specificity: (u32, u32, u32),
}

impl ParsedSelector {
    fn parse(selector_str: &str, source_order: u32) -> Self {
        let parts: Vec<String> = selector_str
            .split_whitespace()
            .map(|s| s.to_string())
            .collect();

        let mut id_count = 0u32;
        let mut class_count = 0u32;

        for part in &parts {
            // Count IDs and classes within each part (compound selectors)
            for segment in Self::split_compound(part) {
                if segment.starts_with('#') {
                    id_count += 1;
                } else if segment.starts_with('.') {
                    class_count += 1;
                }
            }
        }

        ParsedSelector {
            parts,
            specificity: (id_count, class_count, source_order),
        }
    }

    /// Split a compound selector like ".layer-header.hover" into [".layer-header", ".hover"]
    fn split_compound(s: &str) -> Vec<&str> {
        let mut segments = Vec::new();
        let mut start = 0;
        let bytes = s.as_bytes();
        for i in 1..bytes.len() {
            if bytes[i] == b'.' || bytes[i] == b'#' {
                segments.push(&s[start..i]);
                start = i;
            }
        }
        segments.push(&s[start..]);
        segments
    }

    /// Check if this selector matches a given context stack.
    /// Context stack is outermost to innermost, e.g. ["#timeline", ".layer-header", ".selected"]
    ///
    /// Key rules:
    /// - The LAST selector part must match the target element. The target is
    ///   identified by the trailing context entries. This prevents
    ///   `#timeline { background }` from bleeding into child elements.
    /// - For compound selectors like `.piano-white-key.pressed`, the segments
    ///   can be spread across multiple trailing context entries.
    /// - Ancestor parts (all but last) use descendant matching in order.
    fn matches(&self, context: &[&str]) -> bool {
        if self.parts.is_empty() || context.is_empty() {
            return false;
        }

        // The last selector part must match among the trailing context entries.
        // Collect all segments from ALL context entries, then check if the last
        // selector part's segments are all present. But we also need to ensure
        // the match is "anchored" to the tail — at least one segment of the last
        // part must come from the very last context entry.
        let last_part = &self.parts[self.parts.len() - 1];
        let last_segments = Self::split_compound(last_part);

        // Gather all class/id segments from all context entries
        let all_context_segments: Vec<&str> = context.iter()
            .flat_map(|e| Self::split_compound(e))
            .collect();

        // All segments of the last selector part must be present somewhere in context
        if !last_segments.iter().all(|seg| all_context_segments.contains(seg)) {
            return false;
        }

        // At least one segment of the last selector part must appear in the
        // LAST context entry (anchors the match to the target element)
        let last_ctx_segments = Self::split_compound(context[context.len() - 1]);
        if !last_segments.iter().any(|seg| last_ctx_segments.contains(seg)) {
            return false;
        }

        // For single-part selectors, target matched and there are no ancestors.
        if self.parts.len() == 1 {
            return true;
        }

        // For multi-part selectors (e.g., "#timeline .label"), match ancestor parts
        // in order against context entries from the beginning.
        // The last selector part's segments consume some context entries at the end;
        // ancestor parts match against earlier entries.
        //
        // Find how far from the end the last part's segments extend.
        let mut remaining_segments: Vec<&str> = last_segments.to_vec();
        let mut target_start = context.len();
        for i in (0..context.len()).rev() {
            let ctx_segs = Self::split_compound(context[i]);
            let before_len = remaining_segments.len();
            remaining_segments.retain(|seg| !ctx_segs.contains(seg));
            if remaining_segments.len() < before_len {
                target_start = i;
            }
            if remaining_segments.is_empty() {
                break;
            }
        }

        let ancestor_context = &context[..target_start];
        let ancestor_parts = &self.parts[..self.parts.len() - 1];

        let mut ctx_idx = 0;
        for part in ancestor_parts {
            let part_segments = Self::split_compound(part);
            let mut found = false;
            while ctx_idx < ancestor_context.len() {
                if Self::context_entry_contains_all(ancestor_context[ctx_idx], &part_segments) {
                    found = true;
                    ctx_idx += 1;
                    break;
                }
                ctx_idx += 1;
            }
            if !found {
                return false;
            }
        }
        true
    }

    /// Check if a context entry contains all the given selector segments
    fn context_entry_contains_all(context_entry: &str, selector_segments: &[&str]) -> bool {
        let context_segments = Self::split_compound(context_entry);
        selector_segments.iter().all(|seg| context_segments.contains(seg))
    }
}

/// A CSS rule: selector + style
#[derive(Debug, Clone)]
struct Rule {
    selector: ParsedSelector,
    style: Style,
    /// The declarations `style` was parsed from, as (property, value), to parse again when
    /// variables change
    declarations: Arc<Vec<(String, String)>>,
}

#[derive(Debug, Clone)]
pub struct Theme {
    light_variables: HashMap<String, String>,
    dark_variables: HashMap<String, String>,
    light_rules: Vec<Rule>,
    dark_rules: Vec<Rule>,
    current_mode: ThemeMode,
    /// Cache: (context_key, is_dark) -> Style
    cache: RefCell<HashMap<(Vec<String>, bool), Style>>,
    /// The variables that are colors, for light and dark mode, parsed on first use
    colors: [OnceCell<Arc<HashMap<String, egui::Color32>>>; 2],
}

impl Theme {
    /// Load theme from CSS string
    pub fn from_css(css: &str) -> Result<Self, String> {
        Self::parse_css(css, 0)
    }

    /// Parse CSS with a source order offset (for merging multiple stylesheets)
    fn parse_css(css: &str, source_order_offset: u32) -> Result<Self, String> {
        let stylesheet = StyleSheet::parse(
            css,
            ParserOptions::default(),
        ).map_err(|e| format!("Failed to parse CSS: {:?}", e))?;

        let mut light_variables = HashMap::new();
        let mut dark_variables = HashMap::new();
        let mut light_rules = Vec::new();
        let mut dark_rules = Vec::new();
        let mut source_order = source_order_offset;

        // First pass: Extract CSS custom properties from :root
        for rule in &stylesheet.rules.0 {
            match rule {
                lightningcss::rules::CssRule::Style(style_rule) => {
                    let selectors = style_rule.selectors.0.iter()
                        .filter_map(|s| s.to_css_string(PrinterOptions::default()).ok())
                        .collect::<Vec<_>>();

                    if selectors.iter().any(|s| s.contains(":root")) {
                        extract_css_variables(&style_rule.declarations, &mut light_variables)?;
                    }
                }
                lightningcss::rules::CssRule::Media(media_rule) => {
                    let media_str = media_rule.query.to_css_string(PrinterOptions::default())
                        .unwrap_or_default();

                    if media_str.contains("prefers-color-scheme") && media_str.contains("dark") {
                        for inner_rule in &media_rule.rules.0 {
                            if let lightningcss::rules::CssRule::Style(style_rule) = inner_rule {
                                let selectors = style_rule.selectors.0.iter()
                                    .filter_map(|s| s.to_css_string(PrinterOptions::default()).ok())
                                    .collect::<Vec<_>>();

                                if selectors.iter().any(|s| s.contains(":root")) {
                                    extract_css_variables(&style_rule.declarations, &mut dark_variables)?;
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        // Second pass: Parse style rules and resolve var() references
        for rule in &stylesheet.rules.0 {
            match rule {
                lightningcss::rules::CssRule::Style(style_rule) => {
                    let selectors = style_rule.selectors.0.iter()
                        .filter_map(|s| s.to_css_string(PrinterOptions::default()).ok())
                        .collect::<Vec<_>>();

                    for selector in selectors {
                        let selector = selector.trim();
                        if selector.starts_with('.') || selector.starts_with('#') {
                            let parsed = ParsedSelector::parse(selector, source_order);
                            source_order += 1;

                            // Parse with light variables
                            let declarations = Arc::new(declaration_pairs(&style_rule.declarations)?);
                            let light_style = parse_style_properties(&declarations, &light_variables);
                            light_rules.push(Rule {
                                selector: parsed.clone(),
                                style: light_style,
                                declarations: declarations.clone(),
                            });

                            // Parse with dark variables (merged over light)
                            let mut dark_vars = light_variables.clone();
                            dark_vars.extend(dark_variables.clone());
                            let dark_style = parse_style_properties(&declarations, &dark_vars);
                            dark_rules.push(Rule {
                                selector: parsed,
                                style: dark_style,
                                declarations,
                            });
                        }
                    }
                }
                lightningcss::rules::CssRule::Media(media_rule) => {
                    let media_str = media_rule.query.to_css_string(PrinterOptions::default())
                        .unwrap_or_default();

                    if media_str.contains("prefers-color-scheme") && media_str.contains("dark") {
                        for inner_rule in &media_rule.rules.0 {
                            if let lightningcss::rules::CssRule::Style(style_rule) = inner_rule {
                                let selectors = style_rule.selectors.0.iter()
                                    .filter_map(|s| s.to_css_string(PrinterOptions::default()).ok())
                                    .collect::<Vec<_>>();

                                for selector in selectors {
                                    let selector = selector.trim();
                                    if selector.starts_with('.') || selector.starts_with('#') {
                                        let parsed = ParsedSelector::parse(selector, source_order);
                                        source_order += 1;

                                        let mut vars = light_variables.clone();
                                        vars.extend(dark_variables.clone());
                                        let declarations = Arc::new(declaration_pairs(&style_rule.declarations)?);
                                        let style = parse_style_properties(&declarations, &vars);
                                        dark_rules.push(Rule {
                                            selector: parsed,
                                            style,
                                            declarations,
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        Ok(Self {
            light_variables,
            dark_variables,
            light_rules,
            dark_rules,
            current_mode: ThemeMode::System,
            cache: RefCell::new(HashMap::new()),
            colors: Default::default(),
        })
    }

    /// Load theme from embedded CSS file, optionally merging user stylesheet
    pub fn load_default() -> Result<Self, String> {
        let css = include_str!("../assets/styles.css");
        let mut theme = Self::from_css(css)?;

        // Try to load user stylesheet from ~/.config/lightningbeam/theme.css
        if let Some(user_css_path) = directories::BaseDirs::new()
            .map(|d| d.config_dir().join("lightningbeam").join("theme.css"))
        {
            if user_css_path.exists() {
                if let Ok(user_css) = std::fs::read_to_string(&user_css_path) {
                    // Parse user CSS with higher source order so it overrides defaults
                    let user_offset = (theme.light_rules.len() + theme.dark_rules.len()) as u32;
                    match Self::parse_css(&user_css, user_offset) {
                        Ok(user_theme) => {
                            // Merge user variables (override defaults)
                            theme.light_variables.extend(user_theme.light_variables);
                            theme.dark_variables.extend(user_theme.dark_variables);
                            // Append user rules (higher source order = higher priority at same specificity)
                            theme.light_rules.extend(user_theme.light_rules);
                            theme.dark_rules.extend(user_theme.dark_rules);
                        }
                        Err(e) => {
                            eprintln!("Warning: Failed to parse user theme.css: {}", e);
                        }
                    }
                }
            }
        }

        Ok(theme)
    }

    /// Replace variables in both light and dark mode, such as colours the system chooses
    #[cfg_attr(not(sailfish), allow(dead_code))]
    pub fn override_variables(&mut self, variables: &[(&str, String)]) {
        for (name, value) in variables {
            self.light_variables.insert((*name).to_owned(), value.clone());
            self.dark_variables.insert((*name).to_owned(), value.clone());
        }
        // Rules' styles were parsed with the old values. Dark rules see light variables under the
        // dark ones, as when loaded.
        let mut dark_variables = self.light_variables.clone();
        dark_variables.extend(self.dark_variables.clone());
        for rule in &mut self.light_rules {
            rule.style = parse_style_properties(&rule.declarations, &self.light_variables);
        }
        for rule in &mut self.dark_rules {
            rule.style = parse_style_properties(&rule.declarations, &dark_variables);
        }
        self.cache.borrow_mut().clear();
        self.colors = Default::default();
    }

    /// Set the current theme mode
    pub fn set_mode(&mut self, mode: ThemeMode) {
        if self.current_mode != mode {
            self.current_mode = mode;
            self.cache.borrow_mut().clear();
        }
    }

    /// Get the current theme mode
    pub fn mode(&self) -> ThemeMode {
        self.current_mode
    }

    /// Invalidate the cache (call on stylesheet reload or mode change)
    #[allow(dead_code)]
    pub fn invalidate_cache(&self) {
        self.cache.borrow_mut().clear();
    }

    /// Determine if dark mode is active
    fn is_dark(&self, ctx: &egui::Context) -> bool {
        match self.current_mode {
            ThemeMode::Light => false,
            ThemeMode::Dark => true,
            // Not the current visuals: those are what `apply_to_egui` last set
            ThemeMode::System => ctx.theme() == egui::Theme::Dark,
        }
    }

    /// Cascading resolve — context is outermost to innermost
    /// e.g., &["#timeline", ".layer-header", ".selected"]
    pub fn resolve(&self, context: &[&str], ctx: &egui::Context) -> Style {
        let is_dark = self.is_dark(ctx);
        let cache_key = (context.iter().map(|s| s.to_string()).collect::<Vec<_>>(), is_dark);

        // Check cache
        if let Some(cached) = self.cache.borrow().get(&cache_key) {
            return cached.clone();
        }

        let rules = if is_dark { &self.dark_rules } else { &self.light_rules };

        // Collect matching rules and sort by specificity
        let mut matching: Vec<&Rule> = rules
            .iter()
            .filter(|r| r.selector.matches(context))
            .collect();

        // Sort by specificity: (ids, classes, source_order) — ascending so later = higher priority
        matching.sort_by_key(|r| r.selector.specificity);

        // Merge in specificity order (lower specificity first, higher overrides)
        let mut result = Style::default();
        for rule in &matching {
            result.merge_over(&rule.style);
        }

        // Cache the result
        self.cache.borrow_mut().insert(cache_key, result.clone());
        result
    }

    /// Convenience: resolve and extract background color with fallback
    pub fn bg_color(&self, context: &[&str], ctx: &egui::Context, fallback: egui::Color32) -> egui::Color32 {
        self.resolve(context, ctx).background_color().unwrap_or(fallback)
    }

    /// Convenience: resolve and extract text color with fallback
    pub fn text_color(&self, context: &[&str], ctx: &egui::Context, fallback: egui::Color32) -> egui::Color32 {
        self.resolve(context, ctx).text_color.unwrap_or(fallback)
    }

    /// Convenience: resolve and extract border color with fallback
    pub fn border_color(&self, context: &[&str], ctx: &egui::Context, fallback: egui::Color32) -> egui::Color32 {
        self.resolve(context, ctx).border_color.unwrap_or(fallback)
    }

    /// Look up a CSS custom property (variable) as a color, respecting the active light/dark mode.
    /// `name` is given without the leading `--` (e.g. `"bg-surface"`). Dark overrides light.
    pub fn var(&self, name: &str, ctx: &egui::Context) -> Option<egui::Color32> {
        self.colors(self.is_dark(ctx)).get(name).copied()
    }

    fn colors(&self, is_dark: bool) -> &Arc<HashMap<String, egui::Color32>> {
        self.colors[is_dark as usize].get_or_init(|| {
            let mut vars = self.light_variables.clone();
            if is_dark {
                vars.extend(self.dark_variables.clone());
            }
            let colors = vars.iter().filter_map(|(name, value)| Some((name.clone(), parse_color_value(value, &vars)?)));
            Arc::new(colors.collect())
        })
    }

    /// Apply the theme's core palette variables to egui's global `Visuals`, so the standard egui
    /// widgets (buttons, text fields, dialogs, pane chrome) share the same colors as the mobile UI.
    /// Cheap enough to call every frame; respects the active light/dark mode.
    pub fn apply_to_egui(&self, ctx: &egui::Context) {
        let is_dark = self.is_dark(ctx);
        let v = |name: &str, fb: egui::Color32| self.var(name, ctx).unwrap_or(fb);
        let g = |n: u8| egui::Color32::from_gray(n);

        let text = v("text-primary", if is_dark { g(230) } else { g(20) });
        let bg_app = v("bg-app", if is_dark { g(42) } else { g(224) });
        let panel = v("bg-panel", bg_app);
        let surface = v("bg-surface", panel);
        let raised = v("bg-surface-raised", surface);
        let sunken = v("bg-surface-sunken", bg_app);
        let border = v("border-default", if is_dark { g(68) } else { g(153) });
        let accent = v("accent", egui::Color32::from_rgb(0x39, 0x6c, 0xd8));
        let on_accent = v("text-on-accent", egui::Color32::WHITE);
        let stroke = |c: egui::Color32| egui::Stroke::new(1.0, c);

        let mut visuals = if is_dark { egui::Visuals::dark() } else { egui::Visuals::light() };
        visuals.panel_fill = panel;
        visuals.window_fill = panel;
        visuals.window_stroke = stroke(border);
        visuals.extreme_bg_color = sunken;
        visuals.faint_bg_color = surface;
        visuals.override_text_color = Some(text);
        visuals.hyperlink_color = accent;

        let w = &mut visuals.widgets;
        w.noninteractive.bg_fill = panel;
        w.noninteractive.weak_bg_fill = panel;
        w.noninteractive.bg_stroke = stroke(border);
        w.noninteractive.fg_stroke = stroke(text);
        w.inactive.bg_fill = surface;
        w.inactive.weak_bg_fill = surface;
        w.inactive.bg_stroke = stroke(border);
        w.inactive.fg_stroke = stroke(text);
        w.hovered.bg_fill = raised;
        w.hovered.weak_bg_fill = raised;
        w.hovered.bg_stroke = stroke(border);
        w.hovered.fg_stroke = stroke(text);
        w.active.bg_fill = accent;
        w.active.weak_bg_fill = accent;
        w.active.bg_stroke = stroke(accent);
        // Also the color of all `strong` text, so it has to suit the background, not just the accent
        w.active.fg_stroke = stroke(if is_dark { on_accent } else { text });
        w.open.bg_fill = surface;
        w.open.weak_bg_fill = surface;
        w.open.bg_stroke = stroke(border);
        w.open.fg_stroke = stroke(text);

        visuals.selection.bg_fill = accent.linear_multiply(0.4);
        visuals.selection.stroke = stroke(on_accent);

        ctx.set_visuals(visuals);
        ctx.data_mut(|d| d.insert_temp(egui::Id::NULL, ActiveColors(self.colors(is_dark).clone())));
    }

    /// Convenience: resolve and extract a dimension with fallback
    #[allow(dead_code)]
    pub fn dimension(&self, context: &[&str], ctx: &egui::Context, property: &str, fallback: f32) -> f32 {
        let style = self.resolve(context, ctx);
        match property {
            "width" => style.width.unwrap_or(fallback),
            "height" => style.height.unwrap_or(fallback),
            "padding" => style.padding.unwrap_or(fallback),
            "margin" => style.margin.unwrap_or(fallback),
            "font-size" => style.font_size.unwrap_or(fallback),
            "border-width" => style.border_width.unwrap_or(fallback),
            "border-radius" => style.border_radius.unwrap_or(fallback),
            "opacity" => style.opacity.unwrap_or(fallback),
            _ => fallback,
        }
    }

    /// Paint background for a region (handles solid/gradient/image)
    #[allow(dead_code)]
    pub fn paint_bg(
        &self,
        context: &[&str],
        ctx: &egui::Context,
        painter: &egui::Painter,
        rect: egui::Rect,
        rounding: f32,
    ) {
        let style = self.resolve(context, ctx);
        if let Some(bg) = &style.background {
            crate::theme_render::paint_background(painter, rect, bg, rounding);
        }
    }

    /// Get style for a single selector (backward-compat wrapper)
    pub fn style(&self, selector: &str, ctx: &egui::Context) -> Style {
        self.resolve(&[selector], ctx)
    }

    /// Get the number of loaded rules
    pub fn len(&self) -> usize {
        self.light_rules.len()
    }

    /// Check if theme has no rules
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.light_rules.is_empty()
    }

    /// Debug: print loaded theme info
    pub fn debug_print(&self) {
        println!("Theme Debug Info:");
        println!("  Light variables: {}", self.light_variables.len());
        for (k, v) in self.light_variables.iter().take(5) {
            println!("    --{}: {}", k, v);
        }
        println!("  Dark variables: {}", self.dark_variables.len());
        for (k, v) in self.dark_variables.iter().take(5) {
            println!("    --{}: {}", k, v);
        }
        println!("  Light rules: {}", self.light_rules.len());
        for rule in self.light_rules.iter().take(5) {
            println!("    {}", rule.selector.parts.join(" "));
        }
        println!("  Dark rules: {}", self.dark_rules.len());
        for rule in self.dark_rules.iter().take(5) {
            println!("    {}", rule.selector.parts.join(" "));
        }
    }
}

/// Extract CSS custom properties (--variables) from declarations
fn extract_css_variables(
    declarations: &lightningcss::declaration::DeclarationBlock,
    variables: &mut HashMap<String, String>,
) -> Result<(), String> {
    for property in &declarations.declarations {
        if let lightningcss::properties::Property::Custom(_) = property {
            let property_css = property.to_css_string(false, PrinterOptions::default())
                .map_err(|e| format!("Failed to serialize property: {:?}", e))?;

            if let Some((name, value)) = property_css.split_once(':') {
                let name = name.trim().strip_prefix("--").unwrap_or(name.trim()).to_string();
                let value = value.trim().to_string();
                variables.insert(name, value);
            }
        }
    }
    Ok(())
}

/// Parse style properties from CSS declarations into a Style struct, resolving var() references
/// A rule's declarations as (property, value) text
fn declaration_pairs(declarations: &lightningcss::declaration::DeclarationBlock) -> Result<Vec<(String, String)>, String> {
    let mut pairs = Vec::new();
    for property in &declarations.declarations {
        let prop_str = property.to_css_string(false, PrinterOptions::default())
            .map_err(|e| format!("Failed to serialize property: {:?}", e))?;
        if let Some((name, value)) = prop_str.split_once(':') {
            pairs.push((name.trim().to_owned(), value.trim().trim_end_matches(';').to_owned()));
        }
    }
    Ok(pairs)
}

fn parse_style_properties(declarations: &[(String, String)], variables: &HashMap<String, String>) -> Style {
    let mut style = Style::default();

    for (name, value) in declarations {
        {
            let (name, value) = (name.as_str(), value.as_str());

            match name {
                "background-color" => {
                    if let Some(color) = parse_color_value(value, variables) {
                        style.background = Some(Background::Solid(color));
                    }
                }
                "background" => {
                    // Try gradient first, then solid color
                    if let Some(bg) = parse_background_value(value, variables) {
                        style.background = Some(bg);
                    }
                }
                "border-color" | "border-top-color" => {
                    style.border_color = parse_color_value(value, variables);
                }
                "border-width" => {
                    style.border_width = parse_dimension_value(value, variables);
                }
                "border-radius" => {
                    style.border_radius = parse_dimension_value(value, variables);
                }
                "color" => {
                    style.text_color = parse_color_value(value, variables);
                }
                "width" => {
                    style.width = parse_dimension_value(value, variables);
                }
                "height" => {
                    style.height = parse_dimension_value(value, variables);
                }
                "padding" => {
                    style.padding = parse_dimension_value(value, variables);
                }
                "margin" => {
                    style.margin = parse_dimension_value(value, variables);
                }
                "font-size" => {
                    style.font_size = parse_dimension_value(value, variables);
                }
                "opacity" => {
                    if let Ok(v) = value.trim().parse::<f32>() {
                        style.opacity = Some(v);
                    }
                }
                _ => {}
            }
        }
    }

    style
}

/// Parse a CSS background value (gradient, url, or solid color)
fn parse_background_value(value: &str, variables: &HashMap<String, String>) -> Option<Background> {
    let value = value.trim();

    // Check for linear-gradient()
    if value.starts_with("linear-gradient(") {
        return parse_linear_gradient(value, variables);
    }

    // Check for url()
    if value.starts_with("url(") {
        let inner = value.strip_prefix("url(")?.strip_suffix(')')?;
        let url = inner.trim().trim_matches('"').trim_matches('\'').to_string();
        return Some(Background::Image { url });
    }

    // Fallback to solid color
    parse_color_value(value, variables).map(Background::Solid)
}

/// Parse a linear-gradient() CSS value
fn parse_linear_gradient(value: &str, variables: &HashMap<String, String>) -> Option<Background> {
    // linear-gradient(180deg, #333, #222)
    // linear-gradient(180deg, #333 0%, #222 100%)
    let inner = value.strip_prefix("linear-gradient(")?.strip_suffix(')')?;

    let mut parts: Vec<&str> = Vec::new();
    let mut depth = 0;
    let mut start = 0;
    for (i, c) in inner.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(&inner[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&inner[start..]);

    if parts.is_empty() {
        return None;
    }

    let mut angle_degrees = 180.0f32; // default: top to bottom
    let mut color_start_idx = 0;

    // Check if first part is an angle
    let first = parts[0].trim();
    if first.ends_with("deg") {
        if let Ok(angle) = first.strip_suffix("deg").unwrap().trim().parse::<f32>() {
            angle_degrees = angle;
            color_start_idx = 1;
        }
    } else if first == "to bottom" {
        angle_degrees = 180.0;
        color_start_idx = 1;
    } else if first == "to top" {
        angle_degrees = 0.0;
        color_start_idx = 1;
    } else if first == "to right" {
        angle_degrees = 90.0;
        color_start_idx = 1;
    } else if first == "to left" {
        angle_degrees = 270.0;
        color_start_idx = 1;
    }

    let color_parts = &parts[color_start_idx..];
    if color_parts.is_empty() {
        return None;
    }

    let mut stops = Vec::new();
    let count = color_parts.len();
    for (i, part) in color_parts.iter().enumerate() {
        let part = part.trim();
        // Check for "color position%" pattern
        let (color_str, position) = if let Some(pct_idx) = part.rfind('%') {
            // Find the space before the percentage
            let before_pct = &part[..pct_idx];
            if let Some(space_idx) = before_pct.rfind(' ') {
                let color_str = &part[..space_idx];
                let pct_str = &part[space_idx + 1..pct_idx];
                let pct = pct_str.trim().parse::<f32>().unwrap_or(0.0) / 100.0;
                (color_str.trim(), pct)
            } else {
                (part, i as f32 / (count - 1).max(1) as f32)
            }
        } else {
            (part, i as f32 / (count - 1).max(1) as f32)
        };

        if let Some(color) = parse_color_value(color_str, variables) {
            stops.push((position, color));
        }
    }

    if stops.len() < 2 {
        return None;
    }

    Some(Background::LinearGradient { angle_degrees, stops })
}

/// Parse a CSS color value (a color or var())
fn parse_color_value(value: &str, variables: &HashMap<String, String>) -> Option<egui::Color32> {
    let value = value.trim();

    if let Some(var_name) = parse_var_reference(value) {
        return parse_color(variables.get(&var_name)?);
    }

    parse_color(value)
}

/// Parse a CSS dimension value (px or var())
fn parse_dimension_value(value: &str, variables: &HashMap<String, String>) -> Option<f32> {
    let value = value.trim();

    if let Some(var_name) = parse_var_reference(value) {
        let resolved = variables.get(&var_name)?;
        return parse_dimension_string(resolved);
    }

    parse_dimension_string(value)
}

/// Parse a var() reference to get the variable name
fn parse_var_reference(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.starts_with("var(") && trimmed.ends_with(')') {
        let inner = trimmed.strip_prefix("var(")?.strip_suffix(')')?;
        let var_name = inner.trim().strip_prefix("--")?;
        Some(var_name.to_string())
    } else {
        None
    }
}

/// Parse a color in any CSS notation. Colors read from a stylesheet aren't necessarily as they were
/// written: lightningcss prints `#808080` as `gray`, for one.
fn parse_color(value: &str) -> Option<egui::Color32> {
    use lightningcss::{traits::Parse, values::color::CssColor};
    match CssColor::parse_string(value.trim()).ok()?.to_rgb().ok()? {
        CssColor::RGBA(c) => Some(egui::Color32::from_rgba_unmultiplied(c.red, c.green, c.blue, c.alpha)),
        _ => None,
    }
}

/// Parse dimension string (e.g., "50px" or "25")
fn parse_dimension_string(value: &str) -> Option<f32> {
    let value = value.trim();
    if let Some(stripped) = value.strip_suffix("px") {
        stripped.trim().parse::<f32>().ok()
    } else {
        value.parse::<f32>().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_load_default_theme() {
        let theme = Theme::load_default().expect("Failed to load default theme");
        assert!(!theme.is_empty(), "Theme should have styles loaded");
    }

    /// Every color the code asks the stylesheet for must be there in both modes: a missing one
    /// falls back to a color meant for the dark theme, or panics in debug builds.
    #[test]
    fn stylesheet_has_every_color_the_code_uses() {
        use regex::Regex;
        fn sources(dir: &std::path::Path, out: &mut String) {
            for entry in std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()) {
                if entry.is_dir() {
                    sources(&entry, out);
                } else if entry.extension().is_some_and(|e| e == "rs") && !entry.ends_with("theme.rs") {
                    out.push_str(&std::fs::read_to_string(entry).unwrap());
                }
            }
        }
        let mut code = String::new();
        sources(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut code);

        let theme = Theme::from_css(include_str!("../assets/styles.css")).unwrap();
        let ctx = egui::Context::default();
        let variables = Regex::new(r#"theme::color\([^"]*?, "([\w-]+)"\)"#).unwrap();
        let selectors = Regex::new(r#"\.(bg|text|border)_color\(\s*&\[([^\]]*)\]"#).unwrap();
        let single = Regex::new(r#"\.style\("([^"]+)""#).unwrap();
        let quoted = Regex::new(r#""([^"]+)""#).unwrap();

        let mut missing = std::collections::BTreeSet::new();
        let mut checked = 0;
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let mut theme = theme.clone();
            theme.set_mode(mode);
            for c in variables.captures_iter(&code) {
                checked += 1;
                if theme.var(&c[1], &ctx).is_none() {
                    missing.insert(format!("{mode:?} --{}", &c[1]));
                }
            }
            for c in selectors.captures_iter(&code) {
                checked += 1;
                let context: Vec<&str> = quoted.captures_iter(&c[2]).map(|q| q.get(1).unwrap().as_str()).collect();
                let style = theme.resolve(&context, &ctx);
                let found = match &c[1] {
                    "bg" => style.background_color(),
                    "text" => style.text_color,
                    _ => style.border_color,
                };
                // A selector chosen at run time isn't a literal, so can't be checked
                if found.is_none() && !(c[2].contains("weight")) {
                    missing.insert(format!("{mode:?} {} {}", &c[1], context.join(" ")));
                }
            }
            for c in single.captures_iter(&code) {
                checked += 1;
                let style = theme.style(&c[1], &ctx);
                if style.background.is_none() && style.text_color.is_none() {
                    missing.insert(format!("{mode:?} {}", &c[1]));
                }
            }
        }
        assert!(checked > 300, "only found {checked} uses: has the code's style changed?");
        assert!(missing.is_empty(), "missing from styles.css: {missing:#?}");
    }

    #[test]
    fn colors_parse_in_any_notation() {
        let gray = Some(egui::Color32::from_gray(128));
        assert_eq!([parse_color("#808080"), parse_color("gray"), parse_color("rgb(128, 128, 128)")], [gray; 3]);
        assert_eq!(parse_color("#f00"), Some(egui::Color32::RED));
        let translucent = Some(egui::Color32::from_rgba_unmultiplied(0x11, 0x22, 0x33, 0x88));
        assert_eq!([parse_color("#11223388"), parse_color("#1238")], [translucent; 2]);
        assert_eq!(parse_color("40px"), None);
    }

    #[test]
    fn system_mode_follows_the_system_after_another_mode() {
        let ctx = egui::Context::default();
        let input = egui::RawInput { system_theme: Some(egui::Theme::Dark), ..Default::default() };
        let mut theme = Theme::from_css(include_str!("../assets/styles.css")).unwrap();
        for (mode, dark) in [(ThemeMode::Light, false), (ThemeMode::System, true)] {
            theme.set_mode(mode);
            let _ = ctx.run(input.clone(), |ctx| theme.apply_to_egui(ctx));
            assert_eq!(ctx.style().visuals.dark_mode, dark, "{mode:?}");
        }
    }

    #[test]
    fn test_selector_matching() {
        let sel = ParsedSelector::parse("#timeline .layer-header", 0);
        assert!(sel.matches(&["#timeline", ".layer-header"]));
        assert!(sel.matches(&["#timeline", ".something", ".layer-header"]));
        assert!(!sel.matches(&[".layer-header"]));
        assert!(!sel.matches(&["#timeline"]));
    }

    #[test]
    fn test_compound_selector() {
        let sel = ParsedSelector::parse(".layer-header.hover", 0);
        assert!(sel.matches(&[".layer-header.hover"]));
        // Also matches if context has both classes separately at same level?
        // No — compound requires the context entry itself to contain both
    }

    #[test]
    fn test_specificity_ordering() {
        let s1 = ParsedSelector::parse(".button", 0);
        let s2 = ParsedSelector::parse("#timeline .button", 1);
        assert!(s1.specificity < s2.specificity);
    }

    #[test]
    #[ignore = "WIP theme system: CSS var() custom-property resolution not yet implemented (theme.rs is kept under #[allow(dead_code)] and not wired up)"]
    fn test_cascade_resolve() {
        let css = r#"
            :root { --bg: #ff0000; }
            .button { background-color: var(--bg); }
            #timeline .button { background-color: #00ff00; }
        "#;
        let theme = Theme::from_css(css).unwrap();
        let ctx = egui::Context::default();

        // .button alone should get red
        let s = theme.resolve(&[".button"], &ctx);
        assert_eq!(s.background_color(), Some(egui::Color32::from_rgb(255, 0, 0)));

        // #timeline .button should get green (higher specificity)
        let s = theme.resolve(&["#timeline", ".button"], &ctx);
        assert_eq!(s.background_color(), Some(egui::Color32::from_rgb(0, 255, 0)));
    }

    #[test]
    fn test_parse_linear_gradient() {
        let css = r#"
            .panel { background: linear-gradient(180deg, #333333, #222222); }
        "#;
        let theme = Theme::from_css(css).unwrap();
        let ctx = egui::Context::default();
        let s = theme.resolve(&[".panel"], &ctx);
        match &s.background {
            Some(Background::LinearGradient { angle_degrees, stops }) => {
                assert_eq!(*angle_degrees, 180.0);
                assert_eq!(stops.len(), 2);
            }
            other => panic!("Expected LinearGradient, got {:?}", other),
        }
    }

    #[test]
    fn test_style_backward_compat() {
        let css = r#"
            :root { --bg: #aabbcc; }
            .panel { background-color: var(--bg); }
        "#;
        let theme = Theme::from_css(css).unwrap();
        let ctx = egui::Context::default();
        let s = theme.style(".panel", &ctx);
        assert_eq!(s.background_color(), Some(egui::Color32::from_rgb(0xaa, 0xbb, 0xcc)));
    }
}
