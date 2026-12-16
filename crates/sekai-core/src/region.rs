//! Game server regions.

use serde::{Deserialize, Serialize};

/// One region's game server. The serde form (config keys, region lists) is
/// the lowercase name, as is [`ServerRegion::as_str`] (URL path segments, file
/// names, database `server_region` values).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServerRegion {
    Jp,
    En,
    Tw,
    Kr,
    Cn,
}

impl ServerRegion {
    /// Every region, in declaration order. The single list to iterate when
    /// something must cover all regions (registry GC, state import, default
    /// ingest regions): a region missing here would, for example, let blob GC
    /// delete the blobs of that region's manifests.
    pub const ALL: [ServerRegion; 5] = [
        ServerRegion::Jp,
        ServerRegion::En,
        ServerRegion::Tw,
        ServerRegion::Kr,
        ServerRegion::Cn,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            ServerRegion::Jp => "jp",
            ServerRegion::En => "en",
            ServerRegion::Tw => "tw",
            ServerRegion::Kr => "kr",
            ServerRegion::Cn => "cn",
        }
    }

    pub fn is_cp_server(&self) -> bool {
        matches!(self, ServerRegion::Jp | ServerRegion::En)
    }
}

impl std::str::FromStr for ServerRegion {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "jp" => Ok(ServerRegion::Jp),
            "en" => Ok(ServerRegion::En),
            "tw" => Ok(ServerRegion::Tw),
            "kr" => Ok(ServerRegion::Kr),
            "cn" => Ok(ServerRegion::Cn),
            _ => Err(format!("Unknown server region: {}", s)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_regions_parse_and_report_protocol_family() {
        let cases = [
            ("JP", ServerRegion::Jp, true),
            ("en", ServerRegion::En, true),
            ("Tw", ServerRegion::Tw, false),
            ("kr", ServerRegion::Kr, false),
            ("CN", ServerRegion::Cn, false),
        ];

        for (input, expected, is_cp) in cases {
            let parsed: ServerRegion = input.parse().unwrap();
            assert_eq!(parsed, expected);
            assert_eq!(parsed.as_str(), input.to_ascii_lowercase());
            assert_eq!(parsed.is_cp_server(), is_cp);
        }
        assert_eq!(
            "unknown".parse::<ServerRegion>().unwrap_err(),
            "Unknown server region: unknown"
        );
    }

    // `ALL` lists every variant exactly once: the match below fails to compile
    // when a variant is added, and the count catches a missing list entry.
    #[test]
    fn all_lists_every_region_once() {
        let mut seen = std::collections::HashSet::new();
        for region in ServerRegion::ALL {
            match region {
                ServerRegion::Jp
                | ServerRegion::En
                | ServerRegion::Tw
                | ServerRegion::Kr
                | ServerRegion::Cn => {}
            }
            assert!(seen.insert(region), "{region:?} listed twice");
            assert_eq!(region.as_str().parse::<ServerRegion>(), Ok(region));
        }
        assert_eq!(seen.len(), 5);
    }

    #[test]
    fn serde_form_is_the_lowercase_name() {
        for region in ServerRegion::ALL {
            let json = serde_json::to_string(&region).unwrap();
            assert_eq!(json, format!("\"{}\"", region.as_str()));
            let yaml: ServerRegion = serde_yaml::from_str(region.as_str()).unwrap();
            assert_eq!(yaml, region);
        }
    }
}
