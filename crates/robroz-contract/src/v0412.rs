//! Contract-v0.4.12 tests: cancellation reasons on status events and task lists.

#[cfg(test)]
mod tests {
    use crate::{CrossSessionTask, Event, TASK_CANCELED_BRO_DELETED};
    use serde_json::{json, Value};

    #[test]
    fn status_canceled_reason_is_optional_and_round_trips() {
        let old = json!({
            "type": "status", "id": "t1", "taskId": "t1", "botId": "bot-ada",
            "botName": "Ada", "state": "done", "label": "done",
            "createdAt": "2026-10-03T19:00:01.000Z",
            "updatedAt": "2026-10-03T19:00:01.000Z", "containerUp": false
        });
        let mut parsed: Event = serde_json::from_str(&old.to_string()).unwrap();
        let Event::Status {
            canceled_reason, ..
        } = &parsed
        else {
            panic!("expected a status event")
        };
        assert_eq!(*canceled_reason, None);
        let serialized = serde_json::to_string(&parsed).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&serialized).unwrap(), old);
        assert_eq!(serde_json::from_str::<Event>(&serialized).unwrap(), parsed);

        if let Event::Status {
            canceled_reason, ..
        } = &mut parsed
        {
            *canceled_reason = Some(TASK_CANCELED_BRO_DELETED.to_string());
        }
        let mut expected = old;
        expected["canceledReason"] = json!("bro_deleted");
        let serialized = serde_json::to_string(&parsed).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&serialized).unwrap(),
            expected
        );
        assert_eq!(serde_json::from_str::<Event>(&serialized).unwrap(), parsed);
    }

    #[test]
    fn cross_session_task_canceled_reason_is_optional_and_round_trips() {
        let old = json!({
            "id": "t1", "groupId": "g1", "groupName": "Demo Room", "isDm": false,
            "assigneeBotId": "bot-ada", "assigneeBotName": "Ada", "prompt": "Hello",
            "state": "done", "createdAt": "2026-10-03T19:00:01.000Z",
            "updatedAt": "2026-10-03T19:00:01.000Z", "deepLink": "/tasks/t1"
        });
        let mut parsed: CrossSessionTask = serde_json::from_str(&old.to_string()).unwrap();
        assert_eq!(parsed.canceled_reason, None);
        let serialized = serde_json::to_string(&parsed).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&serialized).unwrap(), old);
        assert_eq!(
            serde_json::from_str::<CrossSessionTask>(&serialized).unwrap(),
            parsed
        );

        parsed.canceled_reason = Some(TASK_CANCELED_BRO_DELETED.to_string());
        let mut expected = old;
        expected["canceledReason"] = json!("bro_deleted");
        let serialized = serde_json::to_string(&parsed).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&serialized).unwrap(),
            expected
        );
        assert_eq!(
            serde_json::from_str::<CrossSessionTask>(&serialized).unwrap(),
            parsed
        );
    }
}
