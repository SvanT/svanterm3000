// Host key checks against known_hosts, matching OpenSSH: plain, wildcard,
// negated and hashed host patterns, [host]:port, @revoked and
// @cert-authority markers. Ported from the Electron app's src/ssh.ts, tests
// included.
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use hmac::{Hmac, KeyInit, Mac};
use sha1::Sha1;
use std::collections::HashSet;
use std::path::PathBuf;

#[derive(Default, Debug)]
pub struct HostKeys {
    pub trusted: HashSet<String>,
    pub revoked: HashSet<String>,
}

fn pattern_matches(pattern: &str, name: &str) -> bool {
    if let Some(rest) = pattern.strip_prefix("|1|") {
        let mut parts = rest.split('|');
        let (Some(salt), Some(hash)) = (parts.next(), parts.next()) else { return false };
        let Ok(salt) = B64.decode(salt) else { return false };
        let Ok(mut mac) = Hmac::<Sha1>::new_from_slice(&salt) else { return false };
        mac.update(name.as_bytes());
        return B64.encode(mac.finalize().into_bytes()) == hash;
    }
    wildcard(&pattern.to_ascii_lowercase(), &name.to_ascii_lowercase())
}

// '*' matches any run, '?' any one character.
fn wildcard(p: &str, s: &str) -> bool {
    let (p, s): (Vec<char>, Vec<char>) = (p.chars().collect(), s.chars().collect());
    let (mut pi, mut si, mut star, mut mark) = (0, 0, None, 0);
    while si < s.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = si;
            pi += 1;
        } else if let Some(st) = star {
            pi = st + 1;
            mark += 1;
            si = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn host_field_matches(field: &str, name: &str) -> bool {
    let mut matched = false;
    for pattern in field.split(',') {
        if let Some(neg) = pattern.strip_prefix('!') {
            if pattern_matches(neg, name) {
                return false;
            }
        } else if pattern_matches(pattern, name) {
            matched = true;
        }
    }
    matched
}

pub fn host_keys_from(lines: &[&str], host: &str, port: u16) -> HostKeys {
    let name = if port == 22 { host.to_string() } else { format!("[{host}]:{port}") };
    let mut keys = HostKeys::default();
    for line in lines {
        let mut fields: Vec<&str> = line.split_whitespace().collect();
        if fields.is_empty() || fields[0].starts_with('#') {
            continue;
        }
        let marker = if fields[0].starts_with('@') { Some(fields.remove(0)) } else { None };
        if marker == Some("@cert-authority") || fields.len() < 3 {
            continue;
        }
        if !host_field_matches(fields[0], &name) {
            continue;
        }
        let set = if marker == Some("@revoked") { &mut keys.revoked } else { &mut keys.trusted };
        set.insert(fields[2].to_string());
    }
    keys
}

/// The host's keys (base64 blobs) from the user's and the system's known_hosts.
pub fn host_keys(host: &str, port: u16) -> HostKeys {
    let home = PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default());
    let program_data = PathBuf::from(std::env::var("ProgramData").unwrap_or_else(|_| "C:\\ProgramData".into()));
    let mut text = String::new();
    for file in [home.join(".ssh").join("known_hosts"), program_data.join("ssh").join("ssh_known_hosts")] {
        if let Ok(t) = std::fs::read_to_string(file) {
            text.push_str(&t);
            text.push('\n');
        }
    }
    let lines: Vec<&str> = text.lines().collect();
    host_keys_from(&lines, host, port)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY_A: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    const KEY_B: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB";

    fn hashed(name: &str) -> String {
        let salt = b"0123456789abcdefghij";
        let mut mac = Hmac::<Sha1>::new_from_slice(salt).unwrap();
        mac.update(name.as_bytes());
        format!("|1|{}|{}", B64.encode(salt), B64.encode(mac.finalize().into_bytes()))
    }

    fn trusted(lines: &[&str], host: &str, port: u16) -> Vec<String> {
        let mut v: Vec<String> = host_keys_from(lines, host, port).trusted.into_iter().collect();
        v.sort();
        v
    }

    #[test]
    fn plain_any_key_type() {
        let a = format!("dev.svant.se ssh-ed25519 {KEY_A}");
        let b = format!("dev.svant.se ssh-rsa {KEY_B}");
        assert_eq!(trusted(&[&a, &b], "dev.svant.se", 22), vec![KEY_A, KEY_B]);
    }

    #[test]
    fn comma_names_case_comments_blanks() {
        let l = format!("other,DEV.svant.se,1.2.3.4 ssh-ed25519 {KEY_A} comment");
        assert_eq!(trusted(&["# comment", "", &l], "dev.svant.se", 22), vec![KEY_A]);
    }

    #[test]
    fn other_hosts_and_prefixes_dont_match() {
        let a = format!("dev.svant.se.evil ssh-ed25519 {KEY_A}");
        let b = format!("svant.se ssh-ed25519 {KEY_B}");
        assert!(trusted(&[&a, &b], "dev.svant.se", 22).is_empty());
    }

    #[test]
    fn wildcards() {
        let a = format!("*.svant.se ssh-ed25519 {KEY_A}");
        let b = format!("dev?svant.se ssh-ed25519 {KEY_B}");
        assert_eq!(trusted(&[&a, &b], "dev.svant.se", 22), vec![KEY_A, KEY_B]);
        assert!(trusted(&[&a], "svant.se", 22).is_empty());
    }

    #[test]
    fn negation_overrides() {
        let a = format!("*.svant.se,!dev.svant.se ssh-ed25519 {KEY_A}");
        assert!(trusted(&[&a], "dev.svant.se", 22).is_empty());
    }

    #[test]
    fn hashed_names() {
        let a = format!("{} ssh-ed25519 {KEY_A}", hashed("dev.svant.se"));
        let b = format!("{} ssh-ed25519 {KEY_B}", hashed("other"));
        assert_eq!(trusted(&[&a, &b], "dev.svant.se", 22), vec![KEY_A]);
    }

    #[test]
    fn non_default_port() {
        let a = format!("dev.svant.se ssh-ed25519 {KEY_A}");
        let b = format!("[dev.svant.se]:2222 ssh-ed25519 {KEY_B}");
        let c = format!("{} ssh-rsa {KEY_A}", hashed("[dev.svant.se]:2222"));
        assert_eq!(trusted(&[&a, &b, &c], "dev.svant.se", 2222), vec![KEY_A, KEY_B]);
        assert_eq!(trusted(&[&a, &b, &c], "dev.svant.se", 22), vec![KEY_A]);
    }

    #[test]
    fn revoked_and_cert_authority() {
        let a = format!("@revoked dev.svant.se ssh-ed25519 {KEY_A}");
        let b = format!("@cert-authority dev.svant.se ssh-ed25519 {KEY_B}");
        let k = host_keys_from(&[&a, &b], "dev.svant.se", 22);
        assert!(k.trusted.is_empty());
        assert_eq!(k.revoked.into_iter().collect::<Vec<_>>(), vec![KEY_A.to_string()]);
    }

    #[test]
    fn crlf_and_malformed() {
        let a = format!("dev.svant.se ssh-ed25519 {KEY_A}\r");
        assert_eq!(trusted(&[&a, "dev.svant.se ssh-ed25519", "|1|bad dev.svant.se x"], "dev.svant.se", 22), vec![KEY_A]);
    }
}
