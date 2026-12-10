//! StayOnline: never go idle or AFK. RustCord follows Discord web's
//! presence timings (idle after 10 minutes without input, AFK after the
//! account's Push Notification Inactive Timeout); with this on, the away
//! check is skipped and the status stays whatever it was set to.

use crate::{Cx, Plugin, PluginMeta};

pub struct StayOnline;

impl Plugin for StayOnline {
    fn meta(&self) -> PluginMeta {
        PluginMeta {
            id: "StayOnline",
            name: "StayOnline",
            description: "Never go idle or AFK: your status stays online however long RustCord is untouched.",
            authors: &["RustCord"],
            vencord_equivalent: None,
            default_enabled: false,
        }
    }

    fn idle_allowed(&mut self, _cx: &Cx) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PluginSettings, Rencord};

    #[test]
    fn metadata_matches_spec() {
        let meta = StayOnline.meta();
        assert_eq!(meta.id, "StayOnline");
        assert_eq!(meta.name, "StayOnline");
        assert!(!meta.default_enabled);
    }

    #[test]
    fn forbids_idle_through_the_manager() {
        let settings = PluginSettings::new(StayOnline.settings(), Default::default());
        let cx = Cx { me: None, settings: &settings };
        assert!(!StayOnline.idle_allowed(&cx));

        let mut r = Rencord::load(None);
        let idx = r
            .entries()
            .iter()
            .position(|e| e.meta.id == "StayOnline")
            .expect("StayOnline registered");
        assert!(r.idle_allowed());
        r.set_enabled(idx, true);
        assert!(!r.idle_allowed());
    }
}
