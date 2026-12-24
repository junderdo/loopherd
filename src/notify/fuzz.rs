//! Compares [`summary`] against another revision's on seeded random questions, to show
//! a redaction change hides at least what the base hid. `scripts/redaction-fuzz` drives
//! both tests; each is ignored in a plain `cargo test`.

use super::{MAX_TEXT, summary};
use std::collections::HashMap;
use std::fmt::Write as _;

/// Shapes that leaked in earlier attempts at reading non-ASCII quotes.
const KNOWN_SHAPES: [&str; 19] = [
    "TOKEN passphrase=Bearer” abc123def456 then merge?",
    "TOKEN passphrase=\"Bearer\" abc123def456 then merge?",
    "password: ‘a’ꭓb hunter22 xyz’ ok?",
    "password: ‘a’ɐb hunter22 xyz’ ok?",
    "password: ‘a’ﬁb hunter22 xyz’ ok?",
    "password: ‘a’ｂb hunter22 xyz’ ok?",
    "password: ‘a’ᴀb hunter22 xyz’ ok?",
    "password: ‘a’ấb hunter22 xyz’ ok?",
    "password: ‘a’ḍb hunter22 xyz’ ok?",
    "password passphrase=hunter22 auth=password” abc123def456 ok",
    "«password»: ‚password‘: auth abc123; sid=abc123;",
    "--password ’password’: password=\"abc abc” abc123;",
    "”password”= «password»: password=\"abc x] s3cr3tval",
    "‚password‘: «password»: «abc «TOKEN» s3cr3tval",
    "token : \"Bearer\" : \"token\"= abc hunter22;",
    "«token» : «Bearer» : «token»: abc hunter22;",
    "passphrase=Bearer’ : «password»: l’été abc123;",
    "abc’s passphrase=«Bearer» : “password”: it’s hunter22 session=abc123 Cookie:",
    "password: ‘п’ять hunter22’ ok?",
];

const KEYS: [&str; 18] = [
    "password",
    "passphrase",
    "token",
    "TOKEN",
    "PASSWORD",
    "SECRET",
    "auth",
    "session",
    "key",
    "Bearer",
    "Cookie",
    "Authorization",
    "GITHUB_TOKEN",
    "--password",
    "pw",
    "pass",
    "pwd",
    "sid",
];
const SEPARATORS: [&str; 7] = [":", "=", "is", "to", "was", "is:", "="];
const SECRETS: [&str; 7] = [
    "hunter22",
    "abc123def456",
    "s3cr3tval",
    "abc123",
    "xkcdqwrtz",
    "ghp_abcdefghijkl1234",
    "correct",
];
const PLAIN: [&str; 23] = [
    "https://u:pw@h/x",
    "https://x.io/?token=abc123",
    "then",
    "merge",
    "#107",
    "ok",
    "horse",
    "battery",
    "abc",
    "x]",
    "it’s",
    "l’été",
    "abc’s",
    "don't",
    "п’ять",
    "是吗",
    "Then",
    "the",
    "Set",
    "Use",
    "a",
    "v2",
    "flow",
];
const QUOTE_PAIRS: [(&str, &str); 18] = [
    ("‟", "”"),
    ("‛", "’"),
    ("＇", "＇"),
    ("‹", "›"),
    ("＂", "＂"),
    ("\"", "\""),
    ("'", "'"),
    ("“", "”"),
    ("”", "”"),
    ("„", "“"),
    ("„", "”"),
    ("‚", "‘"),
    ("‚", "’"),
    ("‘", "’"),
    ("’", "’"),
    ("«", "»"),
    ("»", "«"),
    ("(", ")"),
];
const ENDINGS: [&str; 8] = [",", ";", "?", "!", ".", ":", "=", "”"];

/// Parameters of a generated URL: plain, or holding a credential by name, by shape or
/// only by standing beside another. `SIG` is a random base64 signature, escaped.
const PARAMETERS: [&str; 16] = [
    "board=5",
    "state=1",
    "b=1",
    "token=abc123",
    "password=hunter22",
    "password=hun&ter22",
    "password=&hunter22",
    "password=",
    "client_secret=s3cr3tval",
    "code=s3cr3tc0de",
    "AWSAccessKeyId=AKIAIOSFODNN7EXAMPLE",
    "Expires=1141889120",
    "Signature=SIG",
    "sig=SIG",
    "skoid=3f2a8b1c-9d4e-4f60-8a7b-1c2d3e4f5a6b",
    "redirect=https%3A%2F%2Fu%3Ahunter2%40h%2F",
];
/// What may stand around a generated URL in its word.
const AROUND: [(&str, &str); 7] = [
    ("", ""),
    ("", ""),
    ("(", "),"),
    ("{\"url\":\"", "\",\"pin\":\"hunter22\"}"),
    ("pin=hunter22,", ""),
    ("“", "”;hunter22"),
    ("u:", ""),
];

/// xorshift64*, so the base and the head draw the same questions from a seed.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) as usize % n
    }

    fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
        from[self.below(from.len())]
    }

    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
}

fn signature(rng: &mut Rng) -> String {
    const BASE64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let text: String = (0..27).map(|_| BASE64[rng.below(64)] as char).collect();
    text.replace('+', "%2B").replace('/', "%2F") + "%3D"
}

fn url(rng: &mut Rng) -> String {
    let parameters: Vec<String> = (0..1 + rng.below(4))
        .map(|_| match rng.pick(&PARAMETERS) {
            signed if signed.contains("SIG") => signed.replace("SIG", &signature(rng)),
            plain => plain.to_string(),
        })
        .collect();
    let (before, after) = AROUND[rng.below(AROUND.len())];
    format!("{before}https://x.io/k?{}{after}", parameters.join("&"))
}

fn word(rng: &mut Rng) -> String {
    let mut word = match rng.below(12) {
        11 => url(rng),
        0..=2 => rng.pick(&KEYS).to_string(),
        10 => rng.pick(&["a", "b", "x7"]).repeat(5 + rng.below(40)),
        3 => rng.pick(&SEPARATORS).to_string(),
        4 | 5 => rng.pick(&SECRETS).to_string(),
        6 => {
            let (open, close) = QUOTE_PAIRS[rng.below(QUOTE_PAIRS.len())];
            let value = match rng.chance(50) {
                true => format!("{open}{}{close}", rng.pick(&SECRETS)),
                false => rng.pick(&SECRETS).to_string(),
            };
            format!("{}{}{value}", rng.pick(&KEYS), rng.pick(&[":", "="]))
        }
        _ => rng.pick(&PLAIN).to_string(),
    };
    if rng.chance(30) {
        let (open, close) = QUOTE_PAIRS[rng.below(QUOTE_PAIRS.len())];
        word = match rng.below(3) {
            0 => format!("{open}{word}"),
            1 => format!("{word}{close}"),
            _ => format!("{open}{word}{close}"),
        };
    }
    if rng.chance(20) {
        word.push_str(rng.pick(&ENDINGS));
    }
    word
}

fn questions(seed: u64, count: usize) -> impl Iterator<Item = String> {
    let mut rng = Rng(seed.max(1));
    let random = std::iter::repeat_with(move || {
        let words = match rng.chance(25) {
            true => 15 + rng.below(30),
            false => 3 + rng.below(9),
        };
        let words: Vec<String> = (0..words).map(|_| word(&mut rng)).collect();
        words.join(" ")
    });
    KNOWN_SHAPES
        .into_iter()
        .map(String::from)
        .chain(random)
        .take(count)
}

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("set {name}; see scripts/redaction-fuzz"))
}

fn seed_and_count() -> (u64, usize) {
    (
        env("LOOPHERD_FUZZ_SEED").parse().unwrap(),
        env("LOOPHERD_FUZZ_COUNT").parse().unwrap(),
    )
}

/// The parts of a generated URL that hold nothing secret. A base from before LH-1638
/// hid a URL with a credential whole; the head may show these of it.
const KEPT_PARTS: [&str; 21] = [
    "https",
    "x",
    "io",
    "k",
    "board",
    "5",
    "state",
    "1",
    "b",
    "token",
    "password",
    "client",
    "secret",
    "code",
    "AWSAccessKeyId",
    "Expires",
    "Signature",
    "sig",
    "skoid",
    "redirect",
    "url",
];

/// `summary` with each URL in it as only its parts that aren't [`KEPT_PARTS`], so a
/// secret shown beside a kept one stands out.
fn without_kept_urls(summary: &str) -> String {
    let words: Vec<String> = summary
        .split_whitespace()
        .map(|word| {
            if !word.contains("://") {
                return word.to_string();
            }
            let (word, cut) = match word.strip_suffix('…') {
                Some(word) => (word, "…"),
                None => (word, ""),
            };
            let word = match word.rfind('[') {
                Some(at) if !cut.is_empty() && "[redacted]".starts_with(&word[at..]) => &word[..at],
                _ => word,
            };
            let word = word.replace("[redacted]", " ");
            let parts: Vec<&str> = word
                .split(|c: char| !c.is_alphanumeric())
                .filter(|part| !part.is_empty() && !KEPT_PARTS.contains(part))
                .collect();
            parts.join(" ") + cut
        })
        .collect();
    words.join(" ")
}

/// Each word `summary` shows whole, without the punctuation a hidden value can leave
/// glued on, counted; and the words in the token a cut line ends on.
fn shown_words(summary: &str) -> (HashMap<&str, usize>, Vec<&str>) {
    let (whole, cut) = match summary.strip_suffix('…') {
        Some(line) => line.rsplit_once(' ').unwrap_or(("", line)),
        None => (summary, ""),
    };
    let mut shown = HashMap::new();
    for word in words(whole) {
        *shown.entry(word).or_default() += 1;
    }
    let cut = match cut.rfind('[') {
        Some(at) if "[redacted]".starts_with(&cut[at..]) => &cut[..at],
        _ => cut,
    };
    (shown, words(cut).collect())
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split_whitespace()
        .flat_map(|w| w.split("[redacted]"))
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()))
        .filter(|w| !w.is_empty())
}

/// Every word `summary` shows, counted, whole or cut: a line that ends in `…` ends in a
/// token that may be a whole word.
fn all_shown_words(summary: &str) -> HashMap<&str, usize> {
    let (mut whole, cut) = shown_words(summary);
    for word in cut {
        *whole.entry(word).or_default() += 1;
    }
    whole
}

/// What the head shows that the base doesn't, each judged with its cut lifted: a word
/// `head_uncut` shows more often than `base_uncut`, or a start of a word `head` is cut on
/// that no word `base_uncut` shows begins with. A word the base's cut only left off
/// isn't hidden, and lifting the head's cut too keeps a secret the base shows past its
/// cut from excusing the head showing it where the base hid it.
fn shown_only_in(head: &str, head_uncut: &str, base_uncut: &str) -> Vec<String> {
    let base_as_shown = all_shown_words(base_uncut);
    let [head, head_uncut, base_uncut] = [head, head_uncut, base_uncut].map(without_kept_urls);
    let (head, head_uncut, base_uncut) = (&head, &head_uncut, &base_uncut);
    let base = all_shown_words(base_uncut);
    let whole = all_shown_words(head_uncut)
        .into_iter()
        .filter(|(word, n)| base.get(word).unwrap_or(&0) < n)
        .map(|(word, _)| word);
    let cut = shown_words(head)
        .1
        .into_iter()
        .filter(|start| !KEPT_PARTS.iter().any(|part| part.starts_with(start)))
        .filter(|start| {
            let mut shown = base.keys().chain(base_as_shown.keys());
            !shown.any(|word| word.starts_with(start))
        });
    whole.chain(cut).map(String::from).collect()
}

#[test]
#[ignore = "run by scripts/redaction-fuzz"]
fn write_summaries() {
    let (seed, count) = seed_and_count();
    let mut out = String::new();
    for question in questions(seed, count) {
        writeln!(out, "{}", summary(&question)).unwrap();
    }
    std::fs::write(env("LOOPHERD_FUZZ_OUT"), out).unwrap();
}

#[test]
#[ignore = "run by scripts/redaction-fuzz"]
fn shows_no_word_the_base_hid() {
    let (seed, count) = seed_and_count();
    let base = std::fs::read_to_string(env("LOOPHERD_FUZZ_BASE")).unwrap();
    let base_uncut = std::fs::read_to_string(env("LOOPHERD_FUZZ_BASE_UNCUT")).unwrap();
    let head_uncut = std::fs::read_to_string(env("LOOPHERD_FUZZ_HEAD_UNCUT")).unwrap();
    let (mut leaks, mut changed, mut cut) = (Vec::new(), 0, 0);
    let lines = base.lines().zip(base_uncut.lines()).zip(head_uncut.lines());
    for (question, ((base, base_uncut), head_uncut)) in questions(seed, count).zip(lines) {
        cut += usize::from(base.ends_with('…'));
        let head = summary(&question);
        if head == base && head_uncut == base_uncut {
            continue;
        }
        changed += 1;
        if changed <= 20 {
            println!("{question}\n  base: {base}\n  head: {head}");
        }
        let new = shown_only_in(&head, head_uncut, base_uncut);
        if !new.is_empty() {
            leaks.push(format!(
                "{question}\n  base: {base}\n  base uncut: {base_uncut}\n  head: {head}\n  head uncut: {head_uncut}\n  new: {new:?}"
            ));
        }
    }
    println!(
        "{count} questions, {cut} cut at {MAX_TEXT} chars by the base, {changed} summaries changed, {} show a word the base hid",
        leaks.len()
    );
    assert!(leaks.is_empty(), "{}", leaks.join("\n"));
}

#[test]
fn a_word_past_the_bases_cut_is_not_a_leak_but_one_its_rules_hid_is() {
    let base = "password: [redacted] then merge #107?";
    let leaks = |head, head_uncut| shown_only_in(head, head_uncut, base);
    assert!(leaks(base, base).is_empty());
    assert!(leaks("password: [redacted] then me…", base).is_empty());
    assert_eq!(
        leaks(
            "password: hunter22 then me…",
            "password: hunter22 then merge #107?"
        ),
        ["hunter22"]
    );
    assert_eq!(
        leaks(
            "password: [redacted] then hun…",
            "password: [redacted] then hunter22"
        ),
        ["hunter22", "hun"]
    );
}

#[test]
fn a_url_kept_without_its_credential_is_not_a_leak_but_its_credential_is() {
    let base = "Open [redacted] ok";
    let leaks = |head, head_uncut| shown_only_in(head, head_uncut, base);
    let kept = "Open https://x.io/?token=[redacted] ok";
    assert!(leaks(kept, kept).is_empty());
    assert!(leaks("Open https://x.io/?tok…", kept).is_empty());
    assert!(leaks("Open https://x.io/?token=[reda…", kept).is_empty());
    let leaked = "Open https://x.io/?token=abc123 ok";
    assert_eq!(leaks(leaked, leaked), ["abc123"]);
    let shown_by_both = "Open u:https://x.io/k?b=1";
    assert!(shown_only_in("Open u:htt…", shown_by_both, shown_by_both).is_empty());
    let beside = "Open https://x.io/k?token=[redacted]&code=s3cr3tc0de ok";
    assert_eq!(leaks(beside, beside), ["s3cr3tc0de"]);
}

#[test]
fn a_secret_the_base_shows_past_its_cut_doesnt_excuse_one_it_hid() {
    let base_uncut = "Authorization: [redacted]‘ s3cr3tval abc123 hunter22 ok";
    let head = "Authorization: hunter22‘ s3cr3tval a…";
    let head_uncut = "Authorization: hunter22‘ s3cr3tval abc123 hunter22 ok";
    assert_eq!(shown_only_in(head, head_uncut, base_uncut), ["hunter22"]);
}
