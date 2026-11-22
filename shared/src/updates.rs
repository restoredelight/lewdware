//! Whether a newer release is out, from the version manifest lewdware.net serves
//! (`docs/src/data/latest.json`). Every app ships in the same installers and so shares one
//! version and one manifest: the config app and the pack editor both ask this.

use std::time::Duration;

use anyhow::Result;
use serde::Deserialize;

/// The manifest the release workflow generates (`.github/workflows/build.yml`).
pub const MANIFEST_URL: &str = "https://lewdware.net/download/latest.json";

#[derive(Deserialize)]
pub struct UpdateManifest {
    pub version: String,
    pub download_page: String,
}

/// `major.minor.patch`, with anything missing or unreadable as 0.
pub fn parse_version(version: &str) -> (u32, u32, u32) {
    let mut parts = version.split('.').map(|p| p.parse::<u32>().unwrap_or(0));
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

impl UpdateManifest {
    /// The download page, if the manifest's version is newer than `current`.
    pub fn newer_than(self, current: &str) -> Option<String> {
        (parse_version(&self.version) > parse_version(current)).then_some(self.download_page)
    }
}

/// Fetches the manifest. Blocks for up to 15 seconds: call it from a background thread
/// (`blocking::unblock`, or the app's runtime).
pub fn fetch_manifest() -> Result<UpdateManifest> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .into();
    Ok(agent.get(MANIFEST_URL).call()?.body_mut().read_json()?)
}

/// The download page when the published version is newer than `current`, otherwise `None`.
/// Blocks, like [`fetch_manifest`].
pub fn check(current: &str) -> Result<Option<String>> {
    Ok(fetch_manifest()?.newer_than(current))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions_numerically() {
        assert!(parse_version("0.0.10") > parse_version("0.0.9"));
        assert_eq!(parse_version("1.2"), (1, 2, 0));
        assert_eq!(parse_version("garbage"), (0, 0, 0));
    }

    #[test]
    fn only_a_newer_manifest_offers_its_download_page() {
        let manifest = |version: &str| UpdateManifest {
            version: version.into(),
            download_page: "https://lewdware.net/download/".into(),
        };
        assert!(manifest("0.0.3").newer_than("0.0.2").is_some());
        assert!(manifest("0.0.2").newer_than("0.0.2").is_none());
        assert!(manifest("0.0.1").newer_than("0.0.2").is_none());
    }

    #[test]
    fn reads_the_released_manifest() {
        let manifest: UpdateManifest =
            serde_json::from_str(include_str!("../../docs/src/data/latest.json")).unwrap();
        assert!(parse_version(&manifest.version) > (0, 0, 0));
        assert!(manifest.download_page.starts_with("https://"));
    }
}
