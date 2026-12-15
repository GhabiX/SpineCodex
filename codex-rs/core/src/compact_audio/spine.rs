//! Bind edits to pre-edit positions only for a durable Spine audio checkpoint.
//! A private compactor prompt never enters this path.

use super::*;

/// An edit can remove a whole row, including a later reasoning row. Report the
/// actual retention decision so identical clips never need to be matched by value.
pub(super) fn edit_checkpoint(
    sess: &Session,
    items: &mut Vec<ResponseItemEnvelope>,
    edits: Edits,
) -> BTreeMap<usize, Option<usize>> {
    if sess.lock_spine_coordinator().is_none() {
        apply_edits(items, edits);
        return BTreeMap::new();
    }

    recorded_edits(items, edits)
}

fn recorded_edits(
    items: &mut Vec<ResponseItemEnvelope>,
    edits: Edits,
) -> BTreeMap<usize, Option<usize>> {
    let mut changes = BTreeMap::new();
    let mut removed = 0;
    apply_edits_with(items, edits, |position, retained| {
        if retained {
            changes.insert(position, Some(position - removed));
        } else {
            changes.insert(position, None);
            removed += 1;
        }
    });
    changes
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use serde_json::json;

    #[test]
    fn positions_follow_removals_and_preserve_duplicate_sources() {
        let clip = json!({"type":"input_audio","audio_url":"data:audio/wav;base64,AA=="});
        let message = |content| json!({"type":"message","role":"user","content":content});
        let reasoning = json!({"type":"reasoning","id":"r","summary":[]});
        let mut items = [
            reasoning.clone(),
            message(json!([clip])),
            message(json!([clip])),
            reasoning,
            message(json!([clip, clip])),
            json!({"type":"function_call_output","call_id":"listen","output":[clip]}),
        ]
        .into_iter()
        .map(|value| ResponseItemEnvelope::new(serde_json::from_value(value).unwrap()))
        .collect::<Vec<_>>();
        let edits = Edits::from([(1, vec![0]), (4, vec![1]), (5, vec![0])]);
        let mut native = items.clone();
        apply_edits(&mut native, edits.clone());

        let changes = recorded_edits(&mut items, edits);
        assert_eq!(items, native);
        assert_eq!(
            changes,
            BTreeMap::from([(1, None), (3, None), (4, Some(2)), (5, Some(3))])
        );
    }
}
