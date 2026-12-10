//! DeviceSpoof: present RustCord to Discord as another kind of device, so
//! the device icon on your status (desktop, phone, …) follows the choice.
//! The identity is sent with the gateway connection, so a change applies
//! from the next connection — restart RustCord to apply it right away.

use crate::{Cx, Plugin, PluginMeta, SettingDef};
use discord::fingerprint::DeviceKind;

pub struct DeviceSpoof;

impl DeviceSpoof {
    fn apply(cx: &Cx) {
        let kind = match cx.settings.text("device").as_str() {
            "android" => DeviceKind::Android,
            "ios" => DeviceKind::Ios,
            "windows" => DeviceKind::Windows,
            "macos" => DeviceKind::Macos,
            "linux" => DeviceKind::Linux,
            _ => DeviceKind::Auto,
        };
        discord::fingerprint::set_device_spoof(kind);
    }
}

impl Plugin for DeviceSpoof {
    fn meta(&self) -> PluginMeta {
        PluginMeta {
            id: "DeviceSpoof",
            name: "DeviceSpoof",
            description: "Shows you on another kind of device (Android phone, iPhone, Windows, Mac or Linux). Applies from the next connection; restart RustCord to apply it now.",
            authors: &["RustCord"],
            vencord_equivalent: None,
            default_enabled: false,
        }
    }

    fn settings(&self) -> Vec<SettingDef> {
        vec![SettingDef::select(
            "device",
            "Spoofed device",
            "The device kind your status shows.",
            "auto",
            &[
                ("auto", "Auto (this machine)"),
                ("android", "Android phone"),
                ("ios", "iPhone"),
                ("windows", "Windows"),
                ("macos", "Mac"),
                ("linux", "Linux"),
            ],
        )]
    }

    fn start(&mut self, cx: &Cx) {
        Self::apply(cx);
    }

    fn stop(&mut self, _cx: &Cx) {
        discord::fingerprint::set_device_spoof(DeviceKind::Auto);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PluginSettings, Rencord, SettingValue};

    #[test]
    fn metadata_matches_spec() {
        let meta = DeviceSpoof.meta();
        assert_eq!(meta.id, "DeviceSpoof");
        assert_eq!(meta.name, "DeviceSpoof");
        assert!(!meta.default_enabled);
    }

    #[test]
    fn start_applies_the_chosen_device() {
        let mut s = PluginSettings::new(DeviceSpoof.settings(), Default::default());
        s.set("device", SettingValue::Text("android".into()));
        let cx = Cx { me: None, settings: &s };
        let mut plugin = DeviceSpoof;
        plugin.start(&cx);
        assert_eq!(discord::fingerprint::properties()["os"], "Android");
        plugin.stop(&cx);
        assert_ne!(discord::fingerprint::properties()["os"], "Android");
    }

    #[test]
    fn registered_through_the_manager() {
        let mut r = Rencord::load(None);
        assert!(
            r.entries().iter().any(|e| e.meta.id == "DeviceSpoof"),
            "DeviceSpoof registered"
        );
    }
}
