use serde::{Deserialize, Serialize};

/// Supported keyboard layouts (`US QWERTY <-> RU ЙЦУКЕН`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Layout {
    En,
    Ru,
}

/// Russian physical keyboard layout variant.
/// - `RussianPc`: standard PC ЙЦУКЕН used by Linux, Windows, and macOS `com.apple.keylayout.RussianWin`.
/// - `RussianApple`: Apple Russian (`com.apple.keylayout.Russian`) where `Backslash` = `ё`/`Ё`,
///   `Grave` = `]`/`[`, `Shift+6` = `,`, `Shift+7` = `.`, and `Slash` = `/`/`?`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuVariant {
    #[default]
    RussianPc,
    RussianApple,
}

impl Layout {
    #[inline]
    pub const fn opposite(self) -> Self {
        match self {
            Layout::En => Layout::Ru,
            Layout::Ru => Layout::En,
        }
    }

    #[inline]
    pub const fn code(self) -> &'static str {
        match self {
            Layout::En => "EN",
            Layout::Ru => "RU",
        }
    }
}

/// Platform-independent physical key identifier aligned with Linux evdev / PS/2 Set 1 positions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PhysicalKey {
    // Number row
    Grave,
    Digit1,
    Digit2,
    Digit3,
    Digit4,
    Digit5,
    Digit6,
    Digit7,
    Digit8,
    Digit9,
    Digit0,
    Minus,
    Equal,
    // Top letter row
    Q,
    W,
    E,
    R,
    T,
    Y,
    U,
    I,
    O,
    P,
    LeftBrace,
    RightBrace,
    Backslash,
    // Home row
    A,
    S,
    D,
    F,
    G,
    H,
    J,
    K,
    L,
    Semicolon,
    Apostrophe,
    // Bottom row
    Z,
    X,
    C,
    V,
    B,
    N,
    M,
    Comma,
    Dot,
    Slash,
    // Control / triggers / modifiers
    Space,
    Enter,
    Tab,
    Backspace,
    Escape,
    CapsLock,
    Pause,
    LeftShift,
    RightShift,
    LeftCtrl,
    RightCtrl,
    LeftAlt,
    RightAlt,
    LeftMeta,
    RightMeta,
    Navigation,
    Other(u16),
}

impl PhysicalKey {
    /// Convert Linux `input-event-codes.h` evdev keycode to `PhysicalKey`.
    pub const fn from_evdev(code: u16) -> Self {
        match code {
            1 => Self::Escape,
            2 => Self::Digit1,
            3 => Self::Digit2,
            4 => Self::Digit3,
            5 => Self::Digit4,
            6 => Self::Digit5,
            7 => Self::Digit6,
            8 => Self::Digit7,
            9 => Self::Digit8,
            10 => Self::Digit9,
            11 => Self::Digit0,
            12 => Self::Minus,
            13 => Self::Equal,
            14 => Self::Backspace,
            15 => Self::Tab,
            16 => Self::Q,
            17 => Self::W,
            18 => Self::E,
            19 => Self::R,
            20 => Self::T,
            21 => Self::Y,
            22 => Self::U,
            23 => Self::I,
            24 => Self::O,
            25 => Self::P,
            26 => Self::LeftBrace,
            27 => Self::RightBrace,
            28 => Self::Enter,
            29 => Self::LeftCtrl,
            30 => Self::A,
            31 => Self::S,
            32 => Self::D,
            33 => Self::F,
            34 => Self::G,
            35 => Self::H,
            36 => Self::J,
            37 => Self::K,
            38 => Self::L,
            39 => Self::Semicolon,
            40 => Self::Apostrophe,
            41 => Self::Grave,
            42 => Self::LeftShift,
            43 => Self::Backslash,
            44 => Self::Z,
            45 => Self::X,
            46 => Self::C,
            47 => Self::V,
            48 => Self::B,
            49 => Self::N,
            50 => Self::M,
            51 => Self::Comma,
            52 => Self::Dot,
            53 => Self::Slash,
            54 => Self::RightShift,
            56 => Self::LeftAlt,
            57 => Self::Space,
            58 => Self::CapsLock,
            97 => Self::RightCtrl,
            100 => Self::RightAlt,
            102..=111 => Self::Navigation, // Home, Up, PgUp, Left, Right, End, Down, PgDn, Ins, Del
            119 => Self::Pause,
            125 => Self::LeftMeta,
            126 => Self::RightMeta,
            other => Self::Other(other),
        }
    }

    /// Convert `PhysicalKey` back to Linux evdev keycode.
    pub const fn to_evdev(self) -> Option<u16> {
        match self {
            Self::Escape => Some(1),
            Self::Digit1 => Some(2),
            Self::Digit2 => Some(3),
            Self::Digit3 => Some(4),
            Self::Digit4 => Some(5),
            Self::Digit5 => Some(6),
            Self::Digit6 => Some(7),
            Self::Digit7 => Some(8),
            Self::Digit8 => Some(9),
            Self::Digit9 => Some(10),
            Self::Digit0 => Some(11),
            Self::Minus => Some(12),
            Self::Equal => Some(13),
            Self::Backspace => Some(14),
            Self::Tab => Some(15),
            Self::Q => Some(16),
            Self::W => Some(17),
            Self::E => Some(18),
            Self::R => Some(19),
            Self::T => Some(20),
            Self::Y => Some(21),
            Self::U => Some(22),
            Self::I => Some(23),
            Self::O => Some(24),
            Self::P => Some(25),
            Self::LeftBrace => Some(26),
            Self::RightBrace => Some(27),
            Self::Enter => Some(28),
            Self::LeftCtrl => Some(29),
            Self::A => Some(30),
            Self::S => Some(31),
            Self::D => Some(32),
            Self::F => Some(33),
            Self::G => Some(34),
            Self::H => Some(35),
            Self::J => Some(36),
            Self::K => Some(37),
            Self::L => Some(38),
            Self::Semicolon => Some(39),
            Self::Apostrophe => Some(40),
            Self::Grave => Some(41),
            Self::LeftShift => Some(42),
            Self::Backslash => Some(43),
            Self::Z => Some(44),
            Self::X => Some(45),
            Self::C => Some(46),
            Self::V => Some(47),
            Self::B => Some(48),
            Self::N => Some(49),
            Self::M => Some(50),
            Self::Comma => Some(51),
            Self::Dot => Some(52),
            Self::Slash => Some(53),
            Self::RightShift => Some(54),
            Self::LeftAlt => Some(56),
            Self::Space => Some(57),
            Self::CapsLock => Some(58),
            Self::RightCtrl => Some(97),
            Self::RightAlt => Some(100),
            Self::Pause => Some(119),
            Self::LeftMeta => Some(125),
            Self::RightMeta => Some(126),
            Self::Navigation => None,
            Self::Other(c) => Some(c),
        }
    }

    /// Convert Windows hardware scan code (PS/2 Set 1) + extended flag (`LLKHF_EXTENDED`) + `vkCode` to `PhysicalKey`.
    pub const fn from_win_scan(scan: u16, extended: bool, vk: u32) -> Self {
        if vk == 0x13 {
            // VK_PAUSE has a multi-byte hardware scancode sequence on PS/2.
            return Self::Pause;
        }
        if extended {
            return match scan {
                0x1D => Self::RightCtrl,
                0x38 => Self::RightAlt,
                0x5B => Self::LeftMeta,
                0x5C => Self::RightMeta,
                0x1C => Self::Enter, // Numpad Enter
                0x47..=0x53 => Self::Navigation,
                other => Self::Other(other | 0xE000),
            };
        }
        // Main typing block PS/2 Set 1 scancodes 0x01..=0x3A match Linux evdev 1..=58 1-to-1.
        if scan >= 1 && scan <= 58 {
            return Self::from_evdev(scan);
        }
        Self::Other(scan)
    }

    /// Returns `(unshifted, shifted, affected_by_capslock)` in US QWERTY.
    pub const fn en_chars(self) -> Option<(char, char, bool)> {
        Some(match self {
            Self::Grave => ('`', '~', false),
            Self::Digit1 => ('1', '!', false),
            Self::Digit2 => ('2', '@', false),
            Self::Digit3 => ('3', '#', false),
            Self::Digit4 => ('4', '$', false),
            Self::Digit5 => ('5', '%', false),
            Self::Digit6 => ('6', '^', false),
            Self::Digit7 => ('7', '&', false),
            Self::Digit8 => ('8', '*', false),
            Self::Digit9 => ('9', '(', false),
            Self::Digit0 => ('0', ')', false),
            Self::Minus => ('-', '_', false),
            Self::Equal => ('=', '+', false),
            Self::Q => ('q', 'Q', true),
            Self::W => ('w', 'W', true),
            Self::E => ('e', 'E', true),
            Self::R => ('r', 'R', true),
            Self::T => ('t', 'T', true),
            Self::Y => ('y', 'Y', true),
            Self::U => ('u', 'U', true),
            Self::I => ('i', 'I', true),
            Self::O => ('o', 'O', true),
            Self::P => ('p', 'P', true),
            Self::LeftBrace => ('[', '{', false),
            Self::RightBrace => (']', '}', false),
            Self::Backslash => ('\\', '|', false),
            Self::A => ('a', 'A', true),
            Self::S => ('s', 'S', true),
            Self::D => ('d', 'D', true),
            Self::F => ('f', 'F', true),
            Self::G => ('g', 'G', true),
            Self::H => ('h', 'H', true),
            Self::J => ('j', 'J', true),
            Self::K => ('k', 'K', true),
            Self::L => ('l', 'L', true),
            Self::Semicolon => (';', ':', false),
            Self::Apostrophe => ('\'', '"', false),
            Self::Z => ('z', 'Z', true),
            Self::X => ('x', 'X', true),
            Self::C => ('c', 'C', true),
            Self::V => ('v', 'V', true),
            Self::B => ('b', 'B', true),
            Self::N => ('n', 'N', true),
            Self::M => ('m', 'M', true),
            Self::Comma => (',', '<', false),
            Self::Dot => ('.', '>', false),
            Self::Slash => ('/', '?', false),
            _ => return None,
        })
    }

    /// Convert macOS Carbon `Events.h` ANSI virtual keycode (`CGKeyCode`) to `PhysicalKey`.
    /// Preserves ISO Section (`0x0A`) and JIS keys (`0x5D/0x5E/0x5F/0x66/0x68`) as `Other(code)`
    /// rather than blindly swapping `0x0A <-> 0x32`.
    pub const fn from_macos_keycode(code: u16) -> Self {
        match code {
            0x32 => Self::Grave,
            0x12 => Self::Digit1,
            0x13 => Self::Digit2,
            0x14 => Self::Digit3,
            0x15 => Self::Digit4,
            0x17 => Self::Digit5,
            0x16 => Self::Digit6,
            0x1A => Self::Digit7,
            0x1C => Self::Digit8,
            0x19 => Self::Digit9,
            0x1D => Self::Digit0,
            0x1B => Self::Minus,
            0x18 => Self::Equal,
            0x0C => Self::Q,
            0x0D => Self::W,
            0x0E => Self::E,
            0x0F => Self::R,
            0x11 => Self::T,
            0x10 => Self::Y,
            0x20 => Self::U,
            0x22 => Self::I,
            0x1F => Self::O,
            0x23 => Self::P,
            0x21 => Self::LeftBrace,
            0x1E => Self::RightBrace,
            0x2A => Self::Backslash,
            0x00 => Self::A,
            0x01 => Self::S,
            0x02 => Self::D,
            0x03 => Self::F,
            0x05 => Self::G,
            0x04 => Self::H,
            0x26 => Self::J,
            0x28 => Self::K,
            0x25 => Self::L,
            0x29 => Self::Semicolon,
            0x27 => Self::Apostrophe,
            0x06 => Self::Z,
            0x07 => Self::X,
            0x08 => Self::C,
            0x09 => Self::V,
            0x0B => Self::B,
            0x2D => Self::N,
            0x2E => Self::M,
            0x2B => Self::Comma,
            0x2F => Self::Dot,
            0x2C => Self::Slash,
            0x24 => Self::Enter,
            0x30 => Self::Tab,
            0x31 => Self::Space,
            0x33 => Self::Backspace,
            0x35 => Self::Escape,
            0x38 => Self::LeftShift,
            0x3C => Self::RightShift,
            0x3B => Self::LeftCtrl,
            0x3E => Self::RightCtrl,
            0x3A => Self::LeftAlt,
            0x3D => Self::RightAlt,
            0x37 => Self::LeftMeta,
            0x36 => Self::RightMeta,
            0x39 => Self::CapsLock,
            0x73 | 0x74 | 0x75 | 0x77 | 0x79 | 0x7B..=0x7E => Self::Navigation,
            other => Self::Other(other),
        }
    }

    /// Convert `PhysicalKey` back to macOS Carbon `Events.h` ANSI virtual keycode.
    pub const fn to_macos_keycode(self) -> Option<u16> {
        match self {
            Self::Grave => Some(0x32),
            Self::Digit1 => Some(0x12),
            Self::Digit2 => Some(0x13),
            Self::Digit3 => Some(0x14),
            Self::Digit4 => Some(0x15),
            Self::Digit5 => Some(0x17),
            Self::Digit6 => Some(0x16),
            Self::Digit7 => Some(0x1A),
            Self::Digit8 => Some(0x1C),
            Self::Digit9 => Some(0x19),
            Self::Digit0 => Some(0x1D),
            Self::Minus => Some(0x1B),
            Self::Equal => Some(0x18),
            Self::Q => Some(0x0C),
            Self::W => Some(0x0D),
            Self::E => Some(0x0E),
            Self::R => Some(0x0F),
            Self::T => Some(0x11),
            Self::Y => Some(0x10),
            Self::U => Some(0x20),
            Self::I => Some(0x22),
            Self::O => Some(0x1F),
            Self::P => Some(0x23),
            Self::LeftBrace => Some(0x21),
            Self::RightBrace => Some(0x1E),
            Self::Backslash => Some(0x2A),
            Self::A => Some(0x00),
            Self::S => Some(0x01),
            Self::D => Some(0x02),
            Self::F => Some(0x03),
            Self::G => Some(0x05),
            Self::H => Some(0x04),
            Self::J => Some(0x26),
            Self::K => Some(0x28),
            Self::L => Some(0x25),
            Self::Semicolon => Some(0x29),
            Self::Apostrophe => Some(0x27),
            Self::Z => Some(0x06),
            Self::X => Some(0x07),
            Self::C => Some(0x08),
            Self::V => Some(0x09),
            Self::B => Some(0x0B),
            Self::N => Some(0x2D),
            Self::M => Some(0x2E),
            Self::Comma => Some(0x2B),
            Self::Dot => Some(0x2F),
            Self::Slash => Some(0x2C),
            Self::Enter => Some(0x24),
            Self::Tab => Some(0x30),
            Self::Space => Some(0x31),
            Self::Backspace => Some(0x33),
            Self::Escape => Some(0x35),
            Self::LeftShift => Some(0x38),
            Self::RightShift => Some(0x3C),
            Self::LeftCtrl => Some(0x3B),
            Self::RightCtrl => Some(0x3E),
            Self::LeftAlt => Some(0x3A),
            Self::RightAlt => Some(0x3D),
            Self::LeftMeta => Some(0x37),
            Self::RightMeta => Some(0x36),
            Self::CapsLock => Some(0x39),
            Self::Pause | Self::Navigation => None,
            Self::Other(c) => Some(c),
        }
    }

    /// Returns `(unshifted, shifted, affected_by_capslock)` in RU ЙЦУКЕН (PC variant).
    pub const fn ru_chars(self) -> Option<(char, char, bool)> {
        self.ru_chars_for(RuVariant::RussianPc)
    }

    /// Returns `(unshifted, shifted, affected_by_capslock)` in the requested Russian keyboard variant.
    pub const fn ru_chars_for(self, variant: RuVariant) -> Option<(char, char, bool)> {
        if matches!(variant, RuVariant::RussianApple) {
            match self {
                Self::Grave => return Some((']', '[', false)),
                Self::Digit4 => return Some(('4', '%', false)),
                Self::Digit5 => return Some(('5', ':', false)),
                Self::Digit6 => return Some(('6', ',', false)),
                Self::Digit7 => return Some(('7', '.', false)),
                Self::Digit8 => return Some(('8', ';', false)),
                Self::Backslash => return Some(('ё', 'Ё', true)),
                Self::Slash => return Some(('/', '?', false)),
                _ => {}
            }
        }
        Some(match self {
            Self::Grave => ('ё', 'Ё', true),
            Self::Digit1 => ('1', '!', false),
            Self::Digit2 => ('2', '"', false),
            Self::Digit3 => ('3', '№', false),
            Self::Digit4 => ('4', ';', false),
            Self::Digit5 => ('5', '%', false),
            Self::Digit6 => ('6', ':', false),
            Self::Digit7 => ('7', '?', false),
            Self::Digit8 => ('8', '*', false),
            Self::Digit9 => ('9', '(', false),
            Self::Digit0 => ('0', ')', false),
            Self::Minus => ('-', '_', false),
            Self::Equal => ('=', '+', false),
            Self::Q => ('й', 'Й', true),
            Self::W => ('ц', 'Ц', true),
            Self::E => ('у', 'У', true),
            Self::R => ('к', 'К', true),
            Self::T => ('е', 'Е', true),
            Self::Y => ('н', 'Н', true),
            Self::U => ('г', 'Г', true),
            Self::I => ('ш', 'Ш', true),
            Self::O => ('щ', 'Щ', true),
            Self::P => ('з', 'З', true),
            Self::LeftBrace => ('х', 'Х', true),
            Self::RightBrace => ('ъ', 'Ъ', true),
            Self::Backslash => ('\\', '/', false),
            Self::A => ('ф', 'Ф', true),
            Self::S => ('ы', 'Ы', true),
            Self::D => ('в', 'В', true),
            Self::F => ('а', 'А', true),
            Self::G => ('п', 'П', true),
            Self::H => ('р', 'Р', true),
            Self::J => ('о', 'О', true),
            Self::K => ('л', 'Л', true),
            Self::L => ('д', 'Д', true),
            Self::Semicolon => ('ж', 'Ж', true),
            Self::Apostrophe => ('э', 'Э', true),
            Self::Z => ('я', 'Я', true),
            Self::X => ('ч', 'Ч', true),
            Self::C => ('с', 'С', true),
            Self::V => ('м', 'М', true),
            Self::B => ('и', 'И', true),
            Self::N => ('т', 'Т', true),
            Self::M => ('ь', 'Ь', true),
            Self::Comma => ('б', 'Б', true),
            Self::Dot => ('ю', 'Ю', true),
            Self::Slash => ('.', ',', false),
            _ => return None,
        })
    }

    #[inline]
    pub const fn is_letter_in(self, layout: Layout) -> bool {
        self.is_letter_in_variant(layout, RuVariant::RussianPc)
    }

    #[inline]
    pub const fn is_letter_in_variant(self, layout: Layout, ru_variant: RuVariant) -> bool {
        match layout {
            Layout::En => matches!(self.en_chars(), Some((_, _, true))),
            Layout::Ru => matches!(self.ru_chars_for(ru_variant), Some((_, _, true))),
        }
    }

    #[inline]
    pub const fn is_letter_in_either(self) -> bool {
        self.is_letter_in(Layout::En) || self.is_letter_in(Layout::Ru)
    }

    #[inline]
    pub const fn is_printable(self) -> bool {
        self.en_chars().is_some()
    }

    #[inline]
    pub const fn is_modifier(self) -> bool {
        matches!(
            self,
            Self::LeftShift
                | Self::RightShift
                | Self::LeftCtrl
                | Self::RightCtrl
                | Self::LeftAlt
                | Self::RightAlt
                | Self::LeftMeta
                | Self::RightMeta
        )
    }

    /// Map a character (from US QWERTY or RU ЙЦУКЕН) back to its physical key and shift state.
    pub fn from_char(ch: char) -> Option<(Self, Layout, bool)> {
        const ALL_PRINTABLE: &[PhysicalKey] = &[
            PhysicalKey::Grave,
            PhysicalKey::Digit1,
            PhysicalKey::Digit2,
            PhysicalKey::Digit3,
            PhysicalKey::Digit4,
            PhysicalKey::Digit5,
            PhysicalKey::Digit6,
            PhysicalKey::Digit7,
            PhysicalKey::Digit8,
            PhysicalKey::Digit9,
            PhysicalKey::Digit0,
            PhysicalKey::Minus,
            PhysicalKey::Equal,
            PhysicalKey::Q,
            PhysicalKey::W,
            PhysicalKey::E,
            PhysicalKey::R,
            PhysicalKey::T,
            PhysicalKey::Y,
            PhysicalKey::U,
            PhysicalKey::I,
            PhysicalKey::O,
            PhysicalKey::P,
            PhysicalKey::LeftBrace,
            PhysicalKey::RightBrace,
            PhysicalKey::Backslash,
            PhysicalKey::A,
            PhysicalKey::S,
            PhysicalKey::D,
            PhysicalKey::F,
            PhysicalKey::G,
            PhysicalKey::H,
            PhysicalKey::J,
            PhysicalKey::K,
            PhysicalKey::L,
            PhysicalKey::Semicolon,
            PhysicalKey::Apostrophe,
            PhysicalKey::Z,
            PhysicalKey::X,
            PhysicalKey::C,
            PhysicalKey::V,
            PhysicalKey::B,
            PhysicalKey::N,
            PhysicalKey::M,
            PhysicalKey::Comma,
            PhysicalKey::Dot,
            PhysicalKey::Slash,
        ];
        for &k in ALL_PRINTABLE {
            if let Some((u, s, _)) = k.en_chars() {
                if ch == u {
                    return Some((k, Layout::En, false));
                }
                if ch == s {
                    return Some((k, Layout::En, true));
                }
            }
        }
        for &k in ALL_PRINTABLE {
            if let Some((u, s, _)) = k.ru_chars() {
                if ch == u {
                    return Some((k, Layout::Ru, false));
                }
                if ch == s {
                    return Some((k, Layout::Ru, true));
                }
            }
        }
        None
    }
}

/// Recorded physical keystroke with modifier states at the time of press.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyStroke {
    pub key: PhysicalKey,
    pub shift: bool,
    pub capslock: bool,
}

impl KeyStroke {
    #[inline]
    pub const fn new(key: PhysicalKey, shift: bool, capslock: bool) -> Self {
        Self {
            key,
            shift,
            capslock,
        }
    }

    pub const fn to_char(self, layout: Layout) -> Option<char> {
        self.to_char_with_variant(layout, RuVariant::RussianPc)
    }

    pub const fn to_char_with_variant(self, layout: Layout, ru_variant: RuVariant) -> Option<char> {
        let entry = match layout {
            Layout::En => self.key.en_chars(),
            Layout::Ru => self.key.ru_chars_for(ru_variant),
        };
        let Some((unshifted, shifted, capslock_affects)) = entry else {
            return None;
        };
        let effective_shift = if capslock_affects {
            self.shift ^ self.capslock
        } else {
            self.shift
        };
        Some(if effective_shift { shifted } else { unshifted })
    }

    /// Return a new `KeyStroke` whose effective case in `target_layout` matches `want_upper`.
    pub const fn with_letter_case(
        self,
        target_layout: Layout,
        want_upper: bool,
        target_capslock: bool,
    ) -> Self {
        self.with_letter_case_with_variant(
            target_layout,
            want_upper,
            target_capslock,
            RuVariant::RussianPc,
        )
    }

    pub const fn with_letter_case_with_variant(
        self,
        target_layout: Layout,
        want_upper: bool,
        target_capslock: bool,
        ru_variant: RuVariant,
    ) -> Self {
        let affects = match target_layout {
            Layout::En => matches!(self.key.en_chars(), Some((_, _, true))),
            Layout::Ru => matches!(self.key.ru_chars_for(ru_variant), Some((_, _, true))),
        };
        if !affects {
            return Self {
                key: self.key,
                shift: self.shift,
                capslock: target_capslock,
            };
        }
        Self {
            key: self.key,
            shift: want_upper ^ target_capslock,
            capslock: target_capslock,
        }
    }
}

/// Decode a sequence of physical strokes into a string under the given layout (PC RU variant).
pub fn decode_strokes(strokes: &[KeyStroke], layout: Layout) -> String {
    decode_strokes_with_variant(strokes, layout, RuVariant::RussianPc)
}

/// Decode a sequence of physical strokes under the given layout and Russian keyboard variant.
pub fn decode_strokes_with_variant(
    strokes: &[KeyStroke],
    layout: Layout,
    ru_variant: RuVariant,
) -> String {
    let mut out = String::with_capacity(strokes.len() * 2);
    for s in strokes {
        if let Some(ch) = s.to_char_with_variant(layout, ru_variant) {
            out.push(ch);
        }
    }
    out
}

/// Encode a string typed in `layout` into synthetic `KeyStroke`s (for testing and selection conversion).
pub fn encode_text_as_strokes(text: &str, layout: Layout) -> Vec<KeyStroke> {
    encode_text_as_strokes_with_variant(text, layout, RuVariant::RussianPc)
}

pub fn encode_text_as_strokes_with_variant(
    text: &str,
    layout: Layout,
    ru_variant: RuVariant,
) -> Vec<KeyStroke> {
    let mut out = Vec::with_capacity(text.chars().count());
    for ch in text.chars() {
        if ch == ' ' {
            out.push(KeyStroke::new(PhysicalKey::Space, false, false));
            continue;
        }
        let found = match layout {
            Layout::En => find_key_for_en(ch),
            Layout::Ru => find_key_for_ru(ch, ru_variant),
        };
        if let Some((key, shift)) = found {
            out.push(KeyStroke::new(key, shift, false));
        }
    }
    out
}

fn find_key_for_en(ch: char) -> Option<(PhysicalKey, bool)> {
    // Check all keys for exact EN match.
    for code in 2u16..=53 {
        let k = PhysicalKey::from_evdev(code);
        if let Some((u, s, _)) = k.en_chars() {
            if ch == u {
                return Some((k, false));
            }
            if ch == s {
                return Some((k, true));
            }
        }
    }
    None
}

fn find_key_for_ru(ch: char, ru_variant: RuVariant) -> Option<(PhysicalKey, bool)> {
    for code in 2u16..=53 {
        let k = PhysicalKey::from_evdev(code);
        if let Some((u, s, _)) = k.ru_chars_for(ru_variant) {
            if ch == u {
                return Some((k, false));
            }
            if ch == s {
                return Some((k, true));
            }
        }
    }
    None
}

/// Convert arbitrary Unicode text (e.g. from selection/clipboard) between EN and RU layouts.
/// Auto-detects direction if `from` is `None`.
pub fn convert_selection_text(text: &str, from: Option<Layout>) -> (String, Layout) {
    convert_selection_text_with_variant(text, from, RuVariant::RussianPc)
}

pub fn convert_selection_text_with_variant(
    text: &str,
    from: Option<Layout>,
    ru_variant: RuVariant,
) -> (String, Layout) {
    let src = from.unwrap_or_else(|| detect_dominant_script(text).unwrap_or(Layout::En));
    let dst = src.opposite();
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        let mapped = match src {
            Layout::En => find_key_for_en(ch).and_then(|(k, shift)| {
                KeyStroke::new(k, shift, false).to_char_with_variant(dst, ru_variant)
            }),
            Layout::Ru => find_key_for_ru(ch, ru_variant).and_then(|(k, shift)| {
                KeyStroke::new(k, shift, false).to_char_with_variant(dst, ru_variant)
            }),
        };
        out.push(mapped.unwrap_or(ch));
    }
    (out, dst)
}

/// Detect whether text is predominantly Latin (`En`) or Cyrillic (`Ru`).
pub fn detect_dominant_script(text: &str) -> Option<Layout> {
    let mut lat = 0usize;
    let mut cyr = 0usize;
    for ch in text.chars() {
        if ch.is_ascii_alphabetic() {
            lat += 1;
        } else if is_cyrillic_letter(ch) {
            cyr += 1;
        }
    }
    if lat == 0 && cyr == 0 {
        None
    } else if cyr >= lat {
        Some(Layout::Ru)
    } else {
        Some(Layout::En)
    }
}

#[inline]
pub fn is_cyrillic_letter(ch: char) -> bool {
    matches!(ch, 'а'..='я' | 'А'..='Я' | 'ё' | 'Ё')
}

#[inline]
pub fn fold_ru_char(ch: char) -> char {
    match ch {
        'ё' | 'Ё' => 'е',
        other => other.to_lowercase().next().unwrap_or(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_canonical_examples() {
        for (en, ru) in [
            ("ghbdtn", "привет"),
            ("rfr", "как"),
            ("ltkf&", "дела?"),
            ("k.,k.", "люблю"),
            (";bpym", "жизнь"),
            ("[jhjij", "хорошо"),
            ("`krf", "ёлка"),
            ("c]tcnm", "съесть"),
            ("Ghbdtn", "Привет"),
            ("ghbdtn/", "привет."),
        ] {
            let strokes = encode_text_as_strokes(en, Layout::En);
            assert_eq!(decode_strokes(&strokes, Layout::Ru), ru, "en={en}");
            assert_eq!(
                decode_strokes(&strokes, Layout::En),
                en,
                "roundtrip en={en}"
            );
        }
    }

    #[test]
    fn capslock_affects_ru_punctuation_letters_but_not_en_punctuation() {
        let k = KeyStroke::new(PhysicalKey::Comma, false, true);
        assert_eq!(k.to_char(Layout::En), Some(','));
        assert_eq!(k.to_char(Layout::Ru), Some('Б'));
    }

    #[test]
    fn selection_conversion_both_directions() {
        let (converted, target) = convert_selection_text("ghbdtn rfr ltkf&", None);
        assert_eq!(target, Layout::Ru);
        assert_eq!(converted, "привет как дела?");

        let (converted_en, target_en) = convert_selection_text("руддщ цщкдв", None);
        assert_eq!(target_en, Layout::En);
        assert_eq!(converted_en, "hello world");
    }

    #[test]
    fn macos_keycodes_and_apple_russian_variant() {
        // Verify ANSI Events.h round-trip for representative keys & ISO/JIS non-swap.
        assert_eq!(PhysicalKey::from_macos_keycode(0x00), PhysicalKey::A);
        assert_eq!(PhysicalKey::from_macos_keycode(0x32), PhysicalKey::Grave);
        assert_eq!(
            PhysicalKey::from_macos_keycode(0x2A),
            PhysicalKey::Backslash
        );
        assert_eq!(
            PhysicalKey::from_macos_keycode(0x33),
            PhysicalKey::Backspace
        );
        assert_eq!(PhysicalKey::from_macos_keycode(0x31), PhysicalKey::Space);
        assert_eq!(PhysicalKey::from_macos_keycode(0x24), PhysicalKey::Enter);
        assert_eq!(
            PhysicalKey::from_macos_keycode(0x75),
            PhysicalKey::Navigation
        );
        assert_eq!(
            PhysicalKey::from_macos_keycode(0x0A),
            PhysicalKey::Other(0x0A)
        );
        assert_eq!(PhysicalKey::A.to_macos_keycode(), Some(0x00));
        assert_eq!(PhysicalKey::Backspace.to_macos_keycode(), Some(0x33));

        // Apple Russian (`com.apple.keylayout.Russian`): Backslash = ё, Shift+6 = `,`, Shift+7 = `.`, Slash = `/` / `?`.
        assert_eq!(
            KeyStroke::new(PhysicalKey::Backslash, false, false)
                .to_char_with_variant(Layout::Ru, RuVariant::RussianApple),
            Some('ё')
        );
        assert_eq!(
            KeyStroke::new(PhysicalKey::Digit6, true, false)
                .to_char_with_variant(Layout::Ru, RuVariant::RussianApple),
            Some(',')
        );
        assert_eq!(
            KeyStroke::new(PhysicalKey::Digit7, true, false)
                .to_char_with_variant(Layout::Ru, RuVariant::RussianApple),
            Some('.')
        );
        assert_eq!(
            KeyStroke::new(PhysicalKey::Slash, true, false)
                .to_char_with_variant(Layout::Ru, RuVariant::RussianApple),
            Some('?')
        );

        let strokes = encode_text_as_strokes("\\krf", Layout::En);
        assert_eq!(
            decode_strokes_with_variant(&strokes, Layout::Ru, RuVariant::RussianApple),
            "ёлка"
        );
        let (q_converted, q_target) =
            convert_selection_text_with_variant("rfr ltkf?", None, RuVariant::RussianApple);
        assert_eq!(q_target, Layout::Ru);
        assert_eq!(q_converted, "как дела?");
    }
}
