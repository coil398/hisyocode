use std::ops::Range;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum CompositionEdit {
    Commit(String),
    Mark(String, Option<Range<usize>>),
}

pub(super) fn dispatch_composition(
    result: Option<String>,
    preedit: Option<(String, Option<Range<usize>>)>,
    mut dispatch: impl FnMut(CompositionEdit),
) -> Option<isize> {
    // Japanese IMEs can commit the old preedit and start a new one in the same message.
    let handled = result.is_some();
    if let Some(text) = result {
        dispatch(CompositionEdit::Commit(text));
    }
    if let Some((text, caret)) = preedit {
        dispatch(CompositionEdit::Mark(text, caret));
    }
    handled.then_some(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn result_is_applied_before_the_next_preedit_in_the_same_message() {
        let mut edits = Vec::new();
        assert_eq!(
            dispatch_composition(
                Some("？".into()),
                Some(("「".into(), Some(1..1))),
                |edit| edits.push(edit),
            ),
            Some(0),
        );
        assert_eq!(
            edits,
            [
                CompositionEdit::Commit("？".into()),
                CompositionEdit::Mark("「".into(), Some(1..1)),
            ],
        );
    }
}
