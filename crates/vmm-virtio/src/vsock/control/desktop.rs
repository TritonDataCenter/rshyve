// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The desktop verbs: a picture of the display, and input as a remote
//! viewer would send it.
//!
//! ```text
//! screenshot                 -> OK png,<width>,<height>,<bytes> LF <bytes>
//! key <code> down|up         -> OK key,<code>,down
//! pointer <x> <y> <buttons>  -> OK pointer,<x>,<y>,<buttons>
//! scroll <steps>             -> OK scroll,<steps>
//! ```
//!
//! `code` is an evdev key code (`KEY_A` is 30). `x` and `y` are display
//! pixels. `buttons` is a mask: 1 left, 2 middle, 4 right. `steps` is
//! wheel notches, up positive, at most [`SCROLL_MAX`] either way.
//! `screenshot` is the one answer with a body: the line gives its length
//! and the PNG follows it.

/// The most wheel notches one `scroll` moves.
pub const SCROLL_MAX: i8 = 10;

/// The pointer buttons `pointer` takes.
pub const BUTTONS_MASK: u8 = 0b111;

/// One desktop request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopRequest {
    Screenshot,
    Key { code: u16, down: bool },
    Pointer { x: u32, y: u32, buttons: u8 },
    Scroll(i8),
}

/// Whether `verb` is one of these.
pub(super) fn is_desktop_verb(verb: &str) -> bool {
    matches!(verb, "screenshot" | "key" | "pointer" | "scroll")
}

/// Parse a request whose verb [`is_desktop_verb`]. The error is the
/// refusal, ready for the wire once the caller cleans it.
pub(super) fn parse(line: &str) -> Result<DesktopRequest, String> {
    let fields: Vec<&str> = line.split_whitespace().take(5).collect();
    let number = |what: &str, s: &str| -> Result<u32, String> {
        s.parse()
            .map_err(|_| format!("{} is not a {what}", super::value(s)))
    };
    match fields.as_slice() {
        ["screenshot"] => Ok(DesktopRequest::Screenshot),
        ["key", code, state] => {
            let code = u16::try_from(number("key code", code)?)
                .map_err(|_| "a key code is below 65536".to_string())?;
            let down = match *state {
                "down" => true,
                "up" => false,
                other => {
                    return Err(format!(
                        "{} is not down or up",
                        super::value(other)
                    ))
                }
            };
            Ok(DesktopRequest::Key { code, down })
        }
        ["pointer", x, y, buttons] => {
            let x = number("pixel", x)?;
            let y = number("pixel", y)?;
            let buttons = number("button mask", buttons)?;
            match u8::try_from(buttons) {
                Ok(b) if b & !BUTTONS_MASK == 0 => {
                    Ok(DesktopRequest::Pointer { x, y, buttons: b })
                }
                _ => Err(format!(
                    "buttons {buttons} is not a mask of 1, 2 and 4"
                )),
            }
        }
        ["scroll", steps] => match steps.parse::<i8>() {
            Ok(n) if n != 0 && (-SCROLL_MAX..=SCROLL_MAX).contains(&n) => {
                Ok(DesktopRequest::Scroll(n))
            }
            _ => Err(format!(
                "{} is not a step count from -{SCROLL_MAX} to {SCROLL_MAX}, \
                 other than 0",
                super::value(steps)
            )),
        },
        [verb, ..] => Err(format!(
            "{} takes {}",
            super::value(verb),
            match *verb {
                "screenshot" => "no argument",
                "key" => "<code> down|up",
                "pointer" => "<x> <y> <buttons>",
                _ => "<steps>",
            }
        )),
        [] => Err("empty request".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_verb_parses() {
        assert_eq!(parse("screenshot"), Ok(DesktopRequest::Screenshot));
        assert_eq!(
            parse("key 30 down"),
            Ok(DesktopRequest::Key {
                code: 30,
                down: true
            })
        );
        assert_eq!(
            parse("pointer 10 20 5"),
            Ok(DesktopRequest::Pointer {
                x: 10,
                y: 20,
                buttons: 5
            })
        );
        assert_eq!(parse("scroll -3"), Ok(DesktopRequest::Scroll(-3)));
    }

    #[test]
    fn a_bad_argument_is_refused_not_clamped() {
        for line in [
            "screenshot now",
            "key 30",
            "key 70000 down",
            "key -1 down",
            "key 30 sideways",
            "pointer 1 2",
            "pointer -1 2 0",
            "pointer 1 2 8",
            "pointer 1 2 256",
            "pointer 1 2 0 9",
            "scroll 0",
            "scroll 11",
            "scroll -11",
            "scroll 1000",
            "scroll",
        ] {
            assert!(parse(line).is_err(), "{line} parsed");
        }
    }

    #[test]
    fn a_refusal_quotes_the_peer_cleanly() {
        let err = parse("key \u{1b}[2J down").expect_err("not a code");
        assert!(!err.contains('\u{1b}'), "{err}");
    }
}
