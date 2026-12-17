//! Bộ phân tích tin nhắn định dạng Zalo RTF (`action: "rtf"` + `params.styles[]` / `textProperties`)
//! và các thuộc tính ZStyle (màu chữ, màu nền / gradient, in đậm/nghiêng/gạch chân/gạch ngang,
//! cỡ chữ `f_<px>`, danh sách `lst_1`/`lst_2`, thụt lề `ind_<px>`, mức khẩn cấp).
//!
//! Toàn bộ được dựng thành model an toàn (KHÔNG bao giờ dùng `innerHTML`).

use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum RtfListKind {
    #[default]
    None,
    Unordered,
    Ordered,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct RtfRun {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    /// Mã màu chữ đã sanitize (`#rrggbb`).
    pub color: Option<String>,
    /// Mã màu nền inline đã sanitize (`#rrggbb`).
    pub bg_color: Option<String>,
    /// Cỡ chữ đã kẹp `12..=24` px.
    pub font_size: Option<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct RtfLine {
    pub runs: Vec<RtfRun>,
    pub list: RtfListKind,
    pub indent: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct RtfDocument {
    pub lines: Vec<RtfLine>,
    /// Nền thẻ ZStyle đã sanitize (màu đơn `#rrggbb` hoặc CSS gradient an toàn).
    pub card_bg: Option<String>,
    /// Màu chữ mặc định khi có nền thẻ ZStyle.
    pub card_fg: Option<String>,
    /// 1 = Quan trọng, 2 = Khẩn cấp.
    pub urgency: i64,
}

impl RtfDocument {
    pub fn is_renderable(&self) -> bool {
        !self.lines.is_empty()
            && self
                .lines
                .iter()
                .any(|l| l.runs.iter().any(|r| !r.text.is_empty()))
    }
}

/// Kiểm tra mã màu hex 6 ký tự an toàn (`rrggbb` hoặc `#rrggbb`).
pub fn sanitize_hex_color(raw: &str) -> Option<String> {
    let s = raw.trim().trim_start_matches('#');
    if s.len() == 6 && s.chars().all(|c| c.is_ascii_hexdigit()) {
        return Some(format!("#{}", s.to_ascii_lowercase()));
    }
    if s.len() == 3 && s.chars().all(|c| c.is_ascii_hexdigit()) {
        let mut out = String::with_capacity(7);
        out.push('#');
        for c in s.chars() {
            let lc = c.to_ascii_lowercase();
            out.push(lc);
            out.push(lc);
        }
        return Some(out);
    }
    None
}

/// Sanitize giá trị màu/gradient cho nền ZStyle (chỉ cho phép `#hex`, `rgb(...)`, `rgba(...)`,
/// hoặc `linear-gradient(...)` chứa ký tự an toàn — chặn tuyệt đối `url(` / `;` / `expression`).
pub fn sanitize_bg_css(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() || t.len() > 240 {
        return None;
    }
    let low = t.to_ascii_lowercase();
    if low.contains("url(") || low.contains("expression") || low.contains(';') || low.contains('<') {
        return None;
    }
    if let Some(hex) = sanitize_hex_color(t) {
        return Some(hex);
    }
    if low.starts_with("linear-gradient(")
        || low.starts_with("radial-gradient(")
        || low.starts_with("rgb(")
        || low.starts_with("rgba(")
    {
        if t.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '(' | ')' | ',' | '.' | '%' | '#' | ' ' | '-' | '+')
        }) {
            return Some(t.to_string());
        }
    }
    None
}

/// Phân tích `content` JSON của tin nhắn sang `RtfDocument` nếu là `action: "rtf"`,
/// có `styles[]`, hoặc có ZStyle `background`/`bgColor`/`html` nhẹ.
pub fn parse_rtf(content: &str) -> Option<RtfDocument> {
    parse_rtf_with_fallback(content, "")
}

/// Như [`parse_rtf`] nhưng fallback sang cột `messages.text` khi `content` JSON đã được
/// tối ưu lưu trữ (lược bỏ `title`/`text` lặp lại, chỉ giữ `action:"rtf"` và `params.styles[]`).
pub fn parse_rtf_with_fallback(content: &str, fallback_text: &str) -> Option<RtfDocument> {
    let t = content.trim();
    if !t.starts_with('{') {
        return None;
    }
    let root: Value = serde_json::from_str(t).ok()?;
    let action = root
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();

    let params: Value = match root.get("params") {
        Some(Value::String(s)) => serde_json::from_str(s).unwrap_or(Value::Null),
        Some(v @ Value::Object(_)) => v.clone(),
        _ => Value::Null,
    };
    let text_props: Value = match root.get("textProperties").or_else(|| params.get("textProperties")) {
        Some(Value::String(s)) => serde_json::from_str(s).unwrap_or(Value::Null),
        Some(v @ Value::Object(_)) => v.clone(),
        _ => Value::Null,
    };

    let styles = params
        .get("styles")
        .or_else(|| text_props.get("styles"))
        .or_else(|| root.get("styles"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let card_bg = [
        params.get("bgColor"),
        params.get("backgroundColor"),
        params.get("background"),
        params.get("bg"),
        root.get("bgColor"),
        root.get("background"),
    ]
    .into_iter()
    .flatten()
    .find_map(|v| v.as_str().and_then(sanitize_bg_css));

    let card_fg = [
        params.get("textColor"),
        params.get("color"),
        root.get("textColor"),
    ]
    .into_iter()
    .flatten()
    .find_map(|v| v.as_str().and_then(sanitize_hex_color));

    let urgency = root
        .get("specialMsgType")
        .or_else(|| params.get("urgency"))
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let is_rtf = action.eq_ignore_ascii_case("rtf") || !styles.is_empty() || card_bg.is_some();
    if !is_rtf {
        return None;
    }

    let raw_text = root
        .get("title")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            root.get("text")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            root.get("description")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| (!fallback_text.trim().is_empty()).then_some(fallback_text))
        .unwrap_or("");

    if raw_text.is_empty() {
        return None;
    }

    let doc = build_rtf_doc(raw_text, &styles, card_bg, card_fg, urgency);
    doc.is_renderable().then_some(doc)
}

#[derive(Clone, Default)]
struct CharStyle {
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    color: Option<String>,
    bg_color: Option<String>,
    font_size: Option<u8>,
    list: RtfListKind,
    indent: u16,
}

fn build_rtf_doc(
    text: &str,
    styles: &[Value],
    card_bg: Option<String>,
    card_fg: Option<String>,
    urgency: i64,
) -> RtfDocument {
    // Ánh xạ mỗi ký tự UTF-8 kèm offset UTF-16 để đối chiếu đúng `start`/`len` của Zalo JS.
    let chars: Vec<(usize, char)> = {
        let mut v = Vec::with_capacity(text.chars().count());
        let mut u16_pos = 0usize;
        for ch in text.chars() {
            v.push((u16_pos, ch));
            u16_pos += ch.len_utf16();
        }
        v
    };
    let mut per_char: Vec<CharStyle> = vec![CharStyle::default(); chars.len()];

    for item in styles {
        let start = item.get("start").and_then(Value::as_u64).unwrap_or(0) as usize;
        let len = item.get("len").and_then(Value::as_u64).unwrap_or(0) as usize;
        let st_str = item.get("st").and_then(Value::as_str).unwrap_or("");
        if len == 0 || st_str.is_empty() {
            continue;
        }
        let end = start.saturating_add(len);
        for (idx, (u16_off, ch)) in chars.iter().enumerate() {
            let ch_end = u16_off + ch.len_utf16();
            if *u16_off < end && ch_end > start {
                apply_tokens(&mut per_char[idx], st_str);
            }
        }
    }

    // Gom theo dòng (`\n`), trong mỗi dòng gom các ký tự liên tiếp có cùng style thành `RtfRun`.
    let mut lines: Vec<RtfLine> = Vec::new();
    let mut cur_line = RtfLine::default();
    let mut cur_run: Option<RtfRun> = None;

    for (idx, (_, ch)) in chars.iter().enumerate() {
        let cs = &per_char[idx];
        if *ch == '\n' {
            if let Some(r) = cur_run.take() {
                cur_line.runs.push(r);
            }
            lines.push(std::mem::take(&mut cur_line));
            continue;
        }
        if cur_line.list == RtfListKind::None && cs.list != RtfListKind::None {
            cur_line.list = cs.list;
        }
        if cur_line.indent == 0 && cs.indent > 0 {
            cur_line.indent = cs.indent;
        }
        let same = cur_run.as_ref().is_some_and(|r| {
            r.bold == cs.bold
                && r.italic == cs.italic
                && r.underline == cs.underline
                && r.strike == cs.strike
                && r.color == cs.color
                && r.bg_color == cs.bg_color
                && r.font_size == cs.font_size
        });
        if same {
            if let Some(r) = cur_run.as_mut() {
                r.text.push(*ch);
            }
        } else {
            if let Some(r) = cur_run.take() {
                cur_line.runs.push(r);
            }
            cur_run = Some(RtfRun {
                text: ch.to_string(),
                bold: cs.bold,
                italic: cs.italic,
                underline: cs.underline,
                strike: cs.strike,
                color: cs.color.clone(),
                bg_color: cs.bg_color.clone(),
                font_size: cs.font_size,
            });
        }
    }
    if let Some(r) = cur_run.take() {
        cur_line.runs.push(r);
    }
    if !cur_line.runs.is_empty() || lines.is_empty() {
        lines.push(cur_line);
    }

    RtfDocument {
        lines,
        card_bg,
        card_fg,
        urgency,
    }
}

fn apply_tokens(cs: &mut CharStyle, st: &str) {
    for tok in st.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        match tok {
            "b" => cs.bold = true,
            "i" => cs.italic = true,
            "u" => cs.underline = true,
            "s" => cs.strike = true,
            "lst_1" => cs.list = RtfListKind::Unordered,
            "lst_2" => cs.list = RtfListKind::Ordered,
            _ if tok.starts_with("c_") => {
                if let Some(hex) = sanitize_hex_color(&tok[2..]) {
                    cs.color = Some(hex);
                }
            }
            _ if tok.starts_with("bg_") => {
                if let Some(hex) = sanitize_hex_color(&tok[3..]) {
                    cs.bg_color = Some(hex);
                }
            }
            _ if tok.starts_with("f_") => {
                if let Ok(px) = tok[2..].parse::<u8>() {
                    cs.font_size = Some(px.clamp(12, 24));
                }
            }
            _ if tok.starts_with("ind_") => {
                if let Ok(v) = tok[4..].parse::<u16>() {
                    // Zalo chuẩn dùng ind_1..ind_5 (mỗi cấp 16px), đồng thời tương thích ind_16 cũ.
                    let px = if v <= 5 { v * 16 } else { v };
                    // Clamp 80px cho đủ ind_5 (80) — trước đây min(64) làm level 5 trượt về 64.
                    cs.indent = px.min(80);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_zalo_rtf_utf16_styles_and_lists() {
        let raw = serde_json::json!({
            "action": "rtf",
            "title": "Dòng 1\nĐỏ đậm lớn",
            "description": "",
            "params": "{\"styles\":[{\"start\":7,\"len\":10,\"st\":\"b,i,u,s,f_18,c_db342e,lst_1,ind_16\"}],\"ver\":1}"
        })
        .to_string();
        let doc = parse_rtf(&raw).expect("rtf parsed");
        assert_eq!(doc.lines.len(), 2);
        assert_eq!(doc.lines[0].runs[0].text, "Dòng 1");
        assert!(!doc.lines[0].runs[0].bold);
        assert_eq!(doc.lines[1].list, RtfListKind::Unordered);
        assert_eq!(doc.lines[1].indent, 16);
        let r = &doc.lines[1].runs[0];
        assert_eq!(r.text, "Đỏ đậm lớn");
        assert!(r.bold && r.italic && r.underline && r.strike);
        assert_eq!(r.font_size, Some(18));
        assert_eq!(r.color.as_deref(), Some("#db342e"));
    }

    #[test]
    fn sanitizes_card_background_and_rejects_unsafe_css() {
        assert_eq!(
            sanitize_bg_css("linear-gradient(135deg, #0b7cff 0%, #7c3aed 100%)").as_deref(),
            Some("linear-gradient(135deg, #0b7cff 0%, #7c3aed 100%)")
        );
        assert!(sanitize_bg_css("url(javascript:alert(1))").is_none());
        assert!(sanitize_bg_css("#fff; position:fixed").is_none());
    }

    #[test]
    fn parses_compacted_rtf_using_fallback_text_column() {
        // Dạng thật trong DB sau khi nén cột `content` (bỏ `title`, giữ `action:"rtf"` + `params.styles`).
        let raw = r#"{"action":"rtf","params":"{\"styles\":[{\"start\":0,\"len\":4,\"st\":\"b,c_db342e\"}],\"ver\":0}","remains":[]}"#;
        assert!(parse_rtf(raw).is_none());
        let doc = parse_rtf_with_fallback(raw, "Chú ý quan trọng").expect("fallback rtf parsed");
        assert_eq!(doc.lines.len(), 1);
        assert_eq!(doc.lines[0].runs.len(), 2);
        assert_eq!(doc.lines[0].runs[0].text, "Chú ");
        assert!(doc.lines[0].runs[0].bold);
        assert_eq!(doc.lines[0].runs[0].color.as_deref(), Some("#db342e"));
        assert_eq!(doc.lines[0].runs[1].text, "ý quan trọng");
        assert!(!doc.lines[0].runs[1].bold);
    }
}
