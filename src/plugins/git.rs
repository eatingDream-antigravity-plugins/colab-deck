use super::{PluginManifest, MAX_MANIFEST_BYTES, MAX_SCRIPT_BYTES};
use crate::error::{Error, ErrorKind, Result};
use crate::host::{is_public_ip, public_ipv4, public_ipv6, ExecRequest, Host, LineAction};
use crate::util::{write_atomic_private, CancelToken};
use std::net::{Ipv4Addr, Ipv6Addr, ToSocketAddrs};
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct GitRemoteTarget {
    pub(super) is_ssh: bool,
    pub(super) host: String,
    pub(super) port: u16,
}

pub(super) const GIT_SSH_ISOLATED_CMD: &str =
    "ssh -F /dev/null -o BatchMode=yes -o IdentitiesOnly=yes -o StrictHostKeyChecking=yes";

pub(super) fn parse_git_remote(url: &str) -> Result<GitRemoteTarget> {
    let bad = || {
        Error::invalid(
            "url",
            "expected a credential-free public HTTPS (port 443) or valid public SSH Git remote",
        )
    };
    if url.len() > 2048 || !url.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(bad());
    }
    let valid_segment = |segment: &str| {
        !matches!(segment, "." | "..")
            && !segment.starts_with('-')
            && !segment.is_empty()
            && segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    if let Some((scheme, rest)) = url.split_once("://") {
        if !matches!(scheme, "https" | "ssh") {
            return Err(bad());
        }
        let is_ssh = scheme == "ssh";
        let (authority, path) = rest.split_once('/').ok_or_else(bad)?;
        let host_auth = if let Some((user, host)) = authority.split_once('@') {
            if !is_ssh || !valid_segment(user) {
                return Err(bad());
            }
            host
        } else {
            authority
        };
        if !path.split('/').all(valid_segment) {
            return Err(bad());
        }
        let (host, port) = parse_git_host(host_auth, is_ssh, true).ok_or_else(bad)?;
        return Ok(GitRemoteTarget { is_ssh, host, port });
    }
    let (host_auth, path) = url
        .strip_prefix("git@")
        .and_then(|rest| rest.split_once(':'))
        .ok_or_else(bad)?;
    if !path
        .split_once('/')
        .is_some_and(|(owner, repo)| valid_segment(owner) && valid_segment(repo))
    {
        return Err(bad());
    }
    let (host, port) = parse_git_host(host_auth, true, false).ok_or_else(bad)?;
    Ok(GitRemoteTarget {
        is_ssh: true,
        host,
        port,
    })
}

fn parse_git_host(authority: &str, is_ssh: bool, allow_port: bool) -> Option<(String, u16)> {
    let default_port = if is_ssh { 22 } else { 443 };
    let parse_port = |port: &str| -> Option<u16> {
        if !allow_port || !port.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let p = port.parse::<u16>().ok()?;
        if p == 0 || (!is_ssh && p != 443) {
            return None;
        }
        Some(p)
    };
    if let Some((ip_str, suffix)) = authority
        .strip_prefix('[')
        .and_then(|host| host.split_once(']'))
    {
        let ip = ip_str.parse::<Ipv6Addr>().ok()?;
        if !public_ipv6(ip) {
            return None;
        }
        let port = if suffix.is_empty() {
            default_port
        } else {
            suffix.strip_prefix(':').and_then(parse_port)?
        };
        return Some((ip.to_string(), port));
    }
    let (host, port_str) = authority
        .split_once(':')
        .map_or((authority, None), |(host, port)| (host, Some(port)));
    let port = match port_str {
        Some(p) => parse_port(p)?,
        None => default_port,
    };
    if let Ok(ip) = host.parse::<Ipv4Addr>() {
        return public_ipv4(ip).then(|| (ip.to_string(), port));
    }
    if host.is_empty() || host.len() > 253 || !host.contains('.') {
        return None;
    }
    let labels: Vec<&str> = host.split('.').collect();
    if !labels.iter().all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && label
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            && label
                .as_bytes()
                .last()
                .is_some_and(u8::is_ascii_alphanumeric)
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    }) {
        return None;
    }
    // Reject all-numeric TLDs (blocks octal/decimal/hex IPv4 aliases like 0177.0.0.1).
    let tld = labels.last()?;
    if !tld.bytes().any(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    let lower = host.to_ascii_lowercase();
    if lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
        || lower.ends_with(".arpa")
    {
        return None;
    }
    Some((host.to_owned(), port))
}

pub(super) fn verify_public_remote_dns(host: &str, port: u16) -> Result<()> {
    if let Ok(ip) = host.parse::<Ipv4Addr>() {
        return public_ipv4(ip)
            .then_some(())
            .ok_or_else(|| Error::invalid("url", "git remote resolves to a non-public IP"));
    }
    if let Ok(ip) = host.parse::<Ipv6Addr>() {
        return public_ipv6(ip)
            .then_some(())
            .ok_or_else(|| Error::invalid("url", "git remote resolves to a non-public IP"));
    }
    let host_owned = host.to_owned();
    let (tx, rx) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let resolved = (host_owned.as_str(), port)
            .to_socket_addrs()
            .map(|addrs| addrs.collect::<Vec<_>>());
        let _ = tx.send(resolved);
    });
    let addrs = rx
        .recv_timeout(Duration::from_secs(10))
        .map_err(|_| Error::new(ErrorKind::Http, "git remote DNS resolution timed out"))?
        .map_err(|e| Error::new(ErrorKind::Http, format!("git remote DNS failed: {e}")))?;
    if addrs.is_empty() || addrs.iter().any(|addr| !is_public_ip(addr.ip())) {
        return Err(Error::invalid(
            "url",
            "git remote resolves to a non-public or empty address",
        ));
    }
    Ok(())
}

fn git_isolated_env(target: Option<&GitRemoteTarget>) -> Vec<(String, String)> {
    let mut env = vec![
        ("GIT_TERMINAL_PROMPT".into(), "0".into()),
        ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
        ("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()),
    ];
    if let Some(t) = target {
        env.push((
            "GIT_ALLOW_PROTOCOL".into(),
            if t.is_ssh { "ssh" } else { "https" }.into(),
        ));
        if t.is_ssh {
            env.push(("GIT_SSH_COMMAND".into(), GIT_SSH_ISOLATED_CMD.into()));
        }
    }
    env
}

pub(super) fn build_git_clone_request(
    url: &str,
    target: &GitRemoteTarget,
    dest: &Path,
) -> ExecRequest {
    let mut req = ExecRequest::new(
        "git",
        vec![
            "-c".into(),
            "protocol.allow=never".into(),
            "-c".into(),
            "protocol.file.allow=never".into(),
            "-c".into(),
            format!(
                "protocol.https.allow={}",
                if target.is_ssh { "never" } else { "always" }
            ),
            "-c".into(),
            format!(
                "protocol.ssh.allow={}",
                if target.is_ssh { "always" } else { "never" }
            ),
            "-c".into(),
            "core.symlinks=false".into(),
            "-c".into(),
            "core.fsmonitor=false".into(),
            "-c".into(),
            "core.hooksPath=/dev/null".into(),
            "-c".into(),
            "filter.lfs.smudge=".into(),
            "-c".into(),
            "filter.lfs.process=".into(),
            "-c".into(),
            "filter.lfs.required=false".into(),
            "-c".into(),
            "http.followRedirects=false".into(),
            "clone".into(),
            "--depth".into(),
            "1".into(),
            "--no-checkout".into(),
            "--".into(),
            url.to_owned(),
            dest.to_string_lossy().into_owned(),
        ],
    );
    req.env = git_isolated_env(Some(target));
    req.timeout = Some(Duration::from_secs(45));
    req
}

fn read_git_blob(host: &Host, repo_dir: &Path, path: &str, max_bytes: u64) -> Result<String> {
    let git_exec = |mut sub_args: Vec<String>| -> Result<String> {
        let mut args = vec![
            "-C".into(),
            repo_dir.to_string_lossy().into_owned(),
            "-c".into(),
            "core.fsmonitor=false".into(),
            "-c".into(),
            "core.hooksPath=/dev/null".into(),
        ];
        args.append(&mut sub_args);
        let mut req = ExecRequest::new("git", args);
        req.env = git_isolated_env(None);
        req.timeout = Some(Duration::from_secs(10));
        let out = host.run(req, &CancelToken::new(), &mut |_| LineAction::Continue)?;
        if out.code != Some(0) {
            return Err(Error::invalid(
                path,
                format!("git object read failed for {path}: {}", out.stderr.trim()),
            ));
        }
        Ok(out.stdout)
    };
    let listing = git_exec(vec![
        "ls-tree".into(),
        "-l".into(),
        "HEAD".into(),
        "--".into(),
        path.to_owned(),
    ])?;
    let line = listing
        .lines()
        .next()
        .ok_or_else(|| Error::invalid(path, format!("missing {path} in repository HEAD")))?;
    let (meta, name) = line
        .split_once('\t')
        .ok_or_else(|| Error::invalid(path, "malformed git tree entry"))?;
    if name != path {
        return Err(Error::invalid(path, "unexpected git tree path"));
    }
    let parts: Vec<&str> = meta.split_whitespace().collect();
    if parts.len() != 4 {
        return Err(Error::invalid(path, "malformed git tree metadata"));
    }
    let (mode, kind, oid, size_str) = (parts[0], parts[1], parts[2], parts[3]);
    if !matches!(mode, "100644" | "100755") || kind != "blob" {
        return Err(Error::invalid(
            path,
            "symlinks and non-regular git objects are rejected",
        ));
    }
    let size = size_str
        .parse::<u64>()
        .map_err(|_| Error::invalid(path, "invalid git blob size"))?;
    if size > max_bytes {
        return Err(Error::invalid(
            path,
            format!("{path} exceeds {max_bytes} bytes"),
        ));
    }
    let content = git_exec(vec!["cat-file".into(), "blob".into(), oid.to_owned()])?;
    if content.len() as u64 > max_bytes {
        return Err(Error::invalid(
            path,
            format!("{path} exceeds {max_bytes} bytes"),
        ));
    }
    Ok(content)
}

pub(super) fn extract_git_plugin_from_repo(
    host: &Host,
    repo_dir: &Path,
    dest: &Path,
) -> Result<()> {
    let raw_manifest = read_git_blob(host, repo_dir, "plugin.toml", MAX_MANIFEST_BYTES)?;
    let manifest = PluginManifest::parse_and_validate(&raw_manifest)?;
    let script_content = read_git_blob(host, repo_dir, &manifest.run.script, MAX_SCRIPT_BYTES)?;
    write_atomic_private(&dest.join("plugin.toml"), raw_manifest.as_bytes())?;
    write_atomic_private(&dest.join(&manifest.run.script), script_content.as_bytes())?;
    Ok(())
}
