//! Assistant-started round grouping ported from `core/src/compact/rounds.ts`.

/// Group items into rounds that start at an assistant item.
///
/// Without an `assistant_id_of` accessor every assistant item starts a new
/// round when the current group is non-empty (mirrors the upstream
/// `assistantId === undefined || assistantId !== lastAssistantId` condition).
pub fn group_by_assistant_started_rounds<T, FR, FA>(
    items: &[T],
    role_of: FR,
    assistant_id_of: Option<FA>,
) -> Vec<Vec<T>>
where
    T: Clone,
    FR: Fn(&T) -> Option<&'static str>,
    FA: Fn(&T) -> Option<String>,
{
    let mut groups: Vec<Vec<T>> = Vec::new();
    let mut current: Vec<T> = Vec::new();
    let mut last_assistant_id: Option<String> = None;

    for item in items {
        let role = role_of(item);
        let is_assistant = role == Some("assistant");
        let assistant_id = if is_assistant {
            assistant_id_of.as_ref().and_then(|f| f(item))
        } else {
            None
        };
        let starts_new_assistant_round = is_assistant
            && !current.is_empty()
            && (assistant_id.is_none() || assistant_id != last_assistant_id);

        if starts_new_assistant_round {
            groups.push(std::mem::take(&mut current));
            current.push(item.clone());
        } else {
            current.push(item.clone());
        }

        if is_assistant {
            last_assistant_id = assistant_id;
        }
    }

    if !current.is_empty() {
        groups.push(current);
    }
    groups
}
