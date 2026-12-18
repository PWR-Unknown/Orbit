//! The player identity used at launch. Orbit starts the game as an offline player.
use serde_json::{Map, Value};

pub struct Identity { pub name: String, pub uuid: String, pub token: String, pub xuid: String, pub user_type: String }

pub fn offline_identity(name: &str) -> Identity {
    let n = if name.is_empty() { "Player" } else { name };
    Identity { name: n.into(), uuid: crate::launcher::offline_uuid(n), token: "0".into(), xuid: "0".into(), user_type: "legacy".into() }
}

/// Who plays: the offline player named in the settings.
pub fn identity(settings: &Map<String, Value>) -> Identity {
    offline_identity(settings.get("username").and_then(|v| v.as_str()).unwrap_or(""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_identity_defaults() {
        let i = offline_identity("");
        assert_eq!(i.name, "Player");
        assert_eq!(i.user_type, "legacy");
        let i = offline_identity("Steve");
        assert_eq!(i.token, "0");
    }
}
