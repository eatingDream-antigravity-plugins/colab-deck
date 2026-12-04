use serde::Deserialize;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{Duration, SystemTime};

pub(super) const CLI_HISTORY_FILES: usize = 64;
pub(super) const CLI_HISTORY_TAIL_BYTES: u64 = 512 * 1024;
const CLI_HISTORY_RECENT: Duration = Duration::from_secs(48 * 3600);

pub(crate) struct CliHistoryStart {
    pub(crate) started_at_secs: u64,
    pub(crate) external_name: Option<String>,
}

#[derive(Deserialize)]
struct CliHistoryEvent {
    endpoint: Option<String>,
    timestamp: String,
    event_type: CliHistoryEventType,
}

#[derive(Deserialize)]
enum CliHistoryEventType {
    #[serde(rename = "session_created")]
    Created,
    #[serde(rename = "session_terminated", alias = "session_pruned")]
    Terminated,
}

/// Recover only the last lifecycle event for each requested endpoint. The directory,
/// file paths and raw history records stay local to this read-only scan.
pub(crate) fn recover_cli_history<'a>(
    directory: &Path,
    endpoints: &BTreeSet<&'a str>,
    now_secs: u64,
) -> BTreeMap<&'a str, CliHistoryStart> {
    let mut candidates = BinaryHeap::new();
    let now = SystemTime::now();
    if directory.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        if let Ok(entries) = directory.read_dir() {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_none_or(|ext| ext != "jsonl") {
                    continue;
                }
                let Ok(metadata) = path.symlink_metadata() else {
                    continue;
                };
                if !metadata.is_file() {
                    continue;
                }
                let modified = metadata.modified().ok();
                let recent = modified
                    .and_then(|at| now.duration_since(at).ok())
                    .is_some_and(|age| age <= CLI_HISTORY_RECENT);
                candidates.push(Reverse((recent, modified, path)));
                if candidates.len() > CLI_HISTORY_FILES {
                    candidates.pop();
                }
            }
        }
    }

    let mut latest = BTreeMap::new();
    let mut tail = Vec::new();
    for Reverse((_, _, path)) in candidates.into_sorted_vec() {
        tail.clear();
        let Some(truncated) = read_cli_history_tail(&path, &mut tail) else {
            continue;
        };
        let mut in_file = BTreeMap::new();
        let mut last_termination = None;
        for line in tail
            .split(|&byte| byte == b'\n')
            .skip(usize::from(truncated))
        {
            let Ok(event) = serde_json::from_slice::<CliHistoryEvent>(line) else {
                continue;
            };
            let Some(timestamp) = parse_history_timestamp(&event.timestamp) else {
                continue;
            };
            if timestamp.0 > now_secs {
                continue;
            }
            let terminated = matches!(event.event_type, CliHistoryEventType::Terminated);
            let key = (timestamp, terminated);
            if event.endpoint.is_none() && terminated {
                last_termination = last_termination.max(Some((timestamp, true)));
            }
            let Some(&endpoint) = event.endpoint.as_deref().and_then(|ep| endpoints.get(ep)) else {
                continue;
            };
            let latest = in_file.entry(endpoint).or_insert(key);
            *latest = (*latest).max(key);
        }
        for (endpoint, mut key) in in_file {
            if let Some(termination) = last_termination {
                key = key.max(termination);
            }
            if latest
                .get(endpoint)
                .is_some_and(|(previous, _)| *previous >= key)
            {
                continue;
            }
            let (timestamp, terminated) = key;
            let start = (!terminated).then(|| {
                let name = path
                    .file_stem()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
                    .take(32)
                    .collect::<String>();
                CliHistoryStart {
                    started_at_secs: timestamp.0,
                    external_name: (!name.is_empty()).then_some(name),
                }
            });
            latest.insert(endpoint, (key, start));
        }
    }
    latest
        .into_iter()
        .filter_map(|(ep, (_, start))| start.map(|s| (ep, s)))
        .collect()
}

fn read_cli_history_tail(path: &Path, tail: &mut Vec<u8>) -> Option<bool> {
    let mut options = File::options();
    options.read(true);
    // Avoid following a symlink or blocking on a FIFO if the file is replaced
    // between directory enumeration and open on the release platforms.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        #[cfg(target_os = "linux")]
        const FLAGS: i32 = 0o400000 | 0o4000; // O_NOFOLLOW | O_NONBLOCK
        #[cfg(target_os = "macos")]
        const FLAGS: i32 = 0x0100 | 0x0004;
        options.custom_flags(FLAGS);
    }
    if !path.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let mut file = options.open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    let bytes = metadata.len().min(CLI_HISTORY_TAIL_BYTES);
    file.seek(SeekFrom::Start(metadata.len() - bytes)).ok()?;
    file.take(bytes).read_to_end(tail).ok()?;
    Some(bytes < metadata.len())
}

/// Parse a CLI ISO-8601 timestamp. Keep fractional precision for event ordering.
fn parse_history_timestamp(timestamp: &str) -> Option<(u64, u32)> {
    fn digits(bytes: &[u8]) -> Option<i64> {
        bytes.iter().try_fold(0, |n, b| {
            b.is_ascii_digit().then(|| n * 10 + i64::from(b - b'0'))
        })
    }

    let (date, rest) = timestamp.as_bytes().split_first_chunk::<19>()?;
    if date[4] != b'-'
        || date[7] != b'-'
        || !matches!(date[10], b'T' | b't' | b' ')
        || date[13] != b':'
        || date[16] != b':'
    {
        return None;
    }
    let year = digits(&date[..4])?;
    let month = usize::try_from(digits(&date[5..7])? - 1).ok()?;
    let day = digits(&date[8..10])?;
    let hour = digits(&date[11..13])?;
    let minute = digits(&date[14..16])?;
    let second = digits(&date[17..19])?;
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let months = [
        31,
        28 + i64::from(leap),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if !(1..=*months.get(month)?).contains(&day) || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let days_before_year = |year: i64| {
        let y = year - 1;
        y * 365 + y / 4 - y / 100 + y / 400
    };
    let days =
        days_before_year(year) - days_before_year(1970) + months[..month].iter().sum::<i64>() + day
            - 1;
    let (nanos, zone) = if let Some(fraction) = rest.strip_prefix(b".") {
        let length = fraction.iter().take_while(|b| b.is_ascii_digit()).count();
        if length == 0 {
            return None;
        }
        let precision = length.min(9);
        let nanos = digits(&fraction[..precision])? as u32 * 10_u32.pow((9 - precision) as u32);
        (nanos, &fraction[length..])
    } else {
        (0, rest)
    };
    let offset = match zone {
        [b'Z' | b'z'] => 0,
        [sign @ (b'+' | b'-'), h1, h2, b':', m1, m2] | [sign @ (b'+' | b'-'), h1, h2, m1, m2] => {
            let hours = digits(&[*h1, *h2])?;
            let minutes = digits(&[*m1, *m2])?;
            if hours > 23 || minutes > 59 {
                return None;
            }
            let offset = hours * 3600 + minutes * 60;
            if *sign == b'+' {
                offset
            } else {
                -offset
            }
        }
        _ => return None,
    };
    let secs = days * 86_400 + hour * 3600 + minute * 60 + second - offset;
    Some((u64::try_from(secs).ok()?, nanos))
}
