use sha1::{Digest, Sha1};

/// Maximum allowed bencode nesting depth.
///
/// Torrent files are normally only a few levels deep. Limiting recursion
/// prevents a malicious `.torrent` from causing a stack overflow.
const MAX_DEPTH: usize = 64;

/// Extract the info-hash from a .torrent file's bencoded data.
/// Returns `None` if the data is not a valid torrent file.
pub(super) fn extract_infohash(data: &[u8]) -> Option<Vec<String>> {
    let (start, end) = find_info_range(data)?;
    let info_bytes = data.get(start..end)?;
    let mut hasher = Sha1::new();
    hasher.update(info_bytes);
    Some(vec![hex::encode(hasher.finalize())])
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

        let hashes = extract_infohash(&torrent).expect("valid torrent");
        assert_eq!(hashes, vec![sha1_hex(info)]);
    }

    #[test]
    fn rejects_truncated_values_without_panicking() {
        // Missing closing 'e' for integer / list / dict values.
        assert!(extract_infohash(b"d4:infoi123").is_none());
        assert!(extract_infohash(b"d4:infol1:a").is_none());
        assert!(extract_infohash(b"d4:infod1:ai1").is_none());
        assert!(extract_infohash(b"d4:info999999999999999999999999:a").is_none());
        assert!(extract_infohash(b"").is_none());
    }

    #[test]
    fn rejects_non_dict_info_and_malformed_integers() {
        assert!(extract_infohash(b"d4:info4:xxxxe").is_none());
        assert!(extract_infohash(b"d4:infol1:ae").is_none());
        assert!(extract_infohash(b"d4:infod1:ai12x34ee").is_none());
        assert!(extract_infohash(b"d4:infod1:aiee").is_none());
    }

    #[test]
    fn rejects_excessive_nesting_without_stack_overflow() {
        let mut torrent = b"d4:info".to_vec();
        torrent.extend_from_slice(&[b'l'; 500]);
        torrent.extend_from_slice(&[b'e'; 500]);
        torrent.push(b'e');
        assert!(extract_infohash(&torrent).is_none());
    }
}
