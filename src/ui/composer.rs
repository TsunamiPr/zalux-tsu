//! Ô soạn tin nhắn thuần GPUI (`ComposerView`) với hỗ trợ đầy đủ:
//! - `gpui_component::input::Textarea` đa dòng hỗ trợ trực tiếp bộ gõ tiếng Việt Wayland/fcitx5
//!   (không cần JS hack, không ghi đè nội dung khi đang IME composition).
//! - Phím gửi tôn trọng `shell_settings.send_on_enter` (`Enter` gửi / `Shift+Enter` xuống dòng,
//!   hoặc `Ctrl/Cmd+Enter` gửi / `Enter` xuống dòng).
//! - Dán ảnh/tệp trực tiếp từ clipboard (`on_paste` + `Ctrl/Cmd+V` fallback cho Wayland)
//!   và kéo-thả tệp từ trình quản lý tệp (xử lý tập trung tại `RootShell`).
//! - Thanh xem trước trả lời (`reply_to`), thanh đính kèm chờ gửi (`pending_attachments`),
//!   gợi ý `@mention` trong nhóm, gợi ý `:shortcode:` emoji, gợi ý sticker tự động,
//!   chỉ báo đang soạn tin (`typing_until`).
//! - Thanh định dạng văn bản giàu `Aa` (`ComposerFmt`: Đậm, Nghiêng, Gạch chân, Gạch ngang,
//!   Cỡ chữ Thường/18/22, Màu chữ, Danh sách dấu chấm `lst_2` / đánh số `lst_1`,
//!   Ký hiệu nhanh `• ➤ ✔ ✘ ★ ⚡ 📌 → 👉 ✅ ⚠️ 🔥`, Xoá định dạng) đồng bộ chuẩn UTF-16 `styles[]`.
//! - Hàng công cụ hành động: Sticker, Ảnh, Tệp, `Aa`, Emoji, GIF, nút Gửi hoặc Gửi nhanh Like 👍.

use std::time::{Duration, Instant};

use gpui::prelude::*;
use crate::ui::zoom::{logical, px};
use gpui::{
    AnimationExt as _, AnyElement, App, BoxShadow, ClipboardEntry, Context, Entity, Focusable as _,
    FontStyle, FontWeight, HighlightStyle, ImageSource, KeyDownEvent, MouseButton, ObjectFit,
    Render, SharedString, StrikethroughStyle, Subscription, UnderlineStyle, Window, div, img,
    linear_color_stop, linear_gradient, point,
};
use gpui_component::ActiveTheme as _;
use gpui_component::input::{
    Enter, Escape, Indent, IndentInline, InlineToken, InlineTokenContext, InputContent, InputEvent,
    MoveDown, MoveUp, Outdent, OutdentInline, RopeExt as _, TextDecoration, Textarea,
    TextareaState,
};
use gpui_component::tooltip::Tooltip;

use crate::api;
use crate::app::{AppEvent, AppStore, chat_actions, media_actions, spawn_bg};
use crate::emoji_shortcode;
use crate::i18n::{Lang, t};
use crate::ui::common::{
    render_async_img, render_avatar, render_inline_preview_text, request_emoji_for_store,
};
use crate::ui::icons::{IconKind, icon};
use crate::ui::theme::{Palette, hex, hexa, palette};

pub use crate::app::types::{ComposerFmt, FmtOp};

const FMT_COLORS: &[(&str, &str, &str, Option<u32>)] = &[
    ("", "Mặc định", "Default", None),
    ("db342e", "Đỏ", "Red", Some(0xdb342e)),
    ("f27806", "Cam", "Orange", Some(0xf27806)),
    ("f7b503", "Vàng", "Yellow", Some(0xf7b503)),
    ("15a85f", "Xanh lá", "Green", Some(0x15a85f)),
];

const QUICK_SYMBOLS: &[&str] = &[
    "•", "➤", "✔", "✘", "★", "⚡", "◆", "→", "⇒", "✦", "⚠", "❖",
];


/// Trích đoạn `@query` ở cuối `draft` nếu người dùng đang gõ mention trong nhóm.
/// Trả `(byte_index_of_at, query)`.
pub fn trailing_mention_query(draft: &str) -> Option<(usize, &str)> {
    let at = draft.rfind('@')?;
    if at > 0 {
        let prev = draft[..at].chars().last()?;
        if !prev.is_whitespace() {
            return None;
        }
    }
    let q = &draft[at + 1..];
    if q.contains('\n') || q.chars().count() > 32 {
        return None;
    }
    Some((at, q))
}

/// Trích đoạn `:query` ở cuối `draft` khi người dùng đang gõ mã emoji shortcode (vd `:gri`, `:fire`, `:h`).
/// Trả `(byte_index_of_colon, partial_after_colon)`.
pub fn trailing_shortcode_query(draft: &str) -> Option<(usize, &str)> {
    let colon = draft.rfind(':')?;
    if colon > 0 {
        let prev = draft[..colon].chars().last()?;
        if !prev.is_whitespace() {
            return None;
        }
    }
    let after = &draft[colon + 1..];
    if after.is_empty()
        || after.len() > 24
        || after.contains(char::is_whitespace)
        || after.ends_with(':')
    {
        return None;
    }
    // Bỏ qua các mẫu giờ kiểu `:30` hoặc chữ số thuần.
    if after.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some((colon, after))
}

/// Gấp chữ tiếng Việt có dấu về ASCII thường để khớp linh hoạt cả gõ có dấu lẫn không dấu.
fn fold_vi_ascii(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars().flat_map(|c| c.to_lowercase()) {
        let mapped = match ch {
            'à' | 'á' | 'ạ' | 'ả' | 'ã' | 'â' | 'ầ' | 'ấ' | 'ậ' | 'ẩ' | 'ẫ' | 'ă' | 'ằ' | 'ắ'
            | 'ặ' | 'ẳ' | 'ẵ' => 'a',
            'è' | 'é' | 'ẹ' | 'ẻ' | 'ẽ' | 'ê' | 'ề' | 'ế' | 'ệ' | 'ể' | 'ễ' => 'e',
            'ì' | 'í' | 'ị' | 'ỉ' | 'ĩ' => 'i',
            'ò' | 'ó' | 'ọ' | 'ỏ' | 'õ' | 'ô' | 'ồ' | 'ố' | 'ộ' | 'ổ' | 'ỗ' | 'ơ' | 'ờ' | 'ớ'
            | 'ợ' | 'ở' | 'ỡ' => 'o',
            'ù' | 'ú' | 'ụ' | 'ủ' | 'ũ' | 'ư' | 'ừ' | 'ứ' | 'ự' | 'ử' | 'ữ' => 'u',
            'ỳ' | 'ý' | 'ỵ' | 'ỷ' | 'ỹ' => 'y',
            'đ' => 'd',
            other => other,
        };
        out.push(mapped);
    }
    out
}

/// Kiểm tra từ dừng phổ biến tiếng Việt/Anh không nên tự kích hoạt tìm sticker động.
fn is_suggest_stopword(ascii_word: &str) -> bool {
    matches!(
        ascii_word,
        "anh" | "em" | "ban" | "toi" | "minh" | "tao" | "may" | "cau" | "chi" | "chu" | "co"
            | "bac" | "ong" | "ba" | "la" | "va" | "cua" | "cho" | "voi" | "nay" | "kia" | "do"
            | "day" | "the" | "nhe" | "nha" | "nhi" | "roi" | "chua" | "khong" | "ko" | "k"
            | "kh" | "duoc" | "dc" | "de" | "ve" | "ra" | "vao" | "len" | "xuong" | "di" | "den"
            | "tai" | "vi" | "nen" | "nhung" | "ma" | "thi" | "cung" | "rat" | "qua" | "lam"
            | "nhieu" | "it" | "se" | "da" | "dang" | "vua" | "moi" | "con" | "lai" | "nua"
            | "het" | "trong" | "ngoai" | "tren" | "duoi" | "sau" | "truoc" | "khi" | "luc"
            | "hom" | "ngay" | "mai" | "gio" | "mot" | "hai" | "bon" | "nam"
            | "cai" | "nguoi" | "viec" | "ben" | "gui" | "xem" | "noi" | "biet" | "can" | "muon"
            | "phai" | "hay" | "hoac" | "neu" | "nhu" | "tu" | "o" | "a" | "and" | "for"
            | "with" | "this" | "that" | "from" | "have" | "will" | "just" | "are" | "you"
            | "file" | "link" | "code" | "test" | "mail" | "check"
    )
}

/// Quy tắc emoji -> từ khoá tìm sticker gợi ý.
const STICKER_EMOJI_RULES: &[(&[char], &str)] = &[
    (&['😂', '🤣', '😄', '😆', '😁', '😀', '🙂', '😊', '😜', '🤪', '😝', '😛', '😹'], "cười"),
    (&['😭', '😢', '🙁', '😞', '😔', '😥', '😓', '😣', '😖', '😫', '😩', '😿', '🥺'], "buồn"),
    (&['❤', '😍', '🥰', '💖', '💕', '💗', '💘', '💝', '💓', '💞', '🫶', '♥', '😻'], "yêu"),
    (&['😘', '😗', '😙', '😚', '💋'], "hôn"),
    (&['🤗', '🫂'], "ôm"),
    (&['💔'], "thất tình"),
    (&['😡', '😠', '🤬', '😤', '👿', '💢'], "giận"),
    (&['😴', '😪', '🥱', '💤'], "ngủ"),
    (&['👍', '👌', '👏', '🔥', '💯', '⭐', '🌟', '✨', '🏆', '🥇', '🙌'], "tuyệt vời"),
    (&['🙏', '🙇', '🫡'], "cảm ơn"),
    (&['👋'], "tạm biệt"),
    (&['🎂', '🎉', '🎊', '🎁', '🥳', '🎈', '🥂'], "chúc mừng"),
    (&['🍺', '🍻', '🍷', '🥃', '🍹'], "nhậu"),
    (&['☕', '🧋', '🍵'], "cà phê"),
    (&['🍜', '🍕', '🍔', '🍗', '😋', '🤤', '🍰', '🍱', '🍣', '🍲', '🍛'], "ăn"),
    (&['🤔', '🧐', '❓', '❔', '🤷'], "hỏi"),
    (&['😱', '😨', '😰', '😳', '😮', '😲', '🤯'], "bất ngờ"),
    (&['😅', '😬', '🤭', '🙄', '😒', '😕', '🤐', '😶', '😐', '😑', '🫠'], "ngại"),
    (&['💪', '✊', '👊', '🤝', '✌', '⚡'], "cố lên"),
    (&['🤑', '💰', '💸', '💵', '💳', '🧧'], "tiền"),
    (&['🌹', '🥀', '💐', '🌸', '🌺', '🌻', '🌷'], "hoa"),
    (&['😎', '😏', '😉', '🤠', '🕶'], "ngầu"),
    (&['💩', '🤡', '💀', '🤦', '🙅'], "bó tay"),
    (&['🤒', '🤕', '🤢', '🤮', '🤧', '😷'], "ốm"),
    (&['🐱', '🐈', '😺', '😸', '🙀'], "mèo"),
    (&['🐶', '🐕', '🐩'], "chó"),
    (&['🌧', '⛈', '☀', '❄', '🌈', '☔'], "thời tiết"),
    (&['💻', '📊', '📝', '⏰', '📅'], "làm việc"),
    (&['🚗', '✈', '🏖', '🏝', '🧳'], "đi chơi"),
    (&['🤫', '🤐'], "bí mật"),
    (&['👻', '😈'], "ma"),
    (&['📞', '📱', '☎'], "gọi điện"),
];

/// Từ khoá sticker cho một ký tự emoji (nếu thuộc nhóm có gợi ý).
fn sticker_keyword_for_emoji(ch: char) -> Option<&'static str> {
    STICKER_EMOJI_RULES
        .iter()
        .find(|(chars, _)| chars.contains(&ch))
        .map(|(_, kw)| *kw)
}

/// Từ khoá sticker cho một emoticon ASCII kiểu Zalo (`:D`, `:))`, `<3`, `:v`, `:3`…) đứng cuối nháp.
/// Nháp giữ nguyên chuỗi ASCII (icon chỉ được vẽ inline), nên cần tự quy đổi để vẫn gợi ý sticker.
fn sticker_keyword_for_ascii_emoticon(token: &str) -> Option<String> {
    if token.is_empty() || token.len() > 12 || !token.is_ascii() {
        return None;
    }
    match token.to_ascii_lowercase().as_str() {
        // Mã bản địa Zalo không có emoji Unicode tương đương.
        ":v" => return Some("cười".to_string()),
        ":3" => return Some("yêu".to_string()),
        _ => {}
    }
    let uni = emoji_shortcode::lookup_shortcode(token)?;
    uni.chars()
        .find_map(sticker_keyword_for_emoji)
        .map(str::to_string)
}

/// Nhận diện từ khoá hoặc biểu tượng emoji ở **đuôi câu (cửa sổ từ/cụm từ mới nhất)**
/// để gợi ý sticker động từ kho diễn giải Zalo (`/api/message/sticker/search`).
///
/// - Khi gõ qua từ/cụm từ mới: tự đổi sang gợi ý mới hoặc tự ẩn nếu cụm mới là chữ trung tính.
/// - Không còn giới hạn 36 ký tự cả câu; hỗ trợ đầy đủ tiếng Việt có dấu, không dấu, teencode và emoji.
pub fn sticker_suggest_keyword(draft: &str) -> Option<String> {
    let raw = draft.trim();
    // Emoticon ASCII ở cuối nháp (`:D`, `:))`, `<3`, `/-heart`, `:v`…): gợi ý sticker theo cảm xúc đó.
    if !raw.contains("http://") && !raw.contains("https://") {
        if let Some(tok) = raw.split_whitespace().next_back() {
            if let Some(kw) = sticker_keyword_for_ascii_emoticon(tok) {
                return Some(kw);
            }
        }
    }
    if raw.is_empty()
        || raw.starts_with('/')
        || raw.contains("http://")
        || raw.contains("https://")
        || trailing_mention_query(raw).is_some()
        || trailing_shortcode_query(raw).is_some()
    {
        return None;
    }

    // 1) Ưu tiên cao nhất: Emoji ngay cuối chuỗi (chọn từ Emoji Picker hoặc gõ nhanh `:D`, `:)`, `/-heart`…).
    // Dừng ngay khi gặp chữ/số bình thường để emoji cũ đầu câu KHÔNG chặn cụm từ mới gõ phía sau.
    for ch in raw.chars().rev() {
        if ch == '\u{fe0f}' || ch == '\u{200d}' || ch.is_whitespace() {
            continue;
        }
        if let Some(kw) = sticker_keyword_for_emoji(ch) {
            return Some(kw.to_string());
        }
        // Ký tự cuối không phải emoji -> dừng kiểm tra emoji để xét cụm chữ mới gõ ở cuối câu.
        break;
    }

    if raw.starts_with(':') {
        return None;
    }

    // 2) Tách vế cuối sau dấu ngắt câu và chỉ xét cửa sổ 3 → 2 → 1 từ cuối cùng.
    let last_clause = raw
        .rsplit(|c: char| matches!(c, '\n' | '.' | ',' | ';' | '!' | '?'))
        .find(|seg| !seg.trim().is_empty())
        .unwrap_or(raw);
    let raw_words: Vec<&str> = last_clause
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| matches!(c, '"' | '\'' | '(' | ')' | '[' | ']' | '-' | '~')))
        .filter(|w| !w.is_empty())
        .collect();
    if raw_words.is_empty() {
        return None;
    }
    let ascii_words: Vec<String> = raw_words.iter().map(|w| fold_vi_ascii(w)).collect();
    let n = ascii_words.len();

    // Bộ ánh xạ cụm từ cuối câu (đã gấp ASCII để khớp cả có dấu & không dấu) → từ khoá chuẩn Zalo.
    const PHRASE_RULES: &[(&[&str], &str)] = &[
        (
            &[
                "xin chao", "chao", "chao anh", "chao chi", "chao em", "chao ban", "chao moi nguoi",
                "chao buoi sang", "hello", "helo", "hi", "hii", "alo", "alo alo", "good morning",
                "morning",
            ],
            "xin chào",
        ),
        (
            &[
                "ok", "oke", "okie", "okay", "oki", "okela", "ok nha", "ok anh", "ok em", "ok ban",
                "duoc roi", "dc roi", "nhat tri", "dong y", "chot", "chot don", "duyet", "chuan",
                "ro roi", "hieu roi", "da ro", "done", "xong roi",
            ],
            "ok",
        ),
        (
            &[
                "haha", "hihi", "hehe", "kaka", "hoho", "ha ha", "cuoi", "buon cuoi", "mac cuoi",
                "cuoi xiu", "lol", "lmao", "hai qua", "hai huoc", "cuoi chet",
            ],
            "cười",
        ),
        (
            &[
                "cam on", "cam on anh", "cam on chi", "cam on em", "cam on ban", "cam on nhieu",
                "thanks", "thank", "thank you", "tks", "ty", "da ta", "doi on", "biet on",
            ],
            "cảm ơn",
        ),
        (
            &[
                "xin loi", "sorry", "sr", "sory", "loi minh", "thong cam", "bo qua", "tha loi",
                "ngai qua", "ngai ghe",
            ],
            "xin lỗi",
        ),
        (
            &[
                "ngu ngon", "di ngu", "ngu thoi", "buon ngu", "buon ngu qua", "good night", "g9",
                "ngu day", "kho", "chuc ngu ngon", "ngu trua",
            ],
            "ngủ",
        ),
        (
            &[
                "yeu", "yeu qua", "yeu anh", "yeu em", "thuong", "thuong qua", "love", "love you",
                "tha tim", "mai yeu", "nho qua", "nho anh", "nho em", "miss you", "iu",
            ],
            "yêu",
        ),
        (&["hon", "chut", "kiss", "hun"], "hôn"),
        (&["om", "om cai", "hug"], "ôm"),
        (
            &[
                "buon", "buon qua", "khoc", "huhu", "hu hu", "chan", "chan qua", "tui than",
                "toi nghiep", "sad", "khoc rong", "tram cam",
            ],
            "buồn",
        ),
        (
            &[
                "met", "met qua", "met moi", "duoi", "duoi qua", "oai", "ap luc", "kiet suc",
                "tired", "xiu ngang", "sap xiu", "het pin",
            ],
            "mệt",
        ),
        (
            &[
                "gian", "gian qua", "cau", "buc", "buc minh", "quao", "tuc", "tuc qua", "doi",
                "angry", "cay", "cay cu", "nong mat",
            ],
            "giận",
        ),
        (
            &[
                "tuyet", "tuyet voi", "dinh", "qua dinh", "mai dinh", "xin", "xin so", "ngon",
                "ngon qua", "xuat sac", "hay qua", "dep qua", "xinh", "xinh qua", "amazing",
                "good job", "tot lam", "vip", "10 diem",
            ],
            "tuyệt vời",
        ),
        (
            &[
                "cho", "cho chut", "cho xiu", "cho ti", "doi", "doi chut", "doi xiu", "doi ti",
                "ban", "dang ban", "dang hop", "chut nua", "lat nua",
            ],
            "chờ",
        ),
        (
            &[
                "an", "di an", "an trua", "an toi", "an sang", "an gi", "doi qua", "doi bung",
                "com trua", "bun dau", "lau", "nuong",
            ],
            "ăn",
        ),
        (
            &["tra sua", "ca phe", "cafe", "cf", "tra da", "uong nuoc", "lam ly"],
            "cà phê",
        ),
        (&["nhau", "di nhau", "bia", "ruou", "dzo", "123 zo", "lam vai ly", "say"], "nhậu"),
        (
            &[
                "bye", "bye bye", "tam biet", "pp", "bai bai", "ve day", "di ve", "see you",
                "hen gap lai", "tan lam", "ve thoi",
            ],
            "tạm biệt",
        ),
        (
            &[
                "chuc mung", "sinh nhat", "hpbd", "happy birthday", "snvv", "nam moi",
                "chuc mung nam moi", "cuoi tuan vui ve", "congrats", "chuc may man",
            ],
            "chúc mừng",
        ),
        (
            &[
                "co len", "fighting", "chien", "chien thoi", "quyet tam", "co gang", "lam thoi",
                "het minh", "trien thoi", "trien",
            ],
            "cố lên",
        ),
        (
            &[
                "troi oi", "ua", "ha", "wtf", "that ha", "ao that", "bat ngo", "soc", "wow",
                "oi troi", "vai", "xiu", "khong the tin",
            ],
            "bất ngờ",
        ),
        (
            &[
                "so", "so qua", "hoang", "toang", "toang roi", "chet roi", "het cuu", "run qua",
                "nguy hiem", "cuu", "cuu voi",
            ],
            "sợ",
        ),
        (
            &[
                "tien", "luong", "luong ve", "giau", "chuyen khoan", "ting ting", "nhan tien",
                "dai gia", "het tien", "ngheo", "li xi", "no", "pay",
            ],
            "tiền",
        ),
        (
            &[
                "di choi", "du lich", "quay", "cuoi tuan", "chill", "xa hoi", "di bien", "picnic",
            ],
            "đi chơi",
        ),
        (
            &["nghe may", "goi lai", "call nhe", "goi di", "goi dien", "nhac may"],
            "gọi điện",
        ),
        (&["mua", "mua to", "nang", "nang qua", "lanh qua", "nong qua", "bao"], "thời tiết"),
        (
            &[
                "gi vay", "sao the", "tai sao", "khong hieu", "cham hoi", "la sao", "cai gi",
                "dau roi", "o dau", "ai vay",
            ],
            "hỏi",
        ),
        (
            &["deadline", "ot", "tang ca", "lam viec", "hop", "sep", "bao cao", "kpi"],
            "làm việc",
        ),
        (&["bo tay", "chiu", "chiu thua", "po tay", "het noi", "cang qua"], "bó tay"),
        (&["ngau", "chat", "chat qua", "cool", "vip pro", "ba dao"], "ngầu"),
        (&["om", "benh", "sot", "dau dau", "cam cum", "ho qua"], "ốm"),
        (&["khong sao", "ko sao", "k sao", "khong co gi", "ko co gi", "khong co chi"], "không sao"),
        (&["nhanh len", "gap", "gap qua", "tre roi", "muon roi"], "nhanh lên"),
        (&["bi mat", "suyt", "im lang", "dung noi"], "bí mật"),
    ];

    // Khớp từ cụm dài nhất sát cuối câu: 3 từ cuối → 2 từ cuối → 1 từ cuối.
    let max_span = n.min(3);
    for span in (1..=max_span).rev() {
        let tail_ascii = ascii_words[n - span..n].join(" ");
        for &(triggers, kw) in PHRASE_RULES {
            if triggers.iter().any(|&pat| pat == tail_ascii) {
                return Some(kw.to_string());
            }
        }
    }

    // 3) Fallback động: nếu người dùng đang gõ 1 cụm ngắn độc lập (1–2 từ ở vế hiện tại, 2..=16 ký tự)
    // không phải từ dừng → gửi thẳng sang kho diễn giải `/api/message/sticker/search` của Zalo!
    if n <= 2 && raw_words.iter().all(|w| !w.starts_with('@') && !w.starts_with('#')) {
        let tail_raw = raw_words.join(" ").to_lowercase();
        let tail_ascii = ascii_words.join(" ");
        let char_len = tail_raw.chars().count();
        let has_letter = tail_raw.chars().any(|c| c.is_alphabetic());
        if has_letter
            && (2..=16).contains(&char_len)
            && !is_suggest_stopword(&tail_ascii)
            && !(n == 2
                && is_suggest_stopword(&ascii_words[0])
                && is_suggest_stopword(&ascii_words[1]))
        {
            return Some(tail_raw);
        }
    }

    None
}


fn move_cursor_to_end(
    state: &mut TextareaState,
    window: &mut Window,
    cx: &mut Context<TextareaState>,
) {
    let end_off = state.text().len();
    let pos = state.text().offset_to_position(end_off);
    state.set_cursor_position(pos, window, cx);
}

/// Dựng danh sách `TextDecoration` trực tiếp từ `ComposerFmt.spans` để màu chữ, in đậm,
/// in nghiêng, gạch chân, gạch ngang hiển thị **ngay trên văn bản đang gõ** trong `Editor`.
fn build_rich_decorations(fmt: &ComposerFmt, pal: Palette) -> Vec<TextDecoration> {
    fmt.spans
        .iter()
        .filter(|sp| sp.start < sp.end && !sp.style.is_empty())
        .map(|sp| {
            let mut hs = HighlightStyle::default();
            if let Some(ref c) = sp.style.color {
                if let Ok(v) = u32::from_str_radix(c.trim_start_matches('#'), 16) {
                    hs.color = Some(hex(v));
                }
            }
            if sp.style.bold {
                hs.font_weight = Some(FontWeight::BOLD);
            }
            if sp.style.italic {
                hs.font_style = Some(FontStyle::Italic);
            }
            if sp.style.underline {
                hs.underline = Some(UnderlineStyle {
                    thickness: px(1.0),
                    color: hs.color.or(Some(pal.text)),
                    wavy: false,
                });
            }
            if sp.style.strike {
                hs.strikethrough = Some(StrikethroughStyle {
                    thickness: px(1.0),
                    color: hs.color.or(Some(pal.text)),
                });
            }
            if sp.style.font_size == Some(18) {
                if hs.font_weight.is_none() {
                    hs.font_weight = Some(FontWeight::SEMIBOLD);
                }
                hs.background_color = Some(hexa(0x3b82f6, if pal.is_dark { 0.16 } else { 0.11 }));
            } else if sp.style.font_size == Some(13) {
                hs.fade_out = Some(0.22);
            }
            TextDecoration::new(sp.start..sp.end, hs)
        })
        .collect()
}

/// Tìm các khoảng byte `(start, end)` của `@All` / `@Mọi người` / `@<Tên thành viên>` hợp lệ
/// trong chuỗi `draft` để tô sáng trực tiếp trong ô soạn tin giống hệt bong bóng chat phía trên.
fn find_group_mention_byte_ranges(
    text: &str,
    members: &[api::GroupMember],
) -> Vec<(usize, usize)> {
    if !text.contains('@') {
        return Vec::new();
    }
    let mut names: Vec<&str> = members
        .iter()
        .map(|m| m.name.trim())
        .filter(|n| !n.is_empty())
        .collect();
    names.sort_by(|a, b| b.len().cmp(&a.len()));

    let is_before_ok = |idx: usize| -> bool {
        if idx == 0 {
            return true;
        }
        text[..idx]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric() && c != '_')
    };
    let is_after_ok = |end: usize| -> bool {
        if end >= text.len() {
            return true;
        }
        text[end..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric() && c != '_')
    };

    let mut out = Vec::new();
    let mut scan = 0usize;
    while let Some(rel) = text[scan..].find('@') {
        let at_idx = scan + rel;
        if !is_before_ok(at_idx) {
            scan = at_idx + 1;
            continue;
        }
        let after_at = at_idx + 1;
        let rest = &text[after_at..];

        let mut best_end: Option<usize> = None;
        for &name in &names {
            if rest.starts_with(name) {
                let end_b = after_at + name.len();
                if is_after_ok(end_b) {
                    best_end = Some(end_b);
                    break;
                }
            }
        }
        for all_tok in ["Mọi người", "All", "all"] {
            if rest.len() >= all_tok.len()
                && rest.is_char_boundary(all_tok.len())
                && rest[..all_tok.len()].eq_ignore_ascii_case(all_tok)
            {
                let end_b = after_at + all_tok.len();
                if best_end.is_none_or(|prev| end_b > prev) && is_after_ok(end_b) {
                    best_end = Some(end_b);
                }
            }
        }

        if let Some(end_b) = best_end {
            out.push((at_idx, end_b));
            scan = end_b;
        } else {
            scan = after_at;
        }
    }
    out
}

/// Dựng danh sách ứng viên `@mention` khớp truy vấn (có hỗ trợ tìm không dấu tiếng Việt).
fn compute_mention_candidates(
    draft: &str,
    is_group: bool,
    group_members: &[api::GroupMember],
    aliases: &std::collections::HashMap<String, String>,
) -> Option<(usize, String, bool, Vec<api::GroupMember>)> {
    if !is_group {
        return None;
    }
    let (at, q) = trailing_mention_query(draft)?;
    let ql = q.to_lowercase();
    let q_ascii = fold_vi_ascii(q);
    let include_all = ql.is_empty()
        || "all".starts_with(&ql)
        || "mọi người".contains(&ql)
        || (!q_ascii.is_empty() && "moi nguoi".contains(&q_ascii));

    // Khớp theo tên gốc hoặc alias; văn bản chèn luôn là tên gốc.
    let alias_of = |m: &api::GroupMember| crate::app::store::alias_lookup(aliases, &m.uid, &m.global);
    let matches = |s: &str| {
        s.to_lowercase().contains(&ql) || (!q_ascii.is_empty() && fold_vi_ascii(s).contains(&q_ascii))
    };
    let mut list: Vec<api::GroupMember> = group_members
        .iter()
        .filter(|m| !m.name.is_empty())
        .filter(|m| ql.is_empty() || matches(&m.name) || alias_of(m).is_some_and(matches))
        .cloned()
        .collect();
    // Ưu tiên tên bắt đầu bằng từ khoá lên đầu danh sách để bấm Tab/Enter chọn ngay kết quả sát nhất.
    if !ql.is_empty() {
        let rank = |s: &str| -> u8 {
            let nl = s.to_lowercase();
            let na = fold_vi_ascii(s);
            let starts = nl.starts_with(&ql) || (!q_ascii.is_empty() && na.starts_with(&q_ascii));
            let word_starts = nl.split_whitespace().any(|w| w.starts_with(&ql))
                || (!q_ascii.is_empty() && na.split_whitespace().any(|w| w.starts_with(&q_ascii)));
            if starts {
                0
            } else if word_starts {
                1
            } else {
                2
            }
        };
        list.sort_by_key(|m| {
            let r = rank(&m.name);
            alias_of(m).map_or(r, |a| r.min(rank(a)))
        });
    }
    list.truncate(7);
    if !include_all && list.is_empty() {
        None
    } else {
        Some((at, q.to_string(), include_all, list))
    }
}

fn sync_editor_decorations(
    store: &Entity<AppStore>,
    input: &Entity<TextareaState>,
    cx: &mut App,
) {
    let (fmt, theme, draft, is_group, members) = {
        let s = store.read(cx);
        let is_group = s.active_thread().map(|t| t.group).unwrap_or(false);
        let members = if is_group && s.active.as_deref() == Some(s.group_info.id.as_str()) {
            s.group_info.members.clone()
        } else {
            Vec::new()
        };
        (
            s.composer_fmt.clone(),
            s.shell_settings.theme.clone(),
            s.draft.clone(),
            is_group,
            members,
        )
    };
    let pal = palette(&theme);
    let mut decs = build_rich_decorations(&fmt, pal);
    if is_group && draft.contains('@') {
        for (start, end) in find_group_mention_byte_ranges(&draft, &members) {
            let mut hs = HighlightStyle::default();
            hs.color = Some(pal.accent_fg);
            hs.background_color = Some(pal.accent_soft);
            hs.font_weight = Some(FontWeight::SEMIBOLD);
            decs.push(TextDecoration::new(start..end, hs));
        }
    }
    input.update(cx, |ed, cx| {
        ed.set_decorations(decs, cx);
    });
    sync_composer_emoji_tokens(input, cx);
}

/// Lọc bỏ các span bị biên vùng chọn/con trỏ cắt ngang để tránh `InlineTokenError::SplitsSelection`.
fn filter_spans_splitting_selection(
    spans: Vec<(std::ops::Range<usize>, String)>,
    sel: std::ops::Range<usize>,
) -> Vec<(std::ops::Range<usize>, String)> {
    spans
        .into_iter()
        .filter(|(r, _)| {
            let splits_start = r.start < sel.start && sel.start < r.end;
            let splits_end = r.start < sel.end && sel.end < r.end;
            !splits_start && !splits_end
        })
        .collect()
}

/// Đồng bộ các mã biểu cảm Zalo (`:v`, `:3`, `:D`, `:))`, `/-heart`… sau dấu cách, và emoji Unicode)
/// thành `InlineToken` để `Textarea` vẽ trực tiếp ảnh sprite Zalo ngay trong ô nhập liệu mà vẫn giữ
/// nguyên chuỗi văn bản gốc, con trỏ, Backspace, Undo/Redo và bộ gõ tiếng Việt IME.
fn sync_composer_emoji_tokens(input: &Entity<TextareaState>, cx: &mut App) {
    input.update(cx, |ed, cx| {
        if ed.is_composing() {
            return;
        }
        let text = ed.value().to_string();
        let sel = ed.selected_range();
        let plain = crate::message_code::prose(&text);
        let spans = filter_spans_splitting_selection(api::find_composer_emoji_spans(&plain), sel);
        let mut content = InputContent::new(text.clone());
        for (range, pos) in spans {
            if let Some(tok_text) = text.get(range.clone()) {
                match content.with_token(range, InlineToken::new(pos, tok_text.to_string())) {
                    Ok(next) => content = next,
                    Err(_) => {
                        content = InputContent::new(text.clone());
                        break;
                    }
                }
            }
        }
        let _ = ed.set_tokens(content, cx);
    });
}

/// Thành phần khung soạn tin nhắn GPUI (sở hữu `TextareaState` đa dòng hỗ trợ `TextDecoration` tại chỗ).
pub struct ComposerView {
    store: Entity<AppStore>,
    draft_input: Entity<TextareaState>,
    dismissed_picker_tab: Option<(usize, Instant)>,
    show_symbols: bool,
    suggested_stickers: Vec<api::StickerHit>,
    suggest_kw_last: Option<String>,
    suggest_dismissed_kw: Option<String>,
    suggest_gen: u64,
    last_typing_ping: Option<Instant>,
    last_send_on_enter: bool,
    last_placeholder_key: (bool, bool),
    /// Đã đồng bộ token emoji sau khi bộ sprite Zalo nạp xong (nháp khôi phục lúc khởi động).
    emoji_tokens_synced: bool,
    /// Menu `Chọn tệp / Chọn thư mục` mở từ nút kẹp giấy.
    attach_menu_open: bool,
    attach_menu_gen: u64,
    attach_menu_closed_at: Option<Instant>,
    suppress_change: bool,
    mention_sel_idx: usize,
    mention_last_query: String,
    mention_dismissed_at: Option<usize>,
    _subs: Vec<Subscription>,
}

impl ComposerView {
    pub fn new(store: Entity<AppStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (send_on_enter, lang, init_draft, fmt_open) = {
            let s = store.read(cx);
            (
                s.shell_settings.send_on_enter,
                s.lang(),
                s.draft.clone(),
                s.composer_fmt_open,
            )
        };
        let init_ph = Self::draft_placeholder(fmt_open, lang);
        let draft_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 6)
                .soft_wrap(true)
                .submit_on_enter(send_on_enter)
                .placeholder(init_ph)
        });
        if !init_draft.is_empty() {
            draft_input.update(cx, |inp, cx| {
                inp.set_value(init_draft, window, cx);
            });
            sync_composer_emoji_tokens(&draft_input, cx);
        }

        let mut subs = Vec::new();
        subs.push(cx.observe(&store, |_, _, cx| cx.notify()));

        // Lắng nghe sự kiện gõ & nhấn Enter từ Textarea native.
        let store_in = store.clone();
        subs.push(cx.subscribe_in(
            &draft_input,
            window,
            move |this, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    if this.suppress_change || store_in.read(cx).is_active_group_send_locked() {
                        return;
                    }
                    let val = input.read(cx).value().to_string();

                    // Đồng bộ `store.draft` & `rich_styles_json` (giữ nguyên định dạng từng vùng chữ cũ).
                    // Chỉ gọi `cx.notify()` trên `AppStore` toàn cục khi hội thoại vừa có nháp mới / vừa xoá hết nháp
                    // / vừa đổi vị trí lên đầu sidebar để giữ tốc độ gõ 120Hz.
                    let (picker_open, pick_tab) = store_in.update(cx, |s, cx| {
                        let prev = std::mem::replace(&mut s.draft, val.clone());
                        s.composer_fmt.sync_text_edit(&prev, &s.draft);
                        if s.composer_fmt_open || s.composer_fmt.has_any() {
                            s.rich_styles_json = s.composer_fmt.to_zalo_styles_json(&s.draft);
                        } else {
                            s.rich_styles_json = None;
                        }
                        if s.sync_active_draft(chat_actions::now_ms()) {
                            cx.notify();
                        }
                        (s.sticker_open, s.pick_tab)
                    });
                    sync_editor_decorations(&store_in, &input, cx);

                    // Gửi typing ping có điều tiết (tối đa 1 lần / 2.5 giây).
                    if !val.trim().is_empty() {
                        let should_ping = this
                            .last_typing_ping
                            .map(|t0| t0.elapsed() >= Duration::from_millis(2500))
                            .unwrap_or(true);
                        if should_ping {
                            this.last_typing_ping = Some(Instant::now());
                            chat_actions::typing_ping(store_in.clone(), cx);
                        }
                    }

                    // Gợi ý sticker tự động theo cụm từ mới / emoji (vẫn bật khi đang mở tab Emoji!).
                    this.refresh_sticker_suggestions(&val, picker_open && pick_tab != 1, cx);
                    cx.notify();
                }
                InputEvent::PressEnter { secondary, shift } => {
                    if store_in.read(cx).is_active_group_send_locked() {
                        return;
                    }
                    let is_composing = input.read(cx).is_composing();
                    if is_composing {
                        return;
                    }
                    // Nếu popup `@mention` đang mở và không bấm Shift/Ctrl: chọn ngay mục đang highlight
                    // thay vì gửi tin nhắn thô.
                    if !*shift && !*secondary && this.try_accept_active_mention(window, cx) {
                        return;
                    }
                    let send_on_enter = store_in.read(cx).shell_settings.send_on_enter;
                    let should_send = *secondary || (send_on_enter && !*shift);
                    if should_send {
                        // Đảm bảo `store.draft` khớp 100% với nội dung mới nhất trong Textarea trước khi gửi.
                        let latest = input.read(cx).value().to_string();
                        store_in.update(cx, |s, _| {
                            let prev = std::mem::replace(&mut s.draft, latest);
                            s.composer_fmt.sync_text_edit(&prev, &s.draft);
                            if s.composer_fmt_open || s.composer_fmt.has_any() {
                                s.rich_styles_json = s.composer_fmt.to_zalo_styles_json(&s.draft);
                            }
                        });
                        chat_actions::send_text_now(store_in.clone(), cx);
                    } else {
                        // Textarea đã chèn '\n' → nối bullet/numbered cùng cấp hoặc thoát list.
                        this.continue_list_after_newline(window, cx);
                    }
                }
                InputEvent::Focus | InputEvent::Blur => {
                    cx.notify();
                }
            },
        ));

        // Lắng nghe sự kiện chèn / đặt draft từ AppStore (Emoji picker, xoá sau khi gửi, v.v.).
        subs.push(cx.subscribe_in(
            &store,
            window,
            move |this, store, ev: &AppEvent, window, cx| match ev {
                AppEvent::ComposerInsertText(text) => {
                    if store.read(cx).is_active_group_send_locked() {
                        return;
                    }
                    let ins = text.clone();
                    this.suppress_change = true;
                    let updated = this.draft_input.update(cx, |s, cx| {
                        s.insert(ins, window, cx);
                        s.focus(window, cx);
                        s.value().to_string()
                    });
                    this.suppress_change = false;
                    let draft_after = updated.clone();
                    store.update(cx, |s, cx| {
                        let prev = std::mem::replace(&mut s.draft, updated);
                        s.composer_fmt.sync_text_edit(&prev, &s.draft);
                        if s.composer_fmt_open || s.composer_fmt.has_any() {
                            s.rich_styles_json = s.composer_fmt.to_zalo_styles_json(&s.draft);
                        }
                        s.sync_active_draft(chat_actions::now_ms());
                        cx.notify();
                    });
                    sync_editor_decorations(store, &this.draft_input, cx);
                    // Khi chèn emoji từ Emoji Picker cũng lập tức gợi ý sticker khớp cảm xúc!
                    this.refresh_sticker_suggestions(&draft_after, false, cx);
                    cx.notify();
                }
                AppEvent::ComposerSetDraft(text) => {
                    let next = text.clone();
                    this.suppress_change = true;
                    this.draft_input.update(cx, |s, cx| {
                        if next.is_empty() {
                            s.clean(window, cx);
                            s.set_decorations(Vec::new(), cx);
                        } else {
                            s.set_value(next.clone(), window, cx);
                            move_cursor_to_end(s, window, cx);
                        }
                    });
                    this.suppress_change = false;
                    if !next.is_empty() {
                        sync_editor_decorations(store, &this.draft_input, cx);
                    }
                    this.suggested_stickers.clear();
                    this.suggest_kw_last = None;
                    cx.notify();
                }
                AppEvent::FocusComposer => {
                    if !store.read(cx).is_active_group_send_locked() {
                        this.focus_draft(window, cx);
                    }
                }
                _ => {}
            },
        ));

        Self {
            store,
            draft_input,
            dismissed_picker_tab: None,
            show_symbols: false,
            suggested_stickers: Vec::new(),
            suggest_kw_last: None,
            suggest_dismissed_kw: None,
            suggest_gen: 0,
            last_typing_ping: None,
            last_send_on_enter: send_on_enter,
            last_placeholder_key: (fmt_open, lang.is_en()),
            emoji_tokens_synced: false,
            attach_menu_open: false,
            attach_menu_gen: 0,
            attach_menu_closed_at: None,
            suppress_change: false,
            mention_sel_idx: 0,
            mention_last_query: String::new(),
            mention_dismissed_at: None,
            _subs: subs,
        }
    }

    fn active_mention_context(
        &self,
        cx: &App,
    ) -> Option<(String, usize, String, bool, Vec<api::GroupMember>)> {
        let draft = self.draft_input.read(cx).value().to_string();
        let (is_group, members, aliases) = {
            let s = self.store.read(cx);
            let grp = s.active_thread().map(|t| t.group).unwrap_or(false);
            (grp, s.group_info.members.clone(), s.user_aliases.clone())
        };
        let (at, q, include_all, list) =
            compute_mention_candidates(&draft, is_group, &members, &aliases)?;
        if self.mention_dismissed_at == Some(at) {
            return None;
        }
        Some((draft, at, q, include_all, list))
    }

    fn try_accept_active_mention(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some((draft, at, _q, include_all, members)) = self.active_mention_context(cx) else {
            return false;
        };
        let total = usize::from(include_all) + members.len();
        if total == 0 {
            return false;
        }
        let sel = self.mention_sel_idx.min(total - 1);
        let base = &draft[..at];
        let next_draft = if include_all && sel == 0 {
            format!("{base}@All ")
        } else {
            let m_idx = if include_all { sel - 1 } else { sel };
            let Some(m) = members.get(m_idx) else {
                return false;
            };
            format!("{base}@{} ", m.name)
        };
        self.mention_sel_idx = 0;
        self.mention_last_query.clear();
        self.mention_dismissed_at = None;
        self.set_draft_and_focus(next_draft, window, cx);
        true
    }

    /// Đưa con trỏ nhập liệu vào ô soạn tin (gọi khi bấm Trả lời, chọn hội thoại, v.v.).
    pub fn focus_draft(&self, window: &mut Window, cx: &mut App) {
        if self.store.read(cx).is_active_group_send_locked() {
            return;
        }
        self.draft_input.update(cx, |s, cx| s.focus(window, cx));
    }

    fn refresh_sticker_suggestions(
        &mut self,
        draft: &str,
        suppress: bool,
        cx: &mut Context<Self>,
    ) {
        let next_kw = if !suppress {
            sticker_suggest_keyword(draft)
        } else {
            None
        };
        if next_kw != self.suggest_kw_last {
            self.suggest_kw_last = next_kw.clone();
            self.suggest_dismissed_kw = None;
            self.suggest_gen = self.suggest_gen.wrapping_add(1);
            let gen = self.suggest_gen;
            if let Some(kw) = next_kw {
                // Xoá ngay dải cũ khi chuyển sang từ/cụm từ mới để không hiện nhầm sticker của từ cũ.
                self.suggested_stickers.clear();
                cx.spawn(async move |weak, cx| {
                    cx.background_executor()
                        .timer(Duration::from_millis(210))
                        .await;
                    let mut hits = spawn_bg(async move { api::suggest_stickers(&kw).await })
                        .await
                        .unwrap_or_default();
                    let _ = weak.update(cx, |this, cx| {
                        if this.suggest_gen == gen {
                            // Ưu tiên đẩy sticker thuộc bộ user đã tải & sticker dùng gần đây lên đầu dải gợi ý.
                            let (owned_packs, recent_ids): (Vec<i64>, Vec<i64>) = {
                                let s = this.store.read(cx);
                                let packs = s
                                    .saved_packs
                                    .iter()
                                    .map(|p| p.id)
                                    .chain(s.owned_packs.iter().copied())
                                    .collect();
                                let rec = s.sticker_recent.iter().map(|r| r.id).collect();
                                (packs, rec)
                            };
                            hits.sort_by_key(|h| {
                                if recent_ids.contains(&h.id) {
                                    0u8
                                } else if owned_packs.contains(&h.cat_id) {
                                    1u8
                                } else {
                                    2u8
                                }
                            });
                            hits.truncate(8);
                            this.suggested_stickers = hits;
                            cx.notify();
                        }
                    });
                })
                .detach();
            } else {
                self.suggested_stickers.clear();
            }
        }
    }

    fn draft_placeholder(fmt_open: bool, lang: Lang) -> &'static str {
        if fmt_open {
            t(lang, "Nhập tin nhắn định dạng…", "Type a formatted message…")
        } else {
            t(lang, "Nhập tin nhắn…", "Type a message…")
        }
    }

    fn sync_textarea_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (send_on_enter, fmt_open, lang) = {
            let s = self.store.read(cx);
            (
                s.shell_settings.send_on_enter,
                s.composer_fmt_open,
                s.lang(),
            )
        };
        if self.last_send_on_enter != send_on_enter {
            self.last_send_on_enter = send_on_enter;
            self.draft_input
                .update(cx, |s, cx| s.set_submit_on_enter(send_on_enter, cx));
        }
        let ph_key = (fmt_open, lang.is_en());
        if self.last_placeholder_key != ph_key {
            self.last_placeholder_key = ph_key;
            let ph = Self::draft_placeholder(fmt_open, lang);
            self.draft_input
                .update(cx, |s, cx| s.set_placeholder(ph, window, cx));
        }
    }

    fn set_draft_and_focus(&mut self, next: String, window: &mut Window, cx: &mut Context<Self>) {
        self.suppress_change = true;
        self.draft_input.update(cx, |s, cx| {
            if next.is_empty() {
                s.clean(window, cx);
            } else {
                s.set_value(next.clone(), window, cx);
                move_cursor_to_end(s, window, cx);
            }
            s.focus(window, cx);
        });
        self.suppress_change = false;
        self.store.update(cx, |s, cx| {
            let prev = std::mem::replace(&mut s.draft, next);
            s.composer_fmt.sync_text_edit(&prev, &s.draft);
            if s.composer_fmt_open || s.composer_fmt.has_any() {
                s.rich_styles_json = s.composer_fmt.to_zalo_styles_json(&s.draft);
            } else {
                s.rich_styles_json = None;
            }
            s.sync_active_draft(chat_actions::now_ms());
            cx.notify();
        });
        sync_editor_decorations(&self.store, &self.draft_input, cx);
        cx.notify();
    }

    fn toggle_code(
        store: &Entity<AppStore>,
        input: &Entity<TextareaState>,
        window: &mut Window,
        cx: &mut App,
    ) {
        if store.read(cx).is_active_group_send_locked() || input.read(cx).is_composing() {
            return;
        }
        input.update(cx, |ed, cx| {
            let text = ed.value();
            let sel = ed.selected_range();
            let (range, replacement, selection) = crate::message_code::toggle(&text, sel);
            ed.set_selected_range(range, cx);
            ed.replace(replacement, window, cx);
            ed.set_selected_range(selection, cx);
            ed.focus(window, cx);
        });
    }

    fn apply_fmt_op(
        store: &Entity<AppStore>,
        input: &Entity<TextareaState>,
        op: FmtOp,
        cx: &mut App,
    ) {
        let sel = input.read(cx).selected_range();
        store.update(cx, |s, cx| {
            s.composer_fmt.apply_op_to_range(&s.draft, sel, op);
            s.rich_styles_json = s.composer_fmt.to_zalo_styles_json(&s.draft);
            s.persist_composer_fmt_prefs();
            cx.notify();
        });
        sync_editor_decorations(store, input, cx);
    }

    /// Tab / Shift+Tab trên dòng bullet/numbered: tăng/giảm depth thụt lề.
    /// Trả `true` nếu dòng hiện tại thuộc list (đã xử lý — caller chặn event),
    /// `false` nếu không phải dòng list (caller propagate hành vi cũ).
    fn indent_current_list_line(
        &self,
        delta: i8,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let sel = self.draft_input.read(cx).selected_range();
        let is_list_line = {
            let s = self.store.read(cx);
            let caret = crate::app::types::clamp_char_boundary(&s.draft, sel.start.min(sel.end));
            let line_idx = s.draft[..caret]
                .bytes()
                .filter(|&b| b == b'\n')
                .count();
            s.composer_fmt.line_lists.contains_key(&line_idx)
        };
        if !is_list_line {
            return false;
        }
        let job = self.store.update(cx, |s, cx| {
            let cur = s.draft.clone();
            s.composer_fmt
                .adjust_line_list_depth_in_text(&cur, sel.clone(), delta)
                .map(|(updated, nsel)| {
                    s.draft = updated.clone();
                    s.rich_styles_json = s.composer_fmt.to_zalo_styles_json(&s.draft);
                    s.sync_active_draft(chat_actions::now_ms());
                    cx.notify();
                    (updated, nsel)
                })
        });
        if let Some((new_text, new_sel)) = job {
            self.draft_input.update(cx, |ed, cx| {
                ed.set_value(new_text, window, cx);
                ed.set_selected_range(new_sel, cx);
                ed.focus(window, cx);
            });
            sync_editor_decorations(&self.store, &self.draft_input, cx);
            true
        } else {
            false
        }
    }

    /// Sau khi Textarea chèn `'\n'` (Enter/Shift+Enter): nối bullet/numbered cùng cấp
    /// cho dòng mới hoặc thoát list nếu item rỗng. Trả `true` nếu đã chỉnh sửa draft.
    fn continue_list_after_newline(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let caret = {
            let inp = self.draft_input.read(cx);
            let sel = inp.selected_range();
            crate::app::types::clamp_char_boundary(&inp.value(), sel.start.min(sel.end))
        };
        let value = self.draft_input.read(cx).value().to_string();
        let job = self.store.update(cx, |s, cx| {
            let out = s.composer_fmt.continue_list_after_newline(&value, caret);
            if let Some((text, new_caret)) = out {
                s.draft = text.clone();
                if s.composer_fmt_open || s.composer_fmt.has_any() {
                    s.rich_styles_json = s.composer_fmt.to_zalo_styles_json(&text);
                } else {
                    s.rich_styles_json = None;
                }
                s.sync_active_draft(chat_actions::now_ms());
                cx.notify();
                Some((text, new_caret))
            } else {
                None
            }
        });
        if let Some((new_text, new_caret)) = job {
            self.draft_input.update(cx, |ed, cx| {
                ed.set_value(new_text, window, cx);
                ed.set_selected_range(new_caret..new_caret, cx);
                ed.focus(window, cx);
            });
            sync_editor_decorations(&self.store, &self.draft_input, cx);
            true
        } else {
            false
        }
    }

    fn toggle_fmt_list(
        store: &Entity<AppStore>,
        input: &Entity<TextareaState>,
        mode: u8,
        window: &mut Window,
        cx: &mut App,
    ) {
        let sel = input.read(cx).selected_range();
        let (new_text, new_sel) = store.update(cx, |s, cx| {
            let cur = s.draft.clone();
            let (updated, nsel) = s.composer_fmt.toggle_line_list_in_text(&cur, sel, mode);
            s.draft = updated.clone();
            s.rich_styles_json = s.composer_fmt.to_zalo_styles_json(&s.draft);
            s.sync_active_draft(chat_actions::now_ms());
            cx.notify();
            (updated, nsel)
        });
        input.update(cx, |ed, cx| {
            ed.set_value(new_text, window, cx);
            ed.set_selected_range(new_sel, cx);
            ed.focus(window, cx);
        });
        sync_editor_decorations(store, input, cx);
    }

    fn clear_fmt_selection(
        store: &Entity<AppStore>,
        input: &Entity<TextareaState>,
        cx: &mut App,
    ) {
        let sel = input.read(cx).selected_range();
        store.update(cx, |s, cx| {
            s.composer_fmt.clear_range_or_all(&s.draft, sel);
            s.rich_styles_json = s.composer_fmt.to_zalo_styles_json(&s.draft);
            s.persist_composer_fmt_prefs();
            cx.notify();
        });
        sync_editor_decorations(store, input, cx);
    }

    fn move_mention_selection(&mut self, delta: isize, cx: &mut Context<Self>) -> bool {
        let Some((_draft, _at, _q, include_all, members)) = self.active_mention_context(cx) else {
            return false;
        };
        let total = usize::from(include_all) + members.len();
        if total == 0 {
            return false;
        }
        let cur = self.mention_sel_idx.min(total - 1);
        self.mention_sel_idx = if delta < 0 {
            if cur == 0 { total - 1 } else { cur - 1 }
        } else {
            (cur + 1) % total
        };
        cx.notify();
        true
    }

    fn dismiss_active_mention(&mut self, cx: &mut Context<Self>) -> bool {
        let Some((_draft, at, _q, _include_all, _members)) = self.active_mention_context(cx) else {
            return false;
        };
        self.mention_dismissed_at = Some(at);
        cx.notify();
        true
    }

    fn handle_capture_key_down(
        &mut self,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mods = &ev.keystroke.modifiers;
        let ctrl = mods.control || mods.platform;
        let key = ev.keystroke.key.as_str();

        // Tab thường bị focus-traversal xử lý ở tầng window (không luôn đi qua action IndentInline):
        // chặn bằng `window.prevent_default()` + `stop_propagation()` ngay khi popup `@mention` đang mở.
        if !ctrl && !mods.alt && key.eq_ignore_ascii_case("tab") {
            if self.try_accept_active_mention(window, cx) {
                window.prevent_default();
                cx.stop_propagation();
                return;
            }
            // Bullet/numbered list: Tab tăng depth thụt lề (0..=4), Shift+Tab giảm —
            // wire encode `ind_{depth+1}` (tương thích Zalo). Không phải dòng list
            // thì propagate hành vi cũ (gpui indent 2 space / focus-traversal).
            let delta: i8 = if mods.shift { -1 } else { 1 };
            if self.indent_current_list_line(delta, window, cx) {
                window.prevent_default();
                cx.stop_propagation();
                return;
            }
        }

        if key.eq_ignore_ascii_case("escape") {
            if self.dismiss_active_mention(cx) {
                window.prevent_default();
                cx.stop_propagation();
                return;
            }
            if self.attach_menu_open {
                self.attach_menu_open = false;
                cx.notify();
                cx.stop_propagation();
                return;
            }
            let picker_open = self.store.read(cx).sticker_open;
            if picker_open {
                self.store.update(cx, |s, cx| {
                    s.sticker_open = false;
                    cx.notify();
                });
                cx.stop_propagation();
                return;
            }
        }

        if ctrl && mods.shift && !mods.alt && key.eq_ignore_ascii_case("m") {
            window.prevent_default();
            cx.stop_propagation();
            if !ev.is_held {
                Self::toggle_code(&self.store, &self.draft_input, window, cx);
            }
            return;
        }

        if ctrl && !mods.alt && !mods.shift {
            if key.eq_ignore_ascii_case("b") {
                cx.stop_propagation();
                self.store.update(cx, |s, _| s.composer_fmt_open = true);
                Self::apply_fmt_op(&self.store, &self.draft_input, FmtOp::ToggleBold, cx);
            } else if key.eq_ignore_ascii_case("i") {
                cx.stop_propagation();
                self.store.update(cx, |s, _| s.composer_fmt_open = true);
                Self::apply_fmt_op(&self.store, &self.draft_input, FmtOp::ToggleItalic, cx);
            } else if key.eq_ignore_ascii_case("u") {
                cx.stop_propagation();
                self.store.update(cx, |s, _| s.composer_fmt_open = true);
                Self::apply_fmt_op(&self.store, &self.draft_input, FmtOp::ToggleUnderline, cx);
            }
        }
        let _ = window;
    }

    fn render_reply_bar(&self, reply: &api::Message, lang: Lang, pal: Palette, cx: &mut Context<Self>) -> AnyElement {
        let who = if reply.mine {
            t(lang, "Bạn", "You").to_string()
        } else if reply.sender.trim().is_empty() {
            t(lang, "Người gửi", "Sender").to_string()
        } else {
            reply.sender.clone()
        };
        let snippet = if reply.text.trim().is_empty() {
            t(lang, "[Nội dung]", "[Content]").to_string()
        } else {
            reply.text.clone()
        };

        div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .px(px(10.0))
            .py(px(7.0))
            .rounded(px(10.0))
            .bg(pal.panel2)
            .border_1()
            .border_color(pal.border)
            .child(
                div()
                    .w(px(3.0))
                    .h(px(30.0))
                    .rounded_full()
                    .bg(pal.accent)
                    .flex_shrink_0(),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.accent_fg)
                            .truncate()
                            .child(who),
                    )
                    .child(
                        div().w_full().flex().items_center().child(
                            render_inline_preview_text(
                                &self.store,
                                &snippet,
                                12.0,
                                pal.muted,
                                FontWeight::NORMAL,
                                cx,
                            ),
                        ),
                    ),
            )
            .child(
                div()
                    .id("reply-cancel")
                    .size(px(26.0))
                    .rounded(px(7.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_shrink_0()
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3))
                    .on_click(cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        this.store.update(cx, |s, cx| {
                            s.reply_to = None;
                            cx.notify();
                        });
                        this.focus_draft(window, cx);
                    }))
                    .child(icon(IconKind::Close, 14.0, pal.muted)),
            )
            .into_any_element()
    }

    fn render_attachments_strip(
        &self,
        items: &[crate::app::types::PendingAttachment],
        lang: Lang,
        pal: Palette,
        cx: &mut App,
    ) -> AnyElement {
        let count_lbl = if lang.is_en() {
            if items.len() == 1 {
                "1 attachment".to_string()
            } else {
                format!("{} attachments", items.len())
            }
        } else {
            format!("{} ảnh/tệp đính kèm", items.len())
        };
        let store_clear = self.store.clone();
        let store_add = self.store.clone();

        let mut list = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
            .w_full();

        for (idx, item) in items.iter().enumerate() {
            let rm_path = item.path.clone();
            let store_rm = self.store.clone();
            let tile_inner: AnyElement = if item.is_image && !item.preview_url.is_empty() {
                render_async_img(
                    &self.store,
                    &item.preview_url,
                    128,
                    0,
                    58.0,
                    58.0,
                    8.0,
                    pal,
                    cx,
                )
            } else {
                div()
                    .w(px(126.0))
                    .h(px(58.0))
                    .px(px(8.0))
                    .rounded(px(8.0))
                    .bg(pal.surface2)
                    .border_1()
                    .border_color(pal.border)
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(icon(IconKind::File, 18.0, pal.accent_fg))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(11.5))
                            .text_color(pal.text)
                            .truncate()
                            .child(item.name.clone()),
                    )
                    .into_any_element()
            };

            list = list.child(
                div()
                    .id(SharedString::from(format!("pa-{idx}")))
                    .relative()
                    .flex_shrink_0()
                    .child(tile_inner)
                    .child(
                        div()
                            .id(SharedString::from(format!("pa-rm-{idx}")))
                            .absolute()
                            .top(px(-5.0))
                            .right(px(-5.0))
                            .size(px(18.0))
                            .rounded_full()
                            .bg(pal.danger)
                            .text_color(hex(0xffffff))
                            .text_size(px(11.0))
                            .font_weight(FontWeight::BOLD)
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                chat_actions::remove_pending_attachment(
                                    store_rm.clone(),
                                    &rm_path,
                                    cx,
                                );
                            })
                            .child("×"),
                    ),
            );
        }

        if items.len() < 10 {
            list = list.child(
                div()
                    .id("pa-add-more")
                    .size(px(58.0))
                    .rounded(px(8.0))
                    .bg(pal.surface2)
                    .border_1()
                    .border_color(pal.border_strong)
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_shrink_0()
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        chat_actions::pick_image(store_add.clone(), cx);
                    })
                    .child(icon(IconKind::Plus, 18.0, pal.muted)),
            );
        }

        div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .px(px(10.0))
            .py(px(8.0))
            .rounded(px(10.0))
            .bg(pal.panel2)
            .border_1()
            .border_color(pal.border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(pal.muted)
                            .child(count_lbl),
                    )
                    .child(
                        div()
                            .id("pa-clear-all")
                            .px(px(7.0))
                            .py(px(2.0))
                            .rounded(px(6.0))
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(pal.danger)
                            .cursor_pointer()
                            .hover(move |s| s.bg(hexa(0xf05d67, 0.14)))
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                chat_actions::clear_pending_attachments(store_clear.clone(), cx);
                            })
                            .child(t(lang, "Xoá tất cả", "Clear all")),
                    ),
            )
            .child(list)
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_mention_popup(
        &self,
        draft: &str,
        at_pos: usize,
        include_all: bool,
        members: &[api::GroupMember],
        selected_idx: usize,
        lang: Lang,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let base = draft[..at_pos].to_string();
        let mut list = div()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .px(px(10.0))
            .py(px(6.0))
            .rounded(px(10.0))
            .bg(pal.glass)
            .border_1()
            .border_color(pal.border_strong)
            .child(
                div()
                    .w_full()
                    .pb(px(3.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.muted)
                            .child(t(lang, "Nhắc thành viên", "Mention member")),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(pal.faint)
                            .child(t(lang, "↑↓ chọn · Tab / Enter chèn", "↑↓ move · Tab / Enter select")),
                    ),
            );

        if include_all {
            let all_draft = format!("{base}@All ");
            let is_sel = selected_idx == 0;
            list = list.child(
                div()
                    .id("mn-all")
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .px(px(8.0))
                    .py(px(5.0))
                    .rounded(px(8.0))
                    .bg(if is_sel {
                        pal.accent_soft
                    } else {
                        gpui::transparent_black()
                    })
                    .border_1()
                    .border_color(if is_sel {
                        hexa(pal.accent_rgb, 0.35)
                    } else {
                        gpui::transparent_black()
                    })
                    .cursor_pointer()
                    .hover(move |s| s.bg(if is_sel { pal.accent_soft } else { pal.surface3 }))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.mention_sel_idx = 0;
                        this.mention_dismissed_at = None;
                        this.set_draft_and_focus(all_draft.clone(), window, cx);
                    }))
                    .child(
                        div()
                            .size(px(24.0))
                            .rounded_full()
                            .bg(pal.accent_soft)
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(pal.accent_fg)
                            .child("@"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(pal.accent_fg)
                                    .child("@All"),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(pal.muted)
                                    .truncate()
                                    .child(t(
                                        lang,
                                        "Nhắc tất cả thành viên trong nhóm",
                                        "Notify everyone in this group",
                                    )),
                            ),
                    ),
            );
        }

        for (idx, m) in members.iter().enumerate() {
            let item_pos = idx + usize::from(include_all);
            let is_sel = selected_idx == item_pos;
            let mname = m.name.clone();
            // Alias chỉ cho nhãn; `next_draft` giữ tên gốc.
            let label = self
                .store
                .read(cx)
                .alias_of(&m.uid, &m.global)
                .map_or_else(|| m.name.clone(), str::to_string);
            let next_draft = format!("{base}@{mname} ");
            let mut row = div()
                .id(SharedString::from(format!("mn-{idx}-{}", m.uid)))
                .flex()
                .items_center()
                .gap(px(8.0))
                .px(px(8.0))
                .py(px(5.0))
                .rounded(px(8.0))
                .bg(if is_sel {
                    pal.accent_soft
                } else {
                    gpui::transparent_black()
                })
                .border_1()
                .border_color(if is_sel {
                    hexa(pal.accent_rgb, 0.35)
                } else {
                    gpui::transparent_black()
                })
                .cursor_pointer()
                .hover(move |s| s.bg(if is_sel { pal.accent_soft } else { pal.surface3 }))
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.mention_sel_idx = 0;
                    this.mention_dismissed_at = None;
                    this.set_draft_and_focus(next_draft.clone(), window, cx);
                }))
                .child(render_avatar(
                    &self.store,
                    &m.avatar,
                    &label,
                    24.0,
                    false,
                    pal,
                    cx,
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(pal.text)
                        .truncate()
                        .child(label.clone()),
                );

            if m.admin {
                row = row.child(
                    div()
                        .px(px(6.0))
                        .py(px(1.0))
                        .rounded_full()
                        .bg(pal.accent_soft)
                        .text_color(pal.accent_fg)
                        .text_size(px(10.5))
                        .font_weight(FontWeight::MEDIUM)
                        .child(t(lang, "Trưởng nhóm", "Group owner")),
                );
            }
            list = list.child(row);
        }

        list.into_any_element()
    }

    /// Nút kẹp giấy: bấm mở menu nổi `Chọn tệp` / `Chọn thư mục` ngay phía trên nút.
    fn render_attach_button(&self, lang: Lang, pal: Palette, cx: &mut Context<Self>) -> AnyElement {
        let open = self.attach_menu_open;
        let gen = self.attach_menu_gen;
        let button = div()
            .id("tool-file")
            .size(px(30.0))
            .rounded(px(8.0))
            .bg(if open {
                pal.accent_soft
            } else {
                gpui::transparent_black()
            })
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .cursor_pointer()
            .hover(move |s| {
                s.bg(if open {
                    pal.accent_soft
                } else {
                    pal.hover_subtle
                })
            })
            .when(!open, |el| {
                el.tooltip(move |window, cx| {
                    Tooltip::new(t(lang, "Gửi tệp hoặc thư mục", "Send files or a folder"))
                        .build(window, cx)
                })
            })
            .on_click(cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                // Bấm đúng nút khi menu đang mở: `on_mouse_down_out` đã đóng trước, không mở lại.
                if this
                    .attach_menu_closed_at
                    .take()
                    .is_some_and(|at| at.elapsed() < Duration::from_millis(300))
                {
                    return;
                }
                this.attach_menu_open = !this.attach_menu_open;
                if this.attach_menu_open {
                    this.attach_menu_gen = this.attach_menu_gen.wrapping_add(1);
                }
                cx.notify();
            }))
            .child(icon(
                IconKind::Paperclip,
                17.0,
                if open { pal.accent_fg } else { pal.muted },
            ));

        let item = |id: &'static str,
                    kind: IconKind,
                    title: &'static str,
                    folder: bool,
                    cx: &mut Context<Self>|
         -> AnyElement {
            div()
                .id(id)
                .flex()
                .items_center()
                .gap(px(10.0))
                .px(px(9.0))
                .py(px(7.0))
                .rounded(px(8.0))
                .cursor_pointer()
                .hover(move |s| s.bg(pal.hover_subtle))
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.attach_menu_open = false;
                    cx.notify();
                    if folder {
                        chat_actions::pick_folder_and_send(this.store.clone(), cx);
                    } else {
                        chat_actions::pick_file(this.store.clone(), cx);
                    }
                }))
                .child(
                    div()
                        .size(px(26.0))
                        .flex_shrink_0()
                        .rounded(px(7.0))
                        .bg(pal.accent_soft)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon(kind, 15.0, pal.accent_fg)),
                )
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(pal.text)
                        .child(title),
                )
                .into_any_element()
        };

        let file_item = item(
            "attach-file",
            IconKind::File,
            t(lang, "Chọn tệp", "Choose files"),
            false,
            cx,
        );
        let folder_item = item(
            "attach-folder",
            IconKind::Folder,
            t(lang, "Chọn thư mục", "Choose folder"),
            true,
            cx,
        );

        let mut wrap = div().relative().flex_shrink_0().child(button);
        if open {
            let menu = div()
                .id("attach-menu")
                .absolute()
                .left(px(-4.0))
                .w(px(184.0))
                .p(px(5.0))
                .rounded(px(12.0))
                .bg(pal.glass)
                .border_1()
                .border_color(pal.border_strong)
                .shadow(vec![BoxShadow {
                    color: hexa(0x000000, if pal.is_dark { 0.44 } else { 0.14 }),
                    offset: point(px(0.0), px(6.0)),
                    blur_radius: px(22.0),
                    spread_radius: px(0.0),
                    inset: false,
                }])
                .flex()
                .flex_col()
                .gap(px(2.0))
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    if this.attach_menu_open {
                        this.attach_menu_open = false;
                        this.attach_menu_closed_at = Some(Instant::now());
                        cx.notify();
                    }
                }))
                .child(file_item)
                .child(folder_item)
                .with_animation(
                    ("composer-attach-menu-in", gen),
                    gpui::Animation::new(Duration::from_millis(140))
                        .with_easing(gpui::ease_out_quint()),
                    |el, delta| el.opacity(0.2 + 0.8 * delta).bottom(px(36.0 - (1.0 - delta) * 6.0)),
                );
            wrap = wrap.child(gpui::deferred(menu).with_priority(30));
        }
        wrap.into_any_element()
    }
    fn render_sticker_suggest_bar(
        &self,
        beside_emoji_picker: bool,
        lang: Lang,
        pal: Palette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let vw = logical(window.viewport_size().width);
        let max_stickers = if beside_emoji_picker {
            if vw > 100.0 && vw < 760.0 { 4 } else { 5 }
        } else if vw > 100.0 && vw < 580.0 {
            4
        } else if vw > 100.0 && vw < 820.0 {
            5
        } else {
            6
        };

        let mut card = div()
            .id("composer-sticker-suggest-card")
            .flex()
            .items_center()
            .gap(px(4.0))
            .pl(px(10.0))
            .pr(px(7.0))
            .py(px(5.0))
            .rounded(px(14.0))
            .bg(pal.glass)
            .border_1()
            .border_color(pal.border_strong)
            .shadow(vec![BoxShadow {
                color: hexa(0x000000, if pal.is_dark { 0.44 } else { 0.14 }),
                offset: point(px(0.0), px(6.0)),
                blur_radius: px(22.0),
                spread_radius: px(0.0),
                inset: false,
            }])
            .child(
                div()
                    .pr(px(4.0))
                    .text_size(px(11.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(pal.muted)
                    .flex_shrink_0()
                    .child(t(lang, "Gợi ý", "Suggest")),
            );

        for (idx, st) in self.suggested_stickers.iter().take(max_stickers).enumerate() {
            let sid = st.id;
            let cid = st.cat_id;
            let kind = st.kind;
            let url = st.thumb_src(130);
            let store_send = self.store.clone();
            let inst_key = format!("ss-{}-{idx}-{sid}", self.suggest_gen);
            card = card.child(
                div()
                    .id(SharedString::from(inst_key.clone()))
                    .size(px(46.0))
                    .rounded(px(10.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_shrink_0()
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.set_draft_and_focus(String::new(), window, cx);
                        this.suggested_stickers.clear();
                        this.suggest_kw_last = None;
                        media_actions::send_sticker_now(store_send.clone(), sid, cid, kind, cx);
                    }))
                    .child(crate::ui::common::render_picker_sticker_img(
                        &self.store,
                        &inst_key,
                        sid,
                        &url,
                        42.0,
                        pal,
                        cx,
                    )),
            );
        }

        // Nút đóng gọn bên phải để ẩn gợi ý cho từ khoá hiện tại mà không cần xoá chữ.
        card = card.child(
            div()
                .id("composer-sticker-suggest-close")
                .ml(px(2.0))
                .size(px(22.0))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .cursor_pointer()
                .hover(move |s| s.bg(pal.surface3))
                .tooltip(move |window, cx| {
                    Tooltip::new(t(lang, "Ẩn gợi ý", "Dismiss")).build(window, cx)
                })
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.suggest_dismissed_kw = this.suggest_kw_last.clone();
                    cx.notify();
                }))
                .child(icon(IconKind::Close, 11.5, pal.muted)),
        );

        let animated_card = card.with_animation(
            ("composer-sticker-suggest-in", self.suggest_gen),
            gpui::Animation::new(Duration::from_millis(170))
                .with_easing(gpui::ease_out_quint()),
            |el, delta| el.opacity(0.15 + 0.85 * delta).mb(px(-(1.0 - delta) * 8.0)),
        );

        // Neo nổi tuyệt đối ngay trên vỏ composer — KHÔNG làm thay đổi chiều cao composer.
        // Khi Emoji Picker đang mở bên trái (`beside_emoji_picker`): neo gọn sát mép phải với priority 22
        // để hiện bổ sung ngay khi chọn emoji mà KHÔNG che lưới Emoji.
        let mut overlay = div()
            .id("composer-sticker-suggest-overlay")
            .absolute()
            .bottom_full()
            .pb(px(6.0))
            .occlude()
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(animated_card);
        if beside_emoji_picker {
            overlay = overlay.right(px(16.0));
        } else {
            overlay = overlay.left(px(16.0));
        }
        gpui::deferred(overlay).with_priority(22).into_any_element()
    }

    fn render_fmt_toolbar(
        &self,
        draft: &str,
        fmt: &ComposerFmt,
        lang: Lang,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let sel = self.draft_input.read(cx).selected_range();
        let (active_st, active_list) = fmt.active_style_for_range(draft, sel);

        let fmt_btn = |id: &'static str,
                       tooltip: &'static str,
                       active: bool,
                       child_el: AnyElement,
                       on_click: Box<dyn Fn(&mut Window, &mut App)>|
         -> AnyElement {
            let bg = if active {
                pal.accent_soft
            } else {
                gpui::transparent_black()
            };
            let fg = if active { pal.accent_fg } else { pal.text2 };
            div()
                .id(id)
                .min_w(px(26.0))
                .h(px(26.0))
                .px(px(6.0))
                .rounded(px(6.0))
                .bg(bg)
                .text_color(fg)
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(move |s| {
                    s.bg(if active {
                        pal.accent_soft
                    } else {
                        pal.surface3
                    })
                })
                .tooltip(move |window, cx| Tooltip::new(tooltip).build(window, cx))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    on_click(window, cx);
                })
                .child(child_el)
                .into_any_element()
        };

        let sep = || -> AnyElement {
            div()
                .w(px(1.0))
                .h(px(16.0))
                .mx(px(2.0))
                .bg(pal.border_strong)
                .flex_shrink_0()
                .into_any_element()
        };

        let st_b = self.store.clone();
        let st_i = self.store.clone();
        let st_u = self.store.clone();
        let st_s = self.store.clone();
        let st_f13 = self.store.clone();
        let st_f18 = self.store.clone();
        let st_l1 = self.store.clone();
        let st_l2 = self.store.clone();
        let st_clr = self.store.clone();
        let st_code = self.store.clone();
        let in_code = self.draft_input.clone();
        let in_b = self.draft_input.clone();
        let in_i = self.draft_input.clone();
        let in_u = self.draft_input.clone();
        let in_s = self.draft_input.clone();
        let in_f13 = self.draft_input.clone();
        let in_f18 = self.draft_input.clone();
        let in_l1 = self.draft_input.clone();
        let in_l2 = self.draft_input.clone();
        let in_clr = self.draft_input.clone();

        let mut colors_row = div().flex().items_center().gap(px(4.0));
        for &(hex_code, vi, en, rgb_opt) in FMT_COLORS {
            let is_on = match (hex_code.is_empty(), active_st.color.as_deref()) {
                (true, None) => true,
                (false, Some(c)) => c == hex_code,
                _ => false,
            };
            let dot_color = match rgb_opt {
                Some(v) => hex(v),
                None => pal.text,
            };
            let color_tip = t(lang, vi, en);
            let st_c = self.store.clone();
            let in_c = self.draft_input.clone();
            let val = if hex_code.is_empty() {
                None
            } else {
                Some(hex_code.to_string())
            };
            colors_row = colors_row.child(
                div()
                    .id(SharedString::from(format!("fmt-c-{hex_code}")))
                    .size(px(20.0))
                    .rounded_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .border_2()
                    .border_color(if is_on {
                        pal.accent
                    } else {
                        gpui::transparent_black()
                    })
                    .cursor_pointer()
                    .tooltip(move |window, cx| Tooltip::new(color_tip).build(window, cx))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        Self::apply_fmt_op(&st_c, &in_c, FmtOp::SetColor(val.clone()), cx);
                    })
                    .child(div().size(px(12.0)).rounded_full().bg(dot_color)),
            );
        }

        let bar = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(3.0))
            .px(px(10.0))
            .py(px(5.0))
            .bg(pal.panel2)
            .border_b_1()
            .border_color(pal.border)
            // B / I / U / S (áp riêng lên vùng bôi đen hoặc chữ sắp gõ)
            .child(fmt_btn(
                "fmt-bold",
                t(lang, "In đậm (vùng bôi đen hoặc chữ sắp gõ)", "Bold (selection or next text)"),
                active_st.bold,
                div()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::BOLD)
                    .child("B")
                    .into_any_element(),
                Box::new(move |_, cx| Self::apply_fmt_op(&st_b, &in_b, FmtOp::ToggleBold, cx)),
            ))
            .child(fmt_btn(
                "fmt-italic",
                t(lang, "In nghiêng (vùng bôi đen hoặc chữ sắp gõ)", "Italic (selection or next text)"),
                active_st.italic,
                div()
                    .text_size(px(12.5))
                    .italic()
                    .child("I")
                    .into_any_element(),
                Box::new(move |_, cx| Self::apply_fmt_op(&st_i, &in_i, FmtOp::ToggleItalic, cx)),
            ))
            .child(fmt_btn(
                "fmt-underline",
                t(lang, "Gạch chân (vùng bôi đen hoặc chữ sắp gõ)", "Underline (selection or next text)"),
                active_st.underline,
                div()
                    .text_size(px(12.5))
                    .underline()
                    .child("U")
                    .into_any_element(),
                Box::new(move |_, cx| Self::apply_fmt_op(&st_u, &in_u, FmtOp::ToggleUnderline, cx)),
            ))
            .child(fmt_btn(
                "fmt-strike",
                t(lang, "Gạch ngang (vùng bôi đen hoặc chữ sắp gõ)", "Strikethrough (selection or next text)"),
                active_st.strike,
                div()
                    .text_size(px(12.5))
                    .line_through()
                    .child("S")
                    .into_any_element(),
                Box::new(move |_, cx| Self::apply_fmt_op(&st_s, &in_s, FmtOp::ToggleStrike, cx)),
            ))
            .child(fmt_btn(
                "fmt-code",
                t(
                    lang,
                    "Mã nguồn (Ctrl+Shift+M). Chọn nhiều dòng để tạo khối mã.",
                    "Code (Ctrl+Shift+M). Select multiple lines for a code block.",
                ),
                false,
                div()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("</>")
                    .into_any_element(),
                Box::new(move |window, cx| Self::toggle_code(&st_code, &in_code, window, cx)),
            ))
            .child(sep())
            // Cỡ chữ định dạng văn bản: Nhỏ `A-` (`f_13`) / Lớn `A+` (`f_18`)
            .child(fmt_btn(
                "fmt-sz-13",
                t(lang, "Chữ nhỏ (chuẩn Zalo f_13)", "Small text (Zalo f_13)"),
                active_st.font_size == Some(13),
                div()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("A-")
                    .into_any_element(),
                Box::new(move |_, cx| Self::apply_fmt_op(&st_f13, &in_f13, FmtOp::ToggleFontSize(13), cx)),
            ))
            .child(fmt_btn(
                "fmt-sz-18",
                t(lang, "Chữ lớn (chuẩn Zalo f_18)", "Large text (Zalo f_18)"),
                active_st.font_size == Some(18),
                div()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::BOLD)
                    .child("A+")
                    .into_any_element(),
                Box::new(move |_, cx| Self::apply_fmt_op(&st_f18, &in_f18, FmtOp::ToggleFontSize(18), cx)),
            ))
            .child(sep())
            // Colors
            .child(colors_row)
            .child(sep())
            // List modes độc lập từng dòng: Bullet (`lst_1` = •≡) / Numbered (`lst_2` = 1.)
            .child(fmt_btn(
                "fmt-lst-bullet",
                t(lang, "Danh sách dấu chấm cho dòng hiện tại (• )", "Bulleted list for current line (• )"),
                active_list == Some(1),
                div()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .child("•≡")
                    .into_any_element(),
                Box::new(move |window, cx| Self::toggle_fmt_list(&st_l1, &in_l1, 1, window, cx)),
            ))
            .child(fmt_btn(
                "fmt-lst-number",
                t(lang, "Danh sách đánh số cho dòng hiện tại (1. )", "Numbered list for current line (1. )"),
                active_list == Some(2),
                div()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("1.")
                    .into_any_element(),
                Box::new(move |window, cx| Self::toggle_fmt_list(&st_l2, &in_l2, 2, window, cx)),
            ))
            // Quick symbols toggle
            .child(
                div()
                    .id("fmt-sym-toggle")
                    .min_w(px(26.0))
                    .h(px(26.0))
                    .px(px(6.0))
                    .rounded(px(6.0))
                    .bg(if self.show_symbols {
                        pal.accent_soft
                    } else {
                        gpui::transparent_black()
                    })
                    .text_color(if self.show_symbols {
                        pal.accent_fg
                    } else {
                        pal.text2
                    })
                    .text_size(px(13.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3))
                    .tooltip(move |window, cx| {
                        Tooltip::new(t(lang, "Ký hiệu nhanh", "Quick symbols")).build(window, cx)
                    })
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.show_symbols = !this.show_symbols;
                        cx.notify();
                    }))
                    .child("★"),
            )
            // Clear formatting (vùng đang chọn hoặc toàn bộ nếu không bôi đen)
            .child(fmt_btn(
                "fmt-clear",
                t(lang, "Xoá định dạng (vùng chọn / tất cả)", "Clear formatting (selection / all)"),
                false,
                div()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(pal.muted)
                    .child("Tx")
                    .into_any_element(),
                Box::new(move |_, cx| {
                    Self::clear_fmt_selection(&st_clr, &in_clr, cx);
                }),
            ));

        let mut wrap = div().flex().flex_col().child(bar);

        if self.show_symbols {
            let mut sym_row = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(4.0))
                .px(px(10.0))
                .py(px(5.0))
                .bg(pal.panel2)
                .border_b_1()
                .border_color(pal.border);
            for (idx, &sym) in QUICK_SYMBOLS.iter().enumerate() {
                let ins = format!("{sym} ");
                sym_row = sym_row.child(
                    div()
                        .id(SharedString::from(format!("fmt-sym-{idx}")))
                        .size(px(26.0))
                        .rounded(px(6.0))
                        .bg(pal.surface2)
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(13.5))
                        .text_color(pal.text)
                        .cursor_pointer()
                        .hover(move |s| s.bg(pal.surface3))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            let updated = this.draft_input.update(cx, |s, cx| {
                                s.insert(ins.clone(), window, cx);
                                s.focus(window, cx);
                                s.value().to_string()
                            });
                            this.store.update(cx, |s, cx| {
                                let prev = std::mem::replace(&mut s.draft, updated);
                                s.composer_fmt.sync_text_edit(&prev, &s.draft);
                                s.rich_styles_json = s.composer_fmt.to_zalo_styles_json(&s.draft);
                                s.sync_active_draft(chat_actions::now_ms());
                                cx.notify();
                            });
                            sync_editor_decorations(&this.store, &this.draft_input, cx);
                        }))
                        .child(sym),
                );
            }
            wrap = wrap.child(sym_row);
        }

        wrap.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_action_row(
        &self,
        picker_open: bool,
        pick_tab: usize,
        fmt_open: bool,
        send_on_enter: bool,
        lang: Lang,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tool_btn = |id: &'static str,
                        tooltip: &'static str,
                        kind: IconKind,
                        active: bool,
                        on_click: Box<dyn Fn(&mut Window, &mut App)>|
         -> AnyElement {
            let bg = if active {
                pal.accent_soft
            } else {
                gpui::transparent_black()
            };
            let fg = if active { pal.accent_fg } else { pal.muted };
            div()
                .id(id)
                .size(px(30.0))
                .rounded(px(8.0))
                .bg(bg)
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .cursor_pointer()
                .hover(move |s| {
                    s.bg(if active {
                        pal.accent_soft
                    } else {
                        pal.hover_subtle
                    })
                })
                .tooltip(move |window, cx| Tooltip::new(tooltip).build(window, cx))
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    on_click(window, cx);
                })
                .child(icon(kind, 17.0, fg))
                .into_any_element()
        };

        let store_img = self.store.clone();
        let store_card = self.store.clone();

        let kbd_hint = if send_on_enter {
            t(
                lang,
                "Enter gửi · Shift+Enter xuống dòng",
                "Enter to send · Shift+Enter for new line",
            )
        } else {
            t(
                lang,
                "Ctrl+Enter gửi · Enter xuống dòng",
                "Ctrl+Enter to send · Enter for new line",
            )
        };

        // Thanh công cụ khung soạn tin:
        // ĐÚNG 4 nút: Biểu cảm gộp (Emoji · Sticker · GIF), Gửi ảnh, Gửi tệp, Định dạng Aa + gợi ý phím tắt bên phải.
        div()
            .flex()
            .items_center()
            .gap(px(2.0))
            .px(px(8.0))
            .pt(px(5.0))
            .pb(px(4.0))
            .border_b_1()
            .border_color(pal.line_soft)
            // 1. Nút biểu cảm gộp duy nhất (Emoji · Sticker · GIF)
            .child(
                div()
                    .id("tool-picker")
                    .size(px(30.0))
                    .rounded(px(8.0))
                    .bg(if picker_open {
                        pal.accent_soft
                    } else {
                        gpui::transparent_black()
                    })
                    .when(picker_open, |el| {
                        el.border_1().border_color(pal.accent_border)
                    })
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_shrink_0()
                    .cursor_pointer()
                    .hover(move |s| {
                        s.bg(if picker_open {
                            pal.accent_soft
                        } else {
                            pal.hover_subtle
                        })
                    })
                    .tooltip(move |window, cx| {
                        Tooltip::new(t(lang, "Emoji, Sticker & GIF", "Emoji, Stickers & GIFs"))
                            .build(window, cx)
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, _cx| {
                            this.dismissed_picker_tab = if picker_open {
                                Some((pick_tab, Instant::now()))
                            } else {
                                None
                            };
                        }),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        if this
                            .dismissed_picker_tab
                            .take()
                            .is_some_and(|(_, at)| at.elapsed() < Duration::from_millis(400))
                        {
                            this.store.update(cx, |s, cx| {
                                if s.sticker_open {
                                    s.sticker_open = false;
                                    cx.notify();
                                }
                            });
                        } else {
                            let cur_tab = this.store.read(cx).pick_tab;
                            media_actions::open_picker(this.store.clone(), cur_tab, cx);
                        }
                    }))
                    .child(icon(
                        IconKind::Smile,
                        17.0,
                        if picker_open { pal.accent_fg } else { pal.muted },
                    )),
            )
            // 2. Gửi ảnh (chọn nhiều)
            .child(tool_btn(
                "tool-image",
                t(lang, "Gửi hình ảnh", "Send images"),
                IconKind::Image,
                false,
                Box::new(move |_, cx| {
                    chat_actions::pick_image(store_img.clone(), cx);
                }),
            ))
            // 3. Gửi tệp / thư mục (menu chọn)
            .child(self.render_attach_button(lang, pal, cx))
            // 3b. Gửi danh thiếp
            .child(tool_btn(
                "tool-contact-card",
                t(lang, "Gửi danh thiếp", "Send contact card"),
                IconKind::Contacts,
                false,
                Box::new(move |_, cx| {
                    chat_actions::open_send_card(store_card.clone(), cx);
                }),
            ))
            // 4. Định dạng tin nhắn Aa
            .child(
                div()
                    .id("tool-fmt-aa")
                    .h(px(30.0))
                    .px(px(7.0))
                    .rounded(px(8.0))
                    .bg(if fmt_open {
                        pal.accent_soft
                    } else {
                        gpui::transparent_black()
                    })
                    .when(fmt_open, |el| {
                        el.border_1().border_color(pal.accent_border)
                    })
                    .text_color(if fmt_open { pal.accent_fg } else { pal.muted })
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_shrink_0()
                    .cursor_pointer()
                    .hover(move |s| {
                        s.bg(if fmt_open {
                            pal.accent_soft
                        } else {
                            pal.hover_subtle
                        })
                    })
                    .tooltip(move |window, cx| {
                        Tooltip::new(t(lang, "Định dạng tin nhắn", "Format message"))
                            .build(window, cx)
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        let next = !this.store.read(cx).composer_fmt_open;
                        if !next {
                            this.show_symbols = false;
                            this.store.update(cx, |s, cx| {
                                s.composer_fmt.clear();
                                s.rich_styles_json = None;
                                s.composer_fmt_open = false;
                                s.persist_composer_fmt_prefs();
                                cx.notify();
                            });
                            sync_editor_decorations(&this.store, &this.draft_input, cx);
                        } else {
                            this.store.update(cx, |s, cx| {
                                s.composer_fmt_open = true;
                                s.rich_styles_json = s.composer_fmt.to_zalo_styles_json(&s.draft);
                                s.persist_composer_fmt_prefs();
                                cx.notify();
                            });
                            sync_editor_decorations(&this.store, &this.draft_input, cx);
                        }
                        this.focus_draft(window, cx);
                    }))
                    .child("Aa"),
            )
            .child(div().flex_1())
            .child(
                div()
                    .pr(px(4.0))
                    .text_size(px(10.0))
                    .text_color(pal.faint)
                    .whitespace_nowrap()
                    .child(kbd_hint),
            )
            .into_any_element()
    }
}

impl Render for ComposerView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_textarea_settings(window, cx);
        // Bộ sprite Zalo nạp trễ hơn nháp khôi phục: dựng lại token emoji đúng một lần sau render khi không bật IME.
        if !self.emoji_tokens_synced
            && api::emoji_pos(":D").is_some()
            && !self.draft_input.read(cx).is_composing()
        {
            self.emoji_tokens_synced = true;
            let draft_in = self.draft_input.clone();
            cx.defer(move |cx| {
                sync_composer_emoji_tokens(&draft_in, cx);
            });
        }

        let (
            lang,
            theme_name,
            draft,
            pending_att,
            picker_open,
            pick_tab,
            fmt_open,
            fmt,
            send_on_enter,
            is_group,
            send_locked,
            group_members,
            reply_to,
        ) = {
            let s = self.store.read(cx);
            let active_thread = s.active_thread();
            let grp = active_thread.map(|t| t.group).unwrap_or(false);
            (
                s.lang(),
                s.shell_settings.theme.clone(),
                s.draft.clone(),
                s.pending_attachments.clone(),
                s.sticker_open,
                s.pick_tab,
                s.composer_fmt_open,
                s.composer_fmt.clone(),
                s.shell_settings.send_on_enter,
                grp,
                s.is_active_group_send_locked(),
                s.group_info.members.clone(),
                s.reply_to.clone(),
            )
        };

        let pal = palette(&theme_name);

        if send_locked {
            return div()
                .id("composer-locked-wrap")
                .w_full()
                .flex()
                .flex_col()
                .flex_shrink_0()
                .px(px(16.0))
                .pt(px(4.0))
                .pb(px(12.0))
                .bg(pal.chat_bg)
                .child(
                    div()
                        .id("composer-locked-banner")
                        .w_full()
                        .min_h(px(48.0))
                        .px(px(16.0))
                        .py(px(12.0))
                        .rounded(px(16.0))
                        .bg(pal.composer_bg)
                        .border_1()
                        .border_color(pal.border_strong)
                        .flex()
                        .items_center()
                        .justify_center()
                        .gap(px(8.0))
                        .child(icon(IconKind::Lock, 15.0, pal.muted))
                        .child(
                            div()
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(pal.muted)
                                .child(t(
                                    lang,
                                    "Chỉ trưởng/phó nhóm được gửi tin nhắn vào nhóm này",
                                    "Only group owners and admins can send messages in this group",
                                )),
                        ),
                )
                .into_any_element();
        }
        let can_send = !draft.trim().is_empty() || !pending_att.is_empty();

        let mention_aliases = self.store.read(cx).user_aliases.clone();
        let mention_ctx =
            compute_mention_candidates(&draft, is_group, &group_members, &mention_aliases);
        if let Some((at_pos, ref q, include_all, ref list)) = mention_ctx {
            let query_key = format!("{at_pos}:{q}");
            if self.mention_last_query != query_key {
                self.mention_last_query = query_key;
                self.mention_sel_idx = 0;
                if self.mention_dismissed_at.is_some_and(|d| d != at_pos) {
                    self.mention_dismissed_at = None;
                }
            }
            let total = usize::from(include_all) + list.len();
            if total > 0 && self.mention_sel_idx >= total {
                self.mention_sel_idx = 0;
            }
        } else {
            self.mention_sel_idx = 0;
            self.mention_last_query.clear();
            self.mention_dismissed_at = None;
        }
        let mention_ctx = mention_ctx.filter(|(at_pos, _, _, _)| self.mention_dismissed_at != Some(*at_pos));

        let store_paste = self.store.clone();
        let input_paste = self.draft_input.clone();
        let view_paste = cx.entity().downgrade();
        let store_send = self.store.clone();
        let store_like = self.store.clone();

        let is_focused = self.draft_input.focus_handle(cx).is_focused(window);

        let st_comp_hov = self.store.clone();
        let mut root = div()
            .id("composer-wrap")
            .relative()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .flex_shrink_0()
            .px(px(16.0))
            .pt(px(4.0))
            .pb(px(12.0))
            .on_hover(move |hovered, _, cx| {
                if *hovered {
                    crate::ui::bubbles::clear_msg_hover(&st_comp_hov, cx);
                }
            })
            .capture_key_down(cx.listener(Self::handle_capture_key_down))
            // Chặn trực tiếp GPUI actions của `Textarea` ở pha capture (giống `list_popup.rs`
            // trong `gpui-component`) để ↑/↓ đổi người, Tab/Enter chọn người mà KHÔNG gửi nhầm tin nhắn!
            .capture_action(cx.listener(|this, _: &MoveUp, _window, cx| {
                if this.move_mention_selection(-1, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &MoveDown, _window, cx| {
                if this.move_mention_selection(1, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, act: &Enter, window, cx| {
                if !act.shift && !act.secondary && this.try_accept_active_mention(window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &IndentInline, window, cx| {
                if this.try_accept_active_mention(window, cx) {
                    cx.stop_propagation();
                    return;
                }
                // Tab đã bind sẵn `IndentInline` trong Textarea; phải xử lý list depth
                // ở đây vì action chạy trước raw `capture_key_down`.
                if this.indent_current_list_line(1, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &OutdentInline, window, cx| {
                if this.indent_current_list_line(-1, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &Indent, window, cx| {
                if this.try_accept_active_mention(window, cx) {
                    cx.stop_propagation();
                    return;
                }
                if this.indent_current_list_line(1, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &Outdent, window, cx| {
                if this.indent_current_list_line(-1, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &Escape, _window, cx| {
                if this.dismiss_active_mention(cx) {
                    cx.stop_propagation();
                }
            }));

        // Gợi ý @mention trong nhóm (hỗ trợ cả @All + chọn nhanh bằng ↑↓ / Tab / Enter).
        if let Some((at_pos, _q, include_all, members)) = mention_ctx {
            root = root.child(self.render_mention_popup(
                &draft,
                at_pos,
                include_all,
                &members,
                self.mention_sel_idx,
                lang,
                pal,
                cx,
            ));
        }

        // Gợi ý sticker dạng thẻ nổi overlay (hiện cả khi đang mở Emoji Picker để bổ sung ngay khi chọn emoji!).
        let beside_emoji_picker = picker_open && pick_tab == 1;
        if (!picker_open || beside_emoji_picker)
            && !self.suggested_stickers.is_empty()
            && self.suggest_kw_last.is_some()
            && self.suggest_dismissed_kw != self.suggest_kw_last
        {
            root = root.child(self.render_sticker_suggest_bar(
                beside_emoji_picker,
                lang,
                pal,
                window,
                cx,
            ));
        }

        // Thanh trả lời tin nhắn (`reply_to`).
        if let Some(ref reply) = reply_to {
            root = root.child(self.render_reply_bar(reply, lang, pal, cx));
        }

        // Thanh xem trước ảnh / tệp chờ gửi (`pending_attachments`).
        if !pending_att.is_empty() {
            root = root.child(self.render_attachments_strip(&pending_att, lang, pal, cx));
        }

        // Vỏ 2 tầng nổi (floating card) trên nền đồng màu `pal.chat_bg`, viền sáng + glow khi focus:
        let mut shell = div()
            .id("composer-shell")
            .w_full()
            .occlude()
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .flex()
            .flex_col()
            .rounded(px(16.0))
            .bg(if super::wallpaper::visible(self.store.read(cx)) {
                gpui::Hsla { a: 1.0, ..pal.composer_bg }
            } else {
                pal.composer_bg
            })
            .border_1()
            .border_color(if is_focused {
                if pal.is_dark {
                    hexa(0x3b9eff, 0.80)
                } else {
                    pal.accent
                }
            } else {
                pal.border_strong
            })
            .shadow(if is_focused {
                vec![
                    BoxShadow {
                        color: hexa(pal.accent_rgb, if pal.is_dark { 0.30 } else { 0.18 }),
                        offset: point(px(0.0), px(0.0)),
                        blur_radius: px(14.0),
                        spread_radius: px(1.0),
                        inset: false,
                    },
                    BoxShadow {
                        color: hexa(0x000000, if pal.is_dark { 0.34 } else { 0.08 }),
                        offset: point(px(0.0), px(4.0)),
                        blur_radius: px(16.0),
                        spread_radius: px(0.0),
                        inset: false,
                    },
                ]
            } else {
                vec![BoxShadow {
                    color: hexa(0x000000, if pal.is_dark { 0.32 } else { 0.08 }),
                    offset: point(px(0.0), px(4.0)),
                    blur_radius: px(16.0),
                    spread_radius: px(0.0),
                    inset: false,
                }]
            })
            .overflow_hidden()
            .child(self.render_action_row(
                picker_open,
                pick_tab,
                fmt_open,
                send_on_enter,
                lang,
                pal,
                cx,
            ));

        if fmt_open {
            shell = shell.child(self.render_fmt_toolbar(&draft, &fmt, lang, pal, cx));
        }

        // Vùng nhập liệu chính (`Editor` hỗ trợ `TextDecoration` trực tiếp ngay trên từng chữ:
        // màu sắc, in đậm, in nghiêng, gạch chân, gạch ngang và danh sách `• ` / `1. ` ngay tại chỗ).
        let uniform_font_px = if !draft.is_empty()
            && fmt.spans.len() == 1
            && fmt.spans[0].start == 0
            && fmt.spans[0].end == draft.len()
        {
            fmt.spans[0].style.font_size.map(|v| v as f32).unwrap_or(14.0)
        } else {
            14.0
        };
        let st_tok = self.store.clone();
        let tok_size_px = (uniform_font_px * 1.32).round().clamp(18.0, 24.0);
        let tok_sel_bg = pal.accent_soft;
        let tok_fallback_fg = pal.text;
        let ta = Textarea::new(&self.draft_input)
            .font_family(cx.theme().font_family.clone())
            .text_size(px(uniform_font_px))
            .line_height(px((uniform_font_px * 1.42).round()))
            .appearance(false)
            .bordered(false)
            .token(move |ctx: &InlineTokenContext, _window, cx| {
                let pos = ctx.token().id().as_ref();
                let cell = request_emoji_for_store(&st_tok, pos, cx);
                let mut chip = div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(4.0))
                    .when(ctx.is_selected(), |d| d.bg(tok_sel_bg));
                if let Some(cell) = cell {
                    chip = chip.size(px(tok_size_px)).child(
                        img(ImageSource::Render(cell))
                            .size(px(tok_size_px))
                            .object_fit(ObjectFit::Contain),
                    );
                } else {
                    chip = chip
                        .text_color(tok_fallback_fg)
                        .child(ctx.token().label().clone());
                }
                chip
            })
            .on_paste(move |clipboard, window, cx| {
                let mut ext_paths: Vec<String> = Vec::new();
                let mut has_image = false;
                for entry in clipboard.entries() {
                    match entry {
                        ClipboardEntry::ExternalPaths(ep) => {
                            for p in ep.paths() {
                                let s = p.to_string_lossy().to_string();
                                if !s.is_empty() {
                                    ext_paths.push(s);
                                }
                            }
                        }
                        ClipboardEntry::Image(_) => {
                            has_image = true;
                        }
                        ClipboardEntry::String(_) => {}
                    }
                }
                if !ext_paths.is_empty() {
                    chat_actions::queue_pending_files(store_paste.clone(), ext_paths, cx);
                    return true;
                }
                let plain_opt = clipboard.text().filter(|t| !t.is_empty());
                if has_image || plain_opt.is_none() {
                    chat_actions::paste_clipboard_media(store_paste.clone(), false, cx);
                    return true;
                }
                // Chế độ Rich Text (`Aa`): giữ nguyên định dạng từ nguồn ngoài (HTML hoặc Markdown)
                // thay vì dán chữ thuần làm mất in đậm/nghiêng/gạch chân/màu/danh sách.
                if store_paste.read(cx).composer_fmt_open
                    && !plain_opt.as_deref().is_some_and(|v| !crate::message_code::spans(v).is_empty())
                {
                    let parsed = crate::app::read_clipboard_html()
                        .and_then(|html| crate::app::types::parse_html_to_rich_paste(&html))
                        .or_else(|| {
                            plain_opt
                                .as_deref()
                                .and_then(crate::app::types::parse_markdown_to_rich_paste)
                        });
                    if let Some(rich_paste) = parsed {
                        let old_text = input_paste.read(cx).value().to_string();
                        let sel = input_paste.read(cx).selected_range();
                        let (new_text, cursor_off) = store_paste.update(cx, |s, cx| {
                            let res = s.composer_fmt.insert_rich_paste(&old_text, sel, &rich_paste);
                            s.draft = res.0.clone();
                            s.rich_styles_json = s.composer_fmt.to_zalo_styles_json(&s.draft);
                            s.sync_active_draft(chat_actions::now_ms());
                            cx.notify();
                            res
                        });
                        let _ = view_paste.update(cx, |this, _| {
                            this.suppress_change = true;
                        });
                        input_paste.update(cx, |inp, cx| {
                            inp.set_value(new_text, window, cx);
                            let safe_off = cursor_off.min(inp.text().len());
                            let pos = inp.text().offset_to_position(safe_off);
                            inp.set_cursor_position(pos, window, cx);
                        });
                        let _ = view_paste.update(cx, |this, _| {
                            this.suppress_change = false;
                        });
                        sync_editor_decorations(&store_paste, &input_paste, cx);
                        return true;
                    }
                }
                false
            });

        let textarea_wrap = div().flex_1().min_w_0().px(px(2.0)).py(px(1.0)).child(ta);

        // Nút Gửi ("Soft Squircle Gem"): gradient 135° đồng bộ theo màu Primary + mũi tên đối lập màu (`pal.accent_ink`)
        let right_btn: AnyElement = if can_send {
            let g0 = pal.accent_grad_start;
            let g1 = pal.accent_grad_end;
            let gh0 = pal.accent_grad_hover_start;
            let gh1 = pal.accent_grad_hover_end;
            let border_tint = if crate::ui::theme::contrast_ink_rgb(pal.accent_rgb) == 0xffffff {
                hexa(0xffffff, 0.24)
            } else {
                hexa(0x0b1220, 0.16)
            };
            div()
                .id("composer-send-btn")
                .size(px(34.0))
                .rounded(px(10.0))
                .bg(linear_gradient(
                    135.0,
                    linear_color_stop(g0, 0.0),
                    linear_color_stop(g1, 1.0),
                ))
                .border_1()
                .border_color(border_tint)
                .shadow(vec![BoxShadow {
                    color: hexa(pal.accent_rgb, if pal.is_dark { 0.42 } else { 0.28 }),
                    offset: point(px(0.0), px(3.0)),
                    blur_radius: px(10.0),
                    spread_radius: px(0.0),
                    inset: false,
                }])
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .cursor_pointer()
                .hover(move |s| {
                    s.bg(linear_gradient(
                        135.0,
                        linear_color_stop(gh0, 0.0),
                        linear_color_stop(gh1, 1.0),
                    ))
                })
                .active(|s| s.opacity(0.88))
                .tooltip(move |window, cx| {
                    Tooltip::new(t(lang, "Gửi tin nhắn", "Send message")).build(window, cx)
                })
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    chat_actions::send_text_now(store_send.clone(), cx);
                })
                .child(icon(IconKind::Send, 17.0, pal.accent_ink))
                .into_any_element()
        } else {
            div()
                .id("composer-like-btn")
                .size(px(34.0))
                .rounded_full()
                .bg(pal.accent_soft)
                .border_1()
                .border_color(pal.accent_border)
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .cursor_pointer()
                .hover(move |s| s.bg(hexa(pal.accent_rgb, 0.26)))
                .tooltip(move |window, cx| {
                    Tooltip::new(t(lang, "Gửi nhanh lượt thích", "Send quick like"))
                        .build(window, cx)
                })
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    chat_actions::send_quick_like(store_like.clone(), cx);
                })
                .child(icon(IconKind::Like, 16.5, pal.accent_fg))
                .into_any_element()
        };

        shell = shell.child(
            div()
                .flex()
                .items_end()
                .gap(px(6.0))
                .pl(px(11.0))
                .pr(px(7.0))
                .pt(px(5.0))
                .pb(px(6.0))
                .child(textarea_wrap)
                .child(right_btn),
        );

        root = root.child(shell);

        root.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trailing_mention_query_parses_valid_mentions() {
        assert_eq!(trailing_mention_query("@"), Some((0, "")));
        assert_eq!(trailing_mention_query("@An"), Some((0, "An")));
        assert_eq!(trailing_mention_query("Chào @Tuấn"), Some((6, "Tuấn")));
        assert_eq!(trailing_mention_query("email@domain.com"), None);
        assert_eq!(trailing_mention_query("không có mention"), None);
        assert_eq!(trailing_mention_query("@a\nb"), None);
    }

    #[test]
    fn trailing_shortcode_query_detects_colon_prefix_only() {
        assert_eq!(trailing_shortcode_query(":gri"), Some((0, "gri")));
        assert_eq!(trailing_shortcode_query("Chào :fir"), Some((6, "fir")));
        assert_eq!(trailing_shortcode_query("12:30"), None);
        assert_eq!(trailing_shortcode_query(":30"), None);
        assert_eq!(trailing_shortcode_query("https://zalo.me"), None);
        assert_eq!(trailing_shortcode_query(":fire:"), None);
        assert_eq!(trailing_shortcode_query("hello :"), None);
    }

    #[test]
    fn sticker_suggest_keyword_matches_common_phrases() {
        assert_eq!(sticker_suggest_keyword("ok").as_deref(), Some("ok"));
        assert_eq!(sticker_suggest_keyword("Cảm ơn anh").as_deref(), Some("cảm ơn"));
        assert_eq!(sticker_suggest_keyword("cam on nhieu").as_deref(), Some("cảm ơn"));
        assert_eq!(sticker_suggest_keyword("haha buồn cười").as_deref(), Some("cười"));
        // Chuyển sang cụm từ mới ở cuối câu -> gợi ý đổi sang cụm mới (không kẹt "xin chào").
        assert_eq!(
            sticker_suggest_keyword("Chào anh, cảm ơn anh").as_deref(),
            Some("cảm ơn")
        );
        // Gõ qua từ cũ sang cụm trung tính dài -> tự ẩn gợi ý cũ.
        assert_eq!(
            sticker_suggest_keyword("Chào anh hôm nay mình gửi file báo cáo cho anh xem"),
            None
        );
        // Câu dài >36 ký tự nhưng kết thúc bằng cụm có cảm xúc -> vẫn gợi ý đúng cụm cuối!
        assert_eq!(
            sticker_suggest_keyword("Hôm nay làm xong hết báo cáo rồi mệt quá đi ngủ thôi").as_deref(),
            Some("ngủ")
        );
        // Emoji cuối câu kích hoạt ngay; gõ chữ sau emoji thì chuyển sang cụm chữ mới.
        assert_eq!(sticker_suggest_keyword("chào 😂").as_deref(), Some("cười"));
        assert_eq!(sticker_suggest_keyword("😂 cảm ơn").as_deref(), Some("cảm ơn"));
        // Chặn URL / @mention / :shortcode:
        assert_eq!(sticker_suggest_keyword("https://zalo.me/ok"), None);
        assert_eq!(sticker_suggest_keyword("Chào @An"), None);
        assert_eq!(sticker_suggest_keyword(":ok"), None);
    }

    #[test]
    fn sticker_suggest_keyword_handles_ascii_emoticons_kept_in_draft() {
        // Emoticon ASCII giữ nguyên trong nháp (icon chỉ vẽ inline) vẫn phải gợi ý sticker.
        assert_eq!(sticker_suggest_keyword("haha :D").as_deref(), Some("cười"));
        assert_eq!(sticker_suggest_keyword("buồn quá :(").as_deref(), Some("buồn"));
        assert_eq!(sticker_suggest_keyword("yêu <3").as_deref(), Some("yêu"));
        assert_eq!(sticker_suggest_keyword("/-heart").as_deref(), Some("yêu"));
        assert_eq!(sticker_suggest_keyword("ok :v").as_deref(), Some("cười"));
        assert_eq!(sticker_suggest_keyword("ok :V").as_deref(), Some("cười"));
        assert_eq!(sticker_suggest_keyword(":3").as_deref(), Some("yêu"));
        // Không nhận nhầm giờ giấc / URL thành emoticon.
        assert_eq!(sticker_keyword_for_ascii_emoticon("12:30"), None);
        assert_eq!(sticker_suggest_keyword("https://zalo.me:3"), None);
    }

    #[test]
    fn filter_spans_splitting_selection_drops_intersecting_spans_only() {
        let spans = vec![
            (0usize..2usize, "0% 0%".to_string()),
            (5usize..8usize, "10% 0%".to_string()),
            (10usize..12usize, "20% 0%".to_string()),
        ];
        // Con trỏ nằm ngay giữa span [5..8] (selection 6..6) -> loại span 5..8, giữ nguyên 2 span còn lại.
        let kept = filter_spans_splitting_selection(spans.clone(), 6..6);
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].0, 0..2);
        assert_eq!(kept[1].0, 10..12);

        // Vùng chọn bao trọn 5..8 (4..9) -> không cắt ngang span nào, giữ cả 3.
        let kept_full = filter_spans_splitting_selection(spans.clone(), 4..9);
        assert_eq!(kept_full.len(), 3);

        // Vùng chọn bắt đầu giữa span 0..2 (1..6) -> cắt cả span 0..2 lẫn 5..8.
        let kept_partial = filter_spans_splitting_selection(spans, 1..6);
        assert_eq!(kept_partial.len(), 1);
        assert_eq!(kept_partial[0].0, 10..12);
    }

}
