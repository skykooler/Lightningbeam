use serde::{Deserialize, Deserializer, Serialize};

/// Accept a JSON string or number (or null) as `Option<String>`.
fn string_or_number<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum V {
        S(String),
        N(serde_json::Number),
    }
    Ok(match Option::<V>::deserialize(d)? {
        Some(V::S(s)) => Some(s),
        Some(V::N(n)) => Some(n.to_string()),
        None => None,
    })
}

/// `null` and missing both become the default.
fn null_default<'de, D: Deserializer<'de>, T: Deserialize<'de> + Default>(d: D) -> Result<T, D::Error> {
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct EmbeddedUser {
    /// Documented as an integer but observed as a UUID string; kept as text.
    #[serde(default, deserialize_with = "string_or_number")]
    pub id: Option<String>,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub is_verified: bool,
    #[serde(default)]
    pub avatar_url: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
}

impl EmbeddedUser {
    /// Name to credit: the display name for verified creators, else the username.
    pub fn credit(&self) -> &str {
        self.display_name.as_deref().filter(|s| !s.is_empty()).unwrap_or(&self.username)
    }
}

/// A tone (a capture or pack of captures). Enum-like fields are kept as strings so a
/// new value added by TONE3000 can't break parsing.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Tone {
    pub id: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
    /// `amp`, `amp-cab`, `pedal`, `outboard`, `cab`, `space`, `experimental`.
    #[serde(default)]
    pub gear: Option<String>,
    /// `nam`, `ir`, `aida-x`, `aa-snapshot`, `proteus`.
    #[serde(default)]
    pub format: Option<String>,
    /// `t3k`, `cc-by`, `cc-by-sa`, `cc-by-nc`, `cc-by-nc-sa`, `cc-by-nd`, `cc-by-nc-nd`, `cco`.
    #[serde(default)]
    pub license: Option<String>,
    #[serde(default, deserialize_with = "null_default")]
    pub images: Vec<String>,
    #[serde(default)]
    pub user: Option<EmbeddedUser>,
    #[serde(default, deserialize_with = "null_default")]
    pub models_count: u64,
    #[serde(default, deserialize_with = "null_default")]
    pub a1_models_count: u64,
    #[serde(default, deserialize_with = "null_default")]
    pub a2_models_count: u64,
    #[serde(default, deserialize_with = "null_default")]
    pub downloads_count: u64,
    #[serde(default, deserialize_with = "null_default")]
    pub favorites_count: u64,
    /// Public page for the tone on tone3000.com.
    #[serde(default)]
    pub url: Option<String>,
}

impl Tone {
    /// Stand-in when only the id is known (e.g. details unavailable to this client tier).
    pub fn placeholder(id: u64) -> Self {
        serde_json::from_value(serde_json::json!({ "id": id, "title": format!("Tone {id}") }))
            .expect("placeholder tone is valid")
    }

    pub fn creator(&self) -> &str {
        self.user.as_ref().map(|u| u.credit()).unwrap_or("")
    }

    /// Human-readable license name for attribution.
    pub fn license_label(&self) -> &str {
        match self.license.as_deref() {
            Some("t3k") => "TONE3000 license",
            Some("cc-by") => "CC BY",
            Some("cc-by-sa") => "CC BY-SA",
            Some("cc-by-nc") => "CC BY-NC",
            Some("cc-by-nc-sa") => "CC BY-NC-SA",
            Some("cc-by-nd") => "CC BY-ND",
            Some("cc-by-nc-nd") => "CC BY-NC-ND",
            Some("cco") => "CC0",
            Some(other) => other,
            None => "",
        }
    }
}

/// One downloadable model within a tone.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Model {
    pub id: u64,
    #[serde(default, deserialize_with = "null_default")]
    pub tone_id: u64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub model_url: String,
    /// `standard`, `lite`, `feather`, `nano`, `custom`.
    #[serde(default)]
    pub size: Option<String>,
    /// `1` (A1), `2` (A2) or `custom`; null for non-NAM formats.
    #[serde(default, deserialize_with = "string_or_number")]
    pub architecture_version: Option<String>,
}

/// Paginated list envelope.
#[derive(Debug, Clone, Deserialize)]
pub struct Page<T> {
    pub data: Vec<T>,
    #[serde(default, deserialize_with = "null_default")]
    pub page: u32,
    #[serde(default, deserialize_with = "null_default")]
    pub page_size: u32,
    #[serde(default, deserialize_with = "null_default")]
    pub total: u64,
    #[serde(default, deserialize_with = "null_default")]
    pub total_pages: u32,
}

/// Unpaginated feeds (`trending`, `latest`) return just `{ "data": [...] }`.
#[derive(Debug, Deserialize)]
pub(crate) struct Feed<T> {
    pub data: Vec<T>,
}

/// Attribution and provenance saved next to a downloaded model (`<model>.json`), so
/// creator and license stay attached to the file as the API terms require.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedModelInfo {
    pub tone_id: u64,
    pub model_id: u64,
    pub tone_title: String,
    pub model_name: String,
    pub creator: String,
    /// Human-readable license (e.g. "CC BY", "TONE3000 license").
    pub license: String,
    pub tone_url: Option<String>,
    pub architecture_version: Option<String>,
}

impl CachedModelInfo {
    pub fn new(tone: &Tone, model: &Model) -> Self {
        Self {
            tone_id: tone.id,
            model_id: model.id,
            tone_title: tone.title.clone(),
            model_name: model.name.clone(),
            creator: tone.creator().to_string(),
            license: tone.license_label().to_string(),
            tone_url: tone.url.clone(),
            architecture_version: model.architecture_version.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tone_parses_with_nulls_and_missing_fields() {
        let t: Tone = serde_json::from_str(
            r#"{"id": 42, "title": "Plexi", "images": null, "models_count": null,
                "user": {"id": 7, "username": "bob", "display_name": null},
                "license": "cc-by", "gear": "amp", "brand_new_field": [1,2]}"#,
        )
        .unwrap();
        assert_eq!(t.id, 42);
        assert!(t.images.is_empty());
        assert_eq!(t.creator(), "bob");
        assert_eq!(t.license_label(), "CC BY");
    }

    #[test]
    fn user_id_may_be_uuid_string_or_integer() {
        for json in [
            r#"{"id":"bafb58b6-7d4e-471d-aae7-e57d00dd7ac2","username":"x"}"#,
            r#"{"id":7,"username":"x"}"#,
            r#"{"username":"x"}"#,
        ] {
            let u: EmbeddedUser = serde_json::from_str(json).unwrap();
            assert_eq!(u.username, "x", "{json}");
        }
        let t: Tone = serde_json::from_str(
            r#"{"id":1,"title":"t","user":{"id":"bafb58b6-7d4e-471d-aae7-e57d00dd7ac2","username":"x"}}"#,
        )
        .unwrap();
        assert_eq!(t.creator(), "x");
    }

    #[test]
    fn display_name_preferred_for_credit() {
        let u: EmbeddedUser =
            serde_json::from_str(r#"{"id":1,"username":"x","display_name":"Real Name"}"#).unwrap();
        assert_eq!(u.credit(), "Real Name");
    }

    #[test]
    fn model_architecture_may_be_string_number_or_null() {
        for (json, want) in [
            (r#"{"id":1,"architecture_version":"2"}"#, Some("2")),
            (r#"{"id":1,"architecture_version":2}"#, Some("2")),
            (r#"{"id":1,"architecture_version":null}"#, None),
            (r#"{"id":1}"#, None),
        ] {
            let m: Model = serde_json::from_str(json).unwrap();
            assert_eq!(m.architecture_version.as_deref(), want, "{json}");
        }
    }

    #[test]
    fn page_envelope() {
        let p: Page<Tone> = serde_json::from_str(
            r#"{"data":[{"id":1,"title":"a"}],"page":1,"page_size":10,"total":1,"total_pages":1}"#,
        )
        .unwrap();
        assert_eq!(p.data.len(), 1);
        assert_eq!(p.total, 1);
    }
}
