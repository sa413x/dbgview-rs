//! Include / exclude / highlight rules.
//!
//! Pattern syntax (DebugView-compatible superset): terms separated by `;`, each a
//! case-insensitive substring with `*` / `?` wildcards; a term written as `/regex/` is a
//! regular expression. It ends at the first unescaped `/` before a `;` or the end of the
//! field, so the expression itself may contain `;`. All terms of a field compile into one
//! regex, so matching costs one pass per line.

use regex::Regex;

#[derive(Debug, Clone)]
pub struct Matcher {
    re: Regex,
}

impl Matcher {
    /// `Ok(None)` for an empty spec.
    pub fn compile(spec: &str) -> Result<Option<Matcher>, String> {
        let mut alts: Vec<String> = Vec::new();
        let mut rest = spec;
        loop {
            rest = rest.trim_start_matches(|c: char| c == ';' || c.is_whitespace());
            if rest.is_empty() {
                break;
            }
            if let Some((re, tail)) = regex_term(rest) {
                alts.push(re.to_owned());
                rest = tail;
                continue;
            }
            let (term, tail) = rest.split_once(';').unwrap_or((rest, ""));
            let term = term.trim_end();
            // `/foo\/` is an unfinished regex: let it fail to compile rather than search
            // for it literally.
            match term.strip_prefix('/').and_then(|t| t.strip_suffix('/')) {
                Some(re) => alts.push(re.to_owned()),
                None => alts.push(wildcard(term)),
            }
            rest = tail;
        }
        if alts.is_empty() {
            return Ok(None);
        }
        let pattern = format!(
            "(?i){}",
            alts.iter()
                .map(|a| format!("(?:{a})"))
                .collect::<Vec<_>>()
                .join("|")
        );
        Regex::new(&pattern)
            .map(|re| Some(Matcher { re }))
            .map_err(|e| e.to_string())
    }

    #[inline]
    pub fn is_match(&self, text: &str) -> bool {
        self.re.is_match(text)
    }
}

/// Splits a `/regex/` term off the start of `s`: the expression and what follows the
/// closing `/`. `None` when `s` starts with something else (`/usr/bin` is plain text).
fn regex_term(s: &str) -> Option<(&str, &str)> {
    let body = s.strip_prefix('/')?;
    let mut escaped = false;
    for (i, c) in body.char_indices() {
        if escaped {
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == '/' {
            let tail = body[i + 1..].trim_start();
            if tail.is_empty() || tail.starts_with(';') {
                return Some((&body[..i], tail));
            }
        }
    }
    None
}

fn wildcard(term: &str) -> String {
    let mut out = String::with_capacity(term.len() + 8);
    let mut lit = [0u8; 4];
    for c in term.chars() {
        match c {
            '*' => out.push_str(".*"),
            '?' => out.push('.'),
            c => out.push_str(&regex::escape(c.encode_utf8(&mut lit))),
        }
    }
    out
}

/// Text and background colors as COLORREF (`0x00BBGGRR`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Colors {
    pub fg: u32,
    pub bg: u32,
}

#[derive(Debug, Clone)]
pub struct Highlight {
    pub matcher: Matcher,
    pub colors: Colors,
}

#[derive(Debug, Clone, Default)]
pub struct FilterSet {
    pub include: Option<Matcher>,
    pub exclude: Option<Matcher>,
    pub highlights: Vec<Highlight>,
}

impl FilterSet {
    /// True when include/exclude are both empty: every line is shown.
    pub fn shows_all(&self) -> bool {
        self.include.is_none() && self.exclude.is_none()
    }

    /// Lines match on their text or their process name.
    #[inline]
    pub fn passes(&self, process: &str, text: &str) -> bool {
        if let Some(inc) = &self.include
            && !inc.is_match(text)
            && !inc.is_match(process)
        {
            return false;
        }
        if let Some(exc) = &self.exclude
            && (exc.is_match(text) || exc.is_match(process))
        {
            return false;
        }
        true
    }

    /// First matching highlight rule.
    pub fn highlight(&self, process: &str, text: &str) -> Option<Colors> {
        self.highlights
            .iter()
            .find(|h| h.matcher.is_match(text) || h.matcher.is_match(process))
            .map(|h| h.colors)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(spec: &str) -> Matcher {
        Matcher::compile(spec).unwrap().unwrap()
    }

    #[test]
    fn substring_case_insensitive() {
        assert!(m("error").is_match("Fatal ERROR here"));
        assert!(!m("error").is_match("warn"));
        assert!(m("ОШИБКА").is_match("тут ошибка"));
    }

    #[test]
    fn wildcards_and_alternatives() {
        let x = m("foo*bar; b?z");
        assert!(x.is_match("xx foo 123 bar"));
        assert!(x.is_match("baz"));
        assert!(!x.is_match("bar foo"));
    }

    #[test]
    fn regex_metachars_in_wildcards_are_literal() {
        let x = m("a.b(c)");
        assert!(x.is_match("a.b(c)"));
        assert!(!x.is_match("axb(c)"));
    }

    #[test]
    fn regex_terms() {
        assert!(m(r"/^\[\d+\]/").is_match("[12] hi"));
        assert!(m(r"/a;b/").is_match("a;b"), "whole-field regex keeps ';'");
        assert!(m(r"x; /^\d+$/").is_match("123"));
    }

    #[test]
    fn several_regex_terms_are_separate() {
        let x = m("/err(or)?:/; /^warn/");
        assert!(x.is_match("an error: 5"));
        assert!(x.is_match("Warning"));
        assert!(!x.is_match("no warn here"));
        // A ';' inside an expression does not end it, wherever the term stands.
        for spec in ["/a;b/; foo.exe", "foo.exe; /a;b/"] {
            let x = m(spec);
            assert!(x.is_match("a;b") && x.is_match("foo.exe"), "{spec}");
            assert!(!x.is_match("a") && !x.is_match("b/"), "{spec}");
        }
    }

    #[test]
    fn slashes_that_do_not_end_a_regex() {
        let x = m(r"/a\/; b/");
        assert!(x.is_match("a/; b"));
        assert!(!x.is_match("a/"));
        let x = m("/usr/bin; lib");
        assert!(x.is_match("in /usr/bin here") && x.is_match("lib"));
        assert!(!x.is_match("usr"));
    }

    #[test]
    fn empty_and_invalid() {
        assert!(Matcher::compile("  ; ").unwrap().is_none());
        assert!(Matcher::compile("/(/").is_err());
        assert!(Matcher::compile(r"/foo\/").is_err());
    }

    #[test]
    fn include_exclude_on_text_or_process() {
        let f = FilterSet {
            include: Matcher::compile("app.exe; hello").unwrap(),
            exclude: Matcher::compile("noise").unwrap(),
            highlights: vec![],
        };
        assert!(f.passes("app.exe", "anything"));
        assert!(f.passes("other.exe", "say hello"));
        assert!(!f.passes("other.exe", "nothing"));
        assert!(!f.passes("app.exe", "some noise"));
    }
}
