use std::path::{Component, Path};

#[derive(Debug, Clone, PartialEq)]
pub struct FrontMatterParts<'a> {
    pub toml_text: &'a str,
    pub body: &'a str,
}

impl<'a> FrontMatterParts<'a> {
    pub fn parse_toml<T: serde::de::DeserializeOwned>(&self) -> Result<T, toml::de::Error> {
        toml::from_str(self.toml_text)
    }

    pub fn parse_toml_value(&self) -> Result<toml::Value, toml::de::Error> {
        toml::from_str(self.toml_text)
    }
}

/// Validate a single relative identifier (prompt / skill / agent / system prompt
/// stem) so joining `{stem}.md` under a base directory cannot escape that root.
pub(crate) fn validate_safe_stem(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', '\0', ':']) {
        return false;
    }
    let mut comps = Path::new(name).components();
    matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
}

/// Extract `+++`-fenced TOML front matter anchored to standalone lines.
///
/// - Tolerates an optional UTF-8 BOM and leading blank lines before the opening
///   `+++`.
/// - Both opening and closing `+++` must sit on their own lines (optional
///   surrounding horizontal whitespace), so `+++` inside a TOML string or a
///   mid-document Markdown divider never misfires.
/// - Returns `None` when no closing delimiter exists (e.g. a plain document
///   starting with a Markdown `+++` divider).
pub fn extract_front_matter(content: &str) -> Option<FrontMatterParts<'_>> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut lines = content.split_inclusive('\n');
    let mut open_end = 0usize;
    let mut opened = false;
    for line in lines.by_ref() {
        open_end += line.len();
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed == "+++" {
            opened = true;
            break;
        }
        return None;
    }
    if !opened {
        return None;
    }

    let mut close_start = open_end;
    for line in lines {
        let line_end = close_start + line.len();
        if line.trim() == "+++" {
            let toml_text = content[open_end..close_start].trim();
            let body = content[line_end..].trim_start_matches(['\r', '\n']);
            return Some(FrontMatterParts { toml_text, body });
        }
        close_start = line_end;
    }
    None
}

pub fn strip_front_matter(content: &str) -> &str {
    extract_front_matter(content)
        .map(|p| p.body)
        .unwrap_or(content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_front_matter_handles_bom_and_blank_leading_lines() {
        let doc = "\u{feff}\n\n+++\nname = \"a\"\n+++\n\nbody line\n";
        let parts = extract_front_matter(doc).expect("front matter");
        assert_eq!(parts.toml_text, "name = \"a\"");
        assert_eq!(parts.body, "body line\n");
    }

    #[test]
    fn extract_front_matter_ignores_triple_plus_inside_toml_string_and_body() {
        let doc = r#"+++
name = "test"
note = "a +++ b"
+++

# Section

+++

divider after body
"#;
        let parts = extract_front_matter(doc).expect("front matter");
        assert_eq!(
            parts.parse_toml_value().unwrap()["note"].as_str(),
            Some("a +++ b")
        );
        assert!(parts.body.starts_with("# Section\n\n+++\n"));
    }

    #[test]
    fn plain_document_with_markdown_dividers_returns_none() {
        let doc = "# Heading\n\n+++\n\nBody paragraph\n\n+++\n\nMore text\n";
        assert!(extract_front_matter(doc).is_none());
        assert_eq!(strip_front_matter(doc), doc);

        let single_divider = "+++\n\nNot front matter\n";
        assert!(extract_front_matter(single_divider).is_none());
        assert_eq!(strip_front_matter(single_divider), single_divider);
    }

    #[test]
    fn delimiter_must_be_on_standalone_line() {
        let doc = "+++ name = \"x\" +++\nbody";
        assert!(extract_front_matter(doc).is_none());

        let unclosed = "+++\nname = \"x\"\nbody without closing";
        assert!(extract_front_matter(unclosed).is_none());
    }

    #[test]
    fn validate_safe_stem_rejects_traversal_and_separators() {
        for ok in ["agent", "web_automation", "v1.0-skill"] {
            assert!(validate_safe_stem(ok), "{ok} should be allowed");
        }
        for bad in [
            "",
            ".",
            "..",
            "../secret",
            "..\\secret",
            "a/b",
            "a\\b",
            "/etc/passwd",
            "C:foo",
            "foo\0bar",
        ] {
            assert!(!validate_safe_stem(bad), "{bad:?} must be rejected");
        }
    }
}
