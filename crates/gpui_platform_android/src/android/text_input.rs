//! The soft keyboard. Android's GameTextInput keeps a copy of the focused text input, which the
//! keyboard edits: each edit comes back as the whole text, with its selection and what the
//! keyboard composes, and is applied to GPUI's input handler. When the text input changes on
//! its own, its state is given back to GameTextInput.
//!
//! Ranges are in UTF-16 code units, as GPUI counts them and as GameTextInput passes on Java's
//! indices, relative to the start of the editable text.

use android_activity::input::{
    ImeOptions, InputType, TextInputAction as ImeAction, TextInputState, TextSpan,
};
use gpui::{
    Autocapitalize, FocusId, PlatformInputHandler, TextInputAction, TextInputConfiguration,
};
use std::ops::Range;

/// What the keyboard's copy of the text input is known to be, to tell its edits of the focused
/// text input from those it made to an older copy.
#[derive(Debug, Default)]
pub(crate) struct KeyboardCopy {
    /// The text input it is a copy of.
    field: Option<FocusId>,
    /// The text last given to the keyboard, until it reports it back. GameTextInput takes a
    /// new state later, on Android's main thread: what it reports until then, such as its
    /// own restart after Enter, comes from its previous copy, maybe of another text input.
    sent: Option<String>,
}

/// What to do with an edit that the keyboard reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyboardEdit {
    Apply,
    /// Made to the copy of the text input that had the focus before: the keyboard is to be
    /// given the focused one.
    OtherField,
    /// Made to a copy older than the last one given to the keyboard, which is on its way.
    Stale,
}

impl KeyboardCopy {
    /// To be called when the keyboard is given `text`, the text of `field`.
    pub(crate) fn sent(&mut self, field: Option<FocusId>, text: String) {
        self.field = field;
        self.sent = Some(text);
    }

    /// The keyboard reports `text`, while `field` has the focus.
    pub(crate) fn edit(&mut self, field: Option<FocusId>, text: &str) -> KeyboardEdit {
        if field != self.field {
            return KeyboardEdit::OtherField;
        }
        match self.sent.take_if(|sent| sent == text) {
            Some(_) => KeyboardEdit::Apply,
            None if self.sent.is_some() => KeyboardEdit::Stale,
            None => KeyboardEdit::Apply,
        }
    }

    /// The text input whose copy the keyboard has, or is about to have.
    pub(crate) fn field(&self) -> Option<FocusId> {
        self.field
    }
}

/// The editable text of `handler`, with its selection and what is being composed, for the
/// keyboard to show.
pub(crate) fn state_of(handler: &mut PlatformInputHandler) -> Option<TextInputState> {
    let document = document_range(handler)?;
    let text = handler.text_for_range(document.clone(), &mut None)?;
    let local = |range: Range<usize>| TextSpan {
        start: range.start.saturating_sub(document.start),
        end: range.end.saturating_sub(document.start),
    };
    let selection = handler
        .selected_text_range(false)
        .map_or(document.end..document.end, |selection| selection.range);
    Some(TextInputState {
        text,
        selection: local(selection),
        compose_region: handler.marked_text_range().map(local),
    })
}

/// Applies the keyboard's copy of the text to `handler`: replaces only what changed, so that
/// the edit is undone as one, then marks what the keyboard composes and moves the selection.
pub(crate) fn apply(handler: &mut PlatformInputHandler, state: &TextInputState) {
    let Some(document) = document_range(handler) else {
        return;
    };
    let Some(old) = handler.text_for_range(document.clone(), &mut None) else {
        return;
    };
    let global = |range: Range<usize>| (range.start + document.start)..(range.end + document.start);
    if old != state.text {
        let (replaced, inserted) = changed(&old, &state.text);
        let inserted = slice_utf16(&state.text, inserted);
        handler.replace_text_in_range(Some(global(replaced)), inserted);
    }
    match state
        .compose_region
        .map(ordered)
        .filter(|range| !range.is_empty())
    {
        Some(compose) => {
            let composed = slice_utf16(&state.text, compose.clone());
            handler.replace_and_mark_text_in_range(Some(global(compose)), composed, None);
        }
        None => {
            if handler.marked_text_range().is_some() {
                handler.unmark_text();
            }
        }
    }
    let length = utf16_len(&state.text);
    let selection = ordered(state.selection);
    handler.set_selected_text_range(global(
        selection.start.min(length)..selection.end.min(length),
    ));
}

/// What GameTextInput tells the keyboard about the text input: its kind of text, and the label
/// of its confirm key.
pub(crate) fn editor_info(
    configuration: &TextInputConfiguration,
) -> (InputType, ImeAction, ImeOptions) {
    let TextInputConfiguration {
        autocorrect,
        autocapitalize,
        suggestions,
        input_action,
    } = configuration;
    let mut input_type = InputType::TYPE_CLASS_TEXT;
    input_type |= match autocapitalize {
        Autocapitalize::None => InputType::empty(),
        Autocapitalize::Words => InputType::TYPE_TEXT_FLAG_CAP_WORDS,
        Autocapitalize::Sentences => InputType::TYPE_TEXT_FLAG_CAP_SENTENCES,
        Autocapitalize::Characters => InputType::TYPE_TEXT_FLAG_CAP_CHARACTERS,
    };
    if *autocorrect {
        input_type |= InputType::TYPE_TEXT_FLAG_AUTO_CORRECT;
    }
    if !suggestions {
        input_type |= InputType::TYPE_TEXT_FLAG_NO_SUGGESTIONS;
    }
    let action = match input_action {
        TextInputAction::Unspecified => ImeAction::Unspecified,
        // A single line: the key confirms.
        TextInputAction::Enter | TextInputAction::Done => ImeAction::Done,
        TextInputAction::Go => ImeAction::Go,
        TextInputAction::Next => ImeAction::Next,
        TextInputAction::Previous => ImeAction::Previous,
        TextInputAction::Search => ImeAction::Search,
        TextInputAction::Send => ImeAction::Send,
    };
    // The keyboard below the app, never a full screen editor over it.
    let options = ImeOptions::IME_FLAG_NO_FULLSCREEN;
    (input_type, action, options)
}

fn document_range(handler: &mut PlatformInputHandler) -> Option<Range<usize>> {
    handler
        .text_input_editable_range()
        .or_else(|| handler.text_length_utf16().map(|length| 0..length))
        .filter(|range| range.start <= range.end)
}

/// The range of `old` that differs from `new`, and the range of `new` that replaces it, from
/// their common start and end, on whole characters.
fn changed(old: &str, new: &str) -> (Range<usize>, Range<usize>) {
    let prefix: usize = old
        .chars()
        .zip(new.chars())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf16())
        .sum();
    let old_rest = utf16_len(old) - prefix;
    let new_rest = utf16_len(new) - prefix;
    let suffix: usize = old
        .chars()
        .rev()
        .zip(new.chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf16())
        .scan(0, |total, length| {
            *total += length;
            (*total <= old_rest.min(new_rest)).then_some(length)
        })
        .sum();
    (
        prefix..utf16_len(old) - suffix,
        prefix..utf16_len(new) - suffix,
    )
}

fn ordered(span: TextSpan) -> Range<usize> {
    span.start.min(span.end)..span.start.max(span.end)
}

fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

/// The part of `text` in `range`, of UTF-16 code units, rounded to whole characters.
fn slice_utf16(text: &str, range: Range<usize>) -> &str {
    let byte = |target: usize| {
        let mut units = 0;
        for (index, c) in text.char_indices() {
            if units >= target {
                return index;
            }
            units += c.len_utf16();
        }
        text.len()
    };
    &text[byte(range.start)..byte(range.end)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_of_an_older_copy_are_dropped_until_the_keyboard_has_the_new_one() {
        let (title, season) = (Some(FocusId::default()), None);
        let mut copy = KeyboardCopy::default();
        copy.sent(title, "house of the dragon".to_owned());
        assert_eq!(copy.edit(title, "house of the dragon"), KeyboardEdit::Apply);
        assert_eq!(
            copy.edit(title, "house of the dragons"),
            KeyboardEdit::Apply
        );

        // Enter moves the focus on before the keyboard has the season.
        assert_eq!(
            copy.edit(season, "house of the dragons"),
            KeyboardEdit::OtherField
        );
        copy.sent(season, "1".to_owned());
        // The keyboard restarts on its copy of the title, then takes the season.
        assert_eq!(
            copy.edit(season, "house of the dragons"),
            KeyboardEdit::Stale
        );
        assert_eq!(copy.edit(season, "1"), KeyboardEdit::Apply);
        assert_eq!(copy.edit(season, "12"), KeyboardEdit::Apply);
    }

    #[test]
    fn only_the_change_is_replaced() {
        assert_eq!(changed("abc", "abXc"), (2..2, 2..3));
        assert_eq!(changed("abc", "ac"), (1..2, 1..1));
        assert_eq!(changed("abc", "abc"), (3..3, 3..3));
        // The common end does not overlap the common start.
        assert_eq!(changed("aa", "aaa"), (2..2, 2..3));
    }

    #[test]
    fn ranges_count_utf16_units() {
        // "é" is one unit, two bytes; "😀" is two units.
        assert_eq!(changed("é", "éa"), (1..1, 1..2));
        assert_eq!(slice_utf16("é😀a", 1..3), "😀");
        assert_eq!(utf16_len("é😀a"), 4);
    }
}
