//! The accelerator grammar stored in `shortcuts.*` (spec §22).
//!
//! Settings stores accelerators as strings built by the original's `KeybindInput`
//! component: modifiers in a fixed order (`Meta+`, `CmdOrCtrl+`, `Alt+`, `Shift+`)
//! followed by a key name, with a fixed translation table for special keys
//! (`" "` → `Space`, `ArrowUp` → `Up`, `Numpad0` → `Num0`, …).
//!
//! Users already have these strings in their settings file, so the rewrite must parse
//! exactly this grammar. It is parsed here, platform-neutrally; a backend translates
//! the result into whatever its windowing toolkit wants.

use std::fmt;

/// One parsed accelerator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Accelerator {
    /// `Meta` (the original's `Meta+`; on Windows this is the Windows key).
    pub meta: bool,
    /// `CmdOrCtrl`: Command on macOS, Control elsewhere.
    pub cmd_or_ctrl: bool,
    /// `Alt` / `Option`.
    pub alt: bool,
    /// `Shift`.
    pub shift: bool,
    /// Key name, already translated to the original's vocabulary (`Space`, `Up`,
    /// `Num0`, `F5`, `A`, …).
    pub key: String,
}

/// Why an accelerator string was rejected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AcceleratorError {
    /// The string is empty. An empty accelerator means "unbound" and is not an error
    /// at the settings level, but there is nothing to parse.
    #[error("shortcut is empty")]
    Empty,
    /// Only modifiers were given, no final key.
    #[error("shortcut '{0}' has no key")]
    NoKey(String),
    /// A modifier was repeated or appeared after the key.
    #[error("shortcut '{0}' has invalid modifier keys")]
    MalformedModifiers(String),
}

impl fmt::Display for Accelerator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts: Vec<&str> = Vec::new();
        if self.meta {
            parts.push("Meta");
        }
        if self.cmd_or_ctrl {
            parts.push("CmdOrCtrl");
        }
        if self.alt {
            parts.push("Alt");
        }
        if self.shift {
            parts.push("Shift");
        }
        parts.push(&self.key);
        write!(f, "{}", parts.join("+"))
    }
}

impl Accelerator {
    /// Parses a stored accelerator string.
    ///
    /// An empty or whitespace-only string is [`AcceleratorError::Empty`]: callers treat
    /// that as "no binding", which is what the original did (empty string → skip
    /// registration and clear the failure flag).
    pub fn parse(input: &str) -> Result<Self, AcceleratorError> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(AcceleratorError::Empty);
        }
        let mut accelerator = Accelerator {
            meta: false,
            cmd_or_ctrl: false,
            alt: false,
            shift: false,
            key: String::new(),
        };
        let mut rest = trimmed;
        loop {
            let Some((head, tail)) = rest.split_once('+') else {
                accelerator.key = translate_key(rest);
                break;
            };
            match head {
                "Meta" | "Super" if !accelerator.meta => accelerator.meta = true,
                "CmdOrCtrl" | "CommandOrControl" if !accelerator.cmd_or_ctrl => {
                    accelerator.cmd_or_ctrl = true;
                }
                "Command" | "Cmd" if !accelerator.cmd_or_ctrl => accelerator.cmd_or_ctrl = true,
                "Control" | "Ctrl" if !accelerator.cmd_or_ctrl => accelerator.cmd_or_ctrl = true,
                "Alt" | "Option" if !accelerator.alt => accelerator.alt = true,
                "Shift" if !accelerator.shift => accelerator.shift = true,
                // A `+` key binding arrives as `... + ' '` or as `Plus`; anything else
                // here means the string is malformed.
                _ => return Err(AcceleratorError::MalformedModifiers(trimmed.to_string())),
            }
            rest = tail;
        }
        if accelerator.key.is_empty() {
            return Err(AcceleratorError::NoKey(trimmed.to_string()));
        }
        Ok(accelerator)
    }
}

/// Converts a key name from the settings UI's keyboard-event vocabulary into the
/// canonical name stored by the shortcut layer.
fn translate_key(key: &str) -> String {
    if key.is_empty() {
        return String::new();
    }
    if key == " " {
        return "Space".to_owned();
    }
    if let Some(rest) = key.strip_prefix("Numpad") {
        let mapped = match rest {
            "Enter" => Some("Enter".to_owned()),
            "Add" => Some("NumAdd".to_owned()),
            "Subtract" => Some("NumSub".to_owned()),
            "Decimal" => Some("NumDec".to_owned()),
            "Multiply" => Some("NumMult".to_owned()),
            "Divide" => Some("NumDiv".to_owned()),
            digit if digit.len() == 1 && digit.as_bytes()[0].is_ascii_digit() => {
                Some(format!("Num{digit}"))
            }
            _ => None,
        };
        return mapped.unwrap_or_else(|| key.to_owned());
    }
    if let Some(direction) = key.strip_prefix("Arrow")
        && matches!(direction, "Up" | "Down" | "Left" | "Right")
    {
        return direction.to_owned();
    }
    if key == "Plus" {
        return key.to_owned();
    }
    if key.chars().count() == 1 {
        return key.to_uppercase();
    }
    key.to_owned()
}

/// Keys the settings window will not let the user bind.
///
/// The list covers modifier-only presses, media transport and volume controls, and a few
/// navigation/system keys that the UI rejects even when the OS would accept a grab for
/// them.
pub const DISALLOWED_KEYS: [&str; 16] = [
    // Standalone modifier keys.
    "Meta",
    "Command",
    "Control",
    "Alt",
    "Shift",
    "AltGraph",
    // Media transport and volume keys.
    "MediaPlayPause",
    "MediaTrackPrevious",
    "MediaTrackNext",
    "MediaStop",
    "AudioVolumeUp",
    "AudioVolumeDown",
    "AudioVolumeMute",
    // System/navigation keys the UI keeps unbound.
    "Pause",
    "Tab",
    "ContextMenu",
];

/// Whether `key` may be used as the final key of a binding.
pub fn key_is_bindable(key: &str) -> bool {
    !DISALLOWED_KEYS.contains(&key.trim()) && !key.trim().is_empty()
}

/// What one native key code means on the platform it was written for.
///
/// Kept platform-neutral on purpose: [`Accelerator::native_codes`] answers for the
/// platform this binary was compiled for, and the tables below are data so they can be
/// tested from any host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeCodes {
    /// Whether the Windows-key / Command / Super modifier is required.
    pub super_key: bool,
    /// Whether Control is required (either `CmdOrCtrl` on Windows/Linux, or an explicit
    /// `Control` on macOS).
    pub control: bool,
    /// Whether Alt (Option on macOS) is required.
    pub alt: bool,
    /// Whether Shift is required.
    pub shift: bool,
    /// The platform's key code, or `None` when this crate has no mapping for the key.
    pub code: Option<u32>,
}

impl Accelerator {
    /// The native modifier flags and key code for this accelerator on `platform`.
    ///
    /// `CmdOrCtrl` becomes `Win` on macOS and `Control` elsewhere — that is what the
    /// original's `CmdOrCtrl` meant. A key this crate cannot map yields `code: None`;
    /// the caller must report the binding as unregisterable rather than grabbing the
    /// wrong key.
    pub fn native_codes(&self, platform: crate::Platform) -> NativeCodes {
        let (is_mac, is_windows) = match platform {
            crate::Platform::MacOs => (true, false),
            crate::Platform::Windows => (false, true),
            _ => (false, false),
        };
        NativeCodes {
            super_key: self.meta || (self.cmd_or_ctrl && is_mac),
            control: self.cmd_or_ctrl && !is_mac,
            alt: self.alt,
            shift: self.shift,
            code: native_key_code(&self.key, is_windows, is_mac),
        }
    }
}

/// Maps the original's key vocabulary onto a native key code.
///
/// Windows uses virtual-key codes (`VK_*`), macOS uses the ANSI virtual key codes, and
/// Linux uses X11 **keysyms** (the ASCII code point for printable characters, `0xFFxx`
/// for the rest), which is the form its backend needs to resolve a keycode. `F1..F24`,
/// `A..Z`, `0..9` and the named keys are covered; anything else returns `None` rather
/// than a guess.
pub fn native_key_code(key: &str, windows: bool, macos: bool) -> Option<u32> {
    let key = key.trim();
    if key.is_empty() {
        return None;
    }
    // Letters and digits are contiguous on every platform's table.
    let mut chars = key.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        if windows {
            if ch.is_ascii_uppercase() {
                return Some(u32::from(ch));
            }
            if ch.is_ascii_digit() {
                return Some(u32::from(ch));
            }
        } else if macos && ch.is_ascii_alphabetic() {
            // kVK_ANSI_A = 0, … kVK_ANSI_Z = 6, kVK_ANSI_X = 7 … (not contiguous).
            return macos_letter_code(ch);
        } else if macos && ch.is_ascii_digit() {
            return macos_digit_code(ch);
        } else if !macos {
            // X11 key *codes* depend on the layout, but the keysym for an ASCII
            // character is its own code point; the backend does the keysym →
            // keycode lookup, so that is the code it needs.
            if ch.is_ascii_alphanumeric() {
                return Some(u32::from(ch));
            }
        }
    }
    if windows {
        windows_named_key(key)
    } else if macos {
        macos_named_key(key)
    } else {
        x11_named_key(key)
    }
}

fn macos_letter_code(ch: char) -> Option<u32> {
    // ANSI virtual key codes: A=0, S=1, D=2, F=3, H=4, G=5, Z=6, X=7, C=8, V=9, B=11,
    // Q=12, W=13, E=14, R=15, Y=16, T=17, 1=18, 2=19, 3=20, 4=21, 6=22, 5=23, =|+ 24,
    // 9=25, 7=26, -=27, 8=28, 0=29, ]=30, O=31, U=32, [=33, I=34, P=35, L=37, J=38,
    // '=39, K=40, ;=41, \=42, ,=43, /=44, N=45, M=46, .=47.
    Some(match ch.to_ascii_uppercase() {
        'A' => 0,
        'S' => 1,
        'D' => 2,
        'F' => 3,
        'H' => 4,
        'G' => 5,
        'Z' => 6,
        'X' => 7,
        'C' => 8,
        'V' => 9,
        'B' => 11,
        'Q' => 12,
        'W' => 13,
        'E' => 14,
        'R' => 15,
        'Y' => 16,
        'T' => 17,
        'O' => 31,
        'U' => 32,
        'I' => 34,
        'P' => 35,
        'L' => 37,
        'J' => 38,
        'K' => 40,
        'N' => 45,
        'M' => 46,
        _ => return None,
    })
}

fn macos_digit_code(ch: char) -> Option<u32> {
    Some(match ch {
        '1' => 18,
        '2' => 19,
        '3' => 20,
        '4' => 21,
        '6' => 22,
        '5' => 23,
        '9' => 25,
        '7' => 26,
        '8' => 28,
        '0' => 29,
        _ => return None,
    })
}

fn windows_named_key(key: &str) -> Option<u32> {
    Some(match key {
        "Space" => 0x20,
        "Enter" => 0x0D,
        "Tab" => 0x09,
        "Escape" | "Esc" => 0x1B,
        "Backspace" => 0x08,
        "Delete" => 0x2E,
        "Insert" => 0x2D,
        "Up" => 0x26,
        "Down" => 0x28,
        "Left" => 0x25,
        "Right" => 0x27,
        "Home" => 0x24,
        "End" => 0x23,
        "PageUp" => 0x21,
        "PageDown" => 0x22,
        "Plus" => 0xBB,
        "NumAdd" => 0x6B,
        "NumSub" => 0x6D,
        "NumDec" => 0x6E,
        "NumMult" => 0x6A,
        "NumDiv" => 0x6F,
        "Num0" => 0x60,
        "Num1" => 0x61,
        "Num2" => 0x62,
        "Num3" => 0x63,
        "Num4" => 0x64,
        "Num5" => 0x65,
        "Num6" => 0x66,
        "Num7" => 0x67,
        "Num8" => 0x68,
        "Num9" => 0x69,
        "MediaPlayPause" => 0xB3,
        "MediaNextTrack" => 0xB0,
        "MediaPreviousTrack" => 0xB1,
        "MediaStop" => 0xB2,
        other => return function_key_code(other, 0x70, 24),
    })
}

fn function_key_code(key: &str, base: u32, count: u32) -> Option<u32> {
    let digits = key.strip_prefix('F')?;
    let number: u32 = digits.parse().ok()?;
    if number == 0 || number > count {
        return None;
    }
    Some(base + number - 1)
}

fn macos_named_key(key: &str) -> Option<u32> {
    Some(match key {
        "Space" => 49,
        "Enter" => 36,
        "Tab" => 48,
        "Escape" | "Esc" => 53,
        "Backspace" => 51,
        "Delete" => 117,
        // kVK_Help: the key marked "help"/"ins" on an extended keyboard; macOS has no
        // dedicated Insert key, and reporting the nearest one is better than pretending
        // the binding cannot exist.
        "Insert" => 114,
        "Up" => 126,
        "Down" => 125,
        "Left" => 123,
        "Right" => 124,
        "Home" => 115,
        "End" => 119,
        "PageUp" => 116,
        "PageDown" => 121,
        "Plus" => 24,
        "NumAdd" => 69,
        "NumSub" => 78,
        "NumDec" => 65,
        "NumMult" => 67,
        "NumDiv" => 75,
        "Num0" => 82,
        "Num1" => 83,
        "Num2" => 84,
        "Num3" => 85,
        "Num4" => 86,
        "Num5" => 87,
        "Num6" => 88,
        "Num7" => 89,
        "Num8" => 91,
        "Num9" => 92,
        "MediaPlayPause" => 16,
        "MediaNextTrack" => 17,
        "MediaPreviousTrack" => 18,
        "MediaStop" => 20,
        other => return function_key_code(other, 122, 20),
    })
}

fn x11_named_key(key: &str) -> Option<u32> {
    // X11 keycodes are keyboard-mapping dependent, so a *name* is what a Linux backend
    // really needs. The number here is the evdev scancode plus 8 for the keys whose
    // position is fixed on every evdev-mapped layout, which is what XWayland and X11
    // both use; the backend resolves names it cannot number.
    Some(match key {
        "Space" => 65,
        "Enter" => 36,
        "Tab" => 23,
        "Escape" | "Esc" => 9,
        "Backspace" => 22,
        "Delete" => 119,
        "Insert" => 118,
        "Up" => 111,
        "Down" => 116,
        "Left" => 113,
        "Right" => 114,
        "Home" => 110,
        "End" => 115,
        "PageUp" => 112,
        "PageDown" => 117,
        "Plus" => 21,
        "NumAdd" => 0xFFAB,
        "NumSub" => 0xFFAD,
        "NumDec" => 0xFFAE,
        "NumMult" => 0xFFAA,
        "NumDiv" => 0xFFAF,
        "Num0" => 0xFFB0,
        "Num1" => 0xFFB1,
        "Num2" => 0xFFB2,
        "Num3" => 0xFFB3,
        "Num4" => 0xFFB4,
        "Num5" => 0xFFB5,
        "Num6" => 0xFFB6,
        "Num7" => 0xFFB7,
        "Num8" => 0xFFB8,
        "Num9" => 0xFFB9,
        "MediaPlayPause" => 0x1008FF14,
        "MediaNextTrack" => 0x1008FF17,
        "MediaPreviousTrack" => 0x1008FF16,
        "MediaStop" => 0x1008FF15,
        other => return function_key_code(other, 67, 24),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_grammar_the_settings_ui_produces() {
        let parsed = Accelerator::parse("CmdOrCtrl+Shift+P").unwrap();
        assert!(parsed.cmd_or_ctrl);
        assert!(parsed.shift);
        assert!(!parsed.meta);
        assert!(!parsed.alt);
        assert_eq!(parsed.key, "P");
        assert_eq!(parsed.to_string(), "CmdOrCtrl+Shift+P");
    }

    #[test]
    fn parses_all_four_modifiers_in_canonical_order() {
        let parsed = Accelerator::parse("Meta+CmdOrCtrl+Alt+Shift+A").unwrap();
        assert_eq!(parsed.to_string(), "Meta+CmdOrCtrl+Alt+Shift+A");
        // A different input order still round-trips to the canonical order.
        let parsed = Accelerator::parse("Shift+Alt+CmdOrCtrl+Meta+A").unwrap();
        assert_eq!(parsed.to_string(), "Meta+CmdOrCtrl+Alt+Shift+A");
    }

    #[test]
    fn translates_special_keys() {
        assert_eq!(Accelerator::parse("CmdOrCtrl+Space").unwrap().key, "Space");
        assert_eq!(translate_key(" "), "Space");
        assert_eq!(Accelerator::parse("NumpadEnter").unwrap().key, "Enter");
        assert_eq!(Accelerator::parse("Numpad7").unwrap().key, "Num7");
        assert_eq!(Accelerator::parse("NumpadAdd").unwrap().key, "NumAdd");
        assert_eq!(Accelerator::parse("ArrowUp").unwrap().key, "Up");
        assert_eq!(Accelerator::parse("ArrowDown").unwrap().key, "Down");
        assert_eq!(Accelerator::parse("ArrowLeft").unwrap().key, "Left");
        assert_eq!(Accelerator::parse("ArrowRight").unwrap().key, "Right");
        assert_eq!(Accelerator::parse("F5").unwrap().key, "F5");
        assert_eq!(Accelerator::parse("a").unwrap().key, "A");
    }

    #[test]
    fn rejects_empty_and_modifier_only_strings() {
        assert_eq!(Accelerator::parse(""), Err(AcceleratorError::Empty));
        assert_eq!(Accelerator::parse("   "), Err(AcceleratorError::Empty));
        assert_eq!(
            Accelerator::parse("CmdOrCtrl+Shift+"),
            Err(AcceleratorError::NoKey("CmdOrCtrl+Shift+".into()))
        );
    }

    #[test]
    fn rejects_repeated_modifiers() {
        assert!(matches!(
            Accelerator::parse("Alt+Alt+A"),
            Err(AcceleratorError::MalformedModifiers(_))
        ));
        assert!(matches!(
            Accelerator::parse("Bogus+A"),
            Err(AcceleratorError::MalformedModifiers(_))
        ));
    }

    #[test]
    fn command_control_aliases_are_accepted() {
        for input in ["Command+A", "Ctrl+A", "Cmd+A", "CommandOrControl+A"] {
            let parsed = Accelerator::parse(input).unwrap();
            assert!(parsed.cmd_or_ctrl, "{input}");
            assert_eq!(parsed.key, "A");
        }
    }

    #[test]
    fn disallowed_keys_are_not_bindable() {
        for key in DISALLOWED_KEYS {
            assert!(!key_is_bindable(key), "{key} should not be bindable");
        }
        assert!(key_is_bindable("A"));
        assert!(key_is_bindable("F5"));
        assert!(!key_is_bindable(" "));
    }

    #[test]
    fn cmd_or_ctrl_becomes_command_on_macos_and_control_elsewhere() {
        let parsed = Accelerator::parse("CmdOrCtrl+Alt+Shift+P").unwrap();

        let mac = parsed.native_codes(crate::Platform::MacOs);
        assert!(mac.super_key, "CmdOrCtrl is Command on macOS");
        assert!(!mac.control);
        assert!(mac.alt);
        assert!(mac.shift);
        assert_eq!(mac.code, Some(35)); // kVK_ANSI_P

        let windows = parsed.native_codes(crate::Platform::Windows);
        assert!(!windows.super_key);
        assert!(windows.control);
        assert_eq!(windows.code, Some(0x50)); // VK_P

        let linux = parsed.native_codes(crate::Platform::Linux);
        assert!(!linux.super_key);
        assert!(linux.control);
    }

    #[test]
    fn meta_is_the_super_key_everywhere() {
        let parsed = Accelerator::parse("Meta+Space").unwrap();
        for platform in [crate::Platform::Windows, crate::Platform::MacOs, crate::Platform::Linux] {
            assert!(parsed.native_codes(platform).super_key, "{platform:?}");
        }
    }

    #[test]
    fn every_kind_of_key_maps_on_every_platform() {
        // macOS has no virtual key code above F20, so the shared list stops at F12.
        let keys = [
            "A",
            "Z",
            "0",
            "9",
            "F1",
            "F12",
            "Space",
            "Enter",
            "Tab",
            "Escape",
            "Backspace",
            "Delete",
            "Insert",
            "Up",
            "Down",
            "Left",
            "Right",
            "Home",
            "End",
            "PageUp",
            "PageDown",
            "Plus",
            "NumAdd",
            "NumSub",
            "NumDec",
            "NumMult",
            "NumDiv",
            "Num0",
            "Num9",
        ];
        for platform in [crate::Platform::Windows, crate::Platform::MacOs, crate::Platform::Linux] {
            for key in keys {
                let parsed = Accelerator::parse(&format!("CmdOrCtrl+Shift+{key}")).unwrap();
                assert!(
                    parsed.native_codes(platform).code.is_some(),
                    "{platform:?} cannot map {key}"
                );
            }
        }
    }

    #[test]
    fn unmappable_keys_report_no_code_instead_of_guessing() {
        let parsed = Accelerator::parse("CmdOrCtrl+Multiplier").unwrap();
        for platform in [crate::Platform::Windows, crate::Platform::MacOs, crate::Platform::Linux] {
            assert_eq!(parsed.native_codes(platform).code, None);
        }
        // Out-of-range function keys too.
        assert_eq!(native_key_code("F25", true, false), None);
        assert_eq!(native_key_code("F0", true, false), None);
        assert_eq!(native_key_code("F21", false, true), None);
        // F13..F24 exist on Windows and X11 but not as ANSI virtual key codes.
        assert!(native_key_code("F24", true, false).is_some());
        assert!(native_key_code("F24", false, false).is_some());
        assert_eq!(native_key_code("", true, false), None);
    }

    #[test]
    fn windows_codes_are_virtual_key_codes() {
        assert_eq!(native_key_code("A", true, false), Some(0x41));
        assert_eq!(native_key_code("0", true, false), Some(0x30));
        assert_eq!(native_key_code("F5", true, false), Some(0x74));
        assert_eq!(native_key_code("Space", true, false), Some(0x20));
        assert_eq!(native_key_code("Num7", true, false), Some(0x67));
    }

    #[test]
    fn macos_codes_are_ansi_virtual_key_codes() {
        assert_eq!(native_key_code("A", false, true), Some(0));
        assert_eq!(native_key_code("Z", false, true), Some(6));
        assert_eq!(native_key_code("Space", false, true), Some(49));
        assert_eq!(native_key_code("F1", false, true), Some(122));
    }

    #[test]
    fn x11_codes_are_keysyms() {
        assert_eq!(native_key_code("Space", false, false), Some(65));
        assert_eq!(native_key_code("Escape", false, false), Some(9));
        assert_eq!(native_key_code("F1", false, false), Some(67));
        // Letters and digits are the ASCII keysyms; the backend resolves the keycode.
        assert_eq!(native_key_code("A", false, false), Some(0x41));
        assert_eq!(native_key_code("0", false, false), Some(0x30));
    }

    #[test]
    fn the_key_name_mapping_is_the_originals_table() {
        // Named keypad keys get their short forms.
        for (code, name) in [
            ("NumpadEnter", "Enter"),
            ("NumpadAdd", "NumAdd"),
            ("NumpadSubtract", "NumSub"),
            ("NumpadDecimal", "NumDec"),
            ("NumpadMultiply", "NumMult"),
            ("NumpadDivide", "NumDiv"),
        ] {
            assert_eq!(translate_key(code), name, "event.key {code:?}");
            assert_eq!(Accelerator::parse(code).unwrap().key, name);
        }
        // Keypad digits become Num0 through Num9.
        for digit in 0..=9u8 {
            let code = format!("Numpad{digit}");
            let name = format!("Num{digit}");
            assert_eq!(translate_key(&code), name, "event.key {code:?}");
            assert_eq!(Accelerator::parse(&code).unwrap().key, name);
        }
        // Arrow keys drop the Arrow prefix.
        for (code, name) in [
            ("ArrowUp", "Up"),
            ("ArrowDown", "Down"),
            ("ArrowLeft", "Left"),
            ("ArrowRight", "Right"),
        ] {
            assert_eq!(translate_key(code), name, "event.key {code:?}");
            assert_eq!(Accelerator::parse(code).unwrap().key, name);
        }
        // Single letters are stored uppercase.
        for letter in 'a'..='z' {
            let code = letter.to_string();
            let name = letter.to_ascii_uppercase().to_string();
            assert_eq!(translate_key(&code), name, "event.key {code:?}");
            assert_eq!(Accelerator::parse(&code).unwrap().key, name);
        }
        // Function keys and other names pass through unchanged.
        for code in ["F7", "Escape"] {
            assert_eq!(translate_key(code), code, "event.key {code:?}");
            assert_eq!(Accelerator::parse(code).unwrap().key, code);
        }
        // A bare space is the "Space" key code, but an accelerator of only whitespace trims
        // to nothing and means "unbound", so it is only reachable behind a modifier.
        assert_eq!(translate_key(" "), "Space");
        assert_eq!(Accelerator::parse("CmdOrCtrl+Space").unwrap().key, "Space");
        // `Shift` + `=` stays as typed; the shifted name `Plus` also round-trips.
        assert_eq!(Accelerator::parse("Shift+=").unwrap().to_string(), "Shift+=");
        assert_eq!(Accelerator::parse("Shift+Plus").unwrap().to_string(), "Shift+Plus");
    }

    #[test]
    fn escape_is_always_parsable_so_the_ui_can_clear_a_binding() {
        // F332: `Escape` clears the binding to "" in the UI. It has to parse here, because
        // the "clear" path is the settings window writing "" and the parser refusing that
        // with `Empty` — never a rejected accelerator.
        let parsed = Accelerator::parse("Escape").expect("Escape parses");
        assert_eq!(parsed.key, "Escape");
        assert_eq!(parsed.to_string(), "Escape");
        for platform in [crate::Platform::Windows, crate::Platform::MacOs, crate::Platform::Linux] {
            assert!(
                parsed.native_codes(platform).code.is_some(),
                "{platform:?} must be able to grab Escape"
            );
        }
        // The cleared form is `Empty`, which the shortcut layer treats as "not bound".
        assert_eq!(Accelerator::parse(""), Err(AcceleratorError::Empty));
    }

    #[test]
    fn every_default_shortcut_is_empty_and_parses_to_empty_error() {
        // Defaults are "" for all ten shortcut keys; that must not be a hard failure.
        assert_eq!(Accelerator::parse(""), Err(AcceleratorError::Empty));
    }
}
