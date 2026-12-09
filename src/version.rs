use std::cmp::Ordering;

/// A parsed version. Equality is string equality of the version, as
/// `_pkg_str` equality is, while ordering is Portage's `vercmp`, so two
/// versions vercmp calls equal (`1.010` and `1.01`) compare `Equal` under
/// `cmp` but are not `==`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version<'a> {
    raw: &'a str,
    base: &'a str,
    suffixes: Vec<Suffix>,
    revision: u64,
}

/// A single `_suffix` component. `rank` is upstream's `suffix_value` weight
/// (`alpha=-4, beta=-3, pre=-2, rc=-1, p=0`); `number` is the trailing count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Suffix {
    rank: i64,
    number: i64,
}

/// Upstream pads a missing suffix position with `("p", "-1")` so that, e.g.,
/// `1 < 1_p0`. See `portage.versions.vercmp`.
const IMPLICIT_SUFFIX: Suffix = Suffix {
    rank: 0,
    number: -1,
};

pub fn vercmp(left: &str, right: &str) -> Ordering {
    // `Version::cmp` asks portage_vercmp first; only its None needs the
    // parsed fallback, and identical strings compare equal either way.
    if left == right {
        return Ordering::Equal;
    }
    portage_vercmp(left, right).unwrap_or_else(|| Version::parse(left).cmp(&Version::parse(right)))
}

/// Portage's `vercmp` with its `None` answer: identical strings compare
/// equal before any parsing, then both sides must match `ver_regexp`
/// (whose trailing `$` also accepts one final newline), else `None`.
/// See `portage.versions.vercmp`.
pub fn vercmp_checked(left: &str, right: &str) -> Option<Ordering> {
    if left == right {
        return Some(Ordering::Equal);
    }
    let left = left.strip_suffix('\n').unwrap_or(left);
    let right = right.strip_suffix('\n').unwrap_or(right);
    portage_vercmp(left, right)
}

/// The first code point of every run of ten Unicode decimal digits
/// (general category Nd) as of Unicode 15.0/15.1, the database of the
/// Python that runs Portage: `ver_regexp` is a `str` pattern compiled
/// without `re.ASCII`, so its `\d` matches every Nd character, and
/// vercmp's `int()` reads each one as its decimal value (`int("١") == 1`).
/// Measured against the legacy: Kawi (U+11F50, Unicode 15.0) digits compare
/// as numbers, Garay (U+10D40, Unicode 16.0) digits make vercmp return None.
const PY_DECIMAL_ZEROS: [u32; 68] = [
    0x0030, 0x0660, 0x06F0, 0x07C0, 0x0966, 0x09E6, 0x0A66, 0x0AE6, 0x0B66, 0x0BE6, 0x0C66, 0x0CE6,
    0x0D66, 0x0DE6, 0x0E50, 0x0ED0, 0x0F20, 0x1040, 0x1090, 0x17E0, 0x1810, 0x1946, 0x19D0, 0x1A80,
    0x1A90, 0x1B50, 0x1BB0, 0x1C40, 0x1C50, 0xA620, 0xA8D0, 0xA900, 0xA9D0, 0xA9F0, 0xAA50, 0xABF0,
    0xFF10, 0x104A0, 0x10D30, 0x11066, 0x110F0, 0x11136, 0x111D0, 0x112F0, 0x11450, 0x114D0,
    0x11650, 0x116C0, 0x11730, 0x118E0, 0x11950, 0x11C50, 0x11D50, 0x11DA0, 0x11F50, 0x16A60,
    0x16AC0, 0x16B50, 0x1D7CE, 0x1D7D8, 0x1D7E2, 0x1D7EC, 0x1D7F6, 0x1E140, 0x1E2F0, 0x1E4F0,
    0x1E950, 0x1FBF0,
];

/// The decimal value of `c` when Python's Unicode `\d` matches it.
fn py_decimal(c: char) -> Option<u32> {
    let code = c as u32;
    if c.is_ascii() {
        return c.to_digit(10);
    }
    PY_DECIMAL_ZEROS
        .iter()
        .find(|zero| (**zero..**zero + 10).contains(&code))
        .map(|zero| code - zero)
}

/// Python's `\d+` on the whole of `s`.
fn py_digits(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| py_decimal(c).is_some())
}

/// Python's `\d*` on the whole of `s`.
fn py_digits_or_empty(s: &str) -> bool {
    s.chars().all(|c| py_decimal(c).is_some())
}

/// `s` with every Python decimal digit written as its ASCII digit, the
/// text `int(s)` reads.
fn py_ascii_digits(s: &str) -> String {
    s.chars()
        .map(|c| {
            py_decimal(c)
                .and_then(|d| char::from_digit(d, 10))
                .unwrap_or(c)
        })
        .collect()
}

impl<'a> Version<'a> {
    pub fn parse(input: &'a str) -> Self {
        let (without_revision, revision) = strip_revision(input);
        let (base, suffixes) = split_suffixes(without_revision);
        Self {
            raw: input,
            base,
            suffixes,
            revision,
        }
    }
}

impl Ord for Version<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        // Every version ordering in the port (cpv sorting, best-version
        // selection) is Portage's vercmp, the comparison `_pkg_str` ordering
        // and best_match_to_list use (portage/versions.py vercmp).
        if let Some(ordering) = portage_vercmp(self.raw, other.raw) {
            return ordering;
        }
        // Reached only when a side fails `ver_regexp`, where Portage's
        // vercmp has no answer: compare_base/compare_suffixes are a lenient
        // fallback that keeps the sort total and never decide the order of
        // two real versions. Callers that need that None use
        // [`vercmp_checked`].
        compare_base(self.base, other.base)
            .then_with(|| compare_suffixes(&self.suffixes, &other.suffixes))
            .then_with(|| self.revision.cmp(&other.revision))
    }
}

impl PartialOrd for Version<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// One entry of the integer lists Portage's `vercmp` builds for the
/// numeric part: `-1` for a missing dotted component (`Missing`), else a
/// non-negative Python int written in decimal without leading zeros.
#[derive(Debug, Clone, PartialEq, Eq)]
enum VerInt {
    Missing,
    Value(String),
}

impl VerInt {
    fn digits(text: &str) -> Self {
        let text = py_ascii_digits(text);
        let trimmed = text.trim_start_matches('0');
        Self::Value(if trimmed.is_empty() { "0" } else { trimmed }.to_string())
    }
}

impl Ord for VerInt {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Missing, Self::Missing) => Ordering::Equal,
            (Self::Missing, Self::Value(_)) => Ordering::Less,
            (Self::Value(_), Self::Missing) => Ordering::Greater,
            (Self::Value(left), Self::Value(right)) => {
                left.len().cmp(&right.len()).then_with(|| left.cmp(right))
            }
        }
    }
}

impl PartialOrd for VerInt {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// The groups of Portage's `ver_regexp` (`^` + `_vr` + `$`) that
/// `vercmp` reads: 1 (first number), 2 (`.N` parts), 4 (letter),
/// 5 (`_suffix` parts) and 9 (revision digits).
struct VerMatch<'a> {
    first: &'a str,
    dotted: &'a str,
    letter: Option<char>,
    suffixes: &'a str,
    revision: Option<&'a str>,
}

/// Matches Portage's `ver_regexp` (`^` + `_vr` + `$`) with Python's
/// Unicode `\d`: `(\d+)((\.\d+)*)([a-z]?)((_(pre|p|beta|alpha|rc)\d*)*)(-r(\d+))?`.
/// `[a-z]` stays ASCII. Atom parsing uses the ASCII [`is_version`]
/// instead, because the legacy's atom regex rejects these digits.
fn ver_match(input: &str) -> Option<VerMatch<'_>> {
    let (without_revision, revision) = match input.rsplit_once("-r") {
        Some((base, rev)) if py_digits(rev) => (base, Some(rev)),
        _ => (input, None),
    };
    let (main, suffixes) = match without_revision.find('_') {
        Some(index) => without_revision.split_at(index),
        None => (without_revision, ""),
    };
    let (numbers, letter) = match main.as_bytes().last() {
        Some(b) if b.is_ascii_lowercase() => (&main[..main.len() - 1], Some(*b as char)),
        _ => (main, None),
    };
    let suffixes_valid = suffixes.split('_').skip(1).all(|token| {
        ["alpha", "beta", "pre", "rc", "p"]
            .iter()
            .any(|name| token.strip_prefix(name).is_some_and(py_digits_or_empty))
    });
    if !numbers.split('.').all(py_digits) || !suffixes_valid {
        return None;
    }
    let (first, dotted) = match numbers.find('.') {
        Some(index) => numbers.split_at(index),
        None => (numbers, ""),
    };
    Some(VerMatch {
        first,
        dotted,
        letter,
        suffixes,
        revision,
    })
}

/// Portage's `portage.versions.vercmp` after its identical-string shortcut,
/// step for step: the first number as an int; each dotted component as an
/// int, a missing one as -1, and when either side starts with `0` both
/// right-padded with zeros to equal length (so `1.010` == `1.01`); the
/// letter appended as its `ord` (compared against the other side's next
/// int); then the `_suffix` list with an implicit `_p` of -1; then the
/// revision. `None` when either side fails `ver_regexp`.
fn portage_vercmp(left: &str, right: &str) -> Option<Ordering> {
    let match1 = ver_match(left)?;
    let match2 = ver_match(right)?;
    let mut list1 = vec![VerInt::digits(match1.first)];
    let mut list2 = vec![VerInt::digits(match2.first)];
    if !match1.dotted.is_empty() || !match2.dotted.is_empty() {
        let vlist1: Vec<&str> = match1.dotted.get(1..).unwrap_or("").split('.').collect();
        let vlist2: Vec<&str> = match2.dotted.get(1..).unwrap_or("").split('.').collect();
        for index in 0..vlist1.len().max(vlist2.len()) {
            let one = vlist1.get(index).copied().unwrap_or("");
            let two = vlist2.get(index).copied().unwrap_or("");
            if one.is_empty() {
                list1.push(VerInt::Missing);
                list2.push(VerInt::digits(two));
            } else if two.is_empty() {
                list1.push(VerInt::digits(one));
                list2.push(VerInt::Missing);
            } else if !one.starts_with('0') && !two.starts_with('0') {
                list1.push(VerInt::digits(one));
                list2.push(VerInt::digits(two));
            } else {
                // `ljust(max_len, "0")` counts characters, not bytes.
                let width = one.chars().count().max(two.chars().count());
                list1.push(VerInt::digits(&format!("{one:0<width$}")));
                list2.push(VerInt::digits(&format!("{two:0<width$}")));
            }
        }
    }
    if let Some(letter) = match1.letter {
        list1.push(VerInt::Value((letter as u32).to_string()));
    }
    if let Some(letter) = match2.letter {
        list2.push(VerInt::Value((letter as u32).to_string()));
    }
    for index in 0..list1.len().max(list2.len()) {
        match (list1.get(index), list2.get(index)) {
            (None, _) => return Some(Ordering::Less),
            (_, None) => return Some(Ordering::Greater),
            (Some(one), Some(two)) if one != two => return Some(one.cmp(two)),
            _ => {}
        }
    }
    let suffixes1: Vec<&str> = match1.suffixes.split('_').skip(1).collect();
    let suffixes2: Vec<&str> = match2.suffixes.split('_').skip(1).collect();
    for index in 0..suffixes1.len().max(suffixes2.len()) {
        let (name1, number1) = suffixes1
            .get(index)
            .map_or(("p", "-1"), |s| split_suffix(s));
        let (name2, number2) = suffixes2
            .get(index)
            .map_or(("p", "-1"), |s| split_suffix(s));
        if name1 != name2 {
            return Some(suffix_value(name1).cmp(&suffix_value(name2)));
        }
        if number1 != number2 {
            let ordering = suffix_number(number1).cmp(&suffix_number(number2));
            if ordering != Ordering::Equal {
                return Some(ordering);
            }
        }
    }
    let revision1 = VerInt::digits(match1.revision.unwrap_or("0"));
    let revision2 = VerInt::digits(match2.revision.unwrap_or("0"));
    Some(revision1.cmp(&revision2))
}

/// `suffix_regexp` (`^(alpha|beta|rc|pre|p)(\d*)$`) groups of one token.
fn split_suffix(token: &str) -> (&str, &str) {
    let split = token
        .find(|c: char| py_decimal(c).is_some())
        .unwrap_or(token.len());
    token.split_at(split)
}

fn suffix_value(name: &str) -> i64 {
    match name {
        "alpha" => -4,
        "beta" => -3,
        "pre" => -2,
        "rc" => -1,
        _ => 0,
    }
}

/// `int(s)` with vercmp's fallback of 0 for an empty number; the implicit
/// suffix's `"-1"` sorts below every written number.
fn suffix_number(number: &str) -> VerInt {
    match number {
        "-1" => VerInt::Missing,
        "" => VerInt::digits("0"),
        digits => VerInt::digits(digits),
    }
}

fn strip_revision(input: &str) -> (&str, u64) {
    if let Some((base, revision)) = input.rsplit_once("-r")
        && !base.is_empty()
        && revision.chars().all(|c| c.is_ascii_digit())
    {
        return (base, revision.parse().unwrap_or(u64::MAX));
    }
    (input, 0)
}

fn split_suffixes(input: &str) -> (&str, Vec<Suffix>) {
    let mut parts = input.split('_');
    let base = parts.next().unwrap_or(input);
    let suffixes = parts.map(parse_suffix).collect();
    (base, suffixes)
}

/// Parses one `_suffix` token into its upstream rank/number. Mirrors
/// `suffix_value` and the `^(alpha|beta|rc|pre|p)(\d*)$` regexp; `pre` is
/// checked before `p` so `pre1` is not mis-read as `p`.
fn parse_suffix(token: &str) -> Suffix {
    for (name, rank) in [
        ("alpha", -4),
        ("beta", -3),
        ("pre", -2),
        ("rc", -1),
        ("p", 0),
    ] {
        if let Some(rest) = token.strip_prefix(name)
            && rest.chars().all(|c| c.is_ascii_digit())
        {
            let number = if rest.is_empty() {
                0
            } else {
                rest.parse().unwrap_or(i64::MAX)
            };
            return Suffix { rank, number };
        }
    }
    // Unknown suffix token (upstream would reject the version outright). Treat
    // it as a neutral `p0` so vercmp stays total on lenient input.
    Suffix { rank: 0, number: 0 }
}

fn compare_base(left: &str, right: &str) -> Ordering {
    let left_segments = split_segments(left);
    let right_segments = split_segments(right);
    let max = left_segments.len().max(right_segments.len());

    for index in 0..max {
        match compare_segment_at(&left_segments, &right_segments, index) {
            Ordering::Equal => {}
            ordering => return ordering,
        }
    }

    Ordering::Equal
}

fn compare_segment_at(left: &[Segment<'_>], right: &[Segment<'_>], index: usize) -> Ordering {
    match (left.get(index), right.get(index)) {
        (Some(left_segment), Some(right_segment)) => compare_segment_pair(
            *left_segment,
            *right_segment,
            index + 1 < left.len(),
            index + 1 < right.len(),
        ),
        (Some(_), None) => Ordering::Greater,
        (None, Some(_)) => Ordering::Less,
        (None, None) => Ordering::Equal,
    }
}

fn compare_segment_pair(
    left: Segment<'_>,
    right: Segment<'_>,
    left_has_more: bool,
    right_has_more: bool,
) -> Ordering {
    let numeric = compare_numeric(left.number, right.number);
    if numeric != Ordering::Equal {
        return numeric;
    }
    match (left.letter, right.letter, left_has_more, right_has_more) {
        (Some(_), None, _, true) => Ordering::Less,
        (None, Some(_), true, _) => Ordering::Greater,
        (Some(left), Some(right), _, _) => left.cmp(&right),
        (Some(_), None, _, _) => Ordering::Greater,
        (None, Some(_), _, _) => Ordering::Less,
        (None, None, _, _) => Ordering::Equal,
    }
}

#[derive(Debug, Clone, Copy)]
struct Segment<'a> {
    number: &'a str,
    letter: Option<char>,
}

fn split_segments(input: &str) -> Vec<Segment<'_>> {
    input
        .split('.')
        .map(|segment| {
            let split = segment
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(segment.len());
            let (number, letter) = segment.split_at(split);
            Segment {
                number,
                letter: letter.chars().next(),
            }
        })
        .collect()
}

fn compare_numeric(left: &str, right: &str) -> Ordering {
    let left_trimmed = left.trim_start_matches('0');
    let right_trimmed = right.trim_start_matches('0');
    let left_normalized = if left_trimmed.is_empty() {
        "0"
    } else {
        left_trimmed
    };
    let right_normalized = if right_trimmed.is_empty() {
        "0"
    } else {
        right_trimmed
    };

    left_normalized
        .len()
        .cmp(&right_normalized.len())
        .then_with(|| left_normalized.cmp(right_normalized))
        .then_with(|| right.len().cmp(&left.len()))
}

fn compare_suffixes(left: &[Suffix], right: &[Suffix]) -> Ordering {
    let max = left.len().max(right.len());
    for index in 0..max {
        let l = left.get(index).copied().unwrap_or(IMPLICIT_SUFFIX);
        let r = right.get(index).copied().unwrap_or(IMPLICIT_SUFFIX);
        let ordering = l.rank.cmp(&r.rank).then_with(|| l.number.cmp(&r.number));
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    Ordering::Equal
}

/// Returns true when `input` is a Portage version string, i.e. it matches
/// `ver_regexp` in `portage.versions`:
/// `(\d+)((\.\d+)*)([a-z]?)((_(pre|p|beta|alpha|rc)\d*)*)(-r(\d+))?`.
/// Used by `dep` helpers and cpv sorting. Wildcard atom tokens are
/// intentionally rejected here; see `atom.rs` for the wildcard-aware variant
/// used during atom parsing.
pub fn is_version(input: &str) -> bool {
    let bytes = input.as_bytes();
    let all_digits = |part: &[u8]| part.iter().all(u8::is_ascii_digit);
    // A trailing `-r<digits>` revision (the last `-r`).
    let mut end = bytes.len();
    if let Some(revision) = input.rfind("-r")
        && revision + 2 < bytes.len()
        && all_digits(&bytes[revision + 2..])
    {
        end = revision;
    }
    let body = &bytes[..end];
    // The base runs to the first `_`; one trailing lowercase letter is
    // the version letter.
    let base_end = body.iter().position(|b| *b == b'_').unwrap_or(body.len());
    let mut base = &body[..base_end];
    if base.last().is_some_and(u8::is_ascii_lowercase) {
        base = &base[..base.len() - 1];
    }
    if !base
        .split(|b| *b == b'.')
        .all(|number| !number.is_empty() && all_digits(number))
    {
        return false;
    }
    // Each `_`-separated suffix: a known name, then digits.
    body[base_end..]
        .split(|b| *b == b'_')
        .skip(1)
        .all(|suffix| {
            [&b"alpha"[..], b"beta", b"pre", b"rc", b"p"]
                .iter()
                .any(|name| suffix.strip_prefix(*name).is_some_and(all_digits))
        })
}

/// Splits a `category/package-version` string into its `cp` and optional
/// version, mirroring Portage's `catpkgsplit` boundary detection.
pub fn split_cpv(cpv: &str) -> (String, Option<String>) {
    let (cp, version) = split_cpv_str(cpv);
    (cp.to_string(), version.map(str::to_string))
}

/// [`split_cpv`] borrowing from `cpv`.
pub fn split_cpv_str(cpv: &str) -> (&str, Option<&str>) {
    for index in cpv.match_indices('-').map(|(index, _)| index).rev() {
        let (cp, version) = (&cpv[..index], &cpv[index + 1..]);
        if !cp.is_empty() && is_version(version) {
            return (cp, Some(version));
        }
    }
    (cpv, None)
}

/// Orders two cpv strings by `cp` then version, matching Portage's
/// `cpv_sort_key` ordering semantics.
pub fn cpv_cmp(left: &str, right: &str) -> Ordering {
    if left == right {
        return Ordering::Equal;
    }
    let (left_cp, left_version) = split_cpv_str(left);
    let (right_cp, right_version) = split_cpv_str(right);
    left_cp
        .cmp(right_cp)
        .then_with(|| match (left_version, right_version) {
            (Some(left), Some(right)) => vercmp(left, right),
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Less,
            (Some(_), None) => Ordering::Greater,
        })
}

/// Sorts cpv strings in place using [`cpv_cmp`].
pub fn sort_cpvs(values: &mut [String]) {
    values.sort_by(|left, right| cpv_cmp(left, right));
}

#[cfg(test)]
mod is_version_tests {
    use super::is_version;

    /// The `ver_regexp` check as a straightforward string scan, which the
    /// byte scanner of [`is_version`] must agree with on every input.
    fn reference(input: &str) -> bool {
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        let without_revision = match input.rsplit_once("-r") {
            Some((base, rev)) if digits(rev) => base,
            _ => input,
        };
        let mut parts = without_revision.split('_');
        let base = parts.next().unwrap_or_default();
        let base = match base.as_bytes().last() {
            Some(b) if b.is_ascii_lowercase() => &base[..base.len() - 1],
            _ => base,
        };
        base.split('.').all(digits)
            && parts.all(|token| {
                ["alpha", "beta", "pre", "rc", "p"].iter().any(|name| {
                    token
                        .strip_prefix(name)
                        .is_some_and(|rest| rest.bytes().all(|b| b.is_ascii_digit()))
                })
            })
    }

    // portage/versions.py ver_regexp:
    // `(\d+)((\.\d+)*)([a-z]?)((_(pre|p|beta|alpha|rc)\d*)*)(-r(\d+))?`.
    #[test]
    fn byte_scan_matches_ver_regexp_scan() {
        let pieces = [
            "1", "02", ".", "_", "-", "-r", "r", "a", "z", "p", "pre", "rc", "alpha", "beta", "x",
            "é", "",
        ];
        let mut checked = 0;
        for a in pieces {
            for b in pieces {
                for c in pieces {
                    for d in pieces {
                        for e in pieces {
                            let input = format!("{a}{b}{c}{d}{e}");
                            assert_eq!(is_version(&input), reference(&input), "{input:?}");
                            checked += 1;
                        }
                    }
                }
            }
        }
        assert_eq!(checked, 17usize.pow(5));
        for version in [
            "1.0",
            "1.0a_pre2_p-r10",
            "2_rc",
            "3b",
            "1.2.3_alpha1_beta_p3-r1",
        ] {
            assert!(is_version(version), "{version}");
        }
        for version in [
            "", "a", "1.", ".1", "1ab", "1_", "1-r", "1_x", "1-r1-r", "1.0-rr1",
        ] {
            assert!(!is_version(version), "{version}");
        }
    }
}
