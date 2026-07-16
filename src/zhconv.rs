//! Traditional → Simplified Chinese character conversion.
//!
//! Zero dependencies. Uses about ~30KB of static character mapping data.
//! The mapping table is compiled into a `HashMap` once at first use via `std::sync::LazyLock`.

use std::{collections::HashMap, sync::LazyLock};

/// Sorted by traditional character. Auto-generated from OpenCC.
const T2S_DATA: &[(char, char)] = include!("t2s_data.rs");

static T2S_MAP: LazyLock<HashMap<char, char>> = LazyLock::new(|| {
    let mut m = HashMap::with_capacity(T2S_DATA.len());
    for &(t, s) in T2S_DATA {
        m.insert(t, s);
    }
    m
});

/// Convert traditional Chinese text to simplified Chinese.
/// Characters not in the mapping table are kept as-is.
pub fn t2s(text: &str) -> String {
    text.chars()
        .map(|c| T2S_MAP.get(&c).copied().unwrap_or(c))
        .collect()
}

/// Normalize a string: traditional→simplified, then lowercase, then trim.
pub fn normalize(text: &str) -> String {
    t2s(text).to_lowercase().trim().to_owned()
}
