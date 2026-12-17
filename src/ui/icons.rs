//! Hệ thống biểu tượng vector sắc nét (`gpui::svg().data(...)`) dùng chung toàn Zalux.
//!
//! Bộ biểu tượng SVG 24×24 (`stroke-width="1.8"`, `stroke-linecap="round"`,
//! `stroke-linejoin="round"`) được raster hoá trực tiếp trên GPU và tô màu theo `text_color(color)`.

use std::borrow::Cow;

use crate::ui::zoom::px;
use gpui::{AnyElement, AssetSource, Hsla, IntoElement, SharedString, Styled, svg};

macro_rules! icon_svg {
    ($body:literal) => {
        concat!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">"#,
            $body,
            r#"</svg>"#
        )
        .as_bytes()
    };
}

macro_rules! icon_svg_filled {
    ($body:literal) => {
        concat!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="currentColor">"#,
            $body,
            r#"</svg>"#
        )
        .as_bytes()
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IconKind {
    Chat,
    Contacts,
    Bell,
    Cloud,
    Trash,
    CheckSquare,
    Settings,
    Sync,
    Search,
    Phone,
    Video,
    Info,
    MoreVert,
    MoreHoriz,
    Pin,
    PinOff,
    Mute,
    Unmute,
    Send,
    Smile,
    Sticker,
    Image,
    Paperclip,
    Like,
    Reply,
    Forward,
    Copy,
    Star,
    StarFilled,
    Clock,
    Eye,
    EyeOff,
    Close,
    Check,
    CheckDouble,
    ChevronLeft,
    ChevronRight,
    ChevronUp,
    ChevronDown,
    Backspace,
    Plus,
    Minus,
    RotateCw,
    Download,
    ExternalLink,
    ZoomIn,
    ZoomOut,
    UserPlus,
    Users,
    Lock,
    Unlock,
    Mic,
    MicOff,
    Volume,
    VolumeOff,
    Camera,
    CameraOff,
    Monitor,
    PhoneOff,
    Maximize,
    Minimize,
    Play,
    Pause,
    File,
    Folder,
    PieChart,
    History,
    MapPin,
    Poll,
    FormatAa,
    Bold,
    Italic,
    Underline,
    Strike,
    ListBullet,
    ListNumber,
    Logout,
    Refresh,
    Filter,
    Tag,
    Shield,
    Sparkles,
    Link,
    Edit,
    Heart,
    HeartFilled,
    Sun,
    Moon,
    Contrast,
    Globe,
    Sliders,
}

/// Trả về dữ liệu SVG tĩnh cho từng loại biểu tượng [`IconKind`].
pub fn svg_bytes(kind: IconKind) -> &'static [u8] {
    match kind {
        IconKind::Chat => icon_svg!(
            r#"<path d="M21 12a8 8 0 0 1-8 8H7l-4 3V12a8 8 0 0 1 8-8h2a8 8 0 0 1 8 8Z"/>"#
        ),
        IconKind::Contacts => icon_svg!(
            r#"<rect x="3" y="5" width="18" height="14" rx="2.5"/><circle cx="9" cy="11" r="2"/><path d="M6.2 15.5c.6-1.4 1.6-2 2.8-2s2.2.6 2.8 2"/><path d="M14.5 10h4M14.5 13.5h3"/>"#
        ),
        IconKind::Bell => icon_svg!(
            r#"<path d="M18 8A6 6 0 0 0 6 8c0 7-3 9-3 9h18s-3-2-3-9"/><path d="M13.73 21a2 2 0 0 1-3.46 0"/>"#
        ),
        IconKind::Cloud => icon_svg!(
            r#"<path d="M17.5 19a4.5 4.5 0 0 0 .42-8.98A6.5 6.5 0 0 0 5.4 12.6 3.8 3.8 0 0 0 6.2 19h11.3z"/>"#
        ),
        IconKind::Trash => icon_svg!(
            r#"<path d="M3 6h18"/><path d="M8 6V4h8v2"/><path d="M19 6l-1 14H6L5 6"/><line x1="10" y1="11" x2="10" y2="17"/><line x1="14" y1="11" x2="14" y2="17"/>"#
        ),
        IconKind::CheckSquare => icon_svg!(
            r#"<rect x="4" y="4" width="16" height="16" rx="3"/><path d="M8.5 10l1.8 1.8L14 8.2"/><path d="M8.5 15.5h7"/>"#
        ),
        IconKind::Settings => icon_svg!(
            r#"<circle cx="12" cy="12" r="3"/><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 0 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 0 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 0 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 0 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 0 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 0 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 0 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9c.02.63.4 1.2 1 1.51H21a2 2 0 0 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z"/>"#
        ),
        IconKind::Sync => icon_svg!(
            r#"<path d="M21 12a9 9 0 1 1-2.64-6.36"/><polyline points="21 3 21 9 15 9"/>"#
        ),
        IconKind::Search => icon_svg!(
            r#"<circle cx="11" cy="11" r="7"/><line x1="21" y1="21" x2="16.65" y2="16.65"/>"#
        ),
        IconKind::Phone => icon_svg!(
            r#"<path d="M22 16.92v3a2 2 0 0 1-2.18 2 19.79 19.79 0 0 1-8.63-3.07 19.5 19.5 0 0 1-6-6A19.79 19.79 0 0 1 2.08 4.18 2 2 0 0 1 4.06 2h3a2 2 0 0 1 2 1.72c.13.96.36 1.9.7 2.81a2 2 0 0 1-.45 2.11L8 10a16 16 0 0 0 6 6l1.36-1.31a2 2 0 0 1 2.11-.45c.91.34 1.85.57 2.81.7A2 2 0 0 1 22 16.92z"/>"#
        ),
        IconKind::Video => icon_svg!(
            r#"<rect x="2" y="6" width="14" height="12" rx="2"/><path d="M22 8l-6 4 6 4V8z"/>"#
        ),
        IconKind::Info => icon_svg!(
            r#"<circle cx="12" cy="12" r="9"/><line x1="12" y1="16" x2="12" y2="12"/><line x1="12" y1="8" x2="12.01" y2="8"/>"#
        ),
        IconKind::MoreVert => icon_svg!(
            r#"<circle cx="12" cy="5" r="1"/><circle cx="12" cy="12" r="1"/><circle cx="12" cy="19" r="1"/>"#
        ),
        IconKind::MoreHoriz => icon_svg!(
            r#"<circle cx="5" cy="12" r="1"/><circle cx="12" cy="12" r="1"/><circle cx="19" cy="12" r="1"/>"#
        ),
        IconKind::Pin => icon_svg!(
            r#"<path d="M9 4h6l-1 6 3 3H7l3-3-1-6z"/><line x1="12" y1="13" x2="12" y2="20"/>"#
        ),
        IconKind::PinOff => icon_svg!(
            r#"<line x1="2" y1="2" x2="22" y2="22"/><path d="M9 4h6l-1 5"/><path d="M15 13H7l2.5-2.5"/><line x1="12" y1="13" x2="12" y2="20"/>"#
        ),
        IconKind::Mute => icon_svg!(
            r#"<polygon points="11 5 6 9 2 9 2 15 6 15 11 19 11 5"/><line x1="22" y1="9" x2="16" y2="15"/><line x1="16" y1="9" x2="22" y2="15"/>"#
        ),
        IconKind::Unmute => icon_svg!(
            r#"<polygon points="11 5 6 9 2 9 2 15 6 15 11 19 11 5"/><path d="M15.54 8.46a5 5 0 0 1 0 7.07"/><path d="M19.07 4.93a10 10 0 0 1 0 14.14"/>"#
        ),
        // Concept C ("Soft Squircle Gem"): mũi tên giấy đặc sắc nét bo mềm độc quyền Zalux
        IconKind::Send => r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="currentColor" stroke="none"><path d="M4.2 5.4C3.7 4.2 5.0 3.0 6.2 3.6L20.3 10.6C21.4 11.2 21.4 12.8 20.3 13.4L6.2 20.4C5.0 21.0 3.7 19.8 4.2 18.6L6.7 13.1L13.4 12.0L6.7 10.9L4.2 5.4Z"/></svg>"#.as_bytes(),
        IconKind::Smile => icon_svg!(
            r#"<circle cx="12" cy="12" r="9"/><path d="M8 14s1.5 2 4 2 4-2 4-2"/><line x1="9" y1="9" x2="9.01" y2="9"/><line x1="15" y1="9" x2="15.01" y2="9"/>"#
        ),
        IconKind::Sticker => icon_svg!(
            r#"<path d="M14 3H6a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V9z"/><path d="M14 3v6h6"/><circle cx="9" cy="14" r="1.4"/>"#
        ),
        IconKind::Image => icon_svg!(
            r#"<rect x="3" y="3" width="18" height="18" rx="2"/><circle cx="8.5" cy="8.5" r="1.5"/><path d="M21 15l-5-5L5 21"/>"#
        ),
        IconKind::Paperclip => icon_svg!(
            r#"<path d="M21.44 11.05l-9.19 9.19a6 6 0 0 1-8.49-8.49l9.19-9.19a4 4 0 0 1 5.66 5.66l-9.2 9.19a2 2 0 0 1-2.83-2.83l8.49-8.48"/>"#
        ),
        IconKind::Like => icon_svg!(
            r#"<path d="M7 10v11"/><path d="M15 5.88L14 10h5.83a2 2 0 0 1 1.92 2.56l-2.33 8A2 2 0 0 1 17.5 22H4a2 2 0 0 1-2-2v-8a2 2 0 0 1 2-2h2.76a2 2 0 0 0 1.79-1.11L12 2a3.13 3.13 0 0 1 3 3.88z"/>"#
        ),
        IconKind::Reply => icon_svg!(
            r#"<polyline points="9 14 4 9 9 4"/><path d="M20 20v-7a4 4 0 0 0-4-4H4"/>"#
        ),
        IconKind::Forward => icon_svg!(
            r#"<path d="M15 17l5-5-5-5"/><path d="M4 18v-2a4 4 0 0 1 4-4h12"/>"#
        ),
        IconKind::Copy => icon_svg!(
            r#"<rect x="9" y="9" width="13" height="13" rx="2"/><path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1"/>"#
        ),
        IconKind::Star => icon_svg!(
            r#"<polygon points="12 2 15.09 8.26 22 9.27 17 14.14 18.18 21.02 12 17.77 5.82 21.02 7 14.14 2 9.27 8.91 8.26 12 2"/>"#
        ),
        IconKind::StarFilled => icon_svg_filled!(
            r#"<polygon points="12 2 15.09 8.26 22 9.27 17 14.14 18.18 21.02 12 17.77 5.82 21.02 7 14.14 2 9.27 8.91 8.26 12 2"/>"#
        ),
        IconKind::Clock => icon_svg!(
            r#"<circle cx="12" cy="12" r="8.5"/><path d="M12 7v5l3.5 2"/>"#
        ),
        IconKind::Eye => icon_svg!(
            r#"<path d="M2 12s3.8-7 10-7 10 7 10 7-3.8 7-10 7-10-7-10-7z"/><circle cx="12" cy="12" r="3"/>"#
        ),
        IconKind::EyeOff => icon_svg!(
            r#"<path d="M17.94 17.94A10.5 10.5 0 0 1 12 19.5C5.5 19.5 2 12 2 12a19.7 19.7 0 0 1 4.13-5.06"/><path d="M9.9 4.24A9.6 9.6 0 0 1 12 4.5c6.5 0 10 7.5 10 7.5a19.8 19.8 0 0 1-2.16 3.19"/><path d="M14.12 14.12a3 3 0 1 1-4.24-4.24"/><line x1="3" y1="3" x2="21" y2="21"/>"#
        ),
        IconKind::Close => icon_svg!(
            r#"<line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/>"#
        ),
        IconKind::Check => icon_svg!(r#"<path d="M20 6L9 17l-5-5"/>"#),
        IconKind::CheckDouble => icon_svg!(
            r#"<path d="M18 6L7 17l-5-5"/><path d="M22 10l-7.5 7.5L13 16"/>"#
        ),
        IconKind::ChevronLeft => icon_svg!(r#"<polyline points="15 6 9 12 15 18"/>"#),
        IconKind::ChevronRight => icon_svg!(r#"<polyline points="9 6 15 12 9 18"/>"#),
        IconKind::ChevronUp => icon_svg!(r#"<polyline points="18 15 12 9 6 15"/>"#),
        IconKind::ChevronDown => icon_svg!(r#"<polyline points="6 9 12 15 18 9"/>"#),
        IconKind::Backspace => icon_svg!(
            r#"<path d="M21 5H9l-6 7 6 7h12a1 1 0 0 0 1-1V6a1 1 0 0 0-1-1z"/><line x1="17" y1="9" x2="11" y2="15"/><line x1="11" y1="9" x2="17" y2="15"/>"#
        ),
        IconKind::Plus => icon_svg!(
            r#"<line x1="12" y1="5" x2="12" y2="19"/><line x1="5" y1="12" x2="19" y2="12"/>"#
        ),
        IconKind::Minus => icon_svg!(r#"<line x1="5" y1="12" x2="19" y2="12"/>"#),
        IconKind::RotateCw => icon_svg!(
            r#"<path d="M21 12a9 9 0 1 1-2.64-6.36"/><polyline points="21 3 21 9 15 9"/>"#
        ),
        IconKind::Download => icon_svg!(
            r#"<path d="M12 3v12"/><path d="M7 10l5 5 5-5"/><path d="M5 21h14a2 2 0 0 0 2-2v-3"/>"#
        ),
        IconKind::ExternalLink => icon_svg!(
            r#"<path d="M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6"/><polyline points="15 3 21 3 21 9"/><line x1="10" y1="14" x2="21" y2="3"/>"#
        ),
        IconKind::ZoomIn => icon_svg!(
            r#"<circle cx="11" cy="11" r="7"/><line x1="21" y1="21" x2="16.65" y2="16.65"/><line x1="11" y1="8" x2="11" y2="14"/><line x1="8" y1="11" x2="14" y2="11"/>"#
        ),
        IconKind::ZoomOut => icon_svg!(
            r#"<circle cx="11" cy="11" r="7"/><line x1="21" y1="21" x2="16.65" y2="16.65"/><line x1="8" y1="11" x2="14" y2="11"/>"#
        ),
        IconKind::UserPlus => icon_svg!(
            r#"<circle cx="10" cy="8" r="3.2"/><path d="M4 20c.6-3.4 3-5.2 6-5.2s5.4 1.8 6 5.2"/><path d="M18 6v6M15 9h6"/>"#
        ),
        IconKind::Users => icon_svg!(
            r#"<path d="M17 21v-2a4 4 0 0 0-4-4H5a4 4 0 0 0-4 4v2"/><circle cx="9" cy="7" r="4"/><path d="M23 21v-2a4 4 0 0 0-3-3.87"/><path d="M16 3.13a4 4 0 0 1 0 7.75"/>"#
        ),
        IconKind::Lock => icon_svg!(
            r#"<rect x="4" y="11" width="16" height="10" rx="2"/><path d="M8 11V7a4 4 0 0 1 8 0v4"/>"#
        ),
        IconKind::Unlock => icon_svg!(
            r#"<rect x="4" y="11" width="16" height="10" rx="2"/><path d="M8 11V7a4 4 0 0 1 7.46-2"/>"#
        ),
        IconKind::Mic => icon_svg!(
            r#"<rect x="9" y="2" width="6" height="11" rx="3"/><path d="M5 10a7 7 0 0 0 14 0"/><line x1="12" y1="19" x2="12" y2="22"/>"#
        ),
        IconKind::MicOff => icon_svg!(
            r#"<line x1="2" y1="2" x2="22" y2="22"/><path d="M18.89 13.23A7.12 7.12 0 0 0 19 12v-2"/><path d="M5 10v2a7 7 0 0 0 12 5"/><path d="M15 9.34V5a3 3 0 0 0-5.68-1.33"/><path d="M9 9v3a3 3 0 0 0 5.12 2.12"/><line x1="12" y1="19" x2="12" y2="22"/>"#
        ),
        IconKind::Volume => icon_svg!(
            r#"<polygon points="11 5 6 9 2 9 2 15 6 15 11 19 11 5"/><path d="M15.54 8.46a5 5 0 0 1 0 7.07"/><path d="M19.07 4.93a10 10 0 0 1 0 14.14"/>"#
        ),
        IconKind::VolumeOff => icon_svg!(
            r#"<polygon points="11 5 6 9 2 9 2 15 6 15 11 19 11 5"/><line x1="22" y1="9" x2="16" y2="15"/><line x1="16" y1="9" x2="22" y2="15"/>"#
        ),
        IconKind::Camera => icon_svg!(
            r#"<rect x="2" y="6" width="14" height="12" rx="2"/><path d="M22 8l-6 4 6 4V8z"/>"#
        ),
        IconKind::CameraOff => icon_svg!(
            r#"<path d="M10.66 6H14a2 2 0 0 1 2 2v2.34l1 1L22 8v8"/><path d="M16 16a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h2"/><line x1="2" y1="2" x2="22" y2="22"/>"#
        ),
        IconKind::Monitor => icon_svg!(
            r#"<rect x="2" y="3" width="20" height="14" rx="2"/><line x1="8" y1="21" x2="16" y2="21"/><line x1="12" y1="17" x2="12" y2="21"/><polyline points="9 10 12 7 15 10"/><line x1="12" y1="7" x2="12" y2="14"/>"#
        ),
        IconKind::PhoneOff => icon_svg_filled!(
            r#"<path d="M12 9c-3.9 0-7.43 1.44-10.14 3.81-.38.33-.42.9-.08 1.28l2.14 2.4c.31.35.84.4 1.21.12.88-.67 1.86-1.2 2.91-1.57.42-.15.7-.54.7-.99V11.6c1.05-.35 2.17-.54 3.26-.54s2.21.19 3.26.54v2.45c0 .45.28.84.7.99 1.05.37 2.03.9 2.91 1.57.37.28.9.23 1.21-.12l2.14-2.4c.34-.38.3-.95-.08-1.28C19.43 10.44 15.9 9 12 9z"/>"#
        ),
        IconKind::Maximize => icon_svg!(
            r#"<polyline points="15 3 21 3 21 9"/><polyline points="9 21 3 21 3 15"/><line x1="21" y1="3" x2="14" y2="10"/><line x1="3" y1="21" x2="10" y2="14"/>"#
        ),
        IconKind::Minimize => icon_svg!(
            r#"<polyline points="4 14 10 14 10 20"/><polyline points="20 10 14 10 14 4"/><line x1="14" y1="10" x2="21" y2="3"/><line x1="3" y1="21" x2="10" y2="14"/>"#
        ),
        IconKind::Play => icon_svg!(r#"<polygon points="6 3 20 12 6 21 6 3"/>"#),
        IconKind::Pause => icon_svg!(
            r#"<rect x="6" y="4" width="4" height="16" rx="1"/><rect x="14" y="4" width="4" height="16" rx="1"/>"#
        ),
        IconKind::File => icon_svg!(
            r#"<path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"/><path d="M14 2v6h6"/><line x1="8" y1="13" x2="16" y2="13"/><line x1="8" y1="17" x2="14" y2="17"/>"#
        ),
        IconKind::Folder => icon_svg!(
            r#"<path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"/>"#
        ),
        IconKind::PieChart => icon_svg!(
            r#"<path d="M21 12c.552 0 1.005-.449.95-.998a10 10 0 0 0-8.953-8.951c-.55-.055-.998.398-.998.95v8a1 1 0 0 0 1 1z"/><path d="M21.21 15.89A10 10 0 1 1 8 2.83"/>"#
        ),
        IconKind::History => icon_svg!(
            r#"<path d="M3 12a9 9 0 1 0 9-9 9.75 9.75 0 0 0-6.74 2.74L3 8"/><path d="M3 3v5h5"/><path d="M12 7v5l4 2"/>"#
        ),
        IconKind::MapPin => icon_svg!(
            r#"<path d="M21 10c0 7-9 13-9 13s-9-6-9-13a9 9 0 0 1 18 0z"/><circle cx="12" cy="10" r="3"/>"#
        ),
        IconKind::Poll => icon_svg!(
            r#"<line x1="6" y1="20" x2="6" y2="14"/><line x1="12" y1="20" x2="12" y2="4"/><line x1="18" y1="20" x2="18" y2="10"/>"#
        ),
        IconKind::FormatAa => icon_svg!(
            r#"<path d="M3 18L7.5 6 12 18"/><line x1="4.7" y1="14" x2="10.3" y2="14"/><path d="M15 12.5a3 3 0 0 1 5.5 1.5V18"/><path d="M20.5 15.5c-1.8 0-5.5.4-5.5 2a1.7 1.7 0 0 0 1.8 1.5c1.8 0 3.7-1.2 3.7-2.5"/>"#
        ),
        IconKind::Bold => icon_svg!(
            r#"<path d="M6 4h8a4 4 0 0 1 4 4 4 4 0 0 1-4 4H6z"/><path d="M6 12h9a4 4 0 0 1 4 4 4 4 0 0 1-4 4H6z"/>"#
        ),
        IconKind::Italic => icon_svg!(
            r#"<line x1="19" y1="4" x2="10" y2="4"/><line x1="14" y1="20" x2="5" y2="20"/><line x1="15" y1="4" x2="9" y2="20"/>"#
        ),
        IconKind::Underline => icon_svg!(
            r#"<path d="M6 4v6a6 6 0 0 0 12 0V4"/><line x1="4" y1="20" x2="20" y2="20"/>"#
        ),
        IconKind::Strike => icon_svg!(
            r#"<path d="M16 4H9a3 3 0 0 0-2.83 4"/><path d="M14 12a4 4 0 0 1 0 8H6"/><line x1="4" y1="12" x2="20" y2="12"/>"#
        ),
        IconKind::ListBullet => icon_svg!(
            r#"<line x1="9" y1="6" x2="20" y2="6"/><line x1="9" y1="12" x2="20" y2="12"/><line x1="9" y1="18" x2="20" y2="18"/><circle cx="4.5" cy="6" r="1"/><circle cx="4.5" cy="12" r="1"/><circle cx="4.5" cy="18" r="1"/>"#
        ),
        IconKind::ListNumber => icon_svg!(
            r#"<line x1="10" y1="6" x2="21" y2="6"/><line x1="10" y1="12" x2="21" y2="12"/><line x1="10" y1="18" x2="21" y2="18"/><path d="M4 6h1v4"/><path d="M4 10h2"/><path d="M6 18H4c0-1 2-2 2-3s-1-1.5-2-1"/>"#
        ),
        IconKind::Logout => icon_svg!(
            r#"<path d="M9 21H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h4"/><path d="M16 17l5-5-5-5"/><line x1="21" y1="12" x2="9" y2="12"/>"#
        ),
        IconKind::Refresh => icon_svg!(
            r#"<path d="M21 12a9 9 0 1 1-2.64-6.36"/><polyline points="21 3 21 9 15 9"/>"#
        ),
        IconKind::Filter => icon_svg!(
            r#"<line x1="4" y1="21" x2="4" y2="14"/><line x1="4" y1="10" x2="4" y2="3"/><line x1="12" y1="21" x2="12" y2="12"/><line x1="12" y1="8" x2="12" y2="3"/><line x1="20" y1="21" x2="20" y2="16"/><line x1="20" y1="12" x2="20" y2="3"/><line x1="2" y1="14" x2="6" y2="14"/><line x1="10" y1="8" x2="14" y2="8"/><line x1="18" y1="16" x2="22" y2="16"/>"#
        ),
        IconKind::Tag => icon_svg!(
            r#"<path d="M20.59 13.41l-7.17 7.17a2 2 0 0 1-2.83 0L2 12V2h10l8.59 8.59a2 2 0 0 1 0 2.82z"/><circle cx="7" cy="7" r="1.2"/>"#
        ),
        IconKind::Shield => icon_svg!(
            r#"<path d="M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z"/>"#
        ),
        IconKind::Sparkles => icon_svg!(
            r#"<path d="M12 3l1.9 4.1L18 9l-4.1 1.9L12 15l-1.9-4.1L6 9l4.1-1.9L12 3z"/><path d="M19 15l.9 2.1L22 18l-2.1.9L19 21l-.9-2.1L16 18l2.1-.9L19 15z"/><path d="M5 17l.6 1.4L7 19l-1.4.6L5 21l-.6-1.4L3 19l1.4-.6L5 17z"/>"#
        ),
        IconKind::Link => icon_svg!(
            r#"<path d="M10 13a5 5 0 0 0 7.07 0l3-3a5 5 0 0 0-7.07-7.07L11 5"/><path d="M14 11a5 5 0 0 0-7.07 0l-3 3a5 5 0 0 0 7.07 7.07L13 19"/>"#
        ),
        IconKind::Edit => icon_svg!(
            r#"<path d="M11 4H4a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2v-7"/><path d="M18.5 2.5a2.12 2.12 0 0 1 3 3L12 15l-4 1 1-4 9.5-9.5z"/>"#
        ),
        IconKind::Heart => icon_svg!(
            r#"<path d="M20.84 4.61a5.5 5.5 0 0 0-7.78 0L12 5.67l-1.06-1.06a5.5 5.5 0 0 0-7.78 7.78l1.06 1.06L12 21.23l7.78-7.78 1.06-1.06a5.5 5.5 0 0 0 0-7.78z"/>"#
        ),
        IconKind::HeartFilled => icon_svg_filled!(
            r#"<path d="M20.84 4.61a5.5 5.5 0 0 0-7.78 0L12 5.67l-1.06-1.06a5.5 5.5 0 0 0-7.78 7.78l1.06 1.06L12 21.23l7.78-7.78 1.06-1.06a5.5 5.5 0 0 0 0-7.78z"/>"#
        ),
        IconKind::Sun => icon_svg!(
            r#"<circle cx="12" cy="12" r="4"/><line x1="12" y1="2" x2="12" y2="4.5"/><line x1="12" y1="19.5" x2="12" y2="22"/><line x1="4.93" y1="4.93" x2="6.7" y2="6.7"/><line x1="17.3" y1="17.3" x2="19.07" y2="19.07"/><line x1="2" y1="12" x2="4.5" y2="12"/><line x1="19.5" y1="12" x2="22" y2="12"/><line x1="4.93" y1="19.07" x2="6.7" y2="17.3"/><line x1="17.3" y1="6.7" x2="19.07" y2="4.93"/>"#
        ),
        IconKind::Contrast => icon_svg!(
            r#"<circle cx="12" cy="12" r="9"/><path d="M5.64 18.36 18.36 5.64A9 9 0 0 1 5.64 18.36Z" fill="currentColor"/>"#
        ),
        IconKind::Moon => icon_svg!(
            r#"<path d="M21 12.79A9 9 0 1 1 11.21 3 7 7 0 0 0 21 12.79z"/>"#
        ),
        IconKind::Globe => icon_svg!(
            r#"<circle cx="12" cy="12" r="9"/><line x1="3" y1="12" x2="21" y2="12"/><path d="M12 3a13.5 13.5 0 0 1 3.6 9 13.5 13.5 0 0 1-3.6 9 13.5 13.5 0 0 1-3.6-9A13.5 13.5 0 0 1 12 3z"/>"#
        ),
        IconKind::Sliders => icon_svg!(
            r#"<line x1="4" y1="21" x2="4" y2="14"/><line x1="4" y1="10" x2="4" y2="3"/><line x1="12" y1="21" x2="12" y2="12"/><line x1="12" y1="8" x2="12" y2="3"/><line x1="20" y1="21" x2="20" y2="16"/><line x1="20" y1="12" x2="20" y2="3"/><line x1="1" y1="14" x2="7" y2="14"/><line x1="9" y1="8" x2="15" y2="8"/><line x1="17" y1="16" x2="23" y2="16"/>"#
        ),
    }
}

/// Đường dẫn tài nguyên tĩnh cho từng `IconKind` (không cấp phát, không băm lại mỗi frame).
pub const fn icon_path(kind: IconKind) -> &'static str {
    match kind {
        IconKind::Chat => "icons/chat.svg",
        IconKind::Contacts => "icons/contacts.svg",
        IconKind::Bell => "icons/bell.svg",
        IconKind::Cloud => "icons/cloud.svg",
        IconKind::Trash => "icons/trash.svg",
        IconKind::CheckSquare => "icons/check-square.svg",
        IconKind::Settings => "icons/settings.svg",
        IconKind::Sync => "icons/sync.svg",
        IconKind::Search => "icons/search.svg",
        IconKind::Phone => "icons/phone.svg",
        IconKind::Video => "icons/video.svg",
        IconKind::Info => "icons/info.svg",
        IconKind::MoreVert => "icons/more-vert.svg",
        IconKind::MoreHoriz => "icons/more-horiz.svg",
        IconKind::Pin => "icons/pin.svg",
        IconKind::PinOff => "icons/pin-off.svg",
        IconKind::Mute => "icons/mute.svg",
        IconKind::Unmute => "icons/unmute.svg",
        IconKind::Send => "icons/send.svg",
        IconKind::Smile => "icons/smile.svg",
        IconKind::Sticker => "icons/sticker.svg",
        IconKind::Image => "icons/image.svg",
        IconKind::Paperclip => "icons/paperclip.svg",
        IconKind::Like => "icons/like.svg",
        IconKind::Reply => "icons/reply.svg",
        IconKind::Forward => "icons/forward.svg",
        IconKind::Copy => "icons/copy.svg",
        IconKind::Star => "icons/star.svg",
        IconKind::StarFilled => "icons/star-filled.svg",
        IconKind::Clock => "icons/clock.svg",
        IconKind::Eye => "icons/eye.svg",
        IconKind::EyeOff => "icons/eye-off.svg",
        IconKind::Close => "icons/close.svg",
        IconKind::Check => "icons/check.svg",
        IconKind::CheckDouble => "icons/check-double.svg",
        IconKind::ChevronLeft => "icons/chevron-left.svg",
        IconKind::ChevronRight => "icons/chevron-right.svg",
        IconKind::ChevronUp => "icons/chevron-up.svg",
        IconKind::ChevronDown => "icons/chevron-down.svg",
        IconKind::Backspace => "icons/backspace.svg",
        IconKind::Plus => "icons/plus.svg",
        IconKind::Minus => "icons/minus.svg",
        IconKind::RotateCw => "icons/rotate-cw.svg",
        IconKind::Download => "icons/download.svg",
        IconKind::ExternalLink => "icons/external-link.svg",
        IconKind::ZoomIn => "icons/zoom-in.svg",
        IconKind::ZoomOut => "icons/zoom-out.svg",
        IconKind::UserPlus => "icons/user-plus.svg",
        IconKind::Users => "icons/users.svg",
        IconKind::Lock => "icons/lock.svg",
        IconKind::Unlock => "icons/unlock.svg",
        IconKind::Mic => "icons/mic.svg",
        IconKind::MicOff => "icons/mic-off.svg",
        IconKind::Volume => "icons/volume.svg",
        IconKind::VolumeOff => "icons/volume-off.svg",
        IconKind::Camera => "icons/camera.svg",
        IconKind::CameraOff => "icons/camera-off.svg",
        IconKind::Monitor => "icons/monitor.svg",
        IconKind::PhoneOff => "icons/phone-off.svg",
        IconKind::Maximize => "icons/maximize.svg",
        IconKind::Minimize => "icons/minimize.svg",
        IconKind::Play => "icons/play.svg",
        IconKind::Pause => "icons/pause.svg",
        IconKind::File => "icons/file.svg",
        IconKind::Folder => "icons/folder.svg",
        IconKind::PieChart => "icons/pie-chart.svg",
        IconKind::History => "icons/history.svg",
        IconKind::MapPin => "icons/map-pin.svg",
        IconKind::Poll => "icons/poll.svg",
        IconKind::FormatAa => "icons/format-aa.svg",
        IconKind::Bold => "icons/bold.svg",
        IconKind::Italic => "icons/italic.svg",
        IconKind::Underline => "icons/underline.svg",
        IconKind::Strike => "icons/strike.svg",
        IconKind::ListBullet => "icons/list-bullet.svg",
        IconKind::ListNumber => "icons/list-number.svg",
        IconKind::Logout => "icons/logout.svg",
        IconKind::Refresh => "icons/refresh.svg",
        IconKind::Filter => "icons/filter.svg",
        IconKind::Tag => "icons/tag.svg",
        IconKind::Shield => "icons/shield.svg",
        IconKind::Sparkles => "icons/sparkles.svg",
        IconKind::Link => "icons/link.svg",
        IconKind::Edit => "icons/edit.svg",
        IconKind::Heart => "icons/heart.svg",
        IconKind::HeartFilled => "icons/heart-filled.svg",
        IconKind::Sun => "icons/sun.svg",
        IconKind::Contrast => "icons/contrast.svg",
        IconKind::Moon => "icons/moon.svg",
        IconKind::Globe => "icons/globe.svg",
        IconKind::Sliders => "icons/sliders.svg",
    }
}

fn icon_from_path(path: &str) -> Option<IconKind> {
    Some(match path {
        "icons/chat.svg" => IconKind::Chat,
        "icons/contacts.svg" => IconKind::Contacts,
        "icons/bell.svg" => IconKind::Bell,
        "icons/cloud.svg" => IconKind::Cloud,
        "icons/trash.svg" => IconKind::Trash,
        "icons/check-square.svg" => IconKind::CheckSquare,
        "icons/settings.svg" => IconKind::Settings,
        "icons/sync.svg" => IconKind::Sync,
        "icons/search.svg" => IconKind::Search,
        "icons/phone.svg" => IconKind::Phone,
        "icons/video.svg" => IconKind::Video,
        "icons/info.svg" => IconKind::Info,
        "icons/more-vert.svg" => IconKind::MoreVert,
        "icons/more-horiz.svg" => IconKind::MoreHoriz,
        "icons/pin.svg" => IconKind::Pin,
        "icons/pin-off.svg" => IconKind::PinOff,
        "icons/mute.svg" => IconKind::Mute,
        "icons/unmute.svg" => IconKind::Unmute,
        "icons/send.svg" => IconKind::Send,
        "icons/smile.svg" => IconKind::Smile,
        "icons/sticker.svg" => IconKind::Sticker,
        "icons/image.svg" => IconKind::Image,
        "icons/paperclip.svg" => IconKind::Paperclip,
        "icons/like.svg" => IconKind::Like,
        "icons/reply.svg" => IconKind::Reply,
        "icons/forward.svg" => IconKind::Forward,
        "icons/copy.svg" => IconKind::Copy,
        "icons/star.svg" => IconKind::Star,
        "icons/star-filled.svg" => IconKind::StarFilled,
        "icons/clock.svg" => IconKind::Clock,
        "icons/eye.svg" => IconKind::Eye,
        "icons/eye-off.svg" => IconKind::EyeOff,
        "icons/close.svg" => IconKind::Close,
        "icons/check.svg" => IconKind::Check,
        "icons/check-double.svg" => IconKind::CheckDouble,
        "icons/chevron-left.svg" => IconKind::ChevronLeft,
        "icons/chevron-right.svg" => IconKind::ChevronRight,
        "icons/chevron-up.svg" => IconKind::ChevronUp,
        "icons/chevron-down.svg" => IconKind::ChevronDown,
        "icons/backspace.svg" => IconKind::Backspace,
        "icons/plus.svg" => IconKind::Plus,
        "icons/minus.svg" => IconKind::Minus,
        "icons/rotate-cw.svg" => IconKind::RotateCw,
        "icons/download.svg" => IconKind::Download,
        "icons/external-link.svg" => IconKind::ExternalLink,
        "icons/zoom-in.svg" => IconKind::ZoomIn,
        "icons/zoom-out.svg" => IconKind::ZoomOut,
        "icons/user-plus.svg" => IconKind::UserPlus,
        "icons/users.svg" => IconKind::Users,
        "icons/lock.svg" => IconKind::Lock,
        "icons/unlock.svg" => IconKind::Unlock,
        "icons/mic.svg" => IconKind::Mic,
        "icons/mic-off.svg" => IconKind::MicOff,
        "icons/volume.svg" => IconKind::Volume,
        "icons/volume-off.svg" => IconKind::VolumeOff,
        "icons/camera.svg" => IconKind::Camera,
        "icons/camera-off.svg" => IconKind::CameraOff,
        "icons/monitor.svg" => IconKind::Monitor,
        "icons/phone-off.svg" => IconKind::PhoneOff,
        "icons/maximize.svg" => IconKind::Maximize,
        "icons/minimize.svg" => IconKind::Minimize,
        "icons/play.svg" => IconKind::Play,
        "icons/pause.svg" => IconKind::Pause,
        "icons/file.svg" => IconKind::File,
        "icons/folder.svg" => IconKind::Folder,
        "icons/pie-chart.svg" => IconKind::PieChart,
        "icons/history.svg" => IconKind::History,
        "icons/map-pin.svg" => IconKind::MapPin,
        "icons/poll.svg" => IconKind::Poll,
        "icons/format-aa.svg" => IconKind::FormatAa,
        "icons/bold.svg" => IconKind::Bold,
        "icons/italic.svg" => IconKind::Italic,
        "icons/underline.svg" => IconKind::Underline,
        "icons/strike.svg" => IconKind::Strike,
        "icons/list-bullet.svg" => IconKind::ListBullet,
        "icons/list-number.svg" => IconKind::ListNumber,
        "icons/logout.svg" => IconKind::Logout,
        "icons/refresh.svg" => IconKind::Refresh,
        "icons/filter.svg" => IconKind::Filter,
        "icons/tag.svg" => IconKind::Tag,
        "icons/shield.svg" => IconKind::Shield,
        "icons/sparkles.svg" => IconKind::Sparkles,
        "icons/link.svg" => IconKind::Link,
        "icons/edit.svg" => IconKind::Edit,
        "icons/heart.svg" => IconKind::Heart,
        "icons/heart-filled.svg" => IconKind::HeartFilled,
        "icons/sun.svg" => IconKind::Sun,
        "icons/contrast.svg" => IconKind::Contrast,
        "icons/moon.svg" => IconKind::Moon,
        "icons/globe.svg" => IconKind::Globe,
        "icons/sliders.svg" => IconKind::Sliders,
        _ => return None,
    })
}

/// Nguồn tài nguyên tĩnh cho toàn bộ icon SVG Zalux — 0 cấp phát, 0 hash lại mỗi frame.
pub struct ZaluxAssets;

impl AssetSource for ZaluxAssets {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        Ok(icon_from_path(path).map(|kind| Cow::Borrowed(svg_bytes(kind))))
    }

    fn list(&self, _path: &str) -> gpui::Result<Vec<SharedString>> {
        Ok(Vec::new())
    }
}

/// Dựng biểu tượng vector ở kích thước `size_px` với màu `color` qua GPU sprite atlas tĩnh.
pub fn icon(kind: IconKind, size_px: f32, color: Hsla) -> AnyElement {
    svg()
        .path(SharedString::new_static(icon_path(kind)))
        .size(px(size_px))
        .flex_shrink_0()
        .text_color(color)
        .into_any_element()
}
