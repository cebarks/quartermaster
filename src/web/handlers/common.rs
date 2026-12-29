use std::time::Duration;

use crate::forge::client::ForgeClient;
use crate::forge::models::FikaCompat;

pub const FORGE_LOOKUP_BUDGET: Duration = Duration::from_secs(12);

pub struct ForgeSearchResult {
    pub id: i64,
    pub name: String,
    pub description: Option<String>,
    pub fika_compatible: String,
}

pub(crate) fn parse_forge_url(input: &str) -> Option<i64> {
    let input = input.trim();
    if let Ok(id) = input.parse::<i64>() {
        return Some(id);
    }
    let url = reqwest::Url::parse(input).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !matches!(url.host_str(), Some("sp-mod.com" | "forge.sp-tarkov.com"))
    {
        return None;
    }
    let mut segments = url.path_segments()?;
    let route = segments.next()?;
    let id_segment = segments.next()?;
    match route {
        "mod" => id_segment.parse().ok(),
        "mods" => id_segment.split('-').next()?.parse().ok(),
        _ => None,
    }
}

pub(crate) fn fika_compat_to_string(fc: &Option<FikaCompat>) -> String {
    match fc {
        Some(FikaCompat::Compatible) => "compatible".to_string(),
        Some(FikaCompat::Incompatible) => "incompatible".to_string(),
        _ => "unknown".to_string(),
    }
}

#[derive(Default)]
pub struct ForgeSearch {
    pub results: Vec<ForgeSearchResult>,
    pub notice: Option<String>,
    pub retryable: bool,
}

impl ForgeSearch {
    fn unavailable() -> Self {
        Self {
            notice: Some("Could not reach SPT Forge.".into()),
            retryable: true,
            ..Self::default()
        }
    }
}

pub async fn forge_search(forge: &ForgeClient, query: &str) -> ForgeSearch {
    use tokio::time::timeout;

    let q = query.trim();
    // Single-digit mod IDs are valid; the minimum only applies to text search.
    let mods = if let Some(mod_id) = parse_forge_url(q) {
        match timeout(FORGE_LOOKUP_BUDGET, forge.get_mod(mod_id, false)).await {
            Ok(Ok(m)) => vec![m],
            Ok(Err(err))
                if err
                    .downcast_ref::<reqwest::Error>()
                    .and_then(reqwest::Error::status)
                    == Some(reqwest::StatusCode::NOT_FOUND) =>
            {
                return ForgeSearch {
                    notice: Some(format!("Mod with ID {mod_id} not found on Forge.")),
                    ..ForgeSearch::default()
                };
            }
            _ => return ForgeSearch::unavailable(),
        }
    } else if q.len() < 2 {
        return ForgeSearch::default();
    } else {
        match timeout(FORGE_LOOKUP_BUDGET, forge.search_mods(q)).await {
            Ok(Ok(mods)) => mods,
            _ => return ForgeSearch::unavailable(),
        }
    };

    ForgeSearch {
        notice: mods.is_empty().then(|| "No matching mods found.".into()),
        results: mods
            .into_iter()
            .map(|m| ForgeSearchResult {
                id: m.id,
                name: m.name,
                description: m.description,
                fika_compatible: fika_compat_to_string(&m.fika_compatibility),
            })
            .collect(),
        retryable: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parse_forge_url_numeric_id() {
        assert_eq!(parse_forge_url("2326"), Some(2326));
    }

    #[test]
    fn parse_forge_url_full_url() {
        assert_eq!(
            parse_forge_url("https://forge.sp-tarkov.com/mods/2326-some-mod"),
            Some(2326)
        );
    }

    #[test]
    fn parse_forge_url_url_with_trailing_slash() {
        assert_eq!(
            parse_forge_url("https://forge.sp-tarkov.com/mods/123-test/"),
            Some(123)
        );
    }

    #[test]
    fn parse_forge_url_current_and_legacy_mod_links() {
        for url in [
            "https://sp-mod.com/mod/2326/project-fika",
            "https://sp-mod.com/mod/2326/project-fika/?details=true#versions",
            "https://sp-mod.com/mods/2326-project-fika",
            "https://forge.sp-tarkov.com/mod/2326/project-fika",
        ] {
            assert_eq!(parse_forge_url(url), Some(2326), "{url}");
        }
    }

    #[test]
    fn parse_forge_url_rejects_unrelated_hosts_and_paths() {
        for url in [
            "https://sp-mod.com.example.org/mod/2326/project-fika",
            "https://example.org/mods/2326-sp-mod.com",
            "https://forge.sp-tarkov.com.example.org/mods/2326-test",
            "https://sp-mod.com/addon/2326/test",
            "https://sp-mod.com/mod/not-an-id/project-fika",
        ] {
            assert_eq!(parse_forge_url(url), None, "{url}");
        }
    }

    #[test]
    fn parse_forge_url_plain_text() {
        assert_eq!(parse_forge_url("SAIN"), None);
    }

    #[test]
    fn parse_forge_url_empty() {
        assert_eq!(parse_forge_url(""), None);
    }

    #[test]
    fn parse_forge_url_whitespace() {
        assert_eq!(parse_forge_url("  2326  "), Some(2326));
    }

    #[test]
    fn parse_forge_url_with_query_params() {
        assert_eq!(
            parse_forge_url("https://forge.sp-tarkov.com/mods/2326-some-mod?details=true"),
            Some(2326)
        );
    }

    #[test]
    fn fika_compat_string_values() {
        use crate::forge::models::FikaCompat;
        assert_eq!(
            fika_compat_to_string(&Some(FikaCompat::Compatible)),
            "compatible"
        );
        assert_eq!(
            fika_compat_to_string(&Some(FikaCompat::Incompatible)),
            "incompatible"
        );
        assert_eq!(fika_compat_to_string(&Some(FikaCompat::Unknown)), "unknown");
        assert_eq!(fika_compat_to_string(&None), "unknown");
    }
}
