//! Small helpers shared across modules.

use std::time::{SystemTime, UNIX_EPOCH};

/// Seconds since the Unix epoch.
pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Lower-case hex of random bytes.
pub fn random_hex(nbytes: usize) -> String {
    let mut out = String::with_capacity(nbytes * 2);
    for _ in 0..nbytes {
        let b: u8 = rand::random();
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// True when `s` is a well-formed lower-case or upper-case sha256 hex string.
pub fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Parse "sha256:<hex>" or bare "<hex>" into lower-case hex.
pub fn parse_digest(s: &str) -> Option<String> {
    let h = s.strip_prefix("sha256:").unwrap_or(s);
    if is_sha256_hex(h) {
        Some(h.to_ascii_lowercase())
    } else {
        None
    }
}

/// Parse a size such as `1048576`, `512MiB`, `20 GB`.
pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let split = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let n: f64 = num.parse().ok()?;
    let mult: f64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1.0,
        "k" | "kb" => 1e3,
        "kib" => 1024.0,
        "m" | "mb" => 1e6,
        "mib" => 1024.0 * 1024.0,
        "g" | "gb" => 1e9,
        "gib" => 1024.0 * 1024.0 * 1024.0,
        "t" | "tb" => 1e12,
        "tib" => 1024.0_f64.powi(4),
        _ => return None,
    };
    Some((n * mult) as u64)
}

/// Format a byte count for humans.
pub fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

/// Minimal levelled logging to stderr. `UBIQUE_LOG=debug` enables debug lines.
pub fn debug_enabled() -> bool {
    use std::sync::OnceLock;
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("UBIQUE_LOG")
            .map(|v| v.eq_ignore_ascii_case("debug"))
            .unwrap_or(false)
    })
}

#[macro_export]
macro_rules! info {
    ($($arg:tt)*) => { eprintln!("ubique: {}", format!($($arg)*)) };
}

#[macro_export]
macro_rules! debug {
    ($($arg:tt)*) => { if $crate::util::debug_enabled() { eprintln!("ubique[debug]: {}", format!($($arg)*)) } };
}

/// Hex sha256 of a byte slice.
pub fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(data))
}

/// The first 60 hex characters of a hash: the DNS-SD subtype label payload.
pub fn hash_prefix60(hash: &str) -> &str {
    &hash[..60.min(hash.len())]
}

/// Match a glob with `*` (any run of characters) against `text`.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti, mut star, mut mark) = (0usize, 0usize, None::<usize>, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Create or replace a file that only its creator (and, on Windows, the administrators) can read.
pub fn write_private_file(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let _ = std::fs::remove_file(path);
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(data)
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, data)?;
        restrict_to_owner(path);
        Ok(())
    }
}

/// Windows: drop inherited permissions and grant access to the current user, SYSTEM and
/// Administrators only.
#[cfg(not(unix))]
pub fn restrict_to_owner(path: &std::path::Path) {
    let user = std::env::var("USERNAME").unwrap_or_default();
    let mut cmd = std::process::Command::new("icacls");
    cmd.arg(path).arg("/inheritance:r").arg("/grant:r");
    if !user.is_empty() {
        cmd.arg(format!("{user}:F"));
    }
    cmd.arg("SYSTEM:F").arg("Administrators:F");
    let _ = cmd.output();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(parse_size("1024"), Some(1024));
        assert_eq!(parse_size("2GiB"), Some(2 * 1024 * 1024 * 1024));
        assert_eq!(parse_size("1 MB"), Some(1_000_000));
        assert_eq!(parse_size("x"), None);
    }

    #[test]
    fn digests() {
        let h = "a".repeat(64);
        assert_eq!(parse_digest(&format!("sha256:{h}")), Some(h.clone()));
        assert_eq!(parse_digest("sha256:abc"), None);
        assert_eq!(hash_prefix60(&h).len(), 60);
    }

    #[test]
    fn globs() {
        assert!(glob_match("library/*", "library/alpine"));
        assert!(glob_match("*", "x/y"));
        assert!(!glob_match("library/*", "other/alpine"));
        assert!(glob_match("a*c", "abbbc"));
    }
}
