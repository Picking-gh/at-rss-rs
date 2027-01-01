use sha1::{Digest, Sha1};

/// Maximum allowed bencode nesting depth.
///
/// Torrent files are normally only a few levels deep. Limiting recursion
/// prevents a malicious `.torrent` from causing a stack overflow.
const MAX_DEPTH: usize = 64;

/// Result of inspecting a torrent's `info` dictionary.
pub(super) enum TorrentInfo {
    /// v1 SHA1 info-hash of the `info` dictionary (also used for hybrid
    /// torrents that retain a v1 `pieces` field).
    V1Hash(String),
    /// Pure BitTorrent v2 torrent: `meta version` >= 2 with no v1 `pieces`.
    V2OnlyUnsupported,
}

/// Extract a v1 info-hash from a .torrent file's bencoded data.
/// Returns `None` if the data is not a valid torrent file; pure v2-only
/// torrents are returned as `V2OnlyUnsupported` instead of being hashed.
pub(super) fn extract_info(data: &[u8]) -> Option<TorrentInfo> {
    let (start, end) = find_info_range(data)?;
    let info_bytes = data.get(start..end)?;
    let (has_pieces, has_v2) = info_dict_formats(data, start, end);
    if has_v2 && !has_pieces {
        return Some(TorrentInfo::V2OnlyUnsupported);
    }
    let mut hasher = Sha1::new();
    hasher.update(info_bytes);
    Some(TorrentInfo::V1Hash(hex::encode(hasher.finalize())))
}

/// Returns `(has_pieces, has_v2_meta_version)` for the `info` dictionary.
/// Pure v2-only torrents have `meta version` >= 2 and no `pieces`; hybrid
/// torrents have both and are handled through their v1 SHA1 info-hash.
fn info_dict_formats(data: &[u8], start: usize, end: usize) -> (bool, bool) {
    let mut pos = start + 1;
    let mut has_pieces = false;
    let mut meta_version = None;
    while pos < end {
        if data.get(pos) == Some(&b'e') {
            break;
        }
        let Some((key, key_end)) = read_bstr(data, pos) else {
            return (has_pieces, meta_version.is_some_and(|v| v >= 2));
        };
        if key_end <= pos {
            return (has_pieces, meta_version.is_some_and(|v| v >= 2));
        }
        pos = key_end;
        let Some((_, value_end)) = skip_bvalue(data, pos, 1) else {
            return (has_pieces, meta_version.is_some_and(|v| v >= 2));
        };
        if value_end <= pos || value_end > end {
            return (has_pieces, meta_version.is_some_and(|v| v >= 2));
        }
        if key == b"pieces" {
            has_pieces = true;
        } else if key == b"meta version" {
            meta_version = parse_bencode_int(data, pos);
        }
        pos = value_end;
    }
    (has_pieces, meta_version.is_some_and(|v| v >= 2))
}

fn parse_bencode_int(data: &[u8], start: usize) -> Option<i64> {
    let rest = data.get(start..)?;
    if rest.first() != Some(&b'i') {
        return None;
    }
    let end = rest.iter().position(|&b| b == b'e')?;
    std::str::from_utf8(rest.get(1..end)?).ok()?.parse().ok()
}

/// Find the byte range of the `info` dictionary in a bencoded torrent file.
fn find_info_range(data: &[u8]) -> Option<(usize, usize)> {
    if data.first()? != &b'd' {
        return None;
    }
    let mut pos = 1;

    loop {
        if *data.get(pos)? == b'e' {
            return None;
        }

        let (key, key_end) = read_bstr(data, pos)?;
        if key_end <= pos {
            return None;
        }
        pos = key_end;

        let value_start = pos;
        let (_, value_end) = skip_bvalue(data, pos, 1)?;
        if value_end <= value_start || value_end > data.len() {
            return None;
        }
        if key == b"info" {
            // A torrent's info value must be a dictionary.
            if data.get(value_start) != Some(&b'd') {
                return None;
            }
            return Some((value_start, value_end));
        }
        pos = value_end;
    }
}

/// Read a bencoded byte string at `start`, returning the string bytes and new position.
fn read_bstr(data: &[u8], start: usize) -> Option<(&[u8], usize)> {
    let rest = data.get(start..)?;
    let colon = rest.iter().position(|&b| b == b':')?;
    let len: usize = std::str::from_utf8(rest.get(..colon)?).ok()?.parse().ok()?;
    let data_start = start.checked_add(colon)?.checked_add(1)?;
    let data_end = data_start.checked_add(len)?;
    if data_end > data.len() {
        return None;
    }
    Some((data.get(data_start..data_end)?, data_end))
}

/// Skip a bencoded value at `start`, returning (bytes_skipped, new_position).
fn skip_bvalue(data: &[u8], start: usize, depth: usize) -> Option<(usize, usize)> {
    if depth > MAX_DEPTH {
        return None;
    }

    let mut pos = start;
    match *data.get(pos)? {
        b'i' => {
            pos += 1;
            if data.get(pos) == Some(&b'-') {
                pos += 1;
            }
            let digits_start = pos;
            while pos < data.len() && data[pos].is_ascii_digit() {
                pos += 1;
            }
            if pos == digits_start || data.get(pos) != Some(&b'e') {
                return None;
            }
            pos += 1;
        }
        b'l' => {
            pos += 1;
            loop {
                match *data.get(pos)? {
                    b'e' => {
                        pos += 1;
                        break;
                    }
                    _ => {
                        let (_, new_pos) = skip_bvalue(data, pos, depth + 1)?;
                        if new_pos <= pos {
                            return None;
                        }
                        pos = new_pos;
                    }
                }
            }
        }
        b'd' => {
            pos += 1;
            loop {
                match *data.get(pos)? {
                    b'e' => {
                        pos += 1;
                        break;
                    }
                    _ => {
                        let (_, key_end) = read_bstr(data, pos)?;
                        if key_end <= pos {
                            return None;
                        }
                        pos = key_end;
                        let (_, val_end) = skip_bvalue(data, pos, depth + 1)?;
                        if val_end <= pos {
                            return None;
                        }
                        pos = val_end;
                    }
                }
            }
        }
        b'0'..=b'9' => {
            let (_, str_end) = read_bstr(data, pos)?;
            if str_end <= pos {
                return None;
            }
            pos = str_end;
        }
        _ => return None,
    }
    Some((pos - start, pos))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha1_hex(data: &[u8]) -> String {
        let mut h = Sha1::new();
        h.update(data);
        hex::encode(h.finalize())
    }

    #[test]
    fn extracts_info_hash_from_valid_torrent() {
        let info = b"d4:name1:ae";
        let mut torrent = Vec::new();
        torrent.extend_from_slice(b"d4:info");
        torrent.extend_from_slice(info);
        torrent.push(b'e');

        match extract_info(&torrent).expect("valid torrent") {
            TorrentInfo::V1Hash(hash) => assert_eq!(hash, sha1_hex(info)),
            TorrentInfo::V2OnlyUnsupported => panic!("v1 torrent marked v2-only"),
        }
    }

    #[test]
    fn marks_v2_only_torrent_unsupported() {
        let info = b"d12:meta versioni2e4:name1:ae";
        let mut torrent = Vec::new();
        torrent.extend_from_slice(b"d4:info");
        torrent.extend_from_slice(info);
        torrent.push(b'e');

        assert!(matches!(
            extract_info(&torrent),
            Some(TorrentInfo::V2OnlyUnsupported)
        ));
    }

    #[test]
    fn hybrid_torrent_uses_v1_info_hash() {
        let info = b"d12:meta versioni2e6:pieces1:ae";
        let mut torrent = Vec::new();
        torrent.extend_from_slice(b"d4:info");
        torrent.extend_from_slice(info);
        torrent.push(b'e');

        match extract_info(&torrent).expect("valid hybrid torrent") {
            TorrentInfo::V1Hash(hash) => assert_eq!(hash, sha1_hex(info)),
            TorrentInfo::V2OnlyUnsupported => panic!("hybrid torrent marked v2-only"),
        }
    }

    #[test]
    fn rejects_truncated_values_without_panicking() {
        // Missing closing 'e' for integer / list / dict values.
        assert!(extract_info(b"d4:infoi123").is_none());
        assert!(extract_info(b"d4:infol1:a").is_none());
        assert!(extract_info(b"d4:infod1:ai1").is_none());
        assert!(extract_info(b"d4:info999999999999999999999999:a").is_none());
        assert!(extract_info(b"").is_none());
    }

    #[test]
    fn rejects_non_dict_info_and_malformed_integers() {
        assert!(extract_info(b"d4:info4:xxxxe").is_none());
        assert!(extract_info(b"d4:infol1:ae").is_none());
        assert!(extract_info(b"d4:infod1:ai12x34ee").is_none());
        assert!(extract_info(b"d4:infod1:aiee").is_none());
    }

    #[test]
    fn rejects_excessive_nesting_without_stack_overflow() {
        let mut torrent = b"d4:info".to_vec();
        torrent.extend_from_slice(&[b'l'; 500]);
        torrent.extend_from_slice(&[b'e'; 500]);
        torrent.push(b'e');
        assert!(extract_info(&torrent).is_none());
    }
}
