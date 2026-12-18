use std::path::PathBuf;

use bt_core::{BtError, BtErrorKind};

fn uri_error(message: &'static str) -> BtError {
    BtError::new(BtErrorKind::Io, message)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(bytes: &[u8]) -> Result<Vec<u8>, BtError> {
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return Err(uri_error("X11 剪贴板文件 URI 百分号编码非法"));
            }
            let high = hex_value(bytes[index + 1]).ok_or_else(|| uri_error("X11 剪贴板文件 URI 百分号编码非法"))?;
            let low = hex_value(bytes[index + 2]).ok_or_else(|| uri_error("X11 剪贴板文件 URI 百分号编码非法"))?;
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    Ok(decoded)
}

/// 严格按 RFC 8089 解析本地 `file://` URI；拒绝远程 authority、相对路径、NUL 与非 file scheme。
pub(crate) fn parse_local_file_uri(line: &[u8]) -> Result<PathBuf, BtError> {
    if line.len() < 7 || !line[..7].eq_ignore_ascii_case(b"file://") {
        return Err(uri_error("X11 剪贴板文件 URI 仅支持本地 file://"));
    }
    let rest = &line[7..];
    let path_start = rest
        .iter()
        .position(|byte| *byte == b'/')
        .ok_or_else(|| uri_error("X11 剪贴板文件 URI 缺少绝对路径"))?;
    let authority = &rest[..path_start];
    if !authority.is_empty() && !authority.eq_ignore_ascii_case(b"localhost") {
        return Err(uri_error("X11 剪贴板文件 URI 不允许远程主机"));
    }
    let encoded_path = &rest[path_start..];
    if encoded_path.first() != Some(&b'/') {
        return Err(uri_error("X11 剪贴板文件 URI 路径必须为绝对路径"));
    }
    let decoded = percent_decode(encoded_path)?;
    if decoded.contains(&0) {
        return Err(uri_error("X11 剪贴板文件 URI 包含 NUL 字节"));
    }
    if decoded.first() != Some(&b'/') {
        return Err(uri_error("X11 剪贴板文件 URI 路径必须为绝对路径"));
    }
    #[cfg(unix)]
    {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        Ok(PathBuf::from(OsString::from_vec(decoded)))
    }
    #[cfg(not(unix))]
    {
        let path = String::from_utf8(decoded).map_err(|_| uri_error("X11 剪贴板文件 URI 编码非法"))?;
        Ok(PathBuf::from(path))
    }
}

pub(crate) fn parse_file_uri_list(bytes: &[u8], gnome: bool) -> Result<Vec<PathBuf>, BtError> {
    let mut lines = bytes.split(|byte| *byte == b'\n');
    if gnome {
        let first = lines.next().unwrap_or(b"");
        let first = first.strip_suffix(b"\r").unwrap_or(first);
        if first != b"copy" && first != b"cut" {
            return Err(uri_error("GNOME 剪贴板文件列表首行必须为 copy 或 cut"));
        }
    }
    let mut paths = Vec::new();
    for raw_line in lines {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if line.is_empty() || line[0] == b'#' {
            continue;
        }
        paths.push(parse_local_file_uri(line)?);
    }
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_ok(input: &[u8]) -> PathBuf {
        parse_local_file_uri(input).unwrap()
    }

    #[test]
    fn parse_local_file_uri_accepts_local_absolute_forms() {
        assert_eq!(parse_ok(b"file:///abs/path"), PathBuf::from("/abs/path"));
        assert_eq!(parse_ok(b"file://localhost/abs"), PathBuf::from("/abs"));
        assert_eq!(parse_ok(b"file://LOCALHOST/abs"), PathBuf::from("/abs"));
        assert_eq!(parse_ok(b"file://LocalHost/"), PathBuf::from("/"));
        assert_eq!(parse_ok(b"FILE:///A%20B.txt"), PathBuf::from("/A B.txt"));
        assert_eq!(parse_ok(b"file:///"), PathBuf::from("/"));
    }

    #[test]
    fn parse_local_file_uri_rejects_remote_relative_nul_and_other_schemes() {
        for input in [
            &b"file://host/path"[..],
            &b"file://host"[..],
            &b"file://relative"[..],
            &b"file://relative/path"[..],
            &b"file://"[..],
            &b"file:/abs"[..],
            &b"file:///tmp/a%00b"[..],
            &b"file:///tmp/a\0b"[..],
            &b"http://example.com/a"[..],
            &b"smb://host/share"[..],
            &b"file:///tmp/%ZZ"[..],
            &b"file:///tmp/%2"[..],
            &b"file://remote:0/path"[..],
        ] {
            assert!(
                parse_local_file_uri(input).is_err(),
                "必须拒绝非法 URI：{}",
                String::from_utf8_lossy(input)
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn parse_local_file_uri_preserves_non_utf8_bytes_on_unix() {
        use std::os::unix::ffi::OsStrExt;
        let path = parse_ok(b"file:///tmp/%FF%FE%E4%B8%AD");
        assert_eq!(path.as_os_str().as_bytes(), b"/tmp/\xFF\xFE\xE4\xB8\xAD");
    }

    #[test]
    fn parse_file_uri_list_requires_strict_gnome_header() {
        assert_eq!(
            parse_file_uri_list(b"copy\nfile:///tmp/a%23b.txt\n", true).unwrap(),
            vec![PathBuf::from("/tmp/a#b.txt")]
        );
        assert_eq!(
            parse_file_uri_list(b"cut\r\nfile:///tmp/a\r\n", true).unwrap(),
            vec![PathBuf::from("/tmp/a")]
        );
        assert!(parse_file_uri_list(b"file:///tmp/a\n", true).is_err());
        assert!(parse_file_uri_list(b"link\nfile:///tmp/a\n", true).is_err());
        assert!(parse_file_uri_list(b"file:///tmp/a\ncopy\n", true).is_err());
        assert!(parse_file_uri_list(b"COPY\nfile:///tmp/a\n", true).is_err());
        assert!(parse_file_uri_list(b"\ncopy\nfile:///tmp/a\n", true).is_err());
        assert!(parse_file_uri_list(b"", true).is_err());
        assert_eq!(parse_file_uri_list(b"copy\n", true).unwrap(), Vec::<PathBuf>::new());
        assert!(
            parse_file_uri_list(b"file:///tmp/a\n", false).is_ok(),
            "uri-list 不要求 GNOME 首行"
        );
    }

    #[test]
    fn parse_file_uri_list_rejects_mixed_remote_schemes_and_comments() {
        assert_eq!(
            parse_file_uri_list(b"# comment\r\nfile:///tmp/%E7%A9%BA%20%E6%A0%BC.txt\r\n", false).unwrap(),
            vec![PathBuf::from("/tmp/空 格.txt")]
        );
        assert!(parse_file_uri_list(b"file:///tmp/a\nhttp://example.com/b\n", false).is_err());
        assert!(parse_file_uri_list(b"smb://host/share\n", false).is_err());
        assert!(parse_file_uri_list(b"file://host/path\n", false).is_err());
        assert!(parse_file_uri_list(b"copy\nfile:///tmp/a\nhttp://x\n", true).is_err());
        assert!(parse_file_uri_list(b"copy\n# comment\nfile:///tmp/a\n", true).is_ok());
    }
}
