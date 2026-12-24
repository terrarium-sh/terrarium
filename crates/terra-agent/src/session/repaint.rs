//! What an attaching client's terminal is sent to look and behave like the session's.

use std::collections::BTreeSet;
use std::fmt::Write as _;

/// Focus reports, mouse positions in pixels, colour-scheme reports and in-band resizes.
const UNMODELED_PRIVATE_MODES: [u16; 4] = [1004, 1016, 2031, 2048];
/// The kitty protocol asks for a limit that drops the oldest entry.
const MAX_KEYBOARD_FLAGS_DEPTH: usize = 8;

/// The modes programs switched on that vt100 does not model.
// ponytail: vt100 does not report a full reset (`ESC c`), so these modes outlive one and the next
// client gets them back. Clear them there once vt100 has a callback for it.
#[derive(Default)]
pub(super) struct UnmodeledModes {
    private_modes: BTreeSet<u16>,
    modify_other_keys_level: u16,
    /// Kitty keyboard flags; each screen has its own stack.
    main_keyboard_flags: Vec<u16>,
    alternate_keyboard_flags: Vec<u16>,
}

pub(super) fn format_repaint(parser: &vt100::Parser<UnmodeledModes>) -> String {
    let screen = parser.screen();
    let modes = parser.callbacks();
    let mut repaint = String::new();
    push_keyboard_flags(&mut repaint, &modes.main_keyboard_flags);
    if screen.alternate_screen() {
        repaint.push_str("\x1b[?1049h");
        push_keyboard_flags(&mut repaint, &modes.alternate_keyboard_flags);
    }
    repaint.push_str(&screen.state_formatted());
    for mode in &modes.private_modes {
        let _ = write!(repaint, "\x1b[?{mode}h");
    }
    if modes.modify_other_keys_level != 0 {
        let _ = write!(repaint, "\x1b[>4;{}m", modes.modify_other_keys_level);
    }
    repaint
}

fn push_keyboard_flags(repaint: &mut String, stack: &[u16]) {
    for flags in stack {
        let _ = write!(repaint, "\x1b[>{flags}u");
    }
}

impl vt100::Callbacks for UnmodeledModes {
    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        prefix: Option<u8>,
        _: Option<u8>,
        parameters: &[&[u16]],
        action: char,
    ) {
        let parameter = |index: usize| {
            let values = parameters.get(index).copied().unwrap_or_default();
            values.first().copied().unwrap_or_default()
        };
        let private_modes = parameters
            .iter()
            .filter_map(|values| values.first())
            .filter(|mode| UNMODELED_PRIVATE_MODES.contains(mode));
        let keyboard_flags = if screen.alternate_screen() {
            &mut self.alternate_keyboard_flags
        } else {
            &mut self.main_keyboard_flags
        };
        match (prefix, action) {
            (Some(b'?'), 'h') => self.private_modes.extend(private_modes),
            (Some(b'?'), 'l') => {
                for mode in private_modes {
                    self.private_modes.remove(mode);
                }
            }
            (Some(b'>'), 'm') if parameter(0) == 4 => self.modify_other_keys_level = parameter(1),
            (Some(b'>'), 'u') => {
                if keyboard_flags.len() == MAX_KEYBOARD_FLAGS_DEPTH {
                    keyboard_flags.remove(0);
                }
                keyboard_flags.push(parameter(0));
            }
            (Some(b'<'), 'u') => {
                let popped = usize::from(parameter(0).max(1));
                keyboard_flags.truncate(keyboard_flags.len().saturating_sub(popped));
            }
            (Some(b'='), 'u') => {
                let current = keyboard_flags.pop().unwrap_or_default();
                keyboard_flags.push(match parameter(1) {
                    2 => current | parameter(0),
                    3 => current & !parameter(0),
                    _ => parameter(0),
                });
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track_modes(output: &str) -> UnmodeledModes {
        let mut parser = vt100::Parser::new_with_callbacks(
            vt100::Parser::DEFAULT_ROWS,
            vt100::Parser::DEFAULT_COLS,
            0,
            UnmodeledModes::default(),
        );
        parser.process(output.as_bytes());
        std::mem::take(parser.callbacks_mut())
    }

    #[test]
    fn keyboard_flags_follow_the_kitty_protocol() {
        for (output, main, alternate) in [
            ("\x1b[>1u\x1b[>5u", &[1, 5][..], &[][..]),
            ("\x1b[>1u\x1b[>5u\x1b[<u", &[1], &[]),
            ("\x1b[>1u\x1b[>5u\x1b[<9u", &[], &[]),
            ("\x1b[=5u", &[5], &[]),
            ("\x1b[>1u\x1b[=4;2u", &[5], &[]),
            ("\x1b[>5u\x1b[=4;3u", &[1], &[]),
            ("\x1b[>1u\x1b[?1049h\x1b[>5u", &[1], &[5]),
            ("\x1b[>1u\x1b[?1049h\x1b[>5u\x1b[?1049l\x1b[<u", &[], &[5]),
            ("\x1b[?u", &[], &[]),
        ] {
            let modes = track_modes(output);
            assert_eq!(modes.main_keyboard_flags, main, "{output:?}");
            assert_eq!(modes.alternate_keyboard_flags, alternate, "{output:?}");
        }
    }

    #[test]
    fn a_program_that_never_pops_keeps_only_its_newest_keyboard_flags() {
        let mut pushes = String::new();
        push_keyboard_flags(&mut pushes, &(1..=100).collect::<Vec<_>>());
        assert_eq!(
            track_modes(&pushes).main_keyboard_flags,
            (93..=100).collect::<Vec<_>>()
        );
    }

    /// A program can be caught in the middle of a synchronized update (2026). Restoring that mode
    /// would hold back the next client's screen.
    #[test]
    fn only_modes_that_stay_on_are_kept() {
        let modes = track_modes("\x1b[?1004;2026;2048h\x1b[?2048l");
        assert_eq!(modes.private_modes, BTreeSet::from([1004]));
    }
}
