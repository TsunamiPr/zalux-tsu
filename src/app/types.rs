//! Kiểu dữ liệu trạng thái UI dùng chung giữa `src/app/` và `src/ui/` (GPUI).

use serde_json::Value;

use crate::api;

#[derive(Clone, Debug, PartialEq)]
pub struct DisplayInfo {
    pub hz: u32,
    pub model: String,
    pub scale: i32,
    pub full_hz_unlocked: bool,
}

impl Default for DisplayInfo {
    fn default() -> Self {
        Self {
            hz: 120,
            model: String::new(),
            scale: 1,
            full_hz_unlocked: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PendingAttachment {
    pub path: String,
    pub name: String,
    pub preview_url: String,
    pub is_image: bool,
}

/// Mục ảnh/video/tệp/link được mở hộp thoại Chuyển tiếp trực tiếp từ Info Panel hoặc Lightbox
/// (kể cả khi tin nhắn gốc đã cuộn ra ngoài cửa sổ `s.messages` trong RAM).
#[derive(Clone, Debug, PartialEq)]
pub struct ForwardMediaTarget {
    pub thread_id: String,
    pub msg_id: String,
    pub cli_id: String,
    pub url: String,
    pub title: String,
    pub is_link: bool,
}

/// Một bong bóng thông báo tin nhắn mới bay nổi cạnh giọt nước khi đang thu gọn Sidebar desktop (#31).
#[derive(Clone, Debug)]
pub struct CollapsedPeekBubble {
    pub thread_id: String,
    pub name: String,
    pub avatar: String,
    pub preview: String,
    pub unread_delta: u32,
    pub slot_from: usize,
    pub slot_to: usize,
    pub anim_gen: u64,
    pub timer_gen: u64,
    pub entering: bool,
    pub promoted: bool,
    pub exiting: bool,
    pub expires_at: std::time::Instant,
}

/// Loại hiệu ứng cầu chất lỏng Metaball giữa giọt nước và bubble tin mới.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiquidBridgeKind {
    /// Tách bubble mới ra khỏi giọt nước (250ms, eo thắt mỏng dần rồi đứt).
    Split,
    /// Hút bubble đang đóng quay trở về nhập vào giọt nước (280ms, eo thắt dày dần lên).
    Join,
}

/// Sự kiện kích hoạt cầu chất lỏng Metaball kèm vị trí slot tại thời điểm phát sinh.
#[derive(Clone, Copy, Debug)]
pub struct LiquidBridgeCue {
    pub seq: u64,
    pub kind: LiquidBridgeKind,
    pub slot_idx: usize,
    pub stack_len: usize,
}

/// Trạng thái soạn tin dở dang lưu riêng cho từng hội thoại (văn bản, ảnh/tệp dán sẵn, định dạng, trả lời).
#[derive(Clone, Debug, Default)]
pub struct ThreadDraft {
    pub text: String,
    pub pending_attachments: Vec<PendingAttachment>,
    pub composer_fmt: ComposerFmt,
    pub rich_styles_json: Option<Value>,
    pub reply_to: Option<api::Message>,
    /// Dấu thời gian chỉnh sửa bản nháp gần nhất (ms) để đẩy hội thoại đang thao tác dở lên đầu danh sách.
    pub updated_at: i64,
}

impl ThreadDraft {
    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty() && self.pending_attachments.is_empty()
    }
}

/// Tập thuộc tính định dạng ký tự dùng cho từng vùng chọn (`RichSpan`) hoặc kiểu đang gõ.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RichTextStyle {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    /// `None` = mặc định (14px), `Some(13)` = Chữ nhỏ (`f_13`), `Some(18)` = Chữ lớn (`f_18`).
    pub font_size: Option<u8>,
    /// Mã hex không dấu `#` (vd `"db342e"`, `"f27806"`, `"f7b503"`, `"15a85f"`).
    pub color: Option<String>,
}

impl RichTextStyle {
    pub fn is_empty(&self) -> bool {
        !self.bold
            && !self.italic
            && !self.underline
            && !self.strike
            && self.font_size.is_none()
            && self.color.as_deref().unwrap_or("").is_empty()
    }

    pub fn to_zalo_token_string(&self) -> String {
        let mut tokens = Vec::new();
        if self.bold {
            tokens.push("b".to_string());
        }
        if self.italic {
            tokens.push("i".to_string());
        }
        if self.underline {
            tokens.push("u".to_string());
        }
        if self.strike {
            tokens.push("s".to_string());
        }
        if let Some(sz) = self.font_size {
            tokens.push(format!("f_{sz}"));
        }
        if let Some(hex) = self.color.as_deref().filter(|s| !s.is_empty()) {
            tokens.push(format!("c_{hex}"));
        }
        tokens.join(",")
    }
}

/// Một vùng định dạng liên tục trên `draft` theo byte offset UTF-8 (`start < end`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RichSpan {
    pub start: usize,
    pub end: usize,
    pub style: RichTextStyle,
}

/// Thao tác định dạng áp lên vùng đang bôi đen (hoặc kiểu sắp gõ nếu không bôi đen).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FmtOp {
    ToggleBold,
    ToggleItalic,
    ToggleUnderline,
    ToggleStrike,
    ToggleFontSize(u8),
    SetColor(Option<String>),
}

/// Cấp thụt lề tối đa của bullet/numbered list — wire token `ind_1..ind_5`
/// (mỗi cấp 16px, đối chiếu rtf.rs + Zalo gốc).
pub const FMT_LIST_MAX_DEPTH: u8 = 4;

/// Pack `mode` (1=bullet, 2=numbered) + depth (0..=4) vào một `u8`:
/// low nibble = mode, high nibble = depth. Giữ nguyên kiểu value của
/// `line_lists` để không đụng serialization/draft clone.
pub fn pack_line_list(mode: u8, depth: u8) -> u8 {
    (depth << 4) | (mode & 0x0F)
}

/// Giải pack `(mode, depth)` — depth 0 = không thụt lề.
pub fn unpack_line_list(v: u8) -> (u8, u8) {
    (v & 0x0F, v >> 4)
}

/// Kết quả tách nội dung có định dạng từ clipboard HTML hoặc Markdown để dán vào chế độ Rich Text (`Aa`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedRichPaste {
    pub text: String,
    pub spans: Vec<RichSpan>,
    pub line_lists: std::collections::BTreeMap<usize, u8>,
}

/// Dữ liệu trạng thái UI dùng chung cho Rich Text paste.
fn decode_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(rel_end) = input[i..].find(';') {
                if rel_end > 1 && rel_end <= 12 {
                    let ent = &input[i + 1..i + rel_end];
                    let decoded = match ent {
                        "amp" => Some("&".to_string()),
                        "lt" => Some("<".to_string()),
                        "gt" => Some(">".to_string()),
                        "quot" => Some("\"".to_string()),
                        "apos" | "#39" | "#x27" => Some("'".to_string()),
                        "nbsp" => Some(" ".to_string()),
                        "ndash" => Some("–".to_string()),
                        "mdash" => Some("—".to_string()),
                        "hellip" => Some("…".to_string()),
                        "bull" => Some("•".to_string()),
                        _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                            u32::from_str_radix(&ent[2..], 16)
                                .ok()
                                .and_then(char::from_u32)
                                .map(|c| c.to_string())
                        }
                        _ if ent.starts_with('#') => ent[1..]
                            .parse::<u32>()
                            .ok()
                            .and_then(char::from_u32)
                            .map(|c| c.to_string()),
                        _ => None,
                    };
                    if let Some(rep) = decoded {
                        out.push_str(&rep);
                        i += rel_end + 1;
                        continue;
                    }
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Ánh xạ màu CSS (`#rrggbb`, `#rgb`, `rgb(r,g,b)`, tên màu) về 4 màu chữ Zalo RTF hỗ trợ
/// (`db342e` đỏ, `f27806` cam, `f7b503` vàng, `15a85f` xanh lá). Bỏ qua màu đen/trắng/xám trung tính.
fn map_css_color_to_zalo(raw: &str) -> Option<String> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() || matches!(s.as_str(), "inherit" | "initial" | "unset" | "currentcolor" | "transparent") {
        return None;
    }
    let rgb: Option<(u8, u8, u8)> = if let Some(hex) = s.strip_prefix('#') {
        if hex.len() == 3 {
            let b = hex.as_bytes();
            let h = |c: u8| -> Option<u8> {
                let d = (c as char).to_digit(16)? as u8;
                Some(d * 17)
            };
            Some((h(b[0])?, h(b[1])?, h(b[2])?))
        } else if hex.len() >= 6 {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            Some((r, g, b))
        } else {
            None
        }
    } else if s.starts_with("rgb(") || s.starts_with("rgba(") {
        let inner = s
            .split_once('(')
            .and_then(|(_, rest)| rest.split_once(')'))
            .map(|(a, _)| a)?;
        let nums: Vec<u8> = inner
            .split([',', '/', ' '])
            .filter(|t| !t.is_empty())
            .take(3)
            .filter_map(|t| t.trim().parse::<f32>().ok().map(|v| v.clamp(0.0, 255.0) as u8))
            .collect();
        if nums.len() == 3 {
            Some((nums[0], nums[1], nums[2]))
        } else {
            None
        }
    } else {
        match s.as_str() {
            "red" | "crimson" | "firebrick" | "darkred" | "tomato" | "indianred" => {
                return Some("db342e".to_string());
            }
            "orange" | "darkorange" | "orangered" | "coral" | "chocolate" => {
                return Some("f27806".to_string());
            }
            "yellow" | "gold" | "goldenrod" | "amber" | "darkgoldenrod" => {
                return Some("f7b503".to_string());
            }
            "green" | "darkgreen" | "forestgreen" | "seagreen" | "mediumseagreen" | "limegreen"
            | "emerald" | "teal" | "olive" => {
                return Some("15a85f".to_string());
            }
            _ => None,
        }
    };
    let (r, g, b) = rgb?;
    let max_c = r.max(g).max(b);
    let min_c = r.min(g).min(b);
    let chroma = max_c.saturating_sub(min_c);
    // Bỏ qua chữ đen/trắng/xám trung tính (từ trang web sáng/tối) để không biến chữ thường thành chữ màu.
    if chroma < 48 || max_c < 70 {
        return None;
    }
    // Bỏ qua nhóm xanh dương thuần (link mặc định / theme accent) nếu không nằm trong 4 màu Zalo.
    if b > r.saturating_add(45) && b > g.saturating_add(30) {
        return None;
    }
    const PALETTE: &[(&str, (i32, i32, i32))] = &[
        ("db342e", (0xdb, 0x34, 0x2e)),
        ("f27806", (0xf2, 0x78, 0x06)),
        ("f7b503", (0xf7, 0xb5, 0x03)),
        ("15a85f", (0x15, 0xa8, 0x5f)),
    ];
    let mut best = ("db342e", i32::MAX);
    for &(code, (pr, pg, pb)) in PALETTE {
        let dr = r as i32 - pr;
        let dg = g as i32 - pg;
        let db = b as i32 - pb;
        let d2 = dr * dr + dg * dg + db * db;
        if d2 < best.1 {
            best = (code, d2);
        }
    }
    Some(best.0.to_string())
}

fn extract_html_attr(attrs: &str, name: &str) -> Option<String> {
    let low = attrs.to_ascii_lowercase();
    let needle = format!("{name}=");
    let mut pos = 0usize;
    while let Some(rel) = low[pos..].find(&needle) {
        let idx = pos + rel;
        let ok_boundary = idx == 0
            || attrs.as_bytes()[idx - 1].is_ascii_whitespace()
            || attrs.as_bytes()[idx - 1] == b'/';
        if !ok_boundary {
            pos = idx + needle.len();
            continue;
        }
        let val_start = idx + needle.len();
        let rest = attrs[val_start..].trim_start();
        if let Some(q) = rest.as_bytes().first().copied().filter(|&b| b == b'"' || b == b'\'') {
            let after_q = &rest[1..];
            if let Some(end) = after_q.find(q as char) {
                return Some(decode_html_entities(&after_q[..end]));
            }
        } else {
            let end = rest
                .find(|c: char| c.is_ascii_whitespace() || c == '>')
                .unwrap_or(rest.len());
            return Some(decode_html_entities(&rest[..end]));
        }
        break;
    }
    None
}

fn apply_inline_css_to_style(css: &str, style: &mut RichTextStyle) {
    for decl in css.split(';') {
        let Some((k_raw, v_raw)) = decl.split_once(':') else {
            continue;
        };
        let k = k_raw.trim().to_ascii_lowercase();
        let v = v_raw
            .trim()
            .trim_end_matches("!important")
            .trim()
            .to_ascii_lowercase();
        match k.as_str() {
            "font-weight" => {
                if v == "bold" || v == "bolder" {
                    style.bold = true;
                } else if v == "normal" || v == "lighter" {
                    style.bold = false;
                } else if let Ok(n) = v.parse::<u16>() {
                    style.bold = n >= 600;
                }
            }
            "font-style" => {
                if v.contains("italic") || v.contains("oblique") {
                    style.italic = true;
                } else if v == "normal" {
                    style.italic = false;
                }
            }
            "text-decoration" | "text-decoration-line" => {
                if v.contains("underline") {
                    style.underline = true;
                }
                if v.contains("line-through") {
                    style.strike = true;
                }
                if v == "none" {
                    style.underline = false;
                    style.strike = false;
                }
            }
            "font-size" => {
                let px_val = if let Some(n) = v.strip_suffix("px") {
                    n.trim().parse::<f32>().ok()
                } else if let Some(n) = v.strip_suffix("pt") {
                    n.trim().parse::<f32>().ok().map(|pt| pt * 1.3333)
                } else if let Some(n) = v.strip_suffix("rem").or_else(|| v.strip_suffix("em")) {
                    n.trim().parse::<f32>().ok().map(|em| em * 14.0)
                } else {
                    None
                };
                if let Some(px_v) = px_val {
                    if px_v >= 17.5 {
                        style.font_size = Some(18);
                    } else if px_v <= 12.0 {
                        style.font_size = Some(13);
                    }
                }
            }
            "color" => {
                if let Some(c) = map_css_color_to_zalo(&v) {
                    style.color = Some(c);
                }
            }
            _ => {}
        }
    }
}

/// Phân tích HTML từ clipboard (`text/html`) sang văn bản thuần + `RichSpan` + `line_lists`
/// tương thích 100% với Zalo RTF (`b/i/u/s`, `f_18/f_13`, `c_*`, `lst_1/lst_2`).
pub fn parse_html_to_rich_paste(raw_html: &str) -> Option<ParsedRichPaste> {
    let mut frag = raw_html;
    if let Some(s) = frag.find("<!--StartFragment-->") {
        let after = &frag[s + "<!--StartFragment-->".len()..];
        frag = if let Some(e) = after.find("<!--EndFragment-->") {
            &after[..e]
        } else {
            after
        };
    }

    let mut out_text = String::new();
    let mut spans: Vec<RichSpan> = Vec::new();
    let mut line_lists: std::collections::BTreeMap<usize, u8> = std::collections::BTreeMap::new();
    let mut style_stack: Vec<(String, RichTextStyle)> =
        vec![(String::new(), RichTextStyle::default())];
    let mut list_stack: Vec<(u8, usize)> = Vec::new();
    let mut skip_depth: usize = 0;
    let mut pre_depth: usize = 0;

    let push_newline = |text: &mut String| {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
    };

    let bytes = frag.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            // Bỏ qua HTML comment `<!-- ... -->`.
            if frag[i..].starts_with("<!--") {
                if let Some(end) = frag[i + 4..].find("-->") {
                    i += 4 + end + 3;
                    continue;
                } else {
                    break;
                }
            }
            let Some(rel_gt) = frag[i..].find('>') else {
                break;
            };
            let tag_inner = frag[i + 1..i + rel_gt].trim();
            i += rel_gt + 1;
            if tag_inner.is_empty() || tag_inner.starts_with('!') || tag_inner.starts_with('?') {
                continue;
            }

            let is_close = tag_inner.starts_with('/');
            let is_self_close = tag_inner.ends_with('/');
            let body = tag_inner
                .trim_start_matches('/')
                .trim_end_matches('/')
                .trim();
            let (raw_name, attrs) = match body.find(|c: char| c.is_ascii_whitespace()) {
                Some(sp) => (&body[..sp], body[sp..].trim()),
                None => (body, ""),
            };
            let tag = raw_name.to_ascii_lowercase();

            if matches!(
                tag.as_str(),
                "head" | "style" | "script" | "title" | "noscript" | "svg"
            ) {
                if is_close {
                    skip_depth = skip_depth.saturating_sub(1);
                } else if !is_self_close {
                    skip_depth += 1;
                }
                continue;
            }
            if skip_depth > 0 || matches!(tag.as_str(), "meta" | "link" | "base") {
                continue;
            }

            if tag == "br" {
                out_text.push('\n');
                continue;
            }

            let is_block = matches!(
                tag.as_str(),
                "p" | "div"
                    | "h1"
                    | "h2"
                    | "h3"
                    | "h4"
                    | "h5"
                    | "h6"
                    | "blockquote"
                    | "pre"
                    | "tr"
                    | "section"
                    | "article"
                    | "header"
                    | "footer"
            );

            if is_close {
                if tag == "pre" {
                    pre_depth = pre_depth.saturating_sub(1);
                }
                if matches!(tag.as_str(), "ul" | "ol") {
                    list_stack.pop();
                    push_newline(&mut out_text);
                } else if tag == "li" || is_block {
                    push_newline(&mut out_text);
                }
                // Đóng thẻ khớp gần nhất trong style_stack.
                if let Some(pos) = style_stack.iter().rposition(|(t, _)| t == &tag) {
                    if pos > 0 {
                        style_stack.truncate(pos);
                    }
                }
                continue;
            }

            if tag == "pre" {
                pre_depth += 1;
            }
            if tag == "ul" {
                push_newline(&mut out_text);
                list_stack.push((1, 0));
            } else if tag == "ol" {
                push_newline(&mut out_text);
                list_stack.push((2, 0));
            } else if tag == "li" {
                push_newline(&mut out_text);
                let line_idx = out_text.bytes().filter(|&b| b == b'\n').count();
                let (mode, prefix) = if let Some(top) = list_stack.last_mut() {
                    top.1 += 1;
                    if top.0 == 2 {
                        (2u8, format!("{}. ", top.1))
                    } else {
                        (1u8, "• ".to_string())
                    }
                } else {
                    (1u8, "• ".to_string())
                };
                // Depth = số cấp list đang lồng (list_stack.len()-1) → ind_N khi gửi.
                let list_depth =
                    list_stack.len().saturating_sub(1).min(FMT_LIST_MAX_DEPTH as usize) as u8;
                line_lists.insert(line_idx, pack_line_list(mode, list_depth));
                out_text.push_str(&prefix);
            } else if is_block && !out_text.is_empty() && !out_text.ends_with('\n') {
                out_text.push('\n');
            } else if tag == "td" || tag == "th" {
                if !out_text.is_empty()
                    && !out_text.ends_with('\n')
                    && !out_text.ends_with('\t')
                    && !out_text.ends_with(' ')
                {
                    out_text.push_str("  ");
                }
            }

            let mut next_style = style_stack
                .last()
                .map(|(_, s)| s.clone())
                .unwrap_or_default();
            match tag.as_str() {
                "b" | "strong" => next_style.bold = true,
                "i" | "em" | "cite" => next_style.italic = true,
                "u" | "ins" => next_style.underline = true,
                "s" | "del" | "strike" => next_style.strike = true,
                "h1" | "h2" | "h3" => {
                    next_style.bold = true;
                    next_style.font_size = Some(18);
                }
                "h4" | "h5" | "h6" => {
                    next_style.bold = true;
                }
                "small" | "sub" | "sup" => {
                    next_style.font_size = Some(13);
                }
                "font" => {
                    if let Some(col) = extract_html_attr(attrs, "color") {
                        if let Some(mapped) = map_css_color_to_zalo(&col) {
                            next_style.color = Some(mapped);
                        }
                    }
                }
                _ => {}
            }
            if let Some(css) = extract_html_attr(attrs, "style") {
                apply_inline_css_to_style(&css, &mut next_style);
            }
            if !is_self_close && !matches!(tag.as_str(), "img" | "hr" | "input" | "col") {
                style_stack.push((tag, next_style));
            }
        } else {
            let next_lt = frag[i..].find('<').map(|d| i + d).unwrap_or(bytes.len());
            let raw_chunk = &frag[i..next_lt];
            i = next_lt;
            if skip_depth > 0 {
                continue;
            }
            let decoded = decode_html_entities(raw_chunk);
            let normalized = if pre_depth > 0 {
                decoded.replace("\r\n", "\n").replace('\r', "\n")
            } else {
                let mut buf = String::with_capacity(decoded.len());
                let mut prev_ws = out_text.is_empty()
                    || out_text.ends_with('\n')
                    || out_text.ends_with(' ');
                for ch in decoded.chars() {
                    if ch.is_whitespace() {
                        if !prev_ws {
                            buf.push(' ');
                            prev_ws = true;
                        }
                    } else {
                        buf.push(ch);
                        prev_ws = false;
                    }
                }
                buf
            };
            if normalized.is_empty() {
                continue;
            }
            let start = out_text.len();
            out_text.push_str(&normalized);
            let end = out_text.len();
            let cur_style = style_stack
                .last()
                .map(|(_, s)| s.clone())
                .unwrap_or_default();
            if !cur_style.is_empty() && start < end {
                if let Some(last) = spans.last_mut() {
                    if last.end == start && last.style == cur_style {
                        last.end = end;
                    } else {
                        spans.push(RichSpan {
                            start,
                            end,
                            style: cur_style,
                        });
                    }
                } else {
                    spans.push(RichSpan {
                        start,
                        end,
                        style: cur_style,
                    });
                }
            }
        }
    }

    // Cắt khoảng trắng/xuống dòng thừa ở cuối cùng và kẹp lại span tương ứng.
    let trimmed_len = out_text.trim_end_matches(['\n', ' ', '\t']).len();
    out_text.truncate(trimmed_len);
    if out_text.is_empty() {
        return None;
    }
    let mut fmt_tmp = ComposerFmt {
        spans,
        line_lists,
        ..Default::default()
    };
    fmt_tmp.normalize_spans(out_text.len());
    let total_lines = out_text.split('\n').count();
    fmt_tmp.line_lists.retain(|&l, _| l < total_lines);

    if fmt_tmp.spans.is_empty() && fmt_tmp.line_lists.is_empty() {
        return None;
    }
    Some(ParsedRichPaste {
        text: out_text,
        spans: fmt_tmp.spans,
        line_lists: fmt_tmp.line_lists,
    })
}

/// Fallback nhận diện định dạng Markdown phổ biến (`# Tiêu đề`, `**đậm**`, `*nghiêng*`,
/// `~~gạch~~`, `- mục`, `1. mục`) khi dán text thuần vào chế độ Rich Text (`Aa`).
pub fn parse_markdown_to_rich_paste(raw: &str) -> Option<ParsedRichPaste> {
    let clean = raw.replace("\r\n", "\n").replace('\r', "\n");
    if clean.trim().is_empty() {
        return None;
    }
    let mut out_text = String::with_capacity(clean.len());
    let mut spans: Vec<RichSpan> = Vec::new();
    let mut line_lists: std::collections::BTreeMap<usize, u8> = std::collections::BTreeMap::new();
    let mut num_counter = 0usize;

    for (line_idx, raw_line) in clean.split('\n').enumerate() {
        if line_idx > 0 {
            out_text.push('\n');
        }
        let trimmed_start = raw_line.trim_start();
        let mut line_base_style = RichTextStyle::default();
        let body = if let Some(rest) = trimmed_start
            .strip_prefix("### ")
            .or_else(|| trimmed_start.strip_prefix("## "))
            .or_else(|| trimmed_start.strip_prefix("# "))
        {
            num_counter = 0;
            line_base_style.bold = true;
            line_base_style.font_size = Some(18);
            rest
        } else if let Some(rest) = trimmed_start
            .strip_prefix("- ")
            .or_else(|| trimmed_start.strip_prefix("* "))
            .or_else(|| trimmed_start.strip_prefix("• "))
        {
            num_counter = 0;
            line_lists.insert(line_idx, pack_line_list(1, 0));
            out_text.push_str("• ");
            rest
        } else {
            let b = trimmed_start.as_bytes();
            let mut d = 0usize;
            while d < b.len() && b[d].is_ascii_digit() {
                d += 1;
            }
            if d > 0 && d + 1 < b.len() && b[d] == b'.' && b[d + 1] == b' ' {
                num_counter += 1;
                line_lists.insert(line_idx, pack_line_list(2, 0));
                out_text.push_str(&format!("{num_counter}. "));
                &trimmed_start[d + 2..]
            } else {
                num_counter = 0;
                raw_line
            }
        };

        // Parse inline `**bold**`, `__bold__`, `~~strike~~`, `*italic*` trên 1 dòng.
        let mut i = 0usize;
        let bytes = body.as_bytes();
        while i < bytes.len() {
            let rest = &body[i..];
            let matched = if rest.starts_with("**") {
                rest[2..].find("**").filter(|&e| e > 0).map(|e| (2, e, 1u8))
            } else if rest.starts_with("__") {
                rest[2..].find("__").filter(|&e| e > 0).map(|e| (2, e, 1u8))
            } else if rest.starts_with("~~") {
                rest[2..].find("~~").filter(|&e| e > 0).map(|e| (2, e, 2u8))
            } else if rest.starts_with('*') && !rest.starts_with("* ") {
                let prev_ok = i == 0 || !body[..i].chars().last().is_some_and(char::is_alphanumeric);
                if prev_ok {
                    rest[1..]
                        .find('*')
                        .filter(|&e| e > 0 && !rest[1..1 + e].starts_with(' '))
                        .map(|e| (1, e, 3u8))
                } else {
                    None
                }
            } else {
                None
            };
            if let Some((delim_len, inner_len, kind)) = matched {
                let inner = &rest[delim_len..delim_len + inner_len];
                let start = out_text.len();
                out_text.push_str(inner);
                let end = out_text.len();
                let mut st = line_base_style.clone();
                match kind {
                    1 => st.bold = true,
                    2 => st.strike = true,
                    3 => st.italic = true,
                    _ => {}
                }
                if !st.is_empty() && start < end {
                    spans.push(RichSpan {
                        start,
                        end,
                        style: st,
                    });
                }
                i += delim_len * 2 + inner_len;
            } else {
                let ch = rest.chars().next().unwrap();
                let start = out_text.len();
                out_text.push(ch);
                let end = out_text.len();
                if !line_base_style.is_empty() {
                    if let Some(last) = spans.last_mut() {
                        if last.end == start && last.style == line_base_style {
                            last.end = end;
                        } else {
                            spans.push(RichSpan {
                                start,
                                end,
                                style: line_base_style.clone(),
                            });
                        }
                    } else {
                        spans.push(RichSpan {
                            start,
                            end,
                            style: line_base_style.clone(),
                        });
                    }
                }
                i += ch.len_utf8();
            }
        }
    }

    let mut fmt_tmp = ComposerFmt {
        spans,
        line_lists,
        ..Default::default()
    };
    fmt_tmp.normalize_spans(out_text.len());
    let total_lines = out_text.split('\n').count();
    fmt_tmp.line_lists.retain(|&l, _| l < total_lines);

    if fmt_tmp.spans.is_empty() && fmt_tmp.line_lists.is_empty() {
        return None;
    }
    Some(ParsedRichPaste {
        text: out_text,
        spans: fmt_tmp.spans,
        line_lists: fmt_tmp.line_lists,
    })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ComposerFmt {
    /// Kiểu đang bật cho ký tự MỚI gõ tiếp tại con trỏ (khi không bôi đen vùng chọn).
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    /// `None` = mặc định (14px), `Some(13)` = Chữ nhỏ (`f_13`), `Some(18)` = Chữ lớn (`f_18`).
    pub font_size: Option<u8>,
    /// Mã hex không dấu `#` (vd `"db342e"`, `"f27806"`, `"f7b503"`, `"15a85f"`).
    pub color: Option<String>,
    /// Danh sách cho dòng hiện tại: `None`, `Some(1)` = dấu chấm (`lst_1`), `Some(2)` = đánh số (`lst_2`).
    pub list_mode: Option<u8>,
    /// Các vùng định dạng độc lập trên văn bản (tăng dần, không chồng chéo, đã hợp nhất liền kề).
    pub spans: Vec<RichSpan>,
    /// Danh sách độc lập từng dòng (`line_idx` 0-based -> `1` = `lst_1` bullet, `2` = `lst_2` numbered).
    pub line_lists: std::collections::BTreeMap<usize, u8>,
}

pub(crate) fn clamp_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Mốc bullet hiển thị theo từng cấp thụt lề (khác icon mỗi level Aa).
const LIST_BULLETS: [&str; 5] = ["• ", "◦ ", "▪ ", "▫ ", "– "];

fn bullet_marker(depth: u8) -> &'static str {
    LIST_BULLETS[(depth as usize).min(LIST_BULLETS.len() - 1)]
}

/// Nhãn chữ cái kiểu bijective base-26: 1→a, 26→z, 27→aa (upper → A, Z, AA).
fn alpha_label(mut n: usize, upper: bool) -> String {
    if n == 0 {
        n = 1;
    }
    let mut chars: Vec<char> = Vec::new();
    while n > 0 {
        n -= 1;
        let mut c = (b'a' + (n % 26) as u8) as char;
        if upper {
            c = c.to_ascii_uppercase();
        }
        chars.push(c);
        n /= 26;
    }
    chars.iter().rev().collect()
}

fn parse_alpha_label(s: &str) -> Option<usize> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    let mut n = 0usize;
    for b in s.bytes() {
        let d = (b.to_ascii_lowercase() - b'a') as usize + 1;
        n = n.checked_mul(26)?.checked_add(d)?;
    }
    Some(n)
}

fn roman_label(mut n: usize, upper: bool) -> String {
    if n == 0 || n > 3999 {
        return n.to_string();
    }
    const VALS: [(usize, &str); 13] = [
        (1000, "m"),
        (900, "cm"),
        (500, "d"),
        (400, "cd"),
        (100, "c"),
        (90, "xc"),
        (50, "l"),
        (40, "xl"),
        (10, "x"),
        (9, "ix"),
        (5, "v"),
        (4, "iv"),
        (1, "i"),
    ];
    let mut out = String::new();
    for (v, s) in VALS {
        while n >= v {
            out.push_str(s);
            n -= v;
        }
    }
    if upper {
        out.to_ascii_uppercase()
    } else {
        out
    }
}

fn parse_roman_label(s: &str) -> Option<usize> {
    let lower = s.to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    let mut total = 0usize;
    let mut prev = 0usize;
    for ch in lower.chars().rev() {
        let v = match ch {
            'i' => 1,
            'v' => 5,
            'x' => 10,
            'l' => 50,
            'c' => 100,
            'd' => 500,
            'm' => 1000,
            _ => return None,
        };
        if v < prev {
            total = total.checked_sub(v)?;
        } else {
            total = total.checked_add(v)?;
            prev = v;
        }
    }
    (total > 0).then_some(total)
}

/// Nhãn số thứ tự theo cấp: 0 = 1,2,3; 1 = a,b,c; 2 = i,ii,iii; 3 = A,B,C; 4 = I,II,III.
fn numbered_label(depth: u8, n: usize) -> String {
    match depth {
        0 => n.max(1).to_string(),
        1 => alpha_label(n, false),
        2 => roman_label(n, false),
        3 => alpha_label(n, true),
        4 => roman_label(n, true),
        _ => n.max(1).to_string(),
    }
}

/// Marker trực quan đầy đủ cho một dòng list (`"• "`, `"a. "`, `"ii. "`…).
fn list_marker_text(mode: u8, depth: u8, n: usize) -> String {
    if mode == 2 {
        format!("{}. ", numbered_label(depth, n))
    } else {
        bullet_marker(depth).to_string()
    }
}

/// Bỏ phần rót marker đầu dòng (`"a. nội dung"` → label `"a"`).
fn line_numbered_label(line: &str) -> Option<&str> {
    let trimmed = line.trim_start_matches([' ', '\t']);
    let n = trimmed.bytes().take_while(|b| b.is_ascii_alphanumeric()).count();
    if n == 0
        || trimmed.as_bytes().get(n) != Some(&b'.')
        || trimmed.as_bytes().get(n + 1) != Some(&b' ')
    {
        return None;
    }
    Some(&trimmed[..n])
}

/// Đọc số thứ tự của marker numbered trên dòng theo đúng kiểu của `depth`.
fn parse_numbered_marker_at(line: &str, depth: u8) -> Option<usize> {
    let label = line_numbered_label(line)?;
    match depth {
        0 => label.parse().ok(),
        1 | 3 => parse_alpha_label(label),
        2 | 4 => parse_roman_label(label),
        _ => label.parse().ok(),
    }
}

/// Độ dài marker trực quan (`"• "`, `"◦ "`, `"10. "`, `"ii. "`…) ở đầu dòng đã trim ws.
fn visual_list_marker_len(trimmed: &str) -> usize {
    for b in LIST_BULLETS {
        if trimmed.starts_with(b) {
            return b.len();
        }
    }
    let n = trimmed.bytes().take_while(|b| b.is_ascii_alphanumeric()).count();
    if n > 0
        && trimmed.as_bytes().get(n) == Some(&b'.')
        && trimmed.as_bytes().get(n + 1) == Some(&b' ')
    {
        return n + 2;
    }
    0
}

/// Gỡ whitespace + tiền tố danh sách trực quan (`"• "`, `"◦ "`, `"a. "`, `"ii. "`…) ở đầu dòng.
/// Dòng có indent trực quan (`"  • "`) cũng được strip sạch ws — compile_for_send
/// loại khỏi wire text (indent wire encode bằng token `ind_N`).
fn strip_visual_list_prefix(line: &str) -> &str {
    let ws_len = line.len() - line.trim_start_matches([' ', '\t']).len();
    let trimmed = &line[ws_len..];
    let marker_len = visual_list_marker_len(trimmed);
    &line[ws_len + marker_len..]
}

impl ComposerFmt {
    pub fn typing_style(&self) -> RichTextStyle {
        RichTextStyle {
            bold: self.bold,
            italic: self.italic,
            underline: self.underline,
            strike: self.strike,
            font_size: self.font_size,
            color: self.color.clone().filter(|c| !c.is_empty()),
        }
    }

    pub fn has_any(&self) -> bool {
        !self.spans.is_empty()
            || !self.line_lists.is_empty()
            || self.bold
            || self.italic
            || self.underline
            || self.strike
            || self.font_size.is_some()
            || self.color.as_deref().is_some_and(|c| !c.is_empty())
            || self.list_mode.is_some()
    }

    /// Có bất kỳ vùng chữ hoặc dòng nào trong `draft` đang mang định dạng hay không.
    pub fn has_rich_content(&self) -> bool {
        !self.spans.is_empty() || !self.line_lists.is_empty()
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Xoá riêng spans + line_lists khi gửi xong hoặc xoá trắng ô soạn tin.
    pub fn clear_content(&mut self) {
        self.spans.clear();
        self.line_lists.clear();
        self.list_mode = None;
    }

    fn normalize_spans(&mut self, text_len: usize) {
        let mut cleaned: Vec<RichSpan> = self
            .spans
            .drain(..)
            .filter_map(|mut sp| {
                sp.start = sp.start.min(text_len);
                sp.end = sp.end.min(text_len);
                if sp.start < sp.end && !sp.style.is_empty() {
                    Some(sp)
                } else {
                    None
                }
            })
            .collect();
        cleaned.sort_by_key(|s| (s.start, s.end));
        let mut merged: Vec<RichSpan> = Vec::with_capacity(cleaned.len());
        for sp in cleaned {
            if let Some(last) = merged.last_mut() {
                if last.end == sp.start && last.style == sp.style {
                    last.end = sp.end;
                    continue;
                }
            }
            merged.push(sp);
        }
        self.spans = merged;
    }

    /// Kiểm tra toàn bộ `[start..end)` có đang thoả mãn một predicate định dạng không.
    fn range_fully_matches(
        &self,
        start: usize,
        end: usize,
        pred: impl Fn(&RichTextStyle) -> bool,
    ) -> bool {
        if start >= end {
            return false;
        }
        let mut covered = start;
        for sp in &self.spans {
            if sp.end <= covered {
                continue;
            }
            if sp.start > covered {
                return false;
            }
            if !pred(&sp.style) {
                return false;
            }
            covered = sp.end.min(end);
            if covered >= end {
                return true;
            }
        }
        covered >= end
    }

    /// Áp thao tác định dạng:
    /// - Nếu đang bôi đen (`start < end`): CHỈ áp lên `[start..end)`, giữ nguyên phần chữ còn lại.
    /// - Nếu không bôi đen (`start == end`): chỉ bật/tắt kiểu cho các ký tự SẮP gõ tiếp.
    pub fn apply_op_to_range(&mut self, text: &str, range: std::ops::Range<usize>, op: FmtOp) {
        let start = clamp_char_boundary(text, range.start.min(range.end));
        let end = clamp_char_boundary(text, range.start.max(range.end));

        if start == end {
            match op {
                FmtOp::ToggleBold => self.bold = !self.bold,
                FmtOp::ToggleItalic => self.italic = !self.italic,
                FmtOp::ToggleUnderline => self.underline = !self.underline,
                FmtOp::ToggleStrike => self.strike = !self.strike,
                FmtOp::ToggleFontSize(sz) => {
                    self.font_size = if self.font_size == Some(sz) {
                        None
                    } else {
                        Some(sz)
                    };
                }
                FmtOp::SetColor(c) => {
                    self.color = c.filter(|s| !s.is_empty());
                }
            }
            return;
        }

        // Xác định giá trị đích (toggle dựa trên trạng thái bao phủ toàn bộ vùng chọn).
        enum ResolvedOp {
            Bold(bool),
            Italic(bool),
            Underline(bool),
            Strike(bool),
            FontSize(Option<u8>),
            Color(Option<String>),
        }
        let resolved = match op {
            FmtOp::ToggleBold => {
                let on = !self.range_fully_matches(start, end, |s| s.bold);
                self.bold = on;
                ResolvedOp::Bold(on)
            }
            FmtOp::ToggleItalic => {
                let on = !self.range_fully_matches(start, end, |s| s.italic);
                self.italic = on;
                ResolvedOp::Italic(on)
            }
            FmtOp::ToggleUnderline => {
                let on = !self.range_fully_matches(start, end, |s| s.underline);
                self.underline = on;
                ResolvedOp::Underline(on)
            }
            FmtOp::ToggleStrike => {
                let on = !self.range_fully_matches(start, end, |s| s.strike);
                self.strike = on;
                ResolvedOp::Strike(on)
            }
            FmtOp::ToggleFontSize(sz) => {
                let next = if self.range_fully_matches(start, end, |s| s.font_size == Some(sz)) {
                    None
                } else {
                    Some(sz)
                };
                self.font_size = next;
                ResolvedOp::FontSize(next)
            }
            FmtOp::SetColor(c) => {
                let next = c.filter(|s| !s.is_empty());
                self.color = next.clone();
                ResolvedOp::Color(next)
            }
        };

        let apply_resolved = |st: &mut RichTextStyle| match &resolved {
            ResolvedOp::Bold(v) => st.bold = *v,
            ResolvedOp::Italic(v) => st.italic = *v,
            ResolvedOp::Underline(v) => st.underline = *v,
            ResolvedOp::Strike(v) => st.strike = *v,
            ResolvedOp::FontSize(v) => st.font_size = *v,
            ResolvedOp::Color(v) => st.color = v.clone(),
        };

        // Chia tách các span hiện hữu tại ranh giới [start, end) và điền kín các khoảng trống bên trong.
        let old_spans = std::mem::take(&mut self.spans);
        let mut out: Vec<RichSpan> = Vec::with_capacity(old_spans.len() + 3);
        let mut cursor = start;

        for sp in old_spans {
            if sp.end <= start {
                out.push(sp);
                continue;
            }
            if sp.start >= end {
                if cursor < end {
                    let mut st = RichTextStyle::default();
                    apply_resolved(&mut st);
                    if !st.is_empty() {
                        out.push(RichSpan {
                            start: cursor,
                            end,
                            style: st,
                        });
                    }
                    cursor = end;
                }
                out.push(sp);
                continue;
            }
            // Phần bên trái ngoài vùng chọn
            if sp.start < start {
                out.push(RichSpan {
                    start: sp.start,
                    end: start,
                    style: sp.style.clone(),
                });
            }
            let ov_start = sp.start.max(start);
            let ov_end = sp.end.min(end);
            // Khoảng chưa định dạng trước `ov_start` bên trong vùng chọn
            if cursor < ov_start {
                let mut st = RichTextStyle::default();
                apply_resolved(&mut st);
                if !st.is_empty() {
                    out.push(RichSpan {
                        start: cursor,
                        end: ov_start,
                        style: st,
                    });
                }
            }
            // Phần chồng lấn bên trong vùng chọn
            if ov_start < ov_end {
                let mut st = sp.style.clone();
                apply_resolved(&mut st);
                if !st.is_empty() {
                    out.push(RichSpan {
                        start: ov_start,
                        end: ov_end,
                        style: st,
                    });
                }
                cursor = ov_end;
            }
            // Phần bên phải ngoài vùng chọn
            if sp.end > end {
                out.push(RichSpan {
                    start: end,
                    end: sp.end,
                    style: sp.style,
                });
            }
        }
        if cursor < end {
            let mut st = RichTextStyle::default();
            apply_resolved(&mut st);
            if !st.is_empty() {
                out.push(RichSpan {
                    start: cursor,
                    end,
                    style: st,
                });
            }
        }

        self.spans = out;
        self.normalize_spans(text.len());
    }

    fn lines_for_range(text: &str, range: std::ops::Range<usize>) -> (usize, usize) {
        let start = clamp_char_boundary(text, range.start.min(range.end));
        let end = clamp_char_boundary(text, range.start.max(range.end));
        let start_line = text[..start].bytes().filter(|&b| b == b'\n').count();
        let end_eff = if end > start && text.as_bytes().get(end - 1) == Some(&b'\n') {
            end - 1
        } else {
            end
        };
        let end_line = text[..end_eff].bytes().filter(|&b| b == b'\n').count();
        (start_line, end_line)
    }

    /// Bật/tắt danh sách (`1` = bullet `lst_1`, `2` = numbered `lst_2`) CHỈ trên các dòng thuộc `range`.
    pub fn toggle_line_list(&mut self, text: &str, range: std::ops::Range<usize>, mode: u8) {
        let (l0, l1) = Self::lines_for_range(text, range);
        let all_on = (l0..=l1)
            .all(|l| self.line_lists.get(&l).map(|&v| unpack_line_list(v).0) == Some(mode));
        if all_on {
            for l in l0..=l1 {
                self.line_lists.remove(&l);
            }
            self.list_mode = None;
        } else {
            for l in l0..=l1 {
                // Giữ depth thụt lề hiện có (Tab) nếu dòng đã trong list.
                let depth = self.line_lists.get(&l).map(|&v| unpack_line_list(v).1).unwrap_or(0);
                self.line_lists.insert(l, pack_line_list(mode, depth));
            }
            self.list_mode = Some(mode);
        }
    }

    /// Xoá định dạng: nếu đang bôi đen thì chỉ xoá trên vùng chọn + các dòng tương ứng;
    /// nếu không bôi đen thì xoá toàn bộ định dạng.
    pub fn clear_range_or_all(&mut self, text: &str, range: std::ops::Range<usize>) {
        let start = clamp_char_boundary(text, range.start.min(range.end));
        let end = clamp_char_boundary(text, range.start.max(range.end));
        if start == end {
            self.clear();
            return;
        }
        let old_spans = std::mem::take(&mut self.spans);
        let mut out = Vec::with_capacity(old_spans.len());
        for sp in old_spans {
            if sp.end <= start || sp.start >= end {
                out.push(sp);
            } else {
                if sp.start < start {
                    out.push(RichSpan {
                        start: sp.start,
                        end: start,
                        style: sp.style.clone(),
                    });
                }
                if sp.end > end {
                    out.push(RichSpan {
                        start: end,
                        end: sp.end,
                        style: sp.style,
                    });
                }
            }
        }
        self.spans = out;
        self.normalize_spans(text.len());
        let (l0, l1) = Self::lines_for_range(text, start..end);
        for l in l0..=l1 {
            self.line_lists.remove(&l);
        }
        self.bold = false;
        self.italic = false;
        self.underline = false;
        self.strike = false;
        self.font_size = None;
        self.color = None;
        self.list_mode = None;
    }

    /// Cập nhật toàn bộ `spans` & `line_lists` khi văn bản thay đổi từ `old_text` sang `new_text`:
    /// - Dời offset của các span hiện có chính xác theo diff UTF-8 char-boundary.
    /// - Áp `typing_style()` CHỈ lên đoạn chữ vừa gõ mới.
    pub fn sync_text_edit(&mut self, old_text: &str, new_text: &str) {
        if old_text == new_text {
            return;
        }
        if new_text.is_empty() {
            self.clear_content();
            return;
        }

        // Tìm tiền tố chung theo ranh giới ký tự UTF-8.
        let mut prefix = 0usize;
        for (a, b) in old_text.chars().zip(new_text.chars()) {
            if a == b {
                prefix += a.len_utf8();
            } else {
                break;
            }
        }
        // Tìm hậu tố chung không chồng lấn với tiền tố.
        let old_rem = &old_text[prefix..];
        let new_rem = &new_text[prefix..];
        let mut suffix = 0usize;
        for (a, b) in old_rem.chars().rev().zip(new_rem.chars().rev()) {
            if a == b {
                suffix += a.len_utf8();
            } else {
                break;
            }
        }

        let old_start = prefix;
        let old_end = old_text.len() - suffix;
        let new_start = prefix;
        let new_end = new_text.len() - suffix;
        let delta = (new_end as isize) - (old_end as isize);

        // 1. Dời/cắt các span hiện có.
        let old_spans = std::mem::take(&mut self.spans);
        let mut next_spans: Vec<RichSpan> = Vec::with_capacity(old_spans.len() + 1);
        for sp in old_spans {
            if sp.end <= old_start {
                next_spans.push(sp);
            } else if sp.start >= old_end {
                let ns = (sp.start as isize + delta).max(0) as usize;
                let ne = (sp.end as isize + delta).max(ns as isize) as usize;
                if ns < ne {
                    next_spans.push(RichSpan {
                        start: ns,
                        end: ne,
                        style: sp.style,
                    });
                }
            } else {
                if sp.start < old_start {
                    next_spans.push(RichSpan {
                        start: sp.start,
                        end: old_start,
                        style: sp.style.clone(),
                    });
                }
                if sp.end > old_end {
                    let ne = (sp.end as isize + delta).max(new_end as isize) as usize;
                    if new_end < ne {
                        next_spans.push(RichSpan {
                            start: new_end,
                            end: ne,
                            style: sp.style,
                        });
                    }
                }
            }
        }

        // 2. Áp kiểu đang gõ CHỈ cho đoạn văn bản mới chèn.
        if new_end > new_start {
            let tstyle = self.typing_style();
            if !tstyle.is_empty() {
                next_spans.push(RichSpan {
                    start: new_start,
                    end: new_end,
                    style: tstyle,
                });
            }
        }
        self.spans = next_spans;
        self.normalize_spans(new_text.len());

        // 3. Dời chỉ số dòng trong `line_lists` khi thêm/xoá ký tự xuống dòng `\n`.
        let start_line = old_text[..old_start].bytes().filter(|&b| b == b'\n').count();
        let old_nl = old_text[old_start..old_end]
            .bytes()
            .filter(|&b| b == b'\n')
            .count();
        let new_nl = new_text[new_start..new_end]
            .bytes()
            .filter(|&b| b == b'\n')
            .count();
        if old_nl != new_nl {
            let line_delta = (new_nl as isize) - (old_nl as isize);
            let old_lists = std::mem::take(&mut self.line_lists);
            let mut next_lists = std::collections::BTreeMap::new();
            let start_mode = old_lists.get(&start_line).copied();
            for (l, mode) in old_lists {
                if l <= start_line {
                    next_lists.insert(l, mode);
                } else if l > start_line + old_nl {
                    let nl = (l as isize + line_delta).max(0) as usize;
                    next_lists.insert(nl, mode);
                }
            }
            // Nhấn Enter trong một dòng danh sách → dòng mới kế tiếp kế thừa danh sách đó.
            if old_nl == 0 && new_nl > 0 {
                if let Some(m) = start_mode {
                    for k in 1..=new_nl {
                        next_lists.insert(start_line + k, m);
                    }
                }
            }
            self.line_lists = next_lists;
        }
        // Dọn các chỉ số dòng vượt quá tổng số dòng hiện có.
        let total_lines = new_text.split('\n').count();
        self.line_lists.retain(|&l, _| l < total_lines);
    }

    /// Chèn đoạn nội dung đã tách định dạng (`ParsedRichPaste`) vào vị trí vùng chọn/con trỏ `range`
    /// trong `old_text`, giữ nguyên định dạng xung quanh và ghép chuẩn `spans` + `line_lists`.
    /// Trả `(new_text, new_cursor_byte_offset)`.
    pub fn insert_rich_paste(
        &mut self,
        old_text: &str,
        range: std::ops::Range<usize>,
        paste: &ParsedRichPaste,
    ) -> (String, usize) {
        let old_start = clamp_char_boundary(old_text, range.start.min(range.end));
        let old_end = clamp_char_boundary(old_text, range.start.max(range.end));
        let mut new_text =
            String::with_capacity(old_text.len() - (old_end - old_start) + paste.text.len());
        new_text.push_str(&old_text[..old_start]);
        new_text.push_str(&paste.text);
        new_text.push_str(&old_text[old_end..]);

        let new_start = old_start;
        let new_end = old_start + paste.text.len();
        let delta = (new_end as isize) - (old_end as isize);

        // 1. Dời/cắt các span hiện có xung quanh vùng thay thế.
        let old_spans = std::mem::take(&mut self.spans);
        let mut next_spans: Vec<RichSpan> = Vec::with_capacity(old_spans.len() + paste.spans.len());
        for sp in old_spans {
            if sp.end <= old_start {
                next_spans.push(sp);
            } else if sp.start >= old_end {
                let ns = (sp.start as isize + delta).max(0) as usize;
                let ne = (sp.end as isize + delta).max(ns as isize) as usize;
                if ns < ne {
                    next_spans.push(RichSpan {
                        start: ns,
                        end: ne,
                        style: sp.style,
                    });
                }
            } else {
                if sp.start < old_start {
                    next_spans.push(RichSpan {
                        start: sp.start,
                        end: old_start,
                        style: sp.style.clone(),
                    });
                }
                if sp.end > old_end {
                    let ne = (sp.end as isize + delta).max(new_end as isize) as usize;
                    if new_end < ne {
                        next_spans.push(RichSpan {
                            start: new_end,
                            end: ne,
                            style: sp.style,
                        });
                    }
                }
            }
        }
        // 2. Ghép toàn bộ span của đoạn vừa dán vào đúng offset `new_start`.
        for sp in &paste.spans {
            let s = new_start + sp.start;
            let e = (new_start + sp.end).min(new_end);
            if s < e && !sp.style.is_empty() {
                next_spans.push(RichSpan {
                    start: s,
                    end: e,
                    style: sp.style.clone(),
                });
            }
        }
        self.spans = next_spans;
        self.normalize_spans(new_text.len());

        // 3. Dời `line_lists` hiện có và chèn danh sách từ nội dung vừa dán.
        let start_line = old_text[..old_start].bytes().filter(|&b| b == b'\n').count();
        let old_nl = old_text[old_start..old_end]
            .bytes()
            .filter(|&b| b == b'\n')
            .count();
        let new_nl = paste.text.bytes().filter(|&b| b == b'\n').count();
        let line_delta = (new_nl as isize) - (old_nl as isize);
        let old_lists = std::mem::take(&mut self.line_lists);
        let mut next_lists = std::collections::BTreeMap::new();
        for (l, mode) in old_lists {
            if l < start_line {
                next_lists.insert(l, mode);
            } else if l > start_line + old_nl {
                let nl = (l as isize + line_delta).max(0) as usize;
                next_lists.insert(nl, mode);
            } else if l == start_line && !paste.line_lists.contains_key(&0) {
                next_lists.insert(l, mode);
            }
        }
        for (&rel_l, &mode) in &paste.line_lists {
            next_lists.insert(start_line + rel_l, mode);
        }
        let total_lines = new_text.split('\n').count();
        next_lists.retain(|&l, _| l < total_lines);
        self.line_lists = next_lists;
        (new_text, new_end)
    }

    /// Trả về trạng thái định dạng hiển thị trên thanh công cụ tại vùng chọn / con trỏ hiện tại.
    pub fn active_style_for_range(
        &self,
        text: &str,
        range: std::ops::Range<usize>,
    ) -> (RichTextStyle, Option<u8>) {
        let start = clamp_char_boundary(text, range.start.min(range.end));
        let end = clamp_char_boundary(text, range.start.max(range.end));
        let (l0, l1) = Self::lines_for_range(text, start..end);
        // `line_lists` lưu packed `(mode, depth)`; toolbar chỉ so sánh mode thô
        // (`Some(1)`/`Some(2)`) nên phải unpack trước khi trả (#0108).
        let packed_list = if l0 == l1 {
            self.line_lists.get(&l0).copied()
        } else {
            let first = self.line_lists.get(&l0).copied();
            if first.is_some() && (l0..=l1).all(|l| self.line_lists.get(&l).copied() == first) {
                first
            } else {
                None
            }
        };
        let list_mode = packed_list.map(|v| unpack_line_list(v).0);

        if start == end {
            return (self.typing_style(), list_mode);
        }

        let bold = self.range_fully_matches(start, end, |s| s.bold);
        let italic = self.range_fully_matches(start, end, |s| s.italic);
        let underline = self.range_fully_matches(start, end, |s| s.underline);
        let strike = self.range_fully_matches(start, end, |s| s.strike);
        let first_style = self
            .spans
            .iter()
            .find(|sp| sp.start <= start && sp.end > start)
            .map(|sp| &sp.style);
        let font_size = first_style
            .and_then(|s| s.font_size)
            .filter(|&sz| self.range_fully_matches(start, end, |s| s.font_size == Some(sz)));
        let color = first_style
            .and_then(|s| s.color.clone())
            .filter(|c| self.range_fully_matches(start, end, |s| s.color.as_deref() == Some(c.as_str())));

        (
            RichTextStyle {
                bold,
                italic,
                underline,
                strike,
                font_size,
                color,
            },
            list_mode,
        )
    }

    /// Tách một đoạn dòng `[line_start..line_end)` thành các phân đoạn liên tiếp kèm `RichTextStyle`
    /// để render xem trước trực tiếp (WYSIWYG) trong composer.
    pub fn line_segments<'a>(
        &self,
        text: &'a str,
        line_start: usize,
        line_end: usize,
    ) -> Vec<(&'a str, RichTextStyle)> {
        if line_start >= line_end || line_end > text.len() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut cursor = line_start;
        for sp in &self.spans {
            if sp.end <= line_start {
                continue;
            }
            if sp.start >= line_end {
                break;
            }
            let s = sp.start.max(line_start);
            let e = sp.end.min(line_end);
            if cursor < s {
                let cs = clamp_char_boundary(text, cursor);
                let ce = clamp_char_boundary(text, s);
                if cs < ce {
                    out.push((&text[cs..ce], RichTextStyle::default()));
                }
            }
            if s < e {
                let cs = clamp_char_boundary(text, s);
                let ce = clamp_char_boundary(text, e);
                if cs < ce {
                    out.push((&text[cs..ce], sp.style.clone()));
                }
                cursor = e;
            }
        }
        if cursor < line_end {
            let cs = clamp_char_boundary(text, cursor);
            let ce = clamp_char_boundary(text, line_end);
            if cs < ce {
                out.push((&text[cs..ce], RichTextStyle::default()));
            }
        }
        out
    }

    /// Bật/tắt danh sách trực tiếp trên chuỗi văn bản (`• ` cho `lst_1`, `1. ` cho `lst_2`)
    /// CHỈ ở các dòng thuộc `range`, đồng thời cập nhật `spans` và `line_lists`.
    /// Trả về `(new_text, new_selection)` để cập nhật ngay vào `EditorState`.
    pub fn toggle_line_list_in_text(
        &mut self,
        text: &str,
        range: std::ops::Range<usize>,
        mode: u8,
    ) -> (String, std::ops::Range<usize>) {
        let (l0, l1) = Self::lines_for_range(text, range.clone());
        let all_on = (l0..=l1)
            .all(|l| self.line_lists.get(&l).map(|&v| unpack_line_list(v).0) == Some(mode));

        let lines: Vec<&str> = text.split('\n').collect();
        let mut out = String::with_capacity(text.len() + 16);
        // Bộ đếm numbered theo từng cấp (0..=FMT_LIST_MAX_DEPTH): 1, a, i, A, I.
        let mut num_counters = [0usize; (FMT_LIST_MAX_DEPTH as usize) + 1];
        let mut new_sel_start = range.start;
        let mut new_sel_end = range.end;
        let mut old_off = 0usize;

        for (i, line) in lines.iter().enumerate() {
            if i > 0 {
                out.push('\n');
                old_off += 1;
            }
            let line_start = old_off;
            let previous = self.line_lists.get(&i).map(|&v| unpack_line_list(v));
            let in_range = i >= l0 && i <= l1;

            // (mode, depth) đích của dòng; `None` = dòng thường không marker.
            // Dòng ngoài range giữ nguyên văn bản — không strip/rebuild marker
            // (trước đây đọc packed như mode làm mất marker dòng depth > 0).
            let target: Option<(u8, u8)> = if !in_range {
                previous
            } else if all_on {
                self.line_lists.remove(&i);
                None
            } else {
                // Giữ depth thụt lề hiện có (Tab) nếu dòng đã trong list.
                let depth = previous.map(|(_, d)| d).unwrap_or(0);
                self.line_lists.insert(i, pack_line_list(mode, depth));
                Some((mode, depth))
            };

            // Cập nhật bộ đếm numbered theo cấp cho cả dòng ngoài range (đọc lại
            // marker hiện có) để đổi kiểu list không reset số giữa chừng.
            if !in_range {
                match target {
                    Some((2, d)) => {
                        let d = (d as usize).min(num_counters.len() - 1);
                        let v = parse_numbered_marker_at(line, d as u8).unwrap_or(0);
                        num_counters[d] = v;
                        for c in &mut num_counters[d + 1..] {
                            *c = 0;
                        }
                    }
                    Some((_, d)) => {
                        let d = (d as usize).min(num_counters.len() - 1);
                        for c in &mut num_counters[d..] {
                            *c = 0;
                        }
                    }
                    None => num_counters = [0; (FMT_LIST_MAX_DEPTH as usize) + 1],
                }
                out.push_str(line);
                old_off += line.len();
                continue;
            }

            let mut marker = String::new();
            match target {
                Some((2, d)) => {
                    let d = (d as usize).min(num_counters.len() - 1);
                    num_counters[d] = num_counters[d].saturating_add(1);
                    for c in &mut num_counters[d + 1..] {
                        *c = 0;
                    }
                    marker = format!("{}. ", numbered_label(d as u8, num_counters[d]));
                }
                Some((1, d)) => {
                    let d = (d as usize).min(num_counters.len() - 1);
                    for c in &mut num_counters[d..] {
                        *c = 0;
                    }
                    marker = bullet_marker(d as u8).to_string();
                }
                _ => num_counters = [0; (FMT_LIST_MAX_DEPTH as usize) + 1],
            }

            // Tắt list vẫn phải strip marker cũ (`previous`): nếu chỉ dựa vào
            // `target` thì "• " còn nguyên trong draft và bị gửi literal lên wire.
            let stripped = if previous.is_some() || target.is_some() {
                strip_visual_list_prefix(line)
            } else {
                line
            };
            let stripped_bytes = line.len() - stripped.len();
            let target_depth = target.map(|(_, d)| d).unwrap_or(0);

            // Tiền tố trực quan gồm indent (2 space/level) + marker; wire sẽ
            // encode thành `ind_{depth+1}` trong `to_zalo_styles_json`.
            let new_prefix = format!("{}{}", "  ".repeat(target_depth as usize), marker);

            let delta = (new_prefix.len() as isize) - (stripped_bytes as isize);
            if line_start <= range.start {
                new_sel_start = (new_sel_start as isize + delta).max(0) as usize;
            }
            if line_start <= range.end {
                new_sel_end = (new_sel_end as isize + delta).max(0) as usize;
            }

            out.push_str(&new_prefix);
            out.push_str(stripped);
            old_off += line.len();
        }

        self.list_mode = if all_on { None } else { Some(mode) };
        self.sync_text_edit(text, &out);
        let clamped_s = clamp_char_boundary(&out, new_sel_start);
        let clamped_e = clamp_char_boundary(&out, new_sel_end.max(clamped_s));
        (out, clamped_s..clamped_e)
    }

    /// Sau khi Textarea đã chèn `'\n'` tại `caret`, nối tiếp bullet/numbered cùng cấp
    /// cho dòng mới (numbered lấy số kế tiếp của dòng trước), hoặc kết thúc list nếu
    /// dòng vừa xuống chỉ là marker rỗng (`"• "` / `"N. "`).
    /// Trả `Some((new_text, new_caret))` nếu có thay đổi.
    pub fn continue_list_after_newline(
        &mut self,
        text: &str,
        caret: usize,
    ) -> Option<(String, usize)> {
        let caret = clamp_char_boundary(text, caret);
        let current_start = text[..caret].rfind('\n')? + 1;
        let prev_end = current_start - 1;
        let prev_start = text[..prev_end].rfind('\n').map(|i| i + 1).unwrap_or(0);
        let prev_idx = text[..prev_start].bytes().filter(|&b| b == b'\n').count();
        let current_idx = prev_idx + 1;
        let prev_line = &text[prev_start..prev_end];
        let packed = self.line_lists.get(&prev_idx).copied()?;
        let (mode, depth) = unpack_line_list(packed);

        // Enter ngay đầu dòng list: nội dung + marker cũ đã trôi sang dòng hiện tại,
        // chỉ cần giữ state list cho dòng đó, không chèn marker mới.
        let current_end = text[caret..].find('\n').map(|i| caret + i).unwrap_or(text.len());
        let current_line = &text[caret..current_end];
        if !current_line.is_empty() && strip_visual_list_prefix(current_line) != current_line {
            self.line_lists.insert(current_idx, packed);
            return None;
        }

        let prev_body = strip_visual_list_prefix(prev_line);
        if prev_body.trim().is_empty() {
            // Dòng list rỗng → thoát list: bỏ marker/indent dòng trước; nếu dòng mới
            // vừa tạo cũng rỗng thì gộp luôn xuống dòng (giống Word/Zalo).
            let removed = prev_line.len() - prev_body.len();
            let new_line_empty = caret >= current_end;
            let mut out = String::with_capacity(text.len());
            out.push_str(&text[..prev_start]);
            out.push_str(prev_body);
            let new_caret = if new_line_empty {
                out.push_str(&text[caret..]);
                prev_start + prev_body.len()
            } else {
                out.push_str(&text[prev_end..]);
                caret.saturating_sub(removed)
            };
            self.line_lists.remove(&prev_idx);
            self.line_lists.remove(&current_idx);
            self.sync_text_edit(text, &out);
            if self.line_lists.is_empty() {
                self.list_mode = None;
            }
            return Some((out, new_caret));
        }

        let indent = "  ".repeat(depth as usize);
        let marker = match mode {
            1 => bullet_marker(depth).to_string(),
            2 => {
                let next = parse_numbered_marker_at(prev_line, depth)
                    .map(|n| n + 1)
                    .unwrap_or(1);
                format!("{}. ", numbered_label(depth, next))
            }
            _ => return None,
        };
        let prefix = format!("{indent}{marker}");
        let mut out = String::with_capacity(text.len() + prefix.len());
        out.push_str(&text[..caret]);
        out.push_str(&prefix);
        out.push_str(&text[caret..]);
        self.line_lists.insert(current_idx, packed);
        self.sync_text_edit(text, &out);
        Some((out, caret + prefix.len()))
    }

    /// Tab / Shift+Tab trên dòng list: tăng/giảm depth thụt lề (0..=`FMT_LIST_MAX_DEPTH`).
    /// Chỉ áp dụng khi dòng tại `range` đang là bullet/numbered; trả `None` nếu dòng
    /// không thuộc list (caller propagate hành vi cũ). Visual: indent = 2 space/level
    /// trước marker; wire encode bằng `ind_{depth+1}` qua `to_zalo_styles_json`.
    pub fn adjust_line_list_depth_in_text(
        &mut self,
        text: &str,
        range: std::ops::Range<usize>,
        delta: i8,
    ) -> Option<(String, std::ops::Range<usize>)> {
        let line_idx = text[..clamp_char_boundary(text, range.start.min(range.end))]
            .bytes()
            .filter(|&b| b == b'\n')
            .count();
        let (_, cur_depth) = self
            .line_lists
            .get(&line_idx)
            .map(|&v| unpack_line_list(v))?;
        let mode = self
            .line_lists
            .get(&line_idx)
            .map(|&v| unpack_line_list(v).0)
            .unwrap_or(1);
        let new_depth = (cur_depth as i8 + delta).clamp(0, FMT_LIST_MAX_DEPTH as i8) as u8;
        if new_depth == cur_depth {
            return Some((text.to_string(), range.clone()));
        }
        self.line_lists
            .insert(line_idx, pack_line_list(mode, new_depth));

        let lines: Vec<&str> = text.split('\n').collect();
        let mut out = String::with_capacity(text.len() + 8);
        let mut new_sel_start = range.start;
        let mut new_sel_end = range.end;
        let mut old_off = 0usize;
        let max_levels = (FMT_LIST_MAX_DEPTH as usize) + 1;
        // Đánh lại số numbered toàn bộ sau khi đổi depth: cấp con tự bắt đầu lại
        // từ a/i theo cấp cha (1,2 → Tab dòng 2 thành "a." của 2) và các mục
        // anh em phía sau dồn số đúng.
        let mut counters = [0usize; 5];
        for (i, line) in lines.iter().enumerate() {
            if i > 0 {
                out.push('\n');
                old_off += 1;
            }
            let line_start = old_off;
            let state = self.line_lists.get(&i).map(|&v| unpack_line_list(v));
            let mut rebuilt: Option<String> = None;
            match state {
                Some((2, d)) => {
                    if line.trim().is_empty() {
                        // Dòng trống còn sót state list: không tự chèn marker, coi như ngắt list.
                        counters = [0; 5];
                    } else {
                        let d = (d as usize).min(max_levels - 1);
                        counters[d] = counters[d].saturating_add(1);
                        for c in &mut counters[d + 1..] {
                            *c = 0;
                        }
                        let body = strip_visual_list_prefix(line);
                        rebuilt = Some(format!(
                            "{}{}{}",
                            "  ".repeat(d),
                            list_marker_text(2, d as u8, counters[d]),
                            body
                        ));
                    }
                }
                Some((1, d)) => {
                    let d = (d as usize).min(max_levels - 1);
                    for c in &mut counters[d..] {
                        *c = 0;
                    }
                    if i == line_idx {
                        let body = strip_visual_list_prefix(line);
                        rebuilt = Some(format!(
                            "{}{}{}",
                            "  ".repeat(d),
                            bullet_marker(d as u8),
                            body
                        ));
                    }
                }
                _ => counters = [0; 5],
            }
            let next = rebuilt.unwrap_or_else(|| (*line).to_string());
            if next != *line {
                let delta_bytes = next.len() as isize - line.len() as isize;
                if line_start <= range.start {
                    new_sel_start = (new_sel_start as isize + delta_bytes).max(0) as usize;
                }
                if line_start <= range.end {
                    new_sel_end = (new_sel_end as isize + delta_bytes).max(0) as usize;
                }
                out.push_str(&next);
            } else {
                out.push_str(line);
            }
            old_off += line.len();
        }

        self.sync_text_edit(text, &out);
        let clamped_s = clamp_char_boundary(&out, new_sel_start);
        let clamped_e = clamp_char_boundary(&out, new_sel_end.max(clamped_s));
        Some((out, clamped_s..clamped_e))
    }

    /// Biên dịch chuỗi nhập liệu có thể chứa tiền tố danh sách trực quan (`• ` / `1. `)
    /// thành `(clean_text, styles_json)` chuẩn Zalo RTF (`lst_1` / `lst_2` + per-span styles).
    pub fn compile_for_send(&self, raw: &str) -> (String, Option<Value>) {
        if self.line_lists.is_empty() {
            return (raw.to_string(), self.to_zalo_styles_json(raw));
        }
        // Gỡ tiền tố trực quan `• ` / `N. ` ở những dòng đang đánh dấu trong `line_lists`
        // và dời chính xác byte offset cho từng `RichSpan`.
        let mut clean = String::with_capacity(raw.len());
        let mut removals: Vec<(usize, usize)> = Vec::new();
        let mut old_off = 0usize;
        for (i, line) in raw.split('\n').enumerate() {
            if i > 0 {
                clean.push('\n');
                old_off += 1;
            }
            if self.line_lists.contains_key(&i) {
                // Strip cả ws indent trực quan lẫn marker — wire indent encode bằng `ind_N`.
                let stripped = strip_visual_list_prefix(line);
                let rem_len = line.len() - stripped.len();
                if rem_len > 0 {
                    removals.push((old_off, old_off + rem_len));
                }
                clean.push_str(stripped);
            } else {
                clean.push_str(line);
            }
            old_off += line.len();
        }

        let map_pos = |pos: usize| -> usize {
            let mut shift = 0usize;
            for &(rs, re) in &removals {
                if pos >= re {
                    shift += re - rs;
                } else if pos > rs {
                    shift += pos - rs;
                }
            }
            pos.saturating_sub(shift)
        };

        let mut adjusted = self.clone();
        adjusted.spans = self
            .spans
            .iter()
            .filter_map(|sp| {
                let ns = map_pos(sp.start);
                let ne = map_pos(sp.end);
                if ns < ne {
                    Some(RichSpan {
                        start: ns,
                        end: ne,
                        style: sp.style.clone(),
                    })
                } else {
                    None
                }
            })
            .collect();
        adjusted.normalize_spans(clean.len());
        let styles = adjusted.to_zalo_styles_json(&clean);
        (clean, styles)
    }

    /// Sinh mảng Zalo `styles[]` chuẩn UTF-16 theo từng vùng chọn (`spans`) và từng dòng (`line_lists`).
    pub fn to_zalo_styles_json(&self, text: &str) -> Option<Value> {
        if text.is_empty() {
            return None;
        }
        let mut styles = Vec::new();

        for sp in &self.spans {
            let s = clamp_char_boundary(text, sp.start);
            let e = clamp_char_boundary(text, sp.end);
            if s >= e {
                continue;
            }
            let tok = sp.style.to_zalo_token_string();
            if tok.is_empty() {
                continue;
            }
            let u16_start = text[..s].encode_utf16().count();
            let u16_len = text[s..e].encode_utf16().count();
            if u16_len > 0 {
                styles.push(serde_json::json!({
                    "start": u16_start,
                    "len": u16_len,
                    "st": tok,
                }));
            }
        }

        if !self.line_lists.is_empty() {
            let mut off = 0usize;
            for (line_idx, line) in text.split('\n').enumerate() {
                let l16 = line.encode_utf16().count();
                if l16 > 0 {
                    if let Some(&lm) = self.line_lists.get(&line_idx) {
                        let (list_mode, depth) = unpack_line_list(lm);
                        // Tương thích Zalo: `lst_N` + `ind_{depth+1}` (mỗi cấp 16px,
                        // ind_1..ind_5) — parser nhận tin của chính Zalux hiểu sẵn (rtf.rs).
                        let st = if depth > 0 {
                            format!("lst_{list_mode},ind_{}", depth + 1)
                        } else {
                            format!("lst_{list_mode}")
                        };
                        styles.push(serde_json::json!({
                            "start": off,
                            "len": l16,
                            "st": st,
                        }));
                    }
                }
                off += l16 + 1;
            }
        }

        if styles.is_empty() {
            None
        } else {
            Some(Value::Array(styles))
        }
    }
}

#[cfg(test)]
mod composer_fmt_tests {
    use super::*;

    #[test]
    fn per_selection_colors_and_styles_do_not_overwrite_other_words() {
        let mut fmt = ComposerFmt::default();
        let text = "Xin chào Việt Nam";
        // Bôi đen "Xin" (0..3) -> màu đỏ
        fmt.apply_op_to_range(text, 0..3, FmtOp::SetColor(Some("db342e".into())));
        // Bôi đen "Việt" -> in đậm + màu xanh
        let v_start = text.find("Việt").unwrap();
        let v_end = v_start + "Việt".len();
        fmt.apply_op_to_range(text, v_start..v_end, FmtOp::ToggleBold);
        fmt.apply_op_to_range(text, v_start..v_end, FmtOp::SetColor(Some("15a85f".into())));

        let val = fmt.to_zalo_styles_json(text).expect("styles json");
        let arr = val.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["start"], 0);
        assert_eq!(arr[0]["len"], 3);
        assert_eq!(arr[0]["st"], "c_db342e");
        // "Xin chào " có 9 UTF-16 code units, "Việt" có 4 UTF-16 code units
        assert_eq!(arr[1]["start"], 9);
        assert_eq!(arr[1]["len"], 4);
        assert_eq!(arr[1]["st"], "b,c_15a85f");
    }

    #[test]
    fn typing_style_only_applies_to_newly_typed_text_and_per_line_lists_are_independent() {
        let mut fmt = ComposerFmt::default();
        // Gõ "Dòng 1" không định dạng
        fmt.sync_text_edit("", "Dòng 1");
        assert!(fmt.to_zalo_styles_json("Dòng 1").is_none());

        // Bật in đậm khi KHÔNG bôi đen -> không được đổi màu/đậm "Dòng 1"
        fmt.apply_op_to_range("Dòng 1", 7..7, FmtOp::ToggleBold);
        assert!(fmt.to_zalo_styles_json("Dòng 1").is_none());

        // Gõ tiếp "\nDòng 2" -> chỉ "\nDòng 2" mới in đậm
        fmt.sync_text_edit("Dòng 1", "Dòng 1\nDòng 2");
        let d2_start = "Dòng 1\n".len();
        // Dòng 1 bullet (`lst_1`), Dòng 2 đánh số (`lst_2`)
        fmt.toggle_line_list("Dòng 1\nDòng 2", 0..0, 1);
        fmt.toggle_line_list("Dòng 1\nDòng 2", d2_start..d2_start, 2);

        let val = fmt.to_zalo_styles_json("Dòng 1\nDòng 2").unwrap();
        let arr = val.as_array().unwrap();
        assert!(arr.iter().any(|s| s["start"] == 0 && s["len"] == 6 && s["st"] == "lst_1"));
        assert!(arr.iter().any(|s| s["start"] == 7 && s["len"] == 6 && s["st"] == "lst_2"));
        assert!(arr.iter().any(|s| s["start"] == 6 && s["len"] == 7 && s["st"] == "b"));
    }

    /// #0107: tắt list phải strip marker trực quan (`• `/`N. `) khỏi draft,
    /// nếu không chữ gửi lên wire sẽ dính literal "• ".
    #[test]
    fn toggle_list_roundtrip_restores_clean_text() {
        let mut fmt = ComposerFmt::default();
        let text = "Mục A\nMục B";
        let (on, sel) = fmt.toggle_line_list_in_text(text, 0..0, 1);
        assert_eq!(on, "• Mục A\nMục B");
        assert_eq!(sel, 4..4);
        let (off, _) = fmt.toggle_line_list_in_text(&on, 0..0, 1);
        assert_eq!(off, text);
        assert!(fmt.line_lists.is_empty());
        // compile_for_send không còn marker lẫn indent trực quan để gửi literal.
        assert_eq!(fmt.compile_for_send(&off).0, text);
    }

    /// #0107: đổi bullet → numbered giữ nguyên depth thụt lề, dòng ngoài range
    /// (kể cả depth > 0) không bị mất marker.
    #[test]
    fn switching_list_type_keeps_depth_and_out_of_range_markers() {
        let mut fmt = ComposerFmt::default();
        let text = "Mục A\nMục B";
        let (on, _) = fmt.toggle_line_list_in_text(text, 0..text.len(), 1);
        assert_eq!(on, "• Mục A\n• Mục B");
        // Tab dòng 0 → depth 1 (2 space trực quan).
        let (indented, _) = fmt.adjust_line_list_depth_in_text(&on, 0..0, 1).expect("dòng list");
        assert_eq!(indented, "  ◦ Mục A\n• Mục B");
        // Đổi dòng 0 sang numbered: giữ 1 cấp thụt lề (dạng chữ a.), dòng 1 ngoài range giữ "• ".
        let (numbered, _) = fmt.toggle_line_list_in_text(&indented, 0..0, 2);
        assert_eq!(numbered, "  a. Mục A\n• Mục B");
        assert_eq!(fmt.line_lists.get(&0).copied(), Some(pack_line_list(2, 1)));
        assert_eq!(fmt.line_lists.get(&1).copied(), Some(pack_line_list(1, 0)));
        // Tắt list dòng 0: strip cả indent + marker; dòng 1 vẫn nguyên vẹn.
        let (off, _) = fmt.toggle_line_list_in_text(&numbered, 0..0, 2);
        assert_eq!(off, "Mục A\n• Mục B");
        assert_eq!(fmt.line_lists.get(&1).copied(), Some(pack_line_list(1, 0)));
    }

    /// #0107: numbered list đánh số liên tục trên nhiều dòng được bôi đen.
    #[test]
    fn numbered_list_numbers_consecutive_lines() {
        let mut fmt = ComposerFmt::default();
        let (on, _) = fmt.toggle_line_list_in_text("A\nB\nC", 0..5, 2);
        assert_eq!(on, "1. A\n2. B\n3. C");
        let (off, _) = fmt.toggle_line_list_in_text(&on, 0..on.len(), 2);
        assert_eq!(off, "A\nB\nC");
    }

    /// #0108: toolbar phải nhận mode list đã unpack cho dòng có depth > 0.
    #[test]
    fn active_style_reports_unpacked_list_mode_for_indented_lines() {
        let mut fmt = ComposerFmt::default();
        let (on, _) = fmt.toggle_line_list_in_text("Mục A", 0..0, 1);
        let (indented, _) = fmt.adjust_line_list_depth_in_text(&on, 0..0, 2).expect("dòng list");
        assert_eq!(indented, "    ▪ Mục A");
        let (_, active) = fmt.active_style_for_range(&indented, 6..6);
        assert_eq!(active, Some(1));
    }

    /// Shift+Enter/Enter trên dòng bullet: dòng mới nối bullet cùng cấp.
    #[test]
    fn continue_bullet_list_on_newline_keeps_same_depth() {
        let mut fmt = ComposerFmt::default();
        fmt.line_lists.insert(0, pack_line_list(1, 2));
        let (out, caret) = fmt
            .continue_list_after_newline("    • Mục A\n", 16)
            .expect("bullet continuation");
        assert_eq!(out, "    • Mục A\n    ▪ ");
        assert_eq!(caret, 24);
        assert_eq!(fmt.line_lists.get(&1).copied(), Some(pack_line_list(1, 2)));
    }

    /// Numbered list tăng số theo dòng trước cùng cấp.
    #[test]
    fn continue_numbered_list_increments_same_level() {
        let mut fmt = ComposerFmt::default();
        fmt.line_lists.insert(0, pack_line_list(2, 0));
        let (out, caret) = fmt
            .continue_list_after_newline("1. Mục A\n", 11)
            .expect("numbered continuation");
        assert_eq!(out, "1. Mục A\n2. ");
        assert_eq!(caret, 14);
        assert_eq!(fmt.line_lists.get(&1).copied(), Some(pack_line_list(2, 0)));
    }

    /// Enter trên dòng list rỗng: bỏ marker + gộp dòng, thoát list.
    #[test]
    fn empty_list_item_ends_list_and_removes_marker() {
        let mut fmt = ComposerFmt::default();
        fmt.line_lists.insert(0, pack_line_list(1, 0));
        fmt.line_lists.insert(1, pack_line_list(1, 0));
        let (out, caret) = fmt
            .continue_list_after_newline("• Mục A\n• \n", 17)
            .expect("end list");
        assert_eq!(out, "• Mục A\n");
        assert_eq!(caret, 12);
        assert_eq!(fmt.line_lists.len(), 1);
        assert!(fmt.line_lists.contains_key(&0));
    }

    /// Marker bullet/đánh số đổi theo cấp: 1 → a → i → A → I và bullet icon khác nhau.
    #[test]
    fn list_markers_vary_by_depth() {
        assert_eq!(bullet_marker(0), "• ");
        assert_eq!(bullet_marker(1), "◦ ");
        assert_eq!(bullet_marker(2), "▪ ");
        assert_eq!(bullet_marker(3), "▫ ");
        assert_eq!(bullet_marker(4), "– ");
        assert_eq!(numbered_label(0, 3), "3");
        assert_eq!(numbered_label(1, 2), "b");
        assert_eq!(numbered_label(2, 4), "iv");
        assert_eq!(numbered_label(3, 27), "AA");
        assert_eq!(numbered_label(4, 9), "IX");
        assert_eq!(parse_numbered_marker_at("  12. abc", 0), Some(12));
        assert_eq!(parse_numbered_marker_at("  b. abc", 1), Some(2));
        assert_eq!(parse_numbered_marker_at("  iv. abc", 2), Some(4));
        assert_eq!(parse_numbered_marker_at("  AA. abc", 3), Some(27));
        assert_eq!(parse_numbered_marker_at("  IX. abc", 4), Some(9));
    }

    /// Nối numbered ở cấp con dùng chữ cái / số La Mã.
    #[test]
    fn continue_nested_numbered_uses_level_style() {
        let mut fmt = ComposerFmt::default();
        fmt.line_lists.insert(0, pack_line_list(2, 1));
        let (out, _) = fmt
            .continue_list_after_newline("  a. Mục A\n", 13)
            .expect("alpha continuation");
        assert_eq!(out, "  a. Mục A\n  b. ");

        let mut fmt = ComposerFmt::default();
        fmt.line_lists.insert(0, pack_line_list(2, 2));
        let (out, _) = fmt
            .continue_list_after_newline("    ii. Mục A\n", 16)
            .expect("roman continuation");
        assert_eq!(out, "    ii. Mục A\n    iii. ");
    }

    /// Tab dòng numbered "2. B" thành cấp con của "1. A" → bắt đầu lại từ "a." của 2;
    /// Shift+Tab quay lại → "2. B".
    #[test]
    fn tab_numbered_child_starts_from_a_and_outdent_restores_number() {
        let mut fmt = ComposerFmt::default();
        fmt.line_lists.insert(0, pack_line_list(2, 0));
        fmt.line_lists.insert(1, pack_line_list(2, 0));
        let text = "1. A\n2. B";
        let (out, _) = fmt.adjust_line_list_depth_in_text(text, 5..5, 1).expect("lên cấp");
        assert_eq!(out, "1. A\n  a. B");
        assert_eq!(fmt.line_lists.get(&1).copied(), Some(pack_line_list(2, 1)));
        let (back, _) = fmt.adjust_line_list_depth_in_text(&out, 5..5, -1).expect("xuống cấp");
        assert_eq!(back, "1. A\n2. B");
    }

    /// Tab dòng giữa danh sách: cấp cha bên dưới được dồn số lại (3. → 2.).
    #[test]
    fn tab_numbered_item_renumbers_following_siblings() {
        let mut fmt = ComposerFmt::default();
        for i in 0..3 {
            fmt.line_lists.insert(i, pack_line_list(2, 0));
        }
        let text = "1. A\n2. B\n3. C";
        let (out, _) = fmt.adjust_line_list_depth_in_text(text, 5..5, 1).expect("lên cấp");
        assert_eq!(out, "1. A\n  a. B\n2. C");
    }

    /// Level 0 và level 1 đếm độc lập: 1, a, 2 (không reset cấp cha khi có cấp con).
    #[test]
    fn nested_numbered_levels_count_independently() {
        let mut fmt = ComposerFmt::default();
        fmt.line_lists.insert(0, pack_line_list(2, 0));
        fmt.line_lists.insert(1, pack_line_list(2, 1));
        let text = "1. x\n  a. y\nz";
        let (out, _) = fmt.toggle_line_list_in_text(text, 0..text.len(), 2);
        assert_eq!(out, "1. x\n  a. y\n2. z");
    }

    /// compile_for_send phải strip mọi marker đa cấp (◦, a., ii.) và giữ đúng ind_N.
    #[test]
    fn compile_for_send_strips_nested_markers() {
        let mut fmt = ComposerFmt::default();
        fmt.line_lists.insert(0, pack_line_list(1, 1));
        fmt.line_lists.insert(1, pack_line_list(2, 1));
        fmt.line_lists.insert(2, pack_line_list(2, 2));
        let raw = "  ◦ A\n  a. B\n    ii. C";
        let (clean, styles) = fmt.compile_for_send(raw);
        assert_eq!(clean, "A\nB\nC");
        let json = styles.expect("styles json").to_string();
        assert!(json.contains("lst_1,ind_2"), "{json}");
        assert!(json.contains("lst_2,ind_2"), "{json}");
        assert!(json.contains("lst_2,ind_3"), "{json}");
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SyncProgress {
    pub running: bool,
    pub done: bool,
    pub phase: String,
    pub status: String,
    pub status_code: i64,
    pub conversations: u64,
    pub round_done: u64,
    pub round_total: u64,
    pub messages: u64,
    pub percent: u8,
    pub error: Option<String>,
}

impl SyncProgress {
    pub fn from_value(v: &Value) -> Self {
        Self {
            running: v.get("running").and_then(|x| x.as_bool()).unwrap_or(false),
            done: v.get("done").and_then(|x| x.as_bool()).unwrap_or(false),
            phase: v
                .get("phase")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            status: v
                .get("status")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            status_code: v.get("status_code").and_then(|x| x.as_i64()).unwrap_or(0),
            conversations: v.get("conversations").and_then(|x| x.as_u64()).unwrap_or(0),
            round_done: v.get("round_done").and_then(|x| x.as_u64()).unwrap_or(0),
            round_total: v.get("round_total").and_then(|x| x.as_u64()).unwrap_or(0),
            messages: v.get("messages").and_then(|x| x.as_u64()).unwrap_or(0),
            percent: v
                .get("percent")
                .and_then(|x| x.as_u64())
                .unwrap_or(0)
                .min(100) as u8,
            error: v
                .get("error")
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SideMediaKind {
    Photo,
    Video,
    File,
    Link,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SideCtxTarget {
    Poll {
        poll: api::PollInfo,
        ts: i64,
    },
    Reminder {
        id: String,
        title: String,
        ts: i64,
        creator: String,
    },
    Pinned {
        id: String,
        msg_id: String,
        cli_id: String,
        ts: i64,
        sender: String,
        title: String,
    },
    /// Menu chuột phải giản lược dùng chung cho Ảnh / Video / Tệp / Link ở Info Panel & Lightbox.
    MediaItem {
        kind: SideMediaKind,
        url: String,
        thumb: String,
        title: String,
        local_path: String,
        thread_id: String,
        msg_id: String,
        cli_id: String,
        ts: i64,
        from_lightbox: bool,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct SideCtxMenu {
    pub target: SideCtxTarget,
    pub x: f64,
    pub y: f64,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct MsgPreviewModalState {
    pub title: String,
    pub sender: String,
    pub body: String,
    pub url: String,
    pub ts: i64,
    pub hint: String,
    pub restore_item: Option<api::HiddenMsgItem>,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct ReminderDetailState {
    pub id: String,
    pub title: String,
    pub creator: String,
    pub created_ts: i64,
    pub due_text: String,
    pub due_ts: i64,
    pub repeat_label: String,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct CallUi {
    pub call_id: u64,
    pub peer_uid: String,
    pub name: String,
    pub avatar: String,
    pub state: String,
    pub video: bool,
    pub cam_on: bool,
    pub sharing_screen: bool,
    pub peer_cam_on: bool,
    pub peer_muted: bool,
    pub muted: bool,
    pub speaker_off: bool,
    pub minimized: bool,
    pub maximized: bool,
    pub error: String,
    pub started_ms: i64,
    pub has_remote_video: bool,
    pub video_w: u32,
    pub video_h: u32,
    pub is_portrait: bool,
    pub portrait_streak: u8,
    pub has_local_video: bool,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct GroupMemberUi {
    pub id: String,
    pub name: String,
    pub avatar: String,
    pub muted: bool,
    pub video: bool,
    pub call_state: i64,
    pub me: bool,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct GroupUi {
    pub call_id: String,
    pub conv_id: String,
    pub host_id: String,
    pub name: String,
    pub avatar: String,
    pub state: String,
    pub video: bool,
    pub muted: bool,
    pub speaker_off: bool,
    pub cam_on: bool,
    pub sharing_screen: bool,
    pub started_ms: i64,
    pub error: String,
    pub members: Vec<GroupMemberUi>,
    pub speaking: Vec<u32>,
    pub has_media: bool,
    pub count: i64,
    pub minimized: bool,
    pub maximized: bool,
}

impl GroupUi {
    pub fn incoming(&self) -> bool {
        self.state == "incoming"
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct IncomingPopupState {
    pub call_id: String,
    pub peer_uid: String,
    pub name: String,
    pub avatar: String,
    pub video: bool,
    pub is_group: bool,
    pub quick_replies: Vec<String>,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub enum ActiveCallSnapshot {
    #[default]
    None,
    OneToOne(CallUi),
    Group(GroupUi),
}

impl ActiveCallSnapshot {
    pub fn is_active(&self) -> bool {
        match self {
            Self::None => false,
            Self::OneToOne(c) => c.state != "incoming" && c.state != "incoming-ended",
            Self::Group(g) => g.state != "incoming" && g.state != "incoming-ended",
        }
    }

    pub fn is_ended(&self) -> bool {
        match self {
            Self::None => true,
            Self::OneToOne(c) => c.state == "ended" || c.state == "incoming-ended",
            Self::Group(g) => g.state == "ended" || g.state == "incoming-ended",
        }
    }
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct MsgDetailState {
    pub idx: usize,
    pub loading: bool,
    pub entries: Vec<api::MsgStatusEntry>,
    pub error: Option<String>,
}

pub fn is_video_media_url(url: &str) -> bool {
    let low = url.trim().to_ascii_lowercase();
    if low.is_empty() {
        return false;
    }
    let path = low.split('?').next().unwrap_or(&low);
    low.contains("video-stal")
        || low.contains(".dlmd.me/")
        || low.contains("zalo-video")
        || path.ends_with(".mp4")
        || path.ends_with(".mov")
        || path.ends_with(".webm")
        || path.ends_with(".mkv")
        || path.ends_with(".m4v")
}

pub fn photo_is_video(kind: &str) -> bool {
    let k = kind.to_ascii_lowercase();
    k.contains("video") || k == "mp4" || k == "mov"
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct LightboxItem {
    pub url: String,
    pub thumb: String,
    pub video: bool,
    pub thread_id: String,
    pub msg_id: String,
    pub cli_id: String,
    pub ts: i64,
}

impl LightboxItem {
    pub fn photo(url: String) -> Self {
        let video = is_video_media_url(&url);
        Self {
            thumb: if video { String::new() } else { url.clone() },
            url,
            video,
            thread_id: String::new(),
            msg_id: String::new(),
            cli_id: String::new(),
            ts: 0,
        }
    }

    pub fn media(url: String, thumb: String, video: bool) -> Self {
        let is_vid = video || is_video_media_url(&url);
        let safe_thumb = if !thumb.is_empty() && !is_video_media_url(&thumb) {
            thumb
        } else if !is_vid {
            url.clone()
        } else {
            String::new()
        };
        Self {
            url,
            thumb: safe_thumb,
            video: is_vid,
            thread_id: String::new(),
            msg_id: String::new(),
            cli_id: String::new(),
            ts: 0,
        }
    }
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct LightboxState {
    pub items: Vec<LightboxItem>,
    pub index: usize,
}

impl LightboxState {
    pub fn current(&self) -> Option<&LightboxItem> {
        self.items.get(self.index)
    }

    pub fn clamp_index(&self, i: usize) -> usize {
        i.min(self.items.len().saturating_sub(1))
    }
}

/// Sự kiện mức ứng dụng phát từ `AppStore` để các cửa sổ/view phản ứng (resize, focus, scroll, mở cửa sổ phụ).
#[derive(Clone, Debug)]
pub enum AppEvent {
    StateChanged,
    ZoomChanged,
    ScrollChatBottom,
    ScrollChatToIndex(usize),
    ScrollSidebarTop,
    LoggedInChanged(bool),
    FocusMainWindow,
    TrayUnavailable,
    QuitApp,
    SyncIncomingCallWindow(Option<IncomingPopupState>),
    SyncActiveCallWindow(ActiveCallSnapshot),
    MediaCacheUpdated(String),
    ComposerInsertText(String),
    ComposerSetDraft(String),
    FocusComposer,
}

#[cfg(test)]
mod rich_paste_tests {
    use super::{parse_html_to_rich_paste, parse_markdown_to_rich_paste, ComposerFmt};

    #[test]
    fn html_paste_preserves_bold_italic_underline_strike_color_heading_and_lists() {
        let html = r#"<!--StartFragment--><h2>Báo cáo</h2><p>Chữ <b>đậm</b>, <i>nghiêng</i>, <u>gạch chân</u>, <s>gạch ngang</s> và <span style="color:#ff1122;font-weight:700">đỏ đậm</span>.</p><ul><li>Mục A</li><li>Mục B</li></ul><ol><li>Bước 1</li><li>Bước 2</li></ol><!--EndFragment-->"#;
        let parsed = parse_html_to_rich_paste(html).expect("phải tách được rich paste từ HTML");
        assert!(parsed.text.contains("Báo cáo\n"));
        assert!(parsed.text.contains("• Mục A\n• Mục B\n1. Bước 1\n2. Bước 2"));
        assert!(parsed
            .spans
            .iter()
            .any(|s| &parsed.text[s.start..s.end] == "Báo cáo" && s.style.bold && s.style.font_size == Some(18)));
        assert!(parsed
            .spans
            .iter()
            .any(|s| &parsed.text[s.start..s.end] == "đậm" && s.style.bold));
        assert!(parsed
            .spans
            .iter()
            .any(|s| &parsed.text[s.start..s.end] == "nghiêng" && s.style.italic));
        assert!(parsed
            .spans
            .iter()
            .any(|s| &parsed.text[s.start..s.end] == "gạch chân" && s.style.underline));
        assert!(parsed
            .spans
            .iter()
            .any(|s| &parsed.text[s.start..s.end] == "gạch ngang" && s.style.strike));
        assert!(parsed
            .spans
            .iter()
            .any(|s| &parsed.text[s.start..s.end] == "đỏ đậm"
                && s.style.bold
                && s.style.color.as_deref() == Some("db342e")));
        assert_eq!(parsed.line_lists.get(&2), Some(&1));
        assert_eq!(parsed.line_lists.get(&3), Some(&1));
        assert_eq!(parsed.line_lists.get(&4), Some(&2));
        assert_eq!(parsed.line_lists.get(&5), Some(&2));

        let mut fmt = ComposerFmt::default();
        let prefix = "Mở đầu: ";
        let (merged, cur) = fmt.insert_rich_paste(prefix, prefix.len()..prefix.len(), &parsed);
        assert!(merged.starts_with("Mở đầu: Báo cáo"));
        assert_eq!(cur, merged.len());
        let json = fmt
            .to_zalo_styles_json(&merged)
            .expect("phải xuất được styles JSON chuẩn Zalo")
            .to_string();
        assert!(json.contains("\"b\"") || json.contains("b,"));
        assert!(json.contains("c_db342e"));
        assert!(json.contains("lst_1"));
        assert!(json.contains("lst_2"));
    }

    #[test]
    fn markdown_paste_fallback_preserves_formatting_and_ignores_plain_text() {
        assert!(parse_markdown_to_rich_paste("Xin chào bình thường").is_none());
        let md = "# Kế hoạch\n- Việc **quan trọng**\n- Kiểm tra *nhanh* và ~~cũ~~";
        let parsed = parse_markdown_to_rich_paste(md).expect("phải parse được Markdown");
        assert!(parsed.text.contains("Kế hoạch\n• Việc quan trọng\n• Kiểm tra nhanh và cũ"));
        assert!(parsed.spans.iter().any(|s| s.style.bold && s.style.font_size == Some(18)));
        assert!(parsed.spans.iter().any(|s| &parsed.text[s.start..s.end] == "quan trọng" && s.style.bold));
        assert!(parsed.spans.iter().any(|s| &parsed.text[s.start..s.end] == "nhanh" && s.style.italic));
        assert!(parsed.spans.iter().any(|s| &parsed.text[s.start..s.end] == "cũ" && s.style.strike));
        assert_eq!(parsed.line_lists.get(&1), Some(&1));
        assert_eq!(parsed.line_lists.get(&2), Some(&1));
    }
}
