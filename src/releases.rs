use std::process::{Command, Stdio};

const RELEASES_URL: &str = "https://api.github.com/repos/5aether/alyss/releases?per_page=100";

#[derive(Clone)]
pub(crate) struct Release {
    pub(crate) tag: String,
    pub(crate) name: String,
    pub(crate) date: String,
    pub(crate) body: String,
}

pub(crate) enum ReleasesState {
    Loading,
    Loaded(Vec<Release>),
    Failed(String),
}

pub(crate) fn parse_releases(json: &str, stable: bool) -> Result<Vec<Release>, String> {
    let value: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("bad releases data: {e}"))?;
    let items = value
        .as_array()
        .ok_or_else(|| "unexpected releases response".to_string())?;
    let mut releases = Vec::new();
    for item in items {
        if item
            .get("draft")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            continue;
        }
        let prerelease = item
            .get("prerelease")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        // A stable install shows normal releases, an unstable install shows
        // prereleases. Each channel has its own list.
        if prerelease == stable {
            continue;
        }
        let text = |key: &str| -> String {
            item.get(key)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };
        let tag = text("tag_name");
        let name = text("name");
        if tag.is_empty() && name.is_empty() {
            continue;
        }
        let date = text("published_at").chars().take(10).collect();
        let body = text("body");
        releases.push(Release {
            tag,
            name,
            date,
            body,
        });
    }
    Ok(releases)
}

pub(crate) fn fetch_releases(stable: bool) -> Result<Vec<Release>, String> {
    let output = Command::new("curl")
        .args([
            "-fsSL",
            "--max-time",
            "20",
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            "User-Agent: alyss-updater",
            RELEASES_URL,
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("could not run curl: {e}"))?;
    if !output.status.success() {
        return Err("Could not load releases from GitHub.".to_string());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    parse_releases(&text, stable).map_err(|_| "Could not read releases from GitHub.".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_releases() {
        let json = r#"[
            {"tag_name":"v45.51-stable","name":"Alyss 45.51","draft":false,"prerelease":false,"published_at":"2026-12-28T14:19:30Z","body":"Line one\nLine two"},
            {"tag_name":"v45.52-unstable","name":"Alyss 45.52 Unstable","draft":false,"prerelease":true,"published_at":"2026-12-28T16:00:00Z","body":"Unstable note"},
            {"tag_name":"v45.50","name":"Draft","draft":true,"prerelease":false,"published_at":"2026-12-28T00:00:00Z","body":""}
        ]"#;
        let list = parse_releases(json, true).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].tag, "v45.51-stable");
        assert_eq!(list[0].name, "Alyss 45.51");
        assert_eq!(list[0].date, "2026-12-28");
        assert_eq!(list[0].body, "Line one\nLine two");
        let unstable = parse_releases(json, false).unwrap();
        assert_eq!(unstable.len(), 1);
        assert_eq!(unstable[0].tag, "v45.52-unstable");
        assert!(parse_releases("not json", true).is_err());
    }
}
