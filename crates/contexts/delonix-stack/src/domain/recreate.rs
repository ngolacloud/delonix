//! What `compose up` does with a container the project already has.
//!
//! `docker compose up` keeps a running container only while it still matches
//! the file: a container whose definition or image changed is recreated. Two
//! labels, written when `compose up` creates the container, carry what it was
//! created from — the hash of the service's definition and the identity of
//! its image — so the next `up` compares them with what the file and the image
//! store say now (#1118). Pure: the caller computes the two values.

use std::collections::BTreeMap;

use delonix_model::records::Status;

/// The hash of the service definition the container was created from.
pub const CONFIG_HASH_LABEL: &str = "delonix.io/compose-config-hash";
/// The identity (layers and config) of the image the container was created from.
pub const IMAGE_LABEL: &str = "delonix.io/compose-image";

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The [`CONFIG_HASH_LABEL`] value: the hash of a service's definition, as the
/// caller serialised it, and of what each of its `env_file`s holds.
pub fn config_hash(definition: &str, env_files: &[String]) -> String {
    sha256_hex((definition.to_string() + &env_files.concat()).as_bytes())
}

/// The [`IMAGE_LABEL`] value: what an image IS — its layers and its config. Not
/// its id: that is the digest of a config blob that carries the build time, so a
/// rebuild of an unchanged project would recreate the container for nothing.
pub fn image_identity(layers: &[String], config: &impl serde::Serialize) -> String {
    let config = serde_json::to_string(config).unwrap_or_default();
    sha256_hex(format!("{}|{config}", layers.join(",")).as_bytes())
}

/// The value of `key` in a `k=v` label list.
pub fn label<'a>(labels: &'a [String], key: &str) -> Option<&'a str> {
    labels
        .iter()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
}

/// Why an existing container no longer matches the compose file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stale {
    /// The service's definition (or an `env_file` it reads) changed.
    Config,
    /// The image the service names was rebuilt or pulled again.
    Image,
}

/// The decision for one existing container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Existing {
    /// Already what the file asks for.
    Keep,
    /// Matches the file, but is down: start it (DEF-003).
    Start,
    /// Remove it and create it again from the file; named volumes stay.
    Recreate(Stale),
}

/// Decides what `compose up` does with an existing container.
///
/// `ours`: the container carries this project's compose label. Only then may it
/// be recreated: a container that merely shares the name (`container_name:`)
/// belongs to someone else. A label that is absent — a container created before
/// these labels existed — is no evidence of a change, so it is never recreated
/// for it. `Paused` is deliberately frozen (`container pause`) and owns its own
/// verb (`unpause`): `up` leaves it alone.
pub fn existing(
    status: &Status,
    labels: &BTreeMap<String, String>,
    ours: bool,
    config_hash: &str,
    image: Option<&str>,
) -> Existing {
    if matches!(status, Status::Paused) {
        return Existing::Keep;
    }
    let differs = |label: &str, now: Option<&str>| matches!((labels.get(label), now), (Some(was), Some(now)) if was != now);
    if ours && differs(CONFIG_HASH_LABEL, Some(config_hash)) {
        return Existing::Recreate(Stale::Config);
    }
    if ours && differs(IMAGE_LABEL, image) {
        return Existing::Recreate(Stale::Image);
    }
    // A down service (`Stopped`/`Failed`/`Crashed`), and a `Created` one never
    // yet started, are drift that reapplying the file must fix — `docker compose
    // up` restarts them, and `up --help` says "Creates/STARTS every service".
    match status {
        Status::Created | Status::Stopped | Status::Failed(_) | Status::Crashed => Existing::Start,
        _ => Existing::Keep,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(config: Option<&str>, image: Option<&str>) -> BTreeMap<String, String> {
        let mut l = BTreeMap::new();
        if let Some(c) = config {
            l.insert(CONFIG_HASH_LABEL.to_string(), c.to_string());
        }
        if let Some(i) = image {
            l.insert(IMAGE_LABEL.to_string(), i.to_string());
        }
        l
    }

    /// DEF-003: a down service is started, a running one is left alone, and a
    /// paused one belongs to `unpause`.
    #[test]
    fn a_matching_container_is_started_only_when_it_is_down() {
        let l = labels(Some("h"), Some("i"));
        for down in [
            Status::Stopped,
            Status::Failed(1),
            Status::Crashed,
            Status::Created,
        ] {
            assert_eq!(existing(&down, &l, true, "h", Some("i")), Existing::Start);
        }
        assert_eq!(
            existing(&Status::Running, &l, true, "h", Some("i")),
            Existing::Keep
        );
        assert_eq!(
            existing(&Status::Paused, &l, true, "h", Some("i")),
            Existing::Keep
        );
    }

    /// #1118: an edited definition or a rebuilt image recreates the container,
    /// running or not.
    #[test]
    fn a_changed_definition_or_image_recreates_it() {
        let l = labels(Some("h"), Some("i"));
        assert_eq!(
            existing(&Status::Running, &l, true, "h2", Some("i")),
            Existing::Recreate(Stale::Config)
        );
        assert_eq!(
            existing(&Status::Stopped, &l, true, "h", Some("i2")),
            Existing::Recreate(Stale::Image)
        );
    }

    /// The hashes move with what they describe, and only with that.
    #[test]
    fn the_hashes_follow_their_input() {
        let h = config_hash("def", &["A=1".into()]);
        assert_eq!(h, config_hash("def", &["A=1".into()]));
        assert_ne!(h, config_hash("def", &["A=2".into()]));
        assert_ne!(h, config_hash("def2", &["A=1".into()]));
        let layers = vec!["sha256:a".to_string()];
        assert_eq!(
            image_identity(&layers, &"cfg"),
            image_identity(&layers, &"cfg")
        );
        assert_ne!(
            image_identity(&layers, &"cfg"),
            image_identity(&layers, &"cfg2")
        );
        let l = vec![format!("{CONFIG_HASH_LABEL}=h"), "x=y".to_string()];
        assert_eq!(label(&l, CONFIG_HASH_LABEL), Some("h"));
        assert_eq!(label(&l, "x"), Some("y"));
        assert_eq!(label(&l, "delonix.io/compose"), None);
    }

    /// A container that only shares the name, one created before the labels
    /// existed, or an image the store no longer resolves, is never recreated.
    #[test]
    fn no_evidence_is_no_recreation() {
        let l = labels(Some("h"), Some("i"));
        assert_eq!(
            existing(&Status::Running, &l, false, "h2", Some("i2")),
            Existing::Keep
        );
        let old = labels(None, None);
        assert_eq!(
            existing(&Status::Running, &old, true, "h2", Some("i2")),
            Existing::Keep
        );
        assert_eq!(
            existing(&Status::Running, &l, true, "h", None),
            Existing::Keep
        );
        assert_eq!(
            existing(&Status::Paused, &l, true, "h2", Some("i")),
            Existing::Keep
        );
    }
}
