//! Include / exclude / highlight rules.
//!
//! Pattern syntax (DebugView-compatible superset): terms separated by `;`, each a
//! case-insensitive substring with `*` / `?` wildcards; a term written as `/regex/` is a
//! regular expression. A field that is a single `/regex/` may contain `;`. All terms of a
//! field compile into one regex, so matching costs one pass per line.

use regex::Regex;

#[derive(Debug, Clone)]
pub struct Matcher {
    re: Regex,
}

impl Matcher {
    /// `Ok(None)` for an empty spec.
    pub fn compile(spec: &str) -> Result<Option<Matcher>, String> {
        let spec = spec.trim();
        if spec.is_empty() {
            return Ok(None);
        }
        let mut alts: Vec<String> = Vec::new();
        if let Some(re) = whole_regex(spec) {
            alts.push(re.to_owned());
        } else {
            for term in spec.split(';').map(str::trim).filter(|t| !t.is_empty()) {
                match whole_regex(term) {
                    Some(re) => alts.push(re.to_owned()),
                    None => alts.push(wildcard(term)),
                }
            }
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

fn whole_regex(s: &str) -> Option<&str> {
    (s.len() >= 2 && s.starts_with('/') && s.ends_with('/')).then(|| &s[1..s.len() - 1])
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
    fn empty_and_invalid() {
        assert!(Matcher::compile("  ; ").unwrap().is_none());
        assert!(Matcher::compile("/(/").is_err());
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
