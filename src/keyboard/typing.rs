use super::languages;
use super::layout::{Layout, keysym};
use crate::message::InputSource;

const RETURN: u32 = 0xff0d;
const TAB: u32 = 0xff09;
const BACKSPACE: u32 = 0xff08;
const SHIFT: u32 = 0xffe1;

// How far back an input method's edit is followed. With corrections off it reaches back one syllable at most.
const REMEMBERED: usize = 64;

/// A key press or release to send, from [`Typing`]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Key {
    pub keysym: u32,
    /// The physical key as a USB HID keyboard usage, or `None` when no key on the Mac's layout types it
    pub usage: Option<u16>,
    pub down: bool,
}

/// Turns what an on-screen keyboard writes into the keys a hardware keyboard would press to write it on the Mac.
///
/// - An input method writes by deleting characters before the caret and inserting text, and a Korean one deletes and
///   inserts again the syllable it composes at each jamo. The Mac's input method composes from the jamo typed, so
///   Hangul goes as the Dubeolsik jamo that type it, and a syllable written again as the jamo that changed at its end.
/// - Each character goes with the key that types it on the Mac's layout for the language, with Shift held when that
///   key needs it, as from a hardware keyboard. A character no key types goes as its keysym alone, and one outside
///   the Basic Multilingual Plane, such as most emoji, does not go: the Mac types another character for it.
/// - It remembers what it wrote, to know what an edit deletes, and whether the Mac still composes the last of it.
///   A new input source on the Mac ends its composition, which it sees from the source each edit is given. Anything
///   else that ends it, such as a click or a hardware key, is told with [`Typing::reset`].
#[derive(Debug, Default)]
pub struct Typing {
    // What it wrote, latest last
    written: Vec<char>,
    // Whether the Mac's input method composes the last character written, from the jamo it was sent
    composing: bool,
    // The ID of the Mac's input source at the last edit that knew it
    source: Option<String>,
}

impl Typing {
    /// The input method deleted `deleted` characters before the caret, then inserted `text`. `language` is its input
    /// language and `source` the Mac's latest input source, as for [`super::character`].
    pub fn edit(
        &mut self,
        deleted: usize,
        text: &str,
        language: Option<&str>,
        source: Option<&InputSource>,
    ) -> Vec<Key> {
        // Switching input sources commits what the Mac composed, whether the switch came from here or from the Mac.
        if let Some(source) = source
            && self.source.replace(source.id.clone()).is_some_and(|id| id != source.id)
        {
            self.composing = false;
        }

        let known = deleted.min(self.written.len());
        let unknown = deleted - known;
        let old = self.written.split_off(self.written.len() - known);
        // The Mac types another character for one outside the Basic Multilingual Plane, as an emoji typed from an iPad
        // showed, so those are left out as if never written: a delete after one then takes what the Mac shows.
        let inserted: Vec<char> = text.chars().filter(|&char| u32::from(char) <= 0xffff).collect();

        // Characters deleted and inserted again stay.
        let same = if unknown == 0 {
            old.iter().zip(&inserted).take_while(|(old, new)| old == new).count()
        } else {
            0
        };
        let (old, new) = (&old[same..], &inserted[same..]);
        let mut after: Vec<char> = new.iter().copied().flat_map(strokes).collect();

        let (backspaces, kept) = match old {
            // The syllable an input method composes, written again: only the jamo at its end changed.
            [replaced] if unknown == 0 && !new.is_empty() => {
                let before = strokes(*replaced);
                let kept = before
                    .iter()
                    .zip(&after)
                    .take_while(|(before, after)| before == after)
                    .count();

                // The Mac's input method deletes a jamo at a time while it composes. Once it no longer does, the
                // character may not even be before its caret any more, so a deleted jamo goes as one backspace.
                let backspaces = if self.composing {
                    before.len() - kept
                } else {
                    usize::from(kept < before.len())
                };
                (backspaces, kept)
            }
            // Each character deleted goes as a backspace, except the one the Mac composes, which takes one per jamo.
            _ => {
                let composed = old
                    .last()
                    .filter(|_| self.composing)
                    .map_or(0, |&last| strokes(last).len() - 1);
                (unknown + old.len() + composed, 0)
            }
        };

        let typed = after.split_off(kept);
        let mut keys = Vec::new();

        for _ in 0..backspaces {
            tap(&mut keys, BACKSPACE, Some((0x2a, false)));
        }

        for &stroke in &typed {
            let (keysym, key) = key(stroke, language, source);
            tap(&mut keys, keysym, key);
        }

        self.composing = match typed.last() {
            Some(&stroke) => is_jamo(stroke),
            // With nothing typed, the Mac composes on only if part of what it composed is left.
            None => self.composing && (kept > 0 || (unknown == 0 && old.is_empty())),
        };

        self.written.extend_from_slice(&inserted);
        let excess = self.written.len().saturating_sub(REMEMBERED);
        self.written.drain(..excess);
        keys
    }

    /// The Mac's composition ended some other way, or its caret moved.
    pub fn reset(&mut self) {
        self.composing = false;
    }
}

// A press and release of a key, with Shift held around them when the key takes it
fn tap(keys: &mut Vec<Key>, keysym: u32, key: Option<(u16, bool)>) {
    let usage = key.map(|(usage, _)| usage);
    let shift = key.is_some_and(|(_, shift)| shift);

    if shift {
        keys.push(Key {
            keysym: SHIFT,
            usage: Some(0xe1),
            down: true,
        });
    }

    keys.push(Key {
        keysym,
        usage,
        down: true,
    });
    keys.push(Key {
        keysym,
        usage,
        down: false,
    });

    if shift {
        keys.push(Key {
            keysym: SHIFT,
            usage: Some(0xe1),
            down: false,
        });
    }
}

// The keysym that types a character, and the key that types it on the Mac's layout for the language with whether that
// key takes Shift, found the way `character` turns keys into characters.
fn key(stroke: char, language: Option<&str>, source: Option<&InputSource>) -> (u32, Option<(u16, bool)>) {
    match stroke {
        '\n' | '\r' => return (RETURN, Some((0x28, false))),
        '\t' => return (TAB, Some((0x2b, false))),
        _ => {}
    }

    let wanted = keysym(stroke);
    let mac = source.map(|source| source.id.as_str());
    let layout = language
        .and_then(|language| languages::layout(language, mac))
        .and_then(Layout::find);
    let types = |latin: char| {
        layout
            .as_ref()
            .map_or(keysym(latin), |layout| layout.translate(keysym(latin)))
    };

    let found = [false, true]
        .into_iter()
        .flat_map(|shift| {
            keys().map(move |(usage, plain, shifted)| (usage, if shift { shifted } else { plain }, shift))
        })
        .find(|&(_, latin, _)| types(latin) == wanted);

    match found {
        // In secure input the Mac forces ABC, so the key's Latin character goes, as a hardware key's would.
        Some((usage, latin, shift)) if source.is_some_and(|source| source.secure) => {
            (keysym(latin), Some((usage, shift)))
        }
        Some((usage, _, shift)) => (wanted, Some((usage, shift))),
        None => (wanted, None),
    }
}

// The keys of the ABC layout that type characters: their USB HID usage, and what they type plain and with Shift
fn keys() -> impl Iterator<Item = (u16, char, char)> {
    let letters = (b'a'..=b'z')
        .zip(0x04..)
        .map(|(letter, usage)| (usage, char::from(letter), char::from(letter.to_ascii_uppercase())));
    let digits = "1234567890"
        .chars()
        .zip("!@#$%^&*()".chars())
        .zip(0x1e..)
        .map(|((plain, shifted), usage)| (usage, plain, shifted));

    letters.chain(digits).chain(SYMBOLS)
}

#[rustfmt::skip]
const SYMBOLS: [(u16, char, char); 12] = [
    (0x2c, ' ', ' '), (0x2d, '-', '_'), (0x2e, '=', '+'), (0x2f, '[', '{'), (0x30, ']', '}'), (0x31, '\\', '|'),
    (0x33, ';', ':'), (0x34, '\'', '"'), (0x35, '`', '~'), (0x36, ',', '<'), (0x37, '.', '>'), (0x38, '/', '?'),
];

// The jamo of the Dubeolsik keys that type a Hangul syllable or compatibility jamo, or else the character itself
fn strokes(char: char) -> Vec<char> {
    let code = u32::from(char);

    if let Some(index) = code.checked_sub(0xac00).filter(|&index| index < 19 * 21 * 28) {
        let index = index as usize;
        let mut strokes = vec![INITIALS[index / (21 * 28)]];
        strokes.extend(MEDIALS[index / 28 % 21].chars());
        strokes.extend(FINALS[index % 28].chars());
        return strokes;
    }

    COMPOUNDS
        .iter()
        .find(|(compound, _)| *compound == char)
        .map_or_else(|| vec![char], |(_, parts)| parts.chars().collect())
}

fn is_jamo(char: char) -> bool {
    ('ㄱ'..='ㅣ').contains(&char)
}

// Syllables are numbered by initial, medial, and final, in these orders.
const INITIALS: [char; 19] = [
    'ㄱ', 'ㄲ', 'ㄴ', 'ㄷ', 'ㄸ', 'ㄹ', 'ㅁ', 'ㅂ', 'ㅃ', 'ㅅ', 'ㅆ', 'ㅇ', 'ㅈ', 'ㅉ', 'ㅊ', 'ㅋ', 'ㅌ', 'ㅍ', 'ㅎ',
];

#[rustfmt::skip]
const MEDIALS: [&str; 21] = [
    "ㅏ", "ㅐ", "ㅑ", "ㅒ", "ㅓ", "ㅔ", "ㅕ", "ㅖ", "ㅗ", "ㅗㅏ", "ㅗㅐ", "ㅗㅣ", "ㅛ", "ㅜ", "ㅜㅓ", "ㅜㅔ", "ㅜㅣ", "ㅠ",
    "ㅡ", "ㅡㅣ", "ㅣ",
];

#[rustfmt::skip]
const FINALS: [&str; 28] = [
    "", "ㄱ", "ㄲ", "ㄱㅅ", "ㄴ", "ㄴㅈ", "ㄴㅎ", "ㄷ", "ㄹ", "ㄹㄱ", "ㄹㅁ", "ㄹㅂ", "ㄹㅅ", "ㄹㅌ", "ㄹㅍ", "ㄹㅎ", "ㅁ",
    "ㅂ", "ㅂㅅ", "ㅅ", "ㅆ", "ㅇ", "ㅈ", "ㅊ", "ㅋ", "ㅌ", "ㅍ", "ㅎ",
];

// Jamo that Dubeolsik types with two keys
#[rustfmt::skip]
const COMPOUNDS: [(char, &str); 18] = [
    ('ㄳ', "ㄱㅅ"), ('ㄵ', "ㄴㅈ"), ('ㄶ', "ㄴㅎ"), ('ㄺ', "ㄹㄱ"), ('ㄻ', "ㄹㅁ"), ('ㄼ', "ㄹㅂ"), ('ㄽ', "ㄹㅅ"),
    ('ㄾ', "ㄹㅌ"), ('ㄿ', "ㄹㅍ"), ('ㅀ', "ㄹㅎ"), ('ㅄ', "ㅂㅅ"), ('ㅘ', "ㅗㅏ"), ('ㅙ', "ㅗㅐ"), ('ㅚ', "ㅗㅣ"),
    ('ㅝ', "ㅜㅓ"), ('ㅞ', "ㅜㅔ"), ('ㅟ', "ㅜㅣ"), ('ㅢ', "ㅡㅣ"),
];

#[cfg(test)]
mod tests {
    use super::{COMPOUNDS, FINALS, INITIALS, Key, MEDIALS, Typing, is_jamo, strokes};
    use crate::message::InputSource;

    const KOREAN: Option<&str> = Some("ko-KR");
    const ENGLISH: Option<&str> = Some("en-US");

    // The keysyms pressed, a backspace as `⌫` and Shift as `⇧`, which shows what the Mac types.
    fn pressed(keys: &[Key]) -> String {
        keys.iter()
            .filter(|key| key.down)
            .map(|key| match key.keysym {
                0xff08 => '⌫',
                0xffe1 => '⇧',
                0xff0d => '⏎',
                keysym => char::from_u32(keysym.checked_sub(0x0100_0000).unwrap_or(keysym)).unwrap(),
            })
            .collect()
    }

    fn korean_mac(secure: bool) -> InputSource {
        InputSource {
            id: "com.apple.inputmethod.Korean.2SetKorean".into(),
            secure,
        }
    }

    #[test]
    fn syllables_split_into_the_jamo_that_type_them() {
        assert_eq!(strokes('값'), ['ㄱ', 'ㅏ', 'ㅂ', 'ㅅ']);
        assert_eq!(strokes('과'), ['ㄱ', 'ㅗ', 'ㅏ']);
        assert_eq!(strokes('힣'), ['ㅎ', 'ㅣ', 'ㅎ']);
        assert_eq!(strokes('ㅘ'), ['ㅗ', 'ㅏ']);
        assert_eq!(strokes('a'), ['a']);
    }

    // Every jamo the tables name is a compatibility jamo, which Dubeolsik types, and each compound is one of them.
    #[test]
    fn jamo_tables_use_compatibility_jamo() {
        let parts = MEDIALS.iter().chain(&FINALS).flat_map(|jamo| jamo.chars());
        assert!(INITIALS.into_iter().chain(parts).all(is_jamo));

        for (compound, parts) in COMPOUNDS {
            assert!(is_jamo(compound));
            assert!(MEDIALS.contains(&parts) || FINALS.contains(&parts), "{compound}");
        }
    }

    // A Korean input method writes each syllable again as jamo are added; the Mac gets the jamo typed, on their keys.
    #[test]
    fn a_syllable_written_again_types_the_jamo_added() {
        let mut typing = Typing::default();
        let source = korean_mac(false);
        let mut edit = |deleted, text| pressed(&typing.edit(deleted, text, KOREAN, Some(&source)));

        assert_eq!(edit(0, "ㄱ"), "ㄱ");
        assert_eq!(edit(1, "가"), "ㅏ");
        assert_eq!(edit(1, "강"), "ㅇ");
        assert_eq!(edit(1, "가아"), "ㅏ");
        assert_eq!(edit(1, "ㅇ"), "⌫");
        assert_eq!(edit(1, ""), "⌫");
        assert_eq!(edit(1, ""), "⌫");
    }

    #[test]
    fn jamo_go_with_their_dubeolsik_key() {
        let mut typing = Typing::default();
        let keys = typing.edit(0, "ㄱ", KOREAN, Some(&korean_mac(false)));
        assert_eq!(
            keys[0],
            Key {
                keysym: 0x0100_3131,
                usage: Some(0x15),
                down: true
            }
        );

        let keys = typing.edit(0, "ㄲ", KOREAN, Some(&korean_mac(false)));
        assert_eq!(pressed(&keys), "⇧ㄲ");
        assert_eq!(keys[1].usage, Some(0x15));
        assert_eq!(
            keys.last(),
            Some(&Key {
                keysym: 0xffe1,
                usage: Some(0xe1),
                down: false
            })
        );
    }

    // While the Mac composes a syllable, deleting it takes a backspace per jamo; once committed, one.
    #[test]
    fn deleting_a_syllable_the_mac_composes_deletes_each_jamo() {
        let mut typing = Typing::default();
        assert_eq!(pressed(&typing.edit(0, "한", KOREAN, None)), "ㅎㅏㄴ");
        assert_eq!(pressed(&typing.edit(1, "", KOREAN, None)), "⌫⌫⌫");

        assert_eq!(pressed(&typing.edit(0, "한 ", KOREAN, None)), "ㅎㅏㄴ ");
        assert_eq!(pressed(&typing.edit(2, "", KOREAN, None)), "⌫⌫");
    }

    // After a click the Mac no longer composes, and its caret may be elsewhere: what the user tapped goes, no more.
    #[test]
    fn after_a_reset_an_edit_types_only_what_was_tapped() {
        let mut typing = Typing::default();
        typing.edit(0, "가", KOREAN, None);
        typing.reset();

        assert_eq!(pressed(&typing.edit(1, "각", KOREAN, None)), "ㄱ");
        typing.reset();
        assert_eq!(pressed(&typing.edit(1, "가", KOREAN, None)), "⌫");
    }

    // Switching to English on the iPad switches the Mac too, with Sync Keyboard Language on, and the Mac commits the
    // syllable it composed: deleting it takes one backspace, and the syllables before it stay.
    #[test]
    fn a_new_input_source_ends_the_composition() {
        let mut typing = Typing::default();
        let korean = korean_mac(false);
        let abc = InputSource {
            id: "com.apple.keylayout.ABC".into(),
            secure: false,
        };

        assert_eq!(
            pressed(&typing.edit(0, "안녕한", KOREAN, Some(&korean))),
            "ㅇㅏㄴㄴㅕㅇㅎㅏㄴ"
        );
        assert_eq!(pressed(&typing.edit(1, "", ENGLISH, Some(&abc))), "⌫");
    }

    // What an edit deletes and writes again is still known to the next edit, which then changes only its end.
    #[test]
    fn characters_written_again_are_remembered() {
        let mut typing = Typing::default();
        typing.edit(0, "ab", ENGLISH, None);

        assert_eq!(pressed(&typing.edit(2, "abc", ENGLISH, None)), "c");
        assert_eq!(pressed(&typing.edit(3, "abd", ENGLISH, None)), "⌫d");
    }

    #[test]
    fn latin_goes_with_its_key_and_shift() {
        let mut typing = Typing::default();
        let keys = typing.edit(0, "aA!", ENGLISH, None);
        assert_eq!(pressed(&keys), "a⇧A⇧!");
        assert_eq!(keys[0].usage, Some(0x04));
        assert_eq!(keys[3].usage, Some(0x04));
        assert_eq!(keys[7].usage, Some(0x1e));
    }

    #[test]
    fn returns_tabs_and_corrections() {
        let mut typing = Typing::default();
        let keys = typing.edit(0, "a\n\t", ENGLISH, None);
        assert_eq!(
            keys[2],
            Key {
                keysym: 0xff0d,
                usage: Some(0x28),
                down: true
            }
        );
        assert_eq!(
            keys[4],
            Key {
                keysym: 0xff09,
                usage: Some(0x2b),
                down: true
            }
        );

        // A double space ending a sentence
        typing.edit(0, "a ", ENGLISH, None);
        assert_eq!(pressed(&typing.edit(1, ". ", ENGLISH, None)), "⌫. ");
    }

    // The Mac mistypes a character outside the Basic Multilingual Plane, so it is not sent, and nothing is deleted for
    // it afterwards.
    #[test]
    fn characters_outside_the_basic_plane_do_not_go() {
        let mut typing = Typing::default();
        assert_eq!(pressed(&typing.edit(0, "a😀", ENGLISH, None)), "a");
        assert_eq!(pressed(&typing.edit(1, "", ENGLISH, None)), "⌫");
    }

    #[test]
    fn characters_no_key_types_go_alone() {
        let keys = Typing::default().edit(0, "é☺", ENGLISH, None);
        assert_eq!(
            keys[0],
            Key {
                keysym: 0xe9,
                usage: None,
                down: true
            }
        );
        assert_eq!(
            keys[2],
            Key {
                keysym: 0x0100_263a,
                usage: None,
                down: true
            }
        );
    }

    // As with a hardware keyboard, a jamo in a password field types the Latin letter on its key.
    #[test]
    fn secure_input_types_the_latin_key() {
        let keys = Typing::default().edit(0, "ㄱ", KOREAN, Some(&korean_mac(true)));
        assert_eq!(
            keys[0],
            Key {
                keysym: u32::from(b'r'),
                usage: Some(0x15),
                down: true
            }
        );
    }

    // Text inserted at once, as by dictation, goes as the jamo that type it, which the Mac's input method composes.
    #[test]
    fn text_inserted_at_once_goes_as_jamo() {
        assert_eq!(
            pressed(&Typing::default().edit(0, "읽어", KOREAN, None)),
            "ㅇㅣㄹㄱㅇㅓ"
        );
    }

    #[test]
    fn deleting_more_than_was_written_sends_a_backspace_each() {
        let mut typing = Typing::default();
        assert_eq!(pressed(&typing.edit(2, "", KOREAN, None)), "⌫⌫");
        assert_eq!(pressed(&typing.edit(1, "a", ENGLISH, None)), "⌫a");
    }
}
