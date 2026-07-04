use sha1::{Digest, Sha1};

/// Extract the info-hash from a .torrent file's bencoded data.
/// Returns `None` if the data is not a valid torrent file.
pub(super) fn extract_infohash(data: &[u8]) -> Option<Vec<String>> {
    let (start, end) = find_info_range(data)?;
    let info_bytes = &data[start..end];
    let mut hasher = Sha1::new();
    hasher.update(info_bytes);
    Some(vec![hex::encode(hasher.finalize())])
}

/// Find the byte range of the `info` dictionary in a bencoded torrent file.
fn find_info_range(data: &[u8]) -> Option<(usize, usize)> {
    let mut pos = 0;
    if data.get(pos)? != &b'd' {
        return None;
    }
    pos += 1;

    while pos < data.len() && data[pos] != b'e' {
        let (key, key_end) = read_bstr(data, pos)?;
        pos = key_end;

        if key == b"info" {
            let value_start = pos;
            let (_, value_end) = skip_bvalue(data, pos)?;
            return Some((value_start, value_end));
        } else {
            let (_, new_pos) = skip_bvalue(data, pos)?;
            pos = new_pos;
        }
    }
    None
}

/// Read a bencoded byte string at `start`, returning the string bytes and new position.
fn read_bstr(data: &[u8], start: usize) -> Option<(&[u8], usize)> {
    let colon = data[start..].iter().position(|&b| b == b':')?;
    let len: usize = std::str::from_utf8(&data[start..start + colon])
        .ok()?
        .parse()
        .ok()?;
    let data_start = start + colon + 1;
    let data_end = data_start + len;
    if data_end > data.len() {
        return None;
    }
    Some((&data[data_start..data_end], data_end))
}

/// Skip a bencoded value at `start`, returning (bytes_skipped, new_position).
fn skip_bvalue(data: &[u8], start: usize) -> Option<(usize, usize)> {
    let mut pos = start;
    match *data.get(pos)? {
        b'i' => {
            pos += 1;
            while pos < data.len() && data[pos] != b'e' {
                pos += 1;
            }
            pos += 1;
        }
        b'l' => {
            pos += 1;
            while pos < data.len() && data[pos] != b'e' {
                let (_, new_pos) = skip_bvalue(data, pos)?;
                pos = new_pos;
            }
            pos += 1;
        }
        b'd' => {
            pos += 1;
            while pos < data.len() && data[pos] != b'e' {
                let (_, key_end) = read_bstr(data, pos)?;
                pos = key_end;
                let (_, val_end) = skip_bvalue(data, pos)?;
                pos = val_end;
            }
            pos += 1;
        }
        b'0'..=b'9' => {
            let (_, str_end) = read_bstr(data, pos)?;
            pos = str_end;
        }
        _ => return None,
    }
    Some((pos - start, pos))
}
