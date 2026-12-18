//! A file's line endings, restored after a serialiser that writes only `\n`.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineEnding {
    Lf,
    Crlf,
}

impl LineEnding {
    /// The ending most of `text`'s lines use; LF on a tie or no line break.
    pub fn of(text: &str) -> Self {
        let lines = text.split_inclusive('\n');
        let (crlf, lf) = lines.fold((0, 0), |(crlf, lf), line| {
            match (line.ends_with("\r\n"), line.ends_with('\n')) {
                (true, _) => (crlf + 1, lf),
                (false, true) => (crlf, lf + 1),
                _ => (crlf, lf),
            }
        });
        match crlf > lf {
            true => Self::Crlf,
            false => Self::Lf,
        }
    }

    /// `text` with every line break made this ending.
    pub fn apply(self, text: &str) -> String {
        let lf = text.replace("\r\n", "\n");
        match self {
            Self::Lf => lf,
            Self::Crlf => lf.replace('\n', "\r\n"),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::Crlf => "\r\n",
        }
    }
}

/// `text`, an edit of `original` that may have lost its line endings, with
/// each line it keeps from `original` ended as it was there, byte for byte,
/// and each other line in [`LineEnding::of`] `original`.
pub fn restore(original: &str, text: &str) -> String {
    let kept: Vec<&str> = original.split_inclusive('\n').collect();
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let (kept_keys, keys): (Vec<_>, Vec<_>) = (
        kept.iter().map(|l| key(l)).collect(),
        lines.iter().map(|l| key(l)).collect(),
    );
    let ending = LineEnding::of(original).as_str();
    let mut out = String::with_capacity(text.len());
    for op in similar::capture_diff_slices(similar::Algorithm::Myers, &kept_keys, &keys) {
        match op.tag() {
            similar::DiffTag::Equal => out.extend(kept[op.old_range()].iter().copied()),
            _ => {
                for line in &lines[op.new_range()] {
                    match line.strip_suffix('\n') {
                        Some(body) => {
                            out.push_str(body.strip_suffix('\r').unwrap_or(body));
                            out.push_str(ending);
                        }
                        None => out.push_str(line),
                    }
                }
            }
        }
    }
    out
}

/// `line` without the carriage returns before its `\n`, so a line matches
/// itself whether or not something stripped one of them.
fn key(line: &str) -> (&str, bool) {
    match line.strip_suffix('\n') {
        Some(body) => (body.trim_end_matches('\r'), true),
        None => (line, false),
    }
}

#[cfg(test)]
mod tests {
    use super::{LineEnding, restore};

    #[test]
    fn a_files_ending_is_the_one_most_of_its_lines_use() {
        assert_eq!(LineEnding::of("a\nb\r\nc\r\n"), LineEnding::Crlf);
        assert_eq!(LineEnding::of("a\r\nb\nc\n"), LineEnding::Lf);
        assert_eq!(LineEnding::of("a\r\nb\n"), LineEnding::Lf);
        assert_eq!(LineEnding::of("a"), LineEnding::Lf);
    }

    #[test]
    fn an_lf_rewrite_of_a_crlf_file_is_crlf() {
        assert_eq!(
            restore("a = 1\r\nb = 2\r\n", "a = 1\nb = 3\n"),
            "a = 1\r\nb = 3\r\n"
        );
    }

    #[test]
    fn an_lf_file_stays_lf() {
        assert_eq!(
            restore("a = 1\nb = 2\n", "a = 1\nb = 3\nc = 4\n"),
            "a = 1\nb = 3\nc = 4\n"
        );
    }

    #[test]
    fn kept_lines_keep_their_own_endings_and_new_ones_take_the_majority() {
        let original = "one\ntwo\r\nthree\r\nfour\r\nfive\n";

        let restored = restore(original, "one\ntwo\n3\nfour\nfive\n");

        assert_eq!(restored, "one\ntwo\r\n3\r\nfour\r\nfive\n");
    }

    #[test]
    fn a_line_with_two_carriage_returns_survives_losing_one() {
        let original = "one\r\ntwo\r\r\nthree\r\n";

        assert_eq!(
            restore(original, "one\ntwo\r\n3\n"),
            "one\r\ntwo\r\r\n3\r\n"
        );
    }

    #[test]
    fn a_rewrite_that_kept_some_crlf_lines_is_restored_the_same() {
        let original = "one\ntwo\r\nthree\r\n";

        assert_eq!(
            restore(original, "one\r\ntwo\r\nadded\n"),
            "one\ntwo\r\nadded\r\n"
        );
    }

    #[test]
    fn a_last_line_keeps_whether_it_has_a_newline() {
        assert_eq!(restore("a\r\nb", "a\nc"), "a\r\nc");
        assert_eq!(restore("a\r\nb", "a\nb\n"), "a\r\nb\r\n");
        assert_eq!(restore("", "a\nb\n"), "a\nb\n");
    }
}
