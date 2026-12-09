//! A small backtracking matcher for regular expressions in RE2 syntax, for
//! patterns the compiler itself applies: `COLUMNS('regex')` and `* SIMILAR
//! TO` over column names. (Queries' regular expressions run in the
//! runtime's linear-time engine.)
//!
//! Supported: literals, `.`, classes (`[a-z]`, `[^...]`, `\d \w \s` and
//! their negations), anchors `^ $ \A \z \b \B`, groups `(...)`, `(?:...)`,
//! `(?P<name>...)`, the flags `(?i)` and `(?s)`, alternation, and greedy or
//! lazy `* + ? {n} {n,} {n,m}`.

#[derive(Debug)]
enum Node {
    /// A literal; with (?i) stored lowercase and compared case-insensitively.
    Char(char, bool),
    Any {
        newline: bool,
    },
    Class {
        ranges: Vec<(char, char)>,
        neg: bool,
    },
    Start,
    End,
    WordBoundary(bool),
    Cat(Vec<Node>),
    Alt(Vec<Node>),
    Rep {
        node: Box<Node>,
        min: u32,
        max: Option<u32>,
        greedy: bool,
    },
}

#[derive(Debug)]
pub struct Regex {
    root: Node,
}

struct Parser<'a> {
    p: &'a [char],
    i: usize,
    icase: bool,
    dotnl: bool,
}

fn perl_class(c: char) -> Option<Vec<(char, char)>> {
    Some(match c.to_ascii_lowercase() {
        'd' => vec![('0', '9')],
        'w' => vec![('0', '9'), ('A', 'Z'), ('a', 'z'), ('_', '_')],
        's' => vec![('\t', '\n'), ('\x0c', '\r'), (' ', ' ')],
        _ => return None,
    })
}

impl Parser<'_> {
    fn more(&self) -> bool {
        self.i < self.p.len()
    }

    fn peek(&self) -> Option<char> {
        self.p.get(self.i).copied()
    }

    fn alt(&mut self) -> Result<Node, String> {
        let mut alts = vec![self.cat()?];
        while self.peek() == Some('|') {
            self.i += 1;
            alts.push(self.cat()?);
        }
        Ok(if alts.len() == 1 {
            alts.pop().unwrap()
        } else {
            Node::Alt(alts)
        })
    }

    fn cat(&mut self) -> Result<Node, String> {
        let mut v = vec![];
        while let Some(c) = self.peek() {
            if c == '|' || c == ')' {
                break;
            }
            let a = self.atom()?;
            v.push(self.repeat(a)?);
        }
        Ok(Node::Cat(v))
    }

    fn number(&mut self) -> Option<u32> {
        let start = self.i;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.i += 1;
        }
        if start == self.i {
            return None;
        }
        self.p[start..self.i]
            .iter()
            .collect::<String>()
            .parse()
            .ok()
    }

    fn repeat(&mut self, mut a: Node) -> Result<Node, String> {
        loop {
            let save = self.i;
            let (min, max) = match self.peek() {
                Some('*') => (0, None),
                Some('+') => (1, None),
                Some('?') => (0, Some(1)),
                Some('{') => {
                    self.i += 1;
                    let Some(lo) = self.number() else {
                        self.i = save;
                        return Ok(a); // a literal '{'
                    };
                    let hi = if self.peek() == Some(',') {
                        self.i += 1;
                        self.number()
                    } else {
                        Some(lo)
                    };
                    if self.peek() != Some('}') {
                        self.i = save;
                        return Ok(a);
                    }
                    if hi.is_some_and(|h| h < lo) {
                        return Err("bad repetition operator".into());
                    }
                    (lo, hi)
                }
                _ => return Ok(a),
            };
            self.i += 1;
            let greedy = if self.peek() == Some('?') {
                self.i += 1;
                false
            } else {
                true
            };
            if matches!(a, Node::Rep { .. }) {
                return Err("bad repetition operator".into());
            }
            a = Node::Rep {
                node: Box::new(a),
                min,
                max,
                greedy,
            };
        }
    }

    fn escape(&mut self) -> Result<char, String> {
        let c = self.peek().ok_or("trailing \\")?;
        self.i += 1;
        Ok(match c {
            'n' => '\n',
            't' => '\t',
            'r' => '\r',
            'f' => '\x0c',
            'v' => '\x0b',
            c if c.is_ascii_alphanumeric() => {
                return Err(format!("invalid escape sequence: \\{c}"))
            }
            c => c,
        })
    }

    fn atom(&mut self) -> Result<Node, String> {
        let c = self.peek().unwrap();
        self.i += 1;
        Ok(match c {
            '(' => {
                let (ic, dn) = (self.icase, self.dotnl);
                if self.peek() == Some('?') {
                    self.i += 1;
                    if self.peek() == Some('P') || self.peek() == Some('<') {
                        while self.more() && self.peek() != Some('>') {
                            self.i += 1;
                        }
                        self.i += 1;
                    } else {
                        let mut on = true;
                        while let Some(f) = self.peek() {
                            match f {
                                '-' => on = false,
                                'i' => self.icase = on,
                                's' => self.dotnl = on,
                                'm' | 'U' => {}
                                ':' | ')' => break,
                                _ => return Err("invalid or unsupported Perl syntax".into()),
                            }
                            self.i += 1;
                        }
                        if self.peek() == Some(')') {
                            // (?i): the flags apply to the rest of the group.
                            self.i += 1;
                            return Ok(Node::Cat(vec![]));
                        }
                        self.i += 1; // ':'
                    }
                }
                let inner = self.alt()?;
                if self.peek() != Some(')') {
                    return Err("missing )".into());
                }
                self.i += 1;
                self.icase = ic;
                self.dotnl = dn;
                inner
            }
            ')' => return Err("unexpected )".into()),
            '*' | '+' | '?' => return Err("missing argument to repetition operator".into()),
            '.' => Node::Any {
                newline: self.dotnl,
            },
            '^' => Node::Start,
            '$' => Node::End,
            '[' => self.class()?,
            '\\' => match self.peek() {
                Some('A') => {
                    self.i += 1;
                    Node::Start
                }
                Some('z') => {
                    self.i += 1;
                    Node::End
                }
                Some('b') | Some('B') => {
                    let b = self.peek() == Some('b');
                    self.i += 1;
                    Node::WordBoundary(b)
                }
                Some(e) if perl_class(e).is_some() => {
                    self.i += 1;
                    Node::Class {
                        ranges: perl_class(e).unwrap(),
                        neg: e.is_ascii_uppercase(),
                    }
                }
                _ => {
                    let c = self.escape()?;
                    self.lit(c)
                }
            },
            c => self.lit(c),
        })
    }

    fn lit(&self, c: char) -> Node {
        if self.icase {
            Node::Char(lower(c), true)
        } else {
            Node::Char(c, false)
        }
    }

    fn class(&mut self) -> Result<Node, String> {
        let neg = self.peek() == Some('^');
        if neg {
            self.i += 1;
        }
        let mut ranges = vec![];
        let mut first = true;
        loop {
            let c = self.peek().ok_or("missing ]")?;
            if c == ']' && !first {
                self.i += 1;
                break;
            }
            first = false;
            self.i += 1;
            let lo = if c == '\\' {
                match self.peek().and_then(perl_class) {
                    Some(r) if !self.peek().unwrap().is_ascii_uppercase() => {
                        self.i += 1;
                        ranges.extend(r);
                        continue;
                    }
                    Some(_) => return Err("negated classes inside [...] are not supported".into()),
                    None => self.escape()?,
                }
            } else {
                c
            };
            let mut hi = lo;
            if self.peek() == Some('-') && self.p.get(self.i + 1).is_some_and(|c| *c != ']') {
                self.i += 1;
                let c = self.peek().unwrap();
                self.i += 1;
                hi = if c == '\\' { self.escape()? } else { c };
                if hi < lo {
                    return Err("invalid character class range".into());
                }
            }
            ranges.push((lo, hi));
        }
        if self.icase {
            let extra: Vec<(char, char)> = ranges
                .iter()
                .flat_map(|&(a, b)| (a..=b).take(512).flat_map(|c| [lower(c), upper(c)]))
                .map(|c| (c, c))
                .collect();
            ranges.extend(extra);
        }
        Ok(Node::Class { ranges, neg })
    }
}

fn lower(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

fn upper(c: char) -> char {
    c.to_uppercase().next().unwrap_or(c)
}

fn is_word(c: Option<&char>) -> bool {
    c.is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_')
}

impl Regex {
    pub fn new(pattern: &str) -> Result<Regex, String> {
        let p: Vec<char> = pattern.chars().collect();
        let mut ps = Parser {
            p: &p,
            i: 0,
            icase: false,
            dotnl: false,
        };
        let root = ps.alt()?;
        if ps.more() {
            return Err("unexpected )".into());
        }
        Ok(Regex { root })
    }

    /// Whether the pattern matches somewhere in `s`.
    pub fn is_match(&self, s: &str) -> bool {
        let s: Vec<char> = s.chars().collect();
        (0..=s.len()).any(|i| self.m(&self.root, &s, i, &mut |_| true))
    }

    /// Whether the pattern matches all of `s`.
    pub fn is_full_match(&self, s: &str) -> bool {
        let s: Vec<char> = s.chars().collect();
        let n = s.len();
        self.m(&self.root, &s, 0, &mut |e| e == n)
    }

    fn m(&self, n: &Node, s: &[char], i: usize, k: &mut dyn FnMut(usize) -> bool) -> bool {
        match n {
            Node::Char(c, icase) => {
                i < s.len() && (s[i] == *c || (*icase && lower(s[i]) == *c)) && k(i + 1)
            }
            Node::Any { newline } => i < s.len() && (*newline || s[i] != '\n') && k(i + 1),
            Node::Class { ranges, neg } => {
                i < s.len()
                    && ranges.iter().any(|(a, b)| (*a..=*b).contains(&s[i])) != *neg
                    && k(i + 1)
            }
            Node::Start => i == 0 && k(i),
            Node::End => i == s.len() && k(i),
            Node::WordBoundary(b) => {
                let before = i > 0 && is_word(s.get(i - 1));
                ((before != is_word(s.get(i))) == *b) && k(i)
            }
            Node::Cat(v) => self.cat(v, s, i, k),
            Node::Alt(v) => v.iter().any(|a| self.m(a, s, i, k)),
            Node::Rep {
                node,
                min,
                max,
                greedy,
            } => self.rep(node, *min, *max, *greedy, 0, s, i, k),
        }
    }

    fn cat(&self, v: &[Node], s: &[char], i: usize, k: &mut dyn FnMut(usize) -> bool) -> bool {
        match v.split_first() {
            None => k(i),
            Some((first, rest)) => self.m(first, s, i, &mut |j| self.cat(rest, s, j, k)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn rep(
        &self,
        node: &Node,
        min: u32,
        max: Option<u32>,
        greedy: bool,
        count: u32,
        s: &[char],
        i: usize,
        k: &mut dyn FnMut(usize) -> bool,
    ) -> bool {
        let can_more = max.is_none_or(|m| count < m);
        let more = |k: &mut dyn FnMut(usize) -> bool| {
            can_more
                && self.m(node, s, i, &mut |j| {
                    // An empty iteration past the minimum would loop forever.
                    (j != i || count < min) && self.rep(node, min, max, greedy, count + 1, s, j, k)
                })
        };
        if count < min {
            return more(k);
        }
        if greedy {
            more(k) || k(i)
        } else {
            k(i) || more(k)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Regex;

    fn m(p: &str, s: &str) -> bool {
        Regex::new(p).unwrap().is_match(s)
    }

    #[test]
    fn basics() {
        assert!(m("^[xy]$", "x"));
        assert!(!m("^[xy]$", "xy"));
        assert!(m("x|y", "grp_y"));
        assert!(m("^id", "id"));
        assert!(m("a.c", "abc"));
        assert!(!m("a.c", "a\nc"));
        assert!(m("(?s)a.c", "a\nc"));
        assert!(m("^a{2,3}$", "aaa"));
        assert!(!m("^a{2,3}$", "aaaa"));
        assert!(m("\\d+", "x12"));
        assert!(m("^\\w+$", "col_1"));
        assert!(m("(?i)ABC", "xabcx"));
        assert!(m("(?i)[A-C]+$", "abc"));
        assert!(m("^(a*)*$", "aaaa"));
        assert!(m("\\bfoo\\b", "a foo b"));
        assert!(!m("\\bfoo\\b", "afoob"));
        assert!(Regex::new("(").is_err());
        assert!(Regex::new("*").is_err());
        assert!(Regex::new("x|y").unwrap().is_full_match("y"));
        assert!(!Regex::new("x|y").unwrap().is_full_match("xy"));
    }
}
