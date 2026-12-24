//! Keep flows pointing at the right notifier when a notifier is renamed.
//!
//! A `notify` step names its notifier with `with.channel`, so renaming a
//! notifier would otherwise leave every flow that mentions the old name
//! failing with "notifier not configured". [`rename_notify_channel`]
//! rewrites those references in a flow's YAML source.

use serde_yaml::Value;

/// Rewrite every `notify` step in `yaml` whose `with.channel` is `old` so it
/// names `new` instead. Returns `None` when nothing referenced `old`.
///
/// The edit is made in the text itself so comments and formatting survive.
/// That text edit is only used when re-parsing it gives exactly the document
/// we expect; otherwise the document is re-serialized from the edited
/// structure (correct, but without comments).
pub fn rename_notify_channel(yaml: &str, old: &str, new: &str) -> anyhow::Result<Option<String>> {
    let mut expected: Value = serde_yaml::from_str(yaml)?;
    if rewrite_value(&mut expected, old, new) == 0 {
        return Ok(None);
    }
    if let Some(text) = rewrite_text(yaml, old, new) {
        if serde_yaml::from_str::<Value>(&text).ok().as_ref() == Some(&expected) {
            return Ok(Some(text));
        }
    }
    Ok(Some(serde_yaml::to_string(&expected)?))
}

fn rewrite_value(v: &mut Value, old: &str, new: &str) -> usize {
    match v {
        Value::Mapping(m) => {
            let mut n = 0;
            if m.get("use").and_then(Value::as_str) == Some("notify") {
                if let Some(Value::Mapping(with)) = m.get_mut("with") {
                    if let Some(Value::String(channel)) = with.get_mut("channel") {
                        if channel == old {
                            *channel = new.to_string();
                            n += 1;
                        }
                    }
                }
            }
            for (_, child) in m.iter_mut() {
                n += rewrite_value(child, old, new);
            }
            n
        }
        Value::Sequence(items) => items.iter_mut().map(|c| rewrite_value(c, old, new)).sum(),
        Value::Tagged(t) => rewrite_value(&mut t.value, old, new),
        _ => 0,
    }
}

/// Replace the value of every `channel: <old>` in the text (block or flow
/// style, plain or quoted). Returns `None` if a quoted value uses escapes we
/// don't want to interpret by hand.
fn rewrite_text(yaml: &str, old: &str, new: &str) -> Option<String> {
    const KEY: &str = "channel:";
    let mut out = String::with_capacity(yaml.len() + new.len());
    let mut cursor = 0;
    for (idx, _) in yaml.match_indices(KEY) {
        if idx < cursor {
            continue;
        }
        let starts_key = match yaml[..idx].chars().next_back() {
            None => true,
            Some(c) => c.is_whitespace() || c == '{' || c == ',',
        };
        if !starts_key {
            continue;
        }
        let after_key = idx + KEY.len();
        let value_start = after_key
            + yaml[after_key..]
                .find(|c: char| c != ' ' && c != '\t')
                .unwrap_or(yaml.len() - after_key);
        let rest = &yaml[value_start..];
        let (content, token_len, quote) = match rest.chars().next() {
            Some(q @ ('"' | '\'')) => {
                let close = rest[1..].find(q)? + 1;
                let content = &rest[1..close];
                if content.contains('\\') || (q == '\'' && rest[close + 1..].starts_with('\'')) {
                    return None;
                }
                (content, close + 1, Some(q))
            }
            Some(_) => {
                let line_end = rest.find(['\n', ',', '}']).unwrap_or(rest.len());
                let line = &rest[..line_end];
                let cut = line.find(" #").unwrap_or(line.len());
                let token = line[..cut].trim_end();
                (token, token.len(), None)
            }
            None => continue,
        };
        if content != old {
            continue;
        }
        out.push_str(&yaml[cursor..value_start]);
        out.push_str(&format_scalar(new, quote));
        cursor = value_start + token_len;
    }
    out.push_str(&yaml[cursor..]);
    Some(out)
}

/// `name` as a YAML scalar in the same style as the one it replaces: plain
/// when that reads back as the same string, single-quoted when the original
/// was and that is safe, double-quoted otherwise (JSON strings are valid YAML).
fn format_scalar(name: &str, original_quote: Option<char>) -> String {
    let plain_ok = original_quote.is_none()
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_alphanumeric() || c == '_')
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'))
        && matches!(serde_yaml::from_str::<Value>(name), Ok(Value::String(s)) if s == name);
    if plain_ok {
        name.to_string()
    } else if original_quote == Some('\'') && !name.contains('\'') && !name.contains('\n') {
        format!("'{name}'")
    } else {
        serde_json::to_string(name).expect("string serializes")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_block_and_flow_style_and_keeps_comments() {
        let yaml = "name: t\ntriggers: [{ webhook: x }]\nsteps:\n  # tell me\n  - use: notify\n    with:\n      channel: tg-main   # main chat\n      template: hi\n  - use: notify\n    with: { channel: \"tg-main\", template: bye }\non_failure:\n  - use: notify\n    with:\n      channel: 'tg-main'\n      template: oops\n";
        let out = rename_notify_channel(yaml, "tg-main", "tg-new")
            .unwrap()
            .unwrap();
        assert_eq!(out, yaml.replace("tg-main", "tg-new"));
        assert!(out.contains("# tell me") && out.contains("# main chat"));
    }

    #[test]
    fn rewrites_nested_conditional_steps() {
        let yaml = "name: t\ntriggers: [{ webhook: x }]\nsteps:\n  - if: \"true\"\n    then:\n      - use: notify\n        with:\n          channel: a\n          template: hi\n";
        let out = rename_notify_channel(yaml, "a", "b").unwrap().unwrap();
        assert!(out.contains("channel: b"));
    }

    #[test]
    fn leaves_other_notifiers_and_steps_alone() {
        let yaml = "name: t\ntriggers: [{ webhook: x }]\nsteps:\n  - use: notify\n    with:\n      channel: other\n      template: hi\n  - use: shell\n    with:\n      channel: tg-main\n";
        assert_eq!(rename_notify_channel(yaml, "tg-main", "x").unwrap(), None);
    }

    #[test]
    fn does_not_match_name_prefixes() {
        let yaml = "name: t\ntriggers: [{ webhook: x }]\nsteps:\n  - use: notify\n    with:\n      channel: tg-main-2\n      template: hi\n";
        assert_eq!(rename_notify_channel(yaml, "tg-main", "x").unwrap(), None);
    }

    #[test]
    fn quotes_new_names_that_are_not_plain_safe() {
        let yaml = "name: t\ntriggers: [{ webhook: x }]\nsteps:\n  - use: notify\n    with:\n      channel: tg\n      template: hi\n";
        let out = rename_notify_channel(yaml, "tg", "my: chat #1")
            .unwrap()
            .unwrap();
        let v: Value = serde_yaml::from_str(&out).unwrap();
        assert_eq!(
            v["steps"][0]["with"]["channel"].as_str(),
            Some("my: chat #1")
        );
        let out = rename_notify_channel(yaml, "tg", "true").unwrap().unwrap();
        let v: Value = serde_yaml::from_str(&out).unwrap();
        assert_eq!(v["steps"][0]["with"]["channel"].as_str(), Some("true"));
    }

    #[test]
    fn falls_back_to_structural_rewrite_when_text_edit_is_unsafe() {
        let yaml = "name: t\ntriggers: [{ webhook: x }]\nsteps:\n  - use: notify\n    with:\n      channel: \"a\\u0062\"\n      template: hi\n";
        let out = rename_notify_channel(yaml, "ab", "c").unwrap().unwrap();
        let v: Value = serde_yaml::from_str(&out).unwrap();
        assert_eq!(v["steps"][0]["with"]["channel"].as_str(), Some("c"));
    }
}
