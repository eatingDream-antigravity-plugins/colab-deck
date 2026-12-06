//! [DP1.2] Passive Google Cloud region & country detection from Colab runtime proxy URLs.
//!
//! Strictly Layer 1: pure parsing with zero network/VM probes. Colab encodes the
//! Google Cloud region inside the runtime proxy hostname
//! (`8080-m-s-...-b.us-west1.prod.r.colab.dev`). Any unrecognized host leaves the
//! region `None` rather than guessing.

use serde::{Deserialize, Serialize};

/// Extract the Google Cloud region (e.g. `us-west1`) from a runtime proxy URL or host.
pub fn region_of_url(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let without_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    let authority = without_scheme.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next()?;
    let host = if host_port.starts_with('[') {
        return None;
    } else {
        host_port.split(':').next()?
    };
    region_of_host(host)
}

/// Extract the Google Cloud region label from a hostname (e.g. `us-west1`).
pub fn region_of_host(host: &str) -> Option<String> {
    host.split('.')
        .find(|label| is_region(label))
        .map(str::to_owned)
}

/// Area + `-` + direction + digits (e.g. `us-west1`, `europe-west10`, `northamerica-northeast2`).
/// Rejects zones (`us-west1-b`) and proxy prefix labels.
fn is_region(label: &str) -> bool {
    let Some((area, rest)) = label.split_once('-') else {
        return false;
    };
    let number = rest.trim_start_matches(|c: char| c.is_ascii_lowercase());
    !area.is_empty()
        && area.bytes().all(|b| b.is_ascii_lowercase())
        && number.len() < rest.len()
        && !number.is_empty()
        && number.bytes().all(|b| b.is_ascii_digit())
}

/// Localized country/territory label for a known Google Cloud region.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegionCountry {
    pub en: &'static str,
    #[serde(rename = "zh-CN")]
    pub zh_cn: &'static str,
}

/// Map a Google Cloud Compute Engine region to its country/territory (43 regions).
pub fn country_of_region(region: &str) -> Option<RegionCountry> {
    let (en, zh_cn) = match region {
        "africa-south1" => ("South Africa", "南非"),
        "asia-east1" => ("Taiwan", "中国台湾"),
        "asia-east2" => ("Hong Kong", "中国香港"),
        "asia-northeast1" | "asia-northeast2" => ("Japan", "日本"),
        "asia-northeast3" => ("South Korea", "韩国"),
        "asia-south1" | "asia-south2" => ("India", "印度"),
        "asia-southeast1" => ("Singapore", "新加坡"),
        "asia-southeast2" => ("Indonesia", "印度尼西亚"),
        "asia-southeast3" => ("Thailand", "泰国"),
        "australia-southeast1" | "australia-southeast2" => ("Australia", "澳大利亚"),
        "europe-central2" => ("Poland", "波兰"),
        "europe-north1" => ("Finland", "芬兰"),
        "europe-north2" => ("Sweden", "瑞典"),
        "europe-southwest1" => ("Spain", "西班牙"),
        "europe-west1" => ("Belgium", "比利时"),
        "europe-west2" => ("United Kingdom", "英国"),
        "europe-west3" | "europe-west10" => ("Germany", "德国"),
        "europe-west4" => ("Netherlands", "荷兰"),
        "europe-west6" => ("Switzerland", "瑞士"),
        "europe-west8" | "europe-west12" => ("Italy", "意大利"),
        "europe-west9" => ("France", "法国"),
        "me-central1" => ("Qatar", "卡塔尔"),
        "me-central2" => ("Saudi Arabia", "沙特阿拉伯"),
        "me-west1" => ("Israel", "以色列"),
        "northamerica-northeast1" | "northamerica-northeast2" => ("Canada", "加拿大"),
        "northamerica-south1" => ("Mexico", "墨西哥"),
        "southamerica-east1" => ("Brazil", "巴西"),
        "southamerica-west1" => ("Chile", "智利"),
        "us-central1" | "us-east1" | "us-east4" | "us-east5" | "us-south1" | "us-west1"
        | "us-west2" | "us-west3" | "us-west4" => ("United States", "美国"),
        _ => return None,
    };
    Some(RegionCountry { en, zh_cn })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_region_from_proxy_url_and_host() {
        let host = "8080-m-s-usw1b11-1xg80oa3u7s0b-b.us-west1.prod.r.colab.dev";
        assert_eq!(region_of_host(host).as_deref(), Some("us-west1"));
        assert_eq!(
            region_of_url(&format!("https://{host}/?token=secret")).as_deref(),
            Some("us-west1")
        );
        for region in [
            "europe-west10",
            "northamerica-northeast2",
            "me-central2",
            "asia-east1",
        ] {
            let url = format!("https://8080-m-s-x-b.{region}.prod.r.colab.dev/");
            assert_eq!(region_of_url(&url).as_deref(), Some(region));
        }
    }

    #[test]
    fn rejects_non_region_labels() {
        for bad in [
            "",
            "localhost",
            "proxy.invalid",
            "abc-foo.colab.googleusercontent.com",
            "8080-m-s-x-b.us-west1-b.prod.r.colab.dev",
            "https://[::1]:8080/",
        ] {
            assert_eq!(region_of_url(bad), None, "{bad}");
        }
    }

    #[test]
    fn maps_known_regions_to_localized_country() {
        assert_eq!(
            country_of_region("us-west1"),
            Some(RegionCountry {
                en: "United States",
                zh_cn: "美国"
            })
        );
        assert_eq!(
            country_of_region("asia-northeast1"),
            Some(RegionCountry {
                en: "Japan",
                zh_cn: "日本"
            })
        );
        assert_eq!(country_of_region("mars-north1"), None);
    }
}
