//! Dấu ` là văn bản thường trên đường truyền. Chỉ diễn giải cặp dấu hoàn chỉnh.
use std::ops::Range;

#[derive(Debug, PartialEq)]
pub(crate) struct Span<'a> {
    pub source: Range<usize>,
    pub body: Range<usize>,
    pub block: bool,
    pub label: Option<&'a str>,
}

pub(crate) fn spans(text: &str) -> Vec<Span<'_>> {
    let mut result = Vec::new();
    let mut at = 0;
    while let Some(pos) = text[at..].find('`') {
        let start = at + pos;
        let count = text[start..].bytes().take_while(|&b| b == b'`').count();
        at = start + count;
        if count != 1 && count != 3 {
            continue;
        }
        let block = count == 3;
        let delimiter = &text[start..at];
        let Some(offset) = text[at..].find(delimiter) else {
            break;
        };
        let end = at + offset;
        let mut from = at;
        let mut body = &text[at..end];
        if !block && (body.contains('\n') || text[end..].starts_with("``")) {
            continue;
        }
        let mut label = None;
        if block {
            if let Some((line, rest)) = body.split_once('\n') {
                let name = line.trim();
                if name.is_empty()
                    || (name.bytes().any(|b| b.is_ascii_alphanumeric())
                        && name
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b".+#_-".contains(&b)))
                {
                    label = (!name.is_empty()).then_some(name);
                    from += line.len() + 1;
                    body = rest;
                }
            }
            body = body
                .strip_suffix("\r\n")
                .or_else(|| body.strip_suffix('\n'))
                .unwrap_or(body);
        }
        at = end + count;
        if !body.trim().is_empty() {
            result.push(Span {
                source: start..at,
                body: from..from + body.len(),
                block,
                label,
            });
        }
    }
    result
}

/// Che mã bằng khoảng trắng cùng số byte để các bộ dò URL, emoji và @mention
/// vẫn trả về đúng vị trí byte trong chuỗi gốc. Không dùng bản này để tính UTF-16.
pub(crate) fn prose(text: &str) -> std::borrow::Cow<'_, str> {
    let mut plain = std::borrow::Cow::Borrowed(text);
    for span in spans(text) {
        plain
            .to_mut()
            .replace_range(span.source.clone(), &" ".repeat(span.source.len()));
    }
    plain
}

/// Giữ nguyên mã, chỉ chuyển đổi emoji trong phần văn bản bên ngoài.
pub(crate) fn wire_text(text: &str) -> String {
    use crate::emoji_shortcode::{convert_all_shortcodes, to_zalo_wire_emoticons};
    let convert = |s: &str| to_zalo_wire_emoticons(&convert_all_shortcodes(s));
    let codes = spans(text);
    if codes.is_empty() {
        return convert(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for code in codes {
        out.push_str(&convert(&text[last..code.source.start]));
        out.push_str(&text[code.source.clone()]);
        last = code.source.end;
    }
    out.push_str(&convert(&text[last..]));
    out
}

fn clamp_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Thay vùng chọn trong một lần để Ctrl+Z hoàn tác được cả cặp dấu.
pub(crate) fn toggle(text: &str, selection: Range<usize>) -> (Range<usize>, String, Range<usize>) {
    let lo = clamp_char_boundary(text, selection.start.min(selection.end));
    let hi = clamp_char_boundary(text, selection.start.max(selection.end));
    let selection = lo..hi;
    for code in spans(text) {
        if code.body == selection || code.source == selection {
            let value = &text[code.body];
            let start = code.source.start;
            return (code.source, value.to_owned(), start..start + value.len());
        }
    }
    let value = &text[selection.clone()];
    let (left, right) = if value.contains(['\n', '`']) {
        ("```\n", "\n```")
    } else {
        ("`", "`")
    };
    let start = selection.start + left.len();
    (
        selection,
        format!("{left}{value}{right}"),
        start..start + value.len(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggle_roundtrips_selection_without_changing_neighboring_text() {
        for body in ["FREESHIP50", "echo `x", "SELECT 1;\n  SELECT 2;\n"] {
            let prefix = "Giảm 🐾 ";
            let mut text = format!("{prefix}{body} nhé");
            let original = text.clone();
            let selected = prefix.len()..prefix.len() + body.len();
            let (range, marked, inner) = toggle(&text, selected.clone());
            text.replace_range(range, &marked);
            assert_eq!(&text[inner.clone()], body);
            let (range, plain, final_selection) = toggle(&text, inner);
            text.replace_range(range, &plain);
            assert_eq!(text, original);
            assert_eq!(final_selection, selected);
        }
        assert_eq!(toggle("", 0..0), (0..0, "``".into(), 1..1));
    }

    #[test]
    fn preserve_indentation_and_unicode_around_code() {
        let text = "Mã `VUI-1`\n```sql\r\n  SELECT 'đẹp';\r\n\tGO\r\n```\n`x < y`";
        let found = spans(text);
        assert_eq!(
            found
                .iter()
                .map(|s| &text[s.body.clone()])
                .collect::<Vec<_>>(),
            ["VUI-1", "  SELECT 'đẹp';\r\n\tGO", "x < y"]
        );
        assert!(found[1].block);
        for line in ["chuỗi `lẻ", "```abc", "``", "`  `", "`x\ny`"] {
            assert!(spans(line).is_empty());
        }
    }

    #[test]
    fn block_label_is_separate_from_body_and_preserved_on_the_wire() {
        for label in ["sql", "JSON", "init.sql", ".env", "C++", "C#", ""] {
            let text = format!("``` {label} \r\n  :D @All\r\n```");
            let code = &spans(&text)[0];
            assert_eq!(code.label, (!label.is_empty()).then_some(label));
            assert_eq!(&text[code.body.clone()], "  :D @All");
            assert_eq!(wire_text(&text), text);
        }
        let text = "```SELECT *\nFROM t\n```";
        let code = &spans(text)[0];
        assert_eq!(code.label, None);
        assert_eq!(&text[code.body.clone()], "SELECT *\nFROM t");
    }

    #[test]
    fn emoji_conversion_skips_only_code() {
        let code = "`:D 😄`\n```\n  :D 😄\n```";
        assert_eq!(wire_text(&format!("😄 {code} 😄")), format!(":D {code} :D"));
    }

    #[test]
    fn toggle_clamps_reversed_and_non_char_boundary_ranges_safely() {
        let text = "Xin chào Việt Nam";
        let start = text.find("Việt").unwrap();
        let end = start + "Việt".len();
        // Vùng chọn ngược (end..start) vẫn bọc đúng mà không panic.
        let (range, marked, inner) = toggle(text, end..start);
        assert_eq!(range, start..end);
        assert_eq!(marked, "`Việt`");
        assert_eq!(inner, (start + 1)..(end + 1));

        // Chỉ số rơi giữa ký tự UTF-8 đa byte hoặc vượt độ dài chuỗi được kẹp an toàn.
        let mid_utf8 = start + "Vi".len() + 1; // giữa byte của 'ệ'
        let (r2, m2, _) = toggle(text, mid_utf8..999);
        assert!(text.is_char_boundary(r2.start) && text.is_char_boundary(r2.end));
        assert!(m2.starts_with('`') && m2.ends_with('`'));
    }
}
