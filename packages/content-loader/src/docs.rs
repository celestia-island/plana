use anyhow::{Result, anyhow};
use std::collections::HashMap;

/// Parse Markdown front matter (`+++`-wrapped TOML).
///
/// Anchors both opening and closing `+++` delimiters to standalone lines
/// (tolerating an optional UTF-8 BOM and leading blank lines) so `+++` inside
/// TOML string values or mid-document Markdown dividers never mis-split the
/// document.
pub fn extract_front_matter(content: &str) -> Option<String> {
    split_front_matter(content).map(|(fm, _)| fm.to_string())
}

/// Validate that a Markdown document's front matter can be parsed as TOML
pub fn validate_markdown_front_matter(content: &str) -> Result<()> {
    let front_matter = extract_front_matter(content)
        .ok_or_else(|| anyhow!("No front matter found (expected +++ delimiters)"))?;

    toml::from_str::<toml::Value>(&front_matter)
        .map_err(|e| anyhow!("Failed to parse front matter TOML: {}", e))?;

    Ok(())
}

/// Strip the front matter (`+++...+++`) from a Markdown prompt and return the
/// body text. The prompt tree lives in the entelecheia repo; consumers embed
/// their own copy and drive this shared helper with its content.
pub fn extract_body_after_front_matter(content: &str) -> &str {
    split_front_matter(content)
        .map(|(_, body)| body)
        .unwrap_or(content)
}

fn split_front_matter(content: &str) -> Option<(&str, &str)> {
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
            return Some((toml_text, body));
        }
        close_start = line_end;
    }
    None
}

/// Expand `{{variable}}` (and spaced `{{ variable }}`) placeholders in a
/// single pass using the provided variable map.
///
/// If a placeholder key is not found in `vars`, it is left verbatim (allowing
/// partial expansion), and substituted values are never re-scanned as
/// placeholders (preventing second-order template expansion).
pub fn expand_dynamic_vars(content: &str, vars: &HashMap<&str, String>) -> String {
    let mut result = String::with_capacity(content.len());
    let mut rest = content;
    while let Some(open) = rest.find("{{") {
        result.push_str(&rest[..open]);
        let after_open = &rest[open + 2..];
        let Some(close) = after_open.find("}}") else {
            result.push_str(&rest[open..]);
            return result;
        };
        let key = after_open[..close].trim();
        if let Some(value) = vars.get(key) {
            result.push_str(value);
        } else {
            result.push_str(&rest[open..open + 2 + close + 2]);
        }
        rest = &after_open[close + 2..];
    }
    result.push_str(rest);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;

    #[test]
    fn test_extract_front_matter() -> Result<()> {
        let content = r#"
+++
name = "test"
description = "A test"
+++

# Body content
"#;
        let front_matter = extract_front_matter(content);
        assert!(front_matter.is_some());
        let fm = front_matter.context("expected front matter")?;
        assert!(fm.contains("name"));
        Ok(())
    }

    #[test]
    fn test_validate_front_matter() -> Result<()> {
        let content = r#"
+++
name = "test"
description = "A test"
+++

# Body content
"#;
        assert!(validate_markdown_front_matter(content).is_ok());
        Ok(())
    }

    #[test]
    fn test_validate_invalid_front_matter() -> Result<()> {
        let content = r#"
+++
name = "test
invalid toml
+++

# Body content
"#;
        assert!(validate_markdown_front_matter(content).is_err());
        Ok(())
    }

    #[test]
    fn test_extract_and_body_handle_bom_triple_plus_in_value_and_dividers() {
        let with_bom =
            "\u{feff}\n+++\nname = \"ok\"\nnote = \"a +++ b\"\n+++\n\n# Heading\n\n+++\n\nMore\n";
        let fm = extract_front_matter(with_bom).expect("front matter");
        let parsed: toml::Value = toml::from_str(&fm).unwrap();
        assert_eq!(parsed["name"].as_str(), Some("ok"));
        assert_eq!(parsed["note"].as_str(), Some("a +++ b"));
        assert_eq!(
            extract_body_after_front_matter(with_bom),
            "# Heading\n\n+++\n\nMore\n"
        );

        let plain = "# Title\n\n+++\n\nMid\n\n+++\n\nEnd\n";
        assert!(extract_front_matter(plain).is_none());
        assert_eq!(extract_body_after_front_matter(plain), plain);
        assert!(validate_markdown_front_matter(plain).is_err());

        let unclosed = "+++\nname = \"x\"\nbody";
        assert!(extract_front_matter(unclosed).is_none());
        assert_eq!(extract_body_after_front_matter(unclosed), unclosed);

        let non_standalone = "+++ name = \"x\" +++\nbody";
        assert!(extract_front_matter(non_standalone).is_none());
        assert_eq!(
            extract_body_after_front_matter(non_standalone),
            non_standalone
        );

        let value_with_delim = "+++\nname = \"a +++ b\"\n+++\nbody";
        assert!(validate_markdown_front_matter(value_with_delim).is_ok());
        assert_eq!(
            extract_front_matter(value_with_delim).as_deref(),
            Some("name = \"a +++ b\"")
        );
    }

    #[test]
    fn test_expand_dynamic_vars_basic() -> Result<()> {
        let content = "Badge: {{container_badge}}, Mode: {{ execution_mode }}";
        let mut vars = HashMap::new();
        vars.insert("container_badge", "#123".to_string());
        vars.insert("execution_mode", "write".to_string());
        let result = expand_dynamic_vars(content, &vars);
        assert_eq!(result, "Badge: #123, Mode: write");
        Ok(())
    }

    #[test]
    fn test_expand_dynamic_vars_missing_var_left_as_is() -> Result<()> {
        let content = "Badge: {{container_badge}}, Unknown: {{unknown_var}}, Unclosed: {{tail";
        let mut vars = HashMap::new();
        vars.insert("container_badge", "#123".to_string());
        let result = expand_dynamic_vars(content, &vars);
        assert_eq!(
            result,
            "Badge: #123, Unknown: {{unknown_var}}, Unclosed: {{tail"
        );
        Ok(())
    }

    #[test]
    fn test_expand_dynamic_vars_does_not_double_expand_values() {
        let vars = HashMap::from([
            ("first", "{{second}}".to_string()),
            ("second", "INJECTED".to_string()),
        ]);
        assert_eq!(
            expand_dynamic_vars("A={{first}} B={{second}}", &vars),
            "A={{second}} B=INJECTED"
        );
    }
}
