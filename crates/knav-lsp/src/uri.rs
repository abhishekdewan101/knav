use lsp_types::Uri;
use std::path::{Path, PathBuf};
use std::str::FromStr;

pub fn path_to_uri(path: &Path) -> Option<Uri> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    // Encode the raw OS bytes: `to_string_lossy` would map non-UTF-8 path bytes to U+FFFD and
    // the URI could never round-trip back to the real path.
    #[cfg(unix)]
    let raw: Vec<u8> = {
        use std::os::unix::ffi::OsStrExt;
        abs.as_os_str().as_bytes().to_vec()
    };
    #[cfg(not(unix))]
    let raw: Vec<u8> = abs.to_string_lossy().as_bytes().to_vec();
    let encoded = percent_encode_path(&raw);
    let uri_str = if encoded.starts_with('/') {
        format!("file://{encoded}")
    } else {
        format!("file:///{encoded}")
    };
    Uri::from_str(&uri_str).ok()
}

pub fn uri_to_path(uri: &Uri) -> Option<PathBuf> {
    let s = uri.as_str();
    let rest = s.strip_prefix("file://")?;
    // Strip optional query / fragment
    let rest = rest.split(&['?', '#'][..]).next().unwrap_or(rest);
    // Handle `file://localhost/path` authority
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    let decoded = percent_decode(rest);
    // Handle Windows drive letter `/C:/...` -> `C:/...`
    let cleaned: &[u8] = if decoded.len() >= 3
        && decoded[0] == b'/'
        && decoded[1].is_ascii_alphabetic()
        && decoded[2] == b':'
    {
        &decoded[1..]
    } else {
        &decoded
    };
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Some(PathBuf::from(std::ffi::OsString::from_vec(
            cleaned.to_vec(),
        )))
    }
    #[cfg(not(unix))]
    {
        Some(PathBuf::from(String::from_utf8_lossy(cleaned).into_owned()))
    }
}

fn percent_encode_path(s: &[u8]) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s {
        let keep = b.is_ascii_alphanumeric()
            || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~');
        if keep {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn percent_decode(s: &str) -> Vec<u8> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn non_utf8_paths_round_trip() {
        use super::*;
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let p = PathBuf::from(OsStr::from_bytes(b"/tmp/knav-\xff\xfe-dir/\x80.kt"));
        let uri = path_to_uri(&p).unwrap();
        assert!(!uri.as_str().contains('\u{FFFD}'), "{}", uri.as_str());
        assert_eq!(uri_to_path(&uri).unwrap(), p);
    }
}
