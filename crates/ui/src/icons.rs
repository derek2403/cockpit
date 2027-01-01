//! Inline icons on a 16 by 16 grid, drawn with the current text colour.

use leptos::prelude::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Glyph {
    Agent,
    Alert,
    ArrowDown,
    Bell,
    BellOff,
    Brain,
    Branch,
    Chats,
    Check,
    Chevron,
    Clock,
    Close,
    Copy,
    Download,
    File,
    FilePlus,
    Files,
    Fold,
    Cross,
    Keyboard,
    Folder,
    FolderPlus,
    Tiles,
    Rows,
    Columns,
    Laptop,
    Server,
    Globe,
    Menu,
    Microphone,
    Minus,
    Moon,
    More,
    MouseRight,
    Panel,
    Pin,
    Play,
    Plus,
    Redo,
    Restart,
    Search,
    Send,
    Settings,
    Stop,
    Sun,
    Terminal,
    Trash,
    Text,
    Undo,
    Upload,
    Pencil,
    Windows,
    Wrap,
}

impl Glyph {
    fn path(self) -> &'static str {
        match self {
            Glyph::Agent => {
                "M4 5.5a1.5 1.5 0 1 0 0-3 1.5 1.5 0 0 0 0 3ZM12 9.5a1.5 1.5 0 1 0 0-3 1.5 1.5 0 0 0 0 3ZM12 15a1.5 1.5 0 1 0 0-3 1.5 1.5 0 0 0 0 3ZM4 5.5v6a2 2 0 0 0 2 2h4.5M4 8h6.5"
            }
            Glyph::Alert => "M8 2.5 14 13H2L8 2.5ZM8 6.5v3M8 11.2v.1",
            Glyph::ArrowDown => "M8 3v10M4 9l4 4 4-4",
            Glyph::Bell => {
                "M8 2.5A3.5 3.5 0 0 0 4.5 6c0 3.2-1.5 4-1.5 5h10c0-1-1.5-1.8-1.5-5A3.5 3.5 0 0 0 8 2.5ZM6.7 13.3a1.5 1.5 0 0 0 2.6 0"
            }
            Glyph::BellOff => {
                "M5.5 3.6A3.5 3.5 0 0 1 11.5 6c0 1.3.2 2.2.5 2.9M4.5 6.5C4.4 9.3 3 10.1 3 11h7.5M6.7 13.3a1.5 1.5 0 0 0 2.6 0M2.5 2.5l11 11"
            }
            Glyph::Brain => {
                "M8 3.6C8 1.2 4.6 1.2 4.5 3.7C2.5 3.6 1.5 5.5 2.3 7C.4 8.4 1.3 11 3.1 11.3C3.1 14.9 8 15 8 12.1ZM8 3.6C8 1.2 11.4 1.2 11.5 3.7C13.5 3.6 14.5 5.5 13.7 7C15.6 8.4 14.7 11 12.9 11.3C12.9 14.9 8 15 8 12.1M2.3 7Q4 8 5 6.4M3.1 11.3Q3 9.6 5 9.6M11.5 3.7Q11.6 5 10.5 5.4M12.9 11.3Q13 9.6 11 9.6M13.7 7Q12.5 7.8 12 7.5"
            }
            Glyph::Branch => {
                "M4.5 5.5a1.5 1.5 0 1 0 0-3 1.5 1.5 0 0 0 0 3ZM4.5 13.5a1.5 1.5 0 1 0 0-3 1.5 1.5 0 0 0 0 3ZM11.5 6.5a1.5 1.5 0 1 0 0-3 1.5 1.5 0 0 0 0 3ZM4.5 5.5v5M11.5 6.5c0 2.5-2 2.5-4 2.7-1.600.2-3 .3-3 1.300"
            }
            Glyph::Chats => "M2.5 3h11v8H8l-3 2.500V11H2.500z",
            Glyph::Check => "m3.5 8.5 3 3 6-7",
            Glyph::Chevron => "m6 4 4 4-4 4",
            Glyph::Clock => "M8 14A6 6 0 1 0 8 2a6 6 0 0 0 0 12ZM8 4.5V8l2.5 1.5",
            Glyph::Close | Glyph::Cross => "m4 4 8 8M12 4l-8 8",
            Glyph::Wrap => {
                "M2.5 3h11M2.5 7.5h8.75a2.5 2.5 0 0 1 0 5H8M9.75 10.75 8 12.5l1.75 1.75M2.5 12.5h2.75"
            }
            Glyph::Copy => "M6 6h7.5v7.5H6zM10 6V2.5H2.5V10H6",
            Glyph::Download => "M8 2.5v8M4.5 7 8 10.5 11.5 7M2.5 13.5h11",
            Glyph::File => "M4 2h5l3.5 3.5V14H4zM9 2v3.5h3.5",
            Glyph::FilePlus => "M12.5 8V5.5L9 2H4v12h4M9 2v3.5h3.5M12 9.5v5M9.5 12h5",
            Glyph::Files => "M5.500 2H10l3 3v6.500H5.500zM10 2v3h3M3 5v9h7.500",
            Glyph::Fold => "M5.500 2.500h8v8h-8zM2.500 5.500v8h8M7.500 6.500h4",
            Glyph::Keyboard => "M1.5 4h13v8h-13zM4 6.5v.1M6.7 6.5v.1M9.3 6.5v.1M12 6.5v.1M5 9.5h6",
            Glyph::Folder => "M2.5 12.5v-9h4l1.5 2h5.5v7z",
            Glyph::FolderPlus => "M7.5 12.5h-5v-9h4l1.5 2h5.5V8M12 9.5v5M9.5 12h5",
            Glyph::Tiles => {
                "M2.5 2.5h4.3v4.3H2.5zM9.2 2.5h4.3v4.3H9.2zM2.5 9.2h4.3v4.3H2.5zM9.2 9.2h4.3v4.3H9.2z"
            }
            Glyph::Rows => "M2.5 3.5h11M2.5 8h11M2.5 12.5h11",
            Glyph::Columns => "M2 3h12v10H2zM6 3v10M10 3v10",
            Glyph::Server => "M2.5 3h11v4h-11zM2.5 9h11v4h-11zM5 5h.01M5 11h.01",
            Glyph::Laptop => "M3 3.5h10v7H3zM1.5 13h13",
            Glyph::Globe => {
                "M8 14A6 6 0 1 0 8 2a6 6 0 0 0 0 12ZM2 8h12M8 2c2 1.8 2.6 3.8 2.6 6S10 12.2 8 14C6 12.2 5.4 10.2 5.4 8S6 3.8 8 2Z"
            }
            Glyph::Minus => "M4 8h8",
            Glyph::Menu => "M2.5 4.5h11M2.5 8h11M2.5 11.5h11",
            Glyph::Microphone => {
                "M8 2a2 2 0 0 0-2 2v3.5a2 2 0 0 0 4 0V4a2 2 0 0 0-2-2ZM3.500 7.500a4.500 4.500 0 0 0 9 0M8 12v2M5.800 14h4.400"
            }
            Glyph::Moon => "M13.2 9.6A5.6 5.6 0 0 1 6.4 2.8a5.6 5.6 0 1 0 6.8 6.8Z",
            Glyph::More => "M3.5 8v.1M8 8v.1M12.5 8v.1",
            Glyph::MouseRight => "M4 6a4 4 0 0 1 8 0v4a4 4 0 0 1-8 0zM8 2v5h4M9.7 4.500v.1",
            Glyph::Panel => "M2.5 3h11v10h-11zM10 3v10",
            Glyph::Pin => "M5.5 2.5h5M6.5 2.5v4L4 9.5h8L9.5 6.5v-4M8 9.5v4.5",
            Glyph::Play => "M5 3.2v9.600l7.500-4.800z",
            Glyph::Plus => "M8 3v10M3 8h10",
            Glyph::Redo => "M10 3.500 13 6.500l-3 3M13 6.500H6.500a3.500 3.500 0 0 0 0 7H8.500",
            Glyph::Restart => "M13 8a5 5 0 1 1-1.6-3.7M13 2.5v3h-3",
            Glyph::Search => "M7 11.5a4.5 4.5 0 1 0 0-9 4.5 4.5 0 0 0 0 9ZM10.3 10.3l3.2 3.2",
            Glyph::Send => "M8 13V3M4 7l4-4 4 4",
            Glyph::Settings => {
                "M2.5 5h5M11.5 5h2M2.5 11h2M8.5 11h5M9.5 7a2 2 0 1 0 0-4 2 2 0 0 0 0 4ZM6.5 13a2 2 0 1 0 0-4 2 2 0 0 0 0 4Z"
            }
            Glyph::Stop => "M4.5 4.5h7v7h-7z",
            Glyph::Sun => {
                "M8 10.8a2.8 2.8 0 1 0 0-5.6 2.8 2.8 0 0 0 0 5.6ZM8 1.5v1.4M8 13.1v1.4M1.5 8h1.4M13.1 8h1.4M3.4 3.4l1 1M11.6 11.6l1 1M3.4 12.6l1-1M11.6 4.4l1-1"
            }
            Glyph::Terminal => "M2 3h12v10H2zM4.5 6l2 2-2 2M8.5 10h3",
            Glyph::Pencil => "M3 13l.6-2.8 7.2-7.2 2.2 2.2-7.2 7.2L3 13ZM9.4 4.4l2.2 2.2",
            Glyph::Trash => "M2.5 4.5h11M6 4.5v-2h4v2M4 4.5l.7 9h6.6l.7-9M6.7 7v4M9.3 7v4",
            Glyph::Text => "M3.500 5V3h9v2M8 3v10M6.300 13h3.400",
            Glyph::Undo => "M6 3.500 3 6.500l3 3M3 6.500h6.500a3.500 3.500 0 0 1 0 7H7.500",
            Glyph::Upload => "M8 10.5v-8M4.5 6 8 2.5 11.5 6M2.5 13.5h11",
            Glyph::Windows => "M5.5 5.5h8.5v7.5H5.5zM3.5 10.5H2V3h8.5v.5",
        }
    }
}

/// The mark of cockpit: the horizon of a flight instrument, in the current text colour.
#[component]
pub fn Logo() -> impl IntoView {
    view! {
        <svg class="logo" viewBox="40 40 432 432" fill="currentColor" aria-hidden="true">
            <path d="M46.3 307.8A216 216 0 0 1 450 160.9L368.4 190.6A130 130 0 0 0 127.9 278.1Z" />
            <path d="M62 351.1A216 216 0 0 0 465.7 204.2Z" />
        </svg>
    }
}

#[component]
pub fn Icon(glyph: Glyph) -> impl IntoView {
    view! {
        <svg class="icon" viewBox="0 0 16 16" width="16" height="16" aria-hidden="true" focusable="false">
            <path d=glyph.path() />
        </svg>
    }
}
