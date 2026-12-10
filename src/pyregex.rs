//! A backtracking matcher for the subset of Python's `re` syntax that
//! `emerge --search` keys use (`_emerge/search.py` compiles the key with
//! `re.compile(key, re.I)` and calls `.search()` on package names and
//! descriptions).
//!
//! Supported: literals, `.`, character classes with ranges and the `\d \w
//! \s` escapes (and their negations), `^`, `$` (end of string or before a
//! final newline, as Python's `$` without MULTILINE), `\A \Z \b \B`,
//! groups (`(...)`, `(?:...)`, `(?P<name>...)`), lookahead
//! (`(?=...)`, `(?!...)`), alternation and the greedy and lazy
//! quantifiers `* + ? {m} {m,} {m,n} {,n}`. Matching is case-insensitive
//! (`re.I`). Syntax Python rejects is a [`PyRegexError::Syntax`]; valid
//! Python syntax this matcher does not model (backreferences, inline flags,
//! lookbehind, possessive quantifiers, atomic groups, conditionals) is
//! [`PyRegexError::Unsupported`].

/// Why a pattern could not be compiled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PyRegexError {
    /// Python's `re.compile` raises `re.error` with this message.
    Syntax(String),
    /// Valid Python syntax outside the modelled subset.
    Unsupported(String),
}

#[derive(Debug, Clone)]
enum ClassItem {
    Range(char, char),
    Digit(bool),
    Word(bool),
    Space(bool),
}

#[derive(Debug, Clone)]
enum Node {
    Char(char),
    Any,
    Class(Vec<ClassItem>, bool),
    Start,
    End,
    StringEnd,
    WordBoundary(bool),
    Group(Vec<Vec<Node>>),
    Look(Vec<Vec<Node>>, bool),
    Repeat(Box<Node>, usize, Option<usize>, bool),
}

/// A compiled pattern, case-insensitive unless compiled with
/// [`PyRegex::compile_case_sensitive`].
#[derive(Debug, Clone)]
pub struct PyRegex {
    alternatives: Vec<Vec<Node>>,
    ignore_case: bool,
}

struct Parser<'a> {
    chars: &'a [char],
    pos: usize,
}

const MAXREPEAT: usize = u32::MAX as usize;

impl Parser<'_> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn error<T>(&self, message: &str, pos: usize) -> Result<T, PyRegexError> {
        Err(PyRegexError::Syntax(format!("{message} at position {pos}")))
    }

    fn alternation(&mut self, depth: usize) -> Result<Vec<Vec<Node>>, PyRegexError> {
        let mut alternatives = vec![self.sequence(depth)?];
        while self.peek() == Some('|') {
            self.pos += 1;
            alternatives.push(self.sequence(depth)?);
        }
        Ok(alternatives)
    }

    fn sequence(&mut self, depth: usize) -> Result<Vec<Node>, PyRegexError> {
        let mut nodes: Vec<Node> = Vec::new();
        // sre_parse: a quantifier after nothing or after an anchor is
        // "nothing to repeat", after another quantifier "multiple repeat".
        let mut last_repeatable = false;
        let mut last_was_repeat = false;
        while let Some(c) = self.peek() {
            match c {
                '|' => break,
                ')' => {
                    if depth == 0 {
                        return self.error("unbalanced parenthesis", self.pos);
                    }
                    break;
                }
                '*' | '+' | '?' | '{' => {
                    let start = self.pos;
                    let Some((min, max)) = self.quantifier()? else {
                        // A '{' that does not form a repeat is a literal.
                        nodes.push(Node::Char('{'));
                        self.pos = start + 1;
                        last_repeatable = true;
                        last_was_repeat = false;
                        continue;
                    };
                    if last_was_repeat {
                        return self.error("multiple repeat", start);
                    }
                    if !last_repeatable {
                        return self.error("nothing to repeat", start);
                    }
                    let greedy = if self.peek() == Some('?') {
                        self.pos += 1;
                        false
                    } else {
                        true
                    };
                    if self.peek() == Some('+') {
                        // Python 3.11's possessive form (an error before it).
                        return Err(PyRegexError::Unsupported("possessive quantifier".into()));
                    }
                    let node = nodes.pop().expect("repeatable item");
                    nodes.push(Node::Repeat(Box::new(node), min, max, greedy));
                    last_was_repeat = true;
                    last_repeatable = false;
                    continue;
                }
                _ => {}
            }
            self.pos += 1;
            let (node, repeatable) = match c {
                '.' => (Node::Any, true),
                '^' => (Node::Start, false),
                '$' => (Node::End, false),
                '[' => (self.class()?, true),
                '(' => (self.group(depth)?, true),
                '\\' => self.escape()?,
                other => (Node::Char(other), true),
            };
            nodes.push(node);
            last_repeatable = repeatable;
            last_was_repeat = false;
        }
        Ok(nodes)
    }

    /// Reads a quantifier at the current position: `None` for a `{` that
    /// does not form one (sre_parse then reads it as a literal).
    fn quantifier(&mut self) -> Result<Option<(usize, Option<usize>)>, PyRegexError> {
        let start = self.pos;
        let c = self.chars[self.pos];
        self.pos += 1;
        Ok(Some(match c {
            '*' => (0, None),
            '+' => (1, None),
            '?' => (0, Some(1)),
            _ => {
                let mut lo = String::new();
                while let Some(d) = self.peek().filter(char::is_ascii_digit) {
                    lo.push(d);
                    self.pos += 1;
                }
                let mut hi = lo.clone();
                if self.peek() == Some(',') {
                    self.pos += 1;
                    hi.clear();
                    while let Some(d) = self.peek().filter(char::is_ascii_digit) {
                        hi.push(d);
                        self.pos += 1;
                    }
                }
                if self.peek() != Some('}')
                    || (lo.is_empty() && hi.is_empty() && self.chars[start + 1] != ',')
                {
                    self.pos = start;
                    return Ok(None);
                }
                self.pos += 1;
                let min = if lo.is_empty() {
                    0
                } else {
                    lo.parse().unwrap_or(MAXREPEAT)
                };
                let max = if hi.is_empty() {
                    None
                } else {
                    Some(hi.parse().unwrap_or(MAXREPEAT))
                };
                if min >= MAXREPEAT || max.is_some_and(|max| max >= MAXREPEAT) {
                    return self.error("the repetition number is too large", start + 1);
                }
                if let Some(max) = max
                    && max < min
                {
                    return self.error("min repeat greater than max repeat", start + 1);
                }
                (min, max)
            }
        }))
    }

    fn group(&mut self, depth: usize) -> Result<Node, PyRegexError> {
        let open = self.pos - 1;
        let mut look = None;
        if self.peek() == Some('?') {
            self.pos += 1;
            match self.peek() {
                Some(':') => self.pos += 1,
                Some('=') => {
                    self.pos += 1;
                    look = Some(true);
                }
                Some('!') => {
                    self.pos += 1;
                    look = Some(false);
                }
                Some('P') if self.chars.get(self.pos + 1) == Some(&'<') => {
                    self.pos += 2;
                    let name_start = self.pos;
                    while self.peek().is_some_and(|c| c != '>') {
                        self.pos += 1;
                    }
                    let name: String = self.chars[name_start..self.pos].iter().collect();
                    if self.peek() != Some('>') {
                        return self.error("missing >, unterminated name", name_start);
                    }
                    let valid = name
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_alphabetic() || c == '_')
                        && name.chars().all(|c| c.is_alphanumeric() || c == '_');
                    if !valid {
                        return if name.is_empty() {
                            self.error("missing group name", name_start)
                        } else {
                            Err(PyRegexError::Syntax(format!(
                                "bad character in group name '{name}' at position {name_start}"
                            )))
                        };
                    }
                    self.pos += 1;
                }
                _ => {
                    return Err(PyRegexError::Unsupported("group extension".into()));
                }
            }
        }
        let alternatives = self.alternation(depth + 1)?;
        if self.peek() != Some(')') {
            return self.error("missing ), unterminated subpattern", open);
        }
        self.pos += 1;
        Ok(match look {
            Some(positive) => Node::Look(alternatives, positive),
            None => Node::Group(alternatives),
        })
    }

    /// An escape outside a class: the node and whether it can repeat.
    fn escape(&mut self) -> Result<(Node, bool), PyRegexError> {
        let start = self.pos - 1;
        let Some(c) = self.peek() else {
            return self.error("bad escape (end of pattern)", start);
        };
        self.pos += 1;
        Ok(match c {
            'A' => (Node::Start, false),
            'Z' => (Node::StringEnd, false),
            'b' => (Node::WordBoundary(true), false),
            'B' => (Node::WordBoundary(false), false),
            'd' => (Node::Class(vec![ClassItem::Digit(true)], false), true),
            'D' => (Node::Class(vec![ClassItem::Digit(false)], false), true),
            'w' => (Node::Class(vec![ClassItem::Word(true)], false), true),
            'W' => (Node::Class(vec![ClassItem::Word(false)], false), true),
            's' => (Node::Class(vec![ClassItem::Space(true)], false), true),
            'S' => (Node::Class(vec![ClassItem::Space(false)], false), true),
            '1'..='9' | 'g' | 'k' => {
                return Err(PyRegexError::Unsupported("backreference".into()));
            }
            _ => (Node::Char(self.escaped_char(c, start)?), true),
        })
    }

    /// The character a non-class-letter escape stands for.
    fn escaped_char(&mut self, c: char, start: usize) -> Result<char, PyRegexError> {
        Ok(match c {
            'a' => '\x07',
            'f' => '\x0c',
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            'v' => '\x0b',
            '0' => {
                let mut value = 0u32;
                let mut digits = 0;
                while digits < 2
                    && let Some(d) = self.peek().and_then(|d| d.to_digit(8))
                {
                    value = value * 8 + d;
                    self.pos += 1;
                    digits += 1;
                }
                char::from_u32(value).unwrap_or('\0')
            }
            'x' | 'u' | 'U' => {
                let width = match c {
                    'x' => 2,
                    'u' => 4,
                    _ => 8,
                };
                let digits: String = self.chars[self.pos..].iter().take(width).collect();
                if digits.chars().count() != width || !digits.chars().all(|d| d.is_ascii_hexdigit())
                {
                    return self.error(&format!("incomplete escape \\{c}{digits}"), start);
                }
                self.pos += width;
                match u32::from_str_radix(&digits, 16)
                    .ok()
                    .and_then(char::from_u32)
                {
                    Some(value) => value,
                    None => return self.error(&format!("bad escape \\{c}{digits}"), start),
                }
            }
            'N' => return Err(PyRegexError::Unsupported("named character escape".into())),
            other if other.is_ascii_alphanumeric() => {
                return self.error(&format!("bad escape \\{other}"), start);
            }
            other => other,
        })
    }

    fn class(&mut self) -> Result<Node, PyRegexError> {
        let open = self.pos - 1;
        let negated = if self.peek() == Some('^') {
            self.pos += 1;
            true
        } else {
            false
        };
        let mut items = Vec::new();
        let first = self.pos;
        loop {
            let Some(c) = self.peek() else {
                return self.error("unterminated character set", open);
            };
            if c == ']' && self.pos > first {
                self.pos += 1;
                break;
            }
            let item_start = self.pos;
            self.pos += 1;
            let low = if c == '\\' {
                let Some(e) = self.peek() else {
                    return self.error("unterminated character set", open);
                };
                self.pos += 1;
                match e {
                    'd' => Err(ClassItem::Digit(true)),
                    'D' => Err(ClassItem::Digit(false)),
                    'w' => Err(ClassItem::Word(true)),
                    'W' => Err(ClassItem::Word(false)),
                    's' => Err(ClassItem::Space(true)),
                    'S' => Err(ClassItem::Space(false)),
                    'b' => Ok('\x08'),
                    '1'..='9' => {
                        return self.error(&format!("bad escape \\{e}"), item_start);
                    }
                    other => Ok(self.escaped_char(other, item_start)?),
                }
            } else {
                Ok(c)
            };
            let low = match low {
                Err(item) => {
                    if self.peek() == Some('-')
                        && self.chars.get(self.pos + 1).is_some_and(|c| *c != ']')
                    {
                        return self.error("bad character range", item_start);
                    }
                    items.push(item);
                    continue;
                }
                Ok(low) => low,
            };
            if self.peek() == Some('-') && self.chars.get(self.pos + 1).is_some_and(|c| *c != ']') {
                self.pos += 1;
                let high_start = self.pos;
                let h = self.chars[self.pos];
                self.pos += 1;
                let high = if h == '\\' {
                    let Some(e) = self.peek() else {
                        return self.error("unterminated character set", open);
                    };
                    self.pos += 1;
                    if matches!(e, 'd' | 'D' | 'w' | 'W' | 's' | 'S') {
                        return self.error("bad character range", item_start);
                    }
                    if e == 'b' {
                        '\x08'
                    } else {
                        self.escaped_char(e, high_start)?
                    }
                } else {
                    h
                };
                if high < low {
                    let text: String = self.chars[item_start..self.pos].iter().collect();
                    return self.error(&format!("bad character range {text}"), item_start);
                }
                items.push(ClassItem::Range(low, high));
            } else {
                items.push(ClassItem::Range(low, low));
            }
        }
        Ok(Node::Class(items, negated))
    }
}

fn fold(c: char) -> char {
    let mut lower = c.to_lowercase();
    match (lower.next(), lower.next()) {
        (Some(single), None) => single,
        _ => c,
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn class_item_matches(item: &ClassItem, c: char, ignore_case: bool) -> bool {
    match item {
        ClassItem::Range(low, high) => {
            let in_range = |x: char| *low <= x && x <= *high;
            in_range(c)
                || ignore_case
                    && (in_range(fold(c))
                        || c.to_uppercase().count() == 1 && c.to_uppercase().any(in_range))
        }
        ClassItem::Digit(positive) => c.is_numeric() == *positive,
        ClassItem::Word(positive) => is_word(c) == *positive,
        ClassItem::Space(positive) => c.is_whitespace() == *positive,
    }
}

impl PyRegex {
    /// `re.compile(pattern, re.I)`.
    pub fn compile(pattern: &str) -> Result<Self, PyRegexError> {
        Self::compile_with(pattern, true)
    }

    /// `re.compile(pattern)`, without `re.I`.
    pub fn compile_case_sensitive(pattern: &str) -> Result<Self, PyRegexError> {
        Self::compile_with(pattern, false)
    }

    fn compile_with(pattern: &str, ignore_case: bool) -> Result<Self, PyRegexError> {
        let chars: Vec<char> = pattern.chars().collect();
        let mut parser = Parser {
            chars: &chars,
            pos: 0,
        };
        let alternatives = parser.alternation(0)?;
        if parser.pos < chars.len() {
            return parser.error("unbalanced parenthesis", parser.pos);
        }
        Ok(Self {
            alternatives,
            ignore_case,
        })
    }

    /// `pattern.search(text) is not None`.
    pub fn is_match(&self, text: &str) -> bool {
        let text: Vec<char> = text.chars().collect();
        (0..=text.len())
            .any(|start| self.alternatives_match(&self.alternatives, &text, start, &|_| true))
    }

    /// `pattern.match(text) is not None`: a match that starts at the
    /// beginning of `text`.
    pub fn is_match_at_start(&self, text: &str) -> bool {
        let text: Vec<char> = text.chars().collect();
        self.alternatives_match(&self.alternatives, &text, 0, &|_| true)
    }

    fn alternatives_match(
        &self,
        alternatives: &[Vec<Node>],
        text: &[char],
        at: usize,
        next: &dyn Fn(usize) -> bool,
    ) -> bool {
        alternatives
            .iter()
            .any(|sequence| self.sequence_match(sequence, text, at, next))
    }

    fn sequence_match(
        &self,
        nodes: &[Node],
        text: &[char],
        at: usize,
        next: &dyn Fn(usize) -> bool,
    ) -> bool {
        match nodes.split_first() {
            None => next(at),
            Some((node, rest)) => self.node_match(node, text, at, &|after| {
                self.sequence_match(rest, text, after, next)
            }),
        }
    }

    fn node_match(
        &self,
        node: &Node,
        text: &[char],
        at: usize,
        next: &dyn Fn(usize) -> bool,
    ) -> bool {
        let single =
            |test: &dyn Fn(char) -> bool| text.get(at).is_some_and(|c| test(*c)) && next(at + 1);
        match node {
            Node::Char(expected) if self.ignore_case => single(&|c| fold(c) == fold(*expected)),
            Node::Char(expected) => single(&|c| c == *expected),
            Node::Any => single(&|c| c != '\n'),
            Node::Class(items, negated) => single(&|c| {
                items
                    .iter()
                    .any(|item| class_item_matches(item, c, self.ignore_case))
                    != *negated
            }),
            Node::Start => at == 0 && next(at),
            Node::End => {
                (at == text.len() || (at + 1 == text.len() && text[at] == '\n')) && next(at)
            }
            Node::StringEnd => at == text.len() && next(at),
            Node::WordBoundary(positive) => {
                let before = at > 0 && is_word(text[at - 1]);
                let after = text.get(at).is_some_and(|c| is_word(*c));
                ((before != after) == *positive) && next(at)
            }
            Node::Group(alternatives) => self.alternatives_match(alternatives, text, at, next),
            Node::Look(alternatives, positive) => {
                self.alternatives_match(alternatives, text, at, &|_| true) == *positive && next(at)
            }
            Node::Repeat(inner, min, max, greedy) => {
                self.repeat_match(inner, *min, *max, *greedy, 0, text, at, next)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn repeat_match(
        &self,
        inner: &Node,
        min: usize,
        max: Option<usize>,
        greedy: bool,
        count: usize,
        text: &[char],
        at: usize,
        next: &dyn Fn(usize) -> bool,
    ) -> bool {
        let more = |this: &Self| {
            max.is_none_or(|max| count < max)
                && this.node_match(inner, text, at, &|after| {
                    // An empty iteration past the minimum cannot progress.
                    (after != at || count < min)
                        && this.repeat_match(inner, min, max, greedy, count + 1, text, after, next)
                })
        };
        // The matcher answers only whether a match exists, so greedy and
        // lazy order give the same result; the order is kept as re's.
        #[expect(clippy::if_same_then_else, reason = "re's greedy/lazy try order")]
        if greedy {
            more(self) || (count >= min && next(at))
        } else {
            (count >= min && next(at)) || more(self)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{PyRegex, PyRegexError};

    fn found(pattern: &str, text: &str) -> bool {
        PyRegex::compile(pattern).expect("compiles").is_match(text)
    }

    // Python: re.compile(p, re.I).search(t) is not None.
    // QA_SONAME_NO_SYMLINK is compiled without re.I and used with .match
    // (doebuild.py:3165-3172, 3283-3286).
    #[test]
    fn case_sensitive_regex_matches_only_at_the_start() {
        let pattern = PyRegex::compile_case_sensitive("^(usr/lib/libfoo.*)$").unwrap();
        assert!(pattern.is_match_at_start("usr/lib/libfoo.so.1"));
        assert!(!pattern.is_match_at_start("usr/lib/LIBFOO.so.1"));
        let unanchored = PyRegex::compile_case_sensitive("lib").unwrap();
        assert!(!unanchored.is_match_at_start("usr/lib"));
        assert!(unanchored.is_match("usr/lib"));
    }

    #[test]
    fn searches_case_insensitively() {
        assert!(found("^Lib", "libfoo"));
        assert!(!found("^ib", "libfoo"));
        assert!(found("o+$", "libfoo"));
        assert!(found("o$", "foo\n"));
        assert!(found("(bar|fo{2})", "xFOO"));
        assert!(found("[a-c]x[^0-9]", "BXy"));
        assert!(!found("[a-c]x[^0-9]", "bx1"));
        assert!(found(r"\d+\.\d", "v1.2"));
        assert!(found("a{2,}?b", "aaab"));
        assert!(found("x{y", "x{y"));
        assert!(found("(?:ab)*c(?!d)", "ababce"));
        assert!(!found("(?:ab)*c(?!d)", "abcd"));
    }

    #[test]
    fn reports_python_errors() {
        let syntax = |p: &str| match PyRegex::compile(p) {
            Err(PyRegexError::Syntax(message)) => message,
            other => panic!("{p}: {other:?}"),
        };
        assert_eq!(
            syntax("(q"),
            "missing ), unterminated subpattern at position 0"
        );
        assert_eq!(syntax("*q"), "nothing to repeat at position 0");
        assert_eq!(syntax("q**"), "multiple repeat at position 2");
        assert_eq!(syntax("[q"), "unterminated character set at position 0");
        assert_eq!(syntax("q)"), "unbalanced parenthesis at position 1");
        assert!(matches!(
            PyRegex::compile(r"(a)\1"),
            Err(PyRegexError::Unsupported(_))
        ));
    }
}
