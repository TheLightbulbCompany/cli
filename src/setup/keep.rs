//! Edits to a settings file that leave the rest of it as the person wrote it, byte for byte:
//! spacing, key order, number and escape spellings, and line ends. Used on Windows; the files
//! setup writes on macOS and Linux keep the form they always had (`edit_json`).

use serde::Serialize;
use serde_json::Value;

/// How new text is laid out: the file's line end, and one step of its indent.
struct Style<'a> {
    newline: &'a str,
    step: &'a str,
}

/// One member of an object or item of an array, as it stands in the text.
struct Item<'a> {
    /// The space before it.
    lead: &'a str,
    key: Option<String>,
    /// `"key": ` (empty in an array).
    name: &'a str,
    value: &'a str,
    /// The space between it and its comma.
    trail: &'a str,
}

/// `text` (JSON that parses) changed to say `new`: only the values that differ are written anew.
pub(super) fn json(text: &str, new: &Value) -> String {
    let start = space(text, 0);
    let end = value_end(text, start);
    let root = &text[start..end];
    let items = items(root).0;
    let step = items.first().and_then(|i| indent_of(i.lead));
    let style = Style {
        newline: if text.contains("\r\n") { "\r\n" } else { "\n" },
        step: step.filter(|s| !s.is_empty()).unwrap_or("  "),
    };
    let root = value(root, new, &style, Some(""));
    format!("{}{root}{}", &text[..start], &text[end..])
}

/// `new`, an edit of `old`, with `old`'s line ends: a line `old` has too is copied from it, and
/// a new one ends in CR LF. (`toml_edit` writes every line end as LF.)
// ponytail: a file that mixes line ends can have one changed where a new line equals a later old
// one; a real diff if that is ever seen.
pub(super) fn line_ends(old: &str, new: &str) -> String {
    if !old.contains("\r\n") {
        return new.into();
    }
    let bare = |l: &str| l.trim_end_matches(['\r', '\n']).to_string();
    let mut rest = old.split_inclusive('\n');
    let mut out = String::with_capacity(new.len() + 64);
    for line in new.split_inclusive('\n') {
        let mut ahead = rest.clone();
        match ahead.find(|o| o.ends_with('\n') && bare(o) == bare(line)) {
            Some(same) => {
                rest = ahead;
                out.push_str(same);
            }
            None if line.ends_with('\n') => out.push_str(&format!("{}\r\n", bare(line))),
            None => out.push_str(line),
        }
    }
    out
}

/// The value `t` changed to say `new`. `indent`: that of the line it starts on, `None` when it
/// stands in a list or object written on one line.
fn value(t: &str, new: &Value, s: &Style, indent: Option<&str>) -> String {
    let old: Value = serde_json::from_str(t).unwrap_or_default();
    if old == *new {
        return t.into();
    }
    let (items, tail) = match (&old, new) {
        (Value::Object(_), Value::Object(_)) | (Value::Array(_), Value::Array(_)) => items(t),
        _ => return written(new, s, indent),
    };
    let inner = match items.first() {
        Some(i) => indent_of(i.lead).map(String::from),
        None => indent.map(|i| format!("{i}{}", s.step)),
    };
    let inner = inner.as_deref();
    // The space before a new item: what its first neighbour has, when it takes that one's place.
    let lead = |first: bool| match inner {
        Some(i) => format!("{}{i}", s.newline),
        None if first => items.first().map_or("", |i| i.lead).into(),
        None => " ".into(),
    };
    let kept = |i: &Item, v: String| format!("{}{}{v}{}", i.lead, i.name, i.trail);
    let mut out: Vec<String> = vec![];
    if let (Value::Object(old), Value::Object(new)) = (&old, new) {
        for i in &items {
            let key = i.key.as_deref().unwrap_or_default();
            let Some(v) = new.get(key) else { continue };
            // Compared as the whole object reads: a key written twice counts once, its last. When
            // that key is changed or removed its first copy goes too; the backup setup makes once
            // (`<file>.lightbulb-backup`) still has it.
            let same = old.get(key) == Some(v);
            let text = if same {
                i.value.into()
            } else {
                value(i.value, v, s, inner)
            };
            out.push(kept(i, text));
        }
        for (k, v) in new.iter().filter(|(k, _)| !old.contains_key(*k)) {
            let name = Value::from(k.as_str());
            let lead = lead(out.is_empty());
            out.push(format!("{lead}{name}: {}", written(v, s, inner)));
        }
    } else if let (Value::Array(old), Value::Array(new)) = (&old, new) {
        let mut new = new.iter().peekable();
        for (n, i) in items.iter().enumerate() {
            let Some(&v) = new.peek() else { break };
            // An item that is not next while a later one is has been taken out.
            if old[n] != *v && old[n + 1..].contains(v) {
                continue;
            }
            new.next();
            out.push(kept(i, value(i.value, v, s, inner)));
        }
        for v in new {
            let lead = lead(out.is_empty());
            out.push(format!("{lead}{}", written(v, s, inner)));
        }
    }
    let tail = match (items.is_empty(), indent) {
        (true, Some(i)) => format!("{}{i}", s.newline),
        _ => tail.into(),
    };
    let (open, close) = (&t[..1], &t[t.len() - 1..]);
    if out.is_empty() {
        return format!("{open}{close}");
    }
    format!("{open}{}{tail}{close}", out.join(","))
}

/// `v` as new text, over several lines when it starts on one indented by `indent`.
fn written(v: &Value, s: &Style, indent: Option<&str>) -> String {
    let Some(indent) = indent else {
        return v.to_string();
    };
    let mut out = vec![];
    let pretty = serde_json::ser::PrettyFormatter::with_indent(s.step.as_bytes());
    let mut to = serde_json::Serializer::with_formatter(&mut out, pretty);
    v.serialize(&mut to).expect("a JSON value");
    // A line end inside a string is written `\n`, so these are all between values.
    String::from_utf8(out)
        .expect("JSON is UTF-8")
        .replace('\n', &format!("{}{indent}", s.newline))
}

/// What follows the last line end of `lead`; `None` when it has none.
fn indent_of(lead: &str) -> Option<&str> {
    lead.rsplit_once('\n').map(|(_, i)| i)
}

/// The items of the object or array `t`, and the space before its closing bracket. None for
/// another value.
fn items(t: &str) -> (Vec<Item<'_>>, &str) {
    let b = t.as_bytes();
    let mut out = vec![];
    if !matches!(b[0], b'{' | b'[') {
        return (out, "");
    }
    let mut at = 1;
    loop {
        let start = space(t, at);
        if matches!(b[start], b'}' | b']') {
            return (out, &t[at..start]); // empty: no comma is ever the last thing in it
        }
        let mut from = start;
        let key = (b[0] == b'{').then(|| {
            let end = value_end(t, start);
            from = space(t, space(t, end) + 1); // past the `:`
            serde_json::from_str(&t[start..end]).unwrap_or_default()
        });
        let end = value_end(t, from);
        let next = space(t, end);
        let more = b[next] == b',';
        out.push(Item {
            lead: &t[at..start],
            key,
            name: &t[start..from],
            value: &t[from..end],
            trail: if more { &t[end..next] } else { "" },
        });
        if !more {
            return (out, &t[end..next]);
        }
        at = next + 1;
    }
}

/// The first place from `at` that is not space.
fn space(t: &str, at: usize) -> usize {
    let more = t.as_bytes()[at..]
        .iter()
        .take_while(|b| b.is_ascii_whitespace());
    at + more.count()
}

/// Where the value that starts at `at` ends.
fn value_end(t: &str, at: usize) -> usize {
    let b = t.as_bytes();
    let string_end = |mut i: usize| {
        while b[i] != b'"' {
            i += if b[i] == b'\\' { 2 } else { 1 };
        }
        i + 1
    };
    match b[at] {
        b'"' => string_end(at + 1),
        b'{' | b'[' => {
            let (mut i, mut depth) = (at, 0);
            loop {
                match b[i] {
                    b'"' => {
                        i = string_end(i + 1);
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => depth -= 1,
                    _ => {}
                }
                i += 1;
                if depth == 0 {
                    return i;
                }
            }
        }
        _ => {
            let word = b[at..]
                .iter()
                .take_while(|c| !c.is_ascii_whitespace() && !b",}]".contains(c));
            at + word.count()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// `text` after `edit`, checked to say what `edit` made of it.
    fn edited(text: &str, edit: impl FnOnce(&mut Value)) -> String {
        let mut doc: Value = serde_json::from_str(text).unwrap();
        edit(&mut doc);
        let out = json(text, &doc);
        assert_eq!(serde_json::from_str::<Value>(&out).unwrap(), doc, "{out}");
        out
    }

    #[test]
    fn only_what_changed_is_written() {
        // Keys out of order, a number and escapes no writer would spell so, one-line lists,
        // tabs, a blank line and a key written twice: all as they were.
        let text = "{\r\n\t\"z\": 1.0e2,\r\n\r\n\t\"big\": 123456789012345678901234567890,\r\n\t\"dup\": 1, \"dup\": 2,\r\n\t\"p\": {\"allow\": [\"Shell(\\u006cs)\" , \"b\"]},\r\n\t\"a\" : [ ]\r\n}\r\n\r\n";
        let out = edited(text, |d| {
            d["p"]["allow"].as_array_mut().unwrap().push(json!("new"));
            d["hooks"] = json!({"Stop": [{"t": 5}]});
        });
        let want = text
            .replace("\"b\"]", "\"b\", \"new\"]")
            .replace("[ ]\r\n}", "[ ],\r\n\t\"hooks\": {\r\n\t\t\"Stop\": [\r\n\t\t\t{\r\n\t\t\t\t\"t\": 5\r\n\t\t\t}\r\n\t\t]\r\n\t}\r\n}");
        assert_eq!(out, want);
        // Taken out again, the file is the one we started from.
        let back = edited(&out, |d| {
            d["p"]["allow"].as_array_mut().unwrap().pop();
            d.as_object_mut().unwrap().remove("hooks");
        });
        assert_eq!(back, text);
    }

    #[test]
    fn items_are_replaced_and_taken_out_where_they_stand() {
        let text = r#"{"l": [ {"b":1,"a":"\u0041"}, 2 , {"mine":1}, [3,  4] ]}"#;
        let l = |d: &mut Value, f: fn(&mut Vec<Value>)| f(d["l"].as_array_mut().unwrap());
        assert_eq!(
            edited(text, |d| l(d, |l| l[2] = json!({"ours": 1}))),
            r#"{"l": [ {"b":1,"a":"\u0041"}, 2 , {"ours": 1}, [3,  4] ]}"#
        );
        assert_eq!(
            edited(text, |d| l(d, |l| drop(l.remove(2)))),
            r#"{"l": [ {"b":1,"a":"\u0041"}, 2 , [3,  4] ]}"#
        );
        assert_eq!(
            edited(text, |d| l(d, |l| drop(l.drain(1..)))),
            r#"{"l": [ {"b":1,"a":"\u0041"} ]}"#
        );
        // One out and another in, as an allow rule that changes its name does.
        assert_eq!(
            edited(r#"["old",  "\u0062"]"#, |d| *d = json!(["b", "new"])),
            r#"[  "\u0062", "new"]"#
        );
    }

    #[test]
    fn an_empty_object_is_filled_and_a_value_of_another_kind_replaced() {
        assert_eq!(
            edited("{}", |d| d["a"] = json!({"b": []})),
            "{\n  \"a\": {\n    \"b\": []\n  }\n}"
        );
        assert_eq!(
            edited(r#"{"a":1}"#, |d| d["a"] = json!([2])),
            r#"{"a":[2]}"#
        );
        assert_eq!(edited("{\n \"a\": 1\n}", |d| *d = json!({})), "{}");
        assert_eq!(
            edited(r#"{"a":"}\\\"]","b":1}"#, |d| d["b"] = json!(null)),
            r#"{"a":"}\\\"]","b":null}"#
        );
    }

    #[test]
    fn line_ends_stay_as_they_were() {
        let old = "a = 1\r\nb = 2\nc = 3\r\nlast = 4";
        assert_eq!(
            line_ends(old, "a = 1\nb = 2\nnew = 0\nc = 3\nlast = 4\n"),
            "a = 1\r\nb = 2\nnew = 0\r\nc = 3\r\nlast = 4\r\n"
        );
        assert_eq!(line_ends("a = 1\n", "a = 1\nb = 2\n"), "a = 1\nb = 2\n");
    }
}
