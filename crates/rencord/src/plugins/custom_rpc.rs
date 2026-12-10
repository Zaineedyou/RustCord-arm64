//! CustomRPC: show a made-up activity as your presence game, like the
//! custom RPC tools (Vesktop's included) do: name, details, state, artwork
//! and buttons of your own, in place of a running game.

use crate::{Cx, Plugin, PluginMeta, SettingDef};
use serde_json::{json, Value};

pub struct CustomRpc;

fn text(cx: &Cx, key: &str) -> String {
    cx.settings.text(key).trim().to_string()
}

impl CustomRpc {
    fn build(cx: &Cx) -> Option<Value> {
        let name = text(cx, "name");
        if name.is_empty() {
            return None;
        }
        let kind: i64 = text(cx, "type").parse().unwrap_or(0);
        let mut activity = json!({ "name": name, "type": kind });
        for key in ["details", "state"] {
            let value = text(cx, key);
            if !value.is_empty() {
                activity[key] = json!(value);
            }
        }
        let mut assets = serde_json::Map::new();
        for key in ["large_image", "large_text", "small_image", "small_text"] {
            let value = text(cx, key);
            if !value.is_empty() {
                assets.insert(key.to_string(), json!(value));
            }
        }
        if !assets.is_empty() {
            activity["assets"] = Value::Object(assets);
        }
        let mut stamps = serde_json::Map::new();
        for key in ["start_at", "end_at"] {
            if let Ok(at) = text(cx, key).parse::<i64>() {
                if at > 0 {
                    stamps.insert(key.replace("_at", "").to_string(), json!(at));
                }
            }
        }
        if !stamps.is_empty() {
            activity["timestamps"] = Value::Object(stamps);
        }
        let mut labels = Vec::new();
        let mut urls = Vec::new();
        for n in [1, 2] {
            let label = text(cx, &format!("button{n}_label"));
            let url = text(cx, &format!("button{n}_url"));
            if !label.is_empty() && url.starts_with("http") {
                labels.push(json!(label));
                urls.push(json!(url));
            }
        }
        if !labels.is_empty() {
            activity["buttons"] = json!(labels);
            activity["metadata"] = json!({ "button_urls": urls });
        }
        Some(activity)
    }
}

impl Plugin for CustomRpc {
    fn meta(&self) -> PluginMeta {
        PluginMeta {
            id: "CustomRPC",
            name: "CustomRPC",
            description: "Shows a made-up activity (name, details, artwork, buttons) as your presence game.",
            authors: &["Altair"],
            vencord_equivalent: None,
            default_enabled: false,
        }
    }

    fn settings(&self) -> Vec<SettingDef> {
        vec![
            SettingDef::select(
                "type",
                "Activity type",
                "Playing, Streaming, Listening to, Watching or Competing.",
                "0",
                &[("0", "Playing"), ("1", "Streaming"), ("2", "Listening"), ("3", "Watching"), ("5", "Competing")],
            ),
            SettingDef::text("name", "Name", "The activity's name (required).", "My Game", false),
            SettingDef::text("details", "Details", "", "Doing something", false),
            SettingDef::text("state", "State", "", "In a mood", false),
            SettingDef::text("large_image", "Large image", "An image URL, or an mp:external asset of another activity.", "", false),
            SettingDef::text("large_text", "Large image text", "", "", false),
            SettingDef::text("small_image", "Small image", "An image URL.", "", false),
            SettingDef::text("small_text", "Small image text", "", "", false),
            SettingDef::text("start_at", "Elapsed start (Unix seconds)", "0 or empty for none.", "", false),
            SettingDef::text("end_at", "Elapsed end (Unix seconds)", "0 or empty for none.", "", false),
            SettingDef::text("button1_label", "Button 1 label", "", "", false),
            SettingDef::text("button1_url", "Button 1 URL", "", "", false),
            SettingDef::text("button2_label", "Button 2 label", "", "", false),
            SettingDef::text("button2_url", "Button 2 URL", "", "", false),
        ]
    }

    fn custom_activity(&mut self, cx: &Cx) -> Option<Value> {
        Self::build(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PluginSettings, Rencord, SettingValue};

    fn settings(values: &[(&str, &str)]) -> PluginSettings {
        let mut s = PluginSettings::new(CustomRpc.settings(), Default::default());
        for (key, value) in values {
            s.set(key, SettingValue::Text(value.to_string()));
        }
        s
    }

    #[test]
    fn metadata_matches_spec() {
        let meta = CustomRpc.meta();
        assert_eq!(meta.id, "CustomRPC");
        assert!(!meta.default_enabled);
    }

    #[test]
    fn builds_the_activity_from_settings() {
        let s = settings(&[
            ("type", "2"),
            ("name", "My Radio"),
            ("details", "A song"),
            ("state", "Chilling"),
            ("large_image", "https://example.com/cover.png"),
            ("start_at", "1700000000"),
            ("button1_label", "Listen"),
            ("button1_url", "https://example.com"),
            ("button2_label", "No url"),
        ]);
        let cx = Cx { me: None, settings: &s };
        let activity = CustomRpc.build(&cx).expect("a named activity");
        assert_eq!(activity["name"], "My Radio");
        assert_eq!(activity["type"], 2);
        assert_eq!(activity["details"], "A song");
        assert_eq!(activity["assets"]["large_image"], "https://example.com/cover.png");
        assert_eq!(activity["timestamps"]["start"], 1_700_000_000_i64);
        assert_eq!(activity["buttons"], json!(["Listen"]));
        assert_eq!(activity["metadata"]["button_urls"], json!(["https://example.com"]));
        // No name, no activity.
        let s = settings(&[]);
        let cx = Cx { me: None, settings: &s };
        assert!(CustomRpc.build(&cx).is_none());
    }

    #[test]
    fn works_through_the_manager() {
        let mut r = Rencord::load(None);
        let idx = r.entries().iter().position(|e| e.meta.id == "CustomRPC").expect("CustomRPC registered");
        assert!(r.custom_activity().is_none());
        r.set_enabled(idx, true);
        r.set_setting(idx, "name", SettingValue::Text("Named".into()));
        assert_eq!(r.custom_activity().expect("enabled with a name")["name"], "Named");
    }
}
