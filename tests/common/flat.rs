//! The installers wrap what they print at 80 columns; tests read it unwrapped.

/// `out` with each run of whitespace, line breaks included, as one space.
pub fn flat(out: impl AsRef<[u8]>) -> String {
    String::from_utf8_lossy(out.as_ref())
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
