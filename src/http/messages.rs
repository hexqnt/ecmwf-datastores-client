use log::Level;
use serde::Deserialize;
use serde_json::Value;

use crate::utils;

const LOG_TARGET: &str = "ecmwf_datastores_client::http";

#[derive(Debug, PartialEq, Eq)]
struct ApiMessage<'a> {
    level: Level,
    content: &'a str,
    date: Option<&'a str>,
}

impl ApiMessage<'_> {
    fn log(self) {
        if let Some(date) = self.date {
            log::log!(target: LOG_TARGET, self.level, "[{date}] {}", self.content);
        } else {
            log::log!(target: LOG_TARGET, self.level, "{}", self.content);
        }
    }
}

// Project only message fields so typed responses do not build an unrelated JSON tree.
#[derive(Deserialize)]
struct ResponseMessageFields {
    message: Option<Value>,
    messages: Option<Value>,
    metadata: Option<MetadataMessageFields>,
}

impl ResponseMessageFields {
    fn messages(&self) -> impl Iterator<Item = ApiMessage<'_>> {
        extract_message_values(
            self.message.as_ref(),
            self.messages.as_ref(),
            self.metadata
                .as_ref()
                .and_then(|metadata| metadata.dataset_metadata.as_ref())
                .and_then(|metadata| metadata.messages.as_ref()),
        )
    }
}

#[derive(Deserialize)]
struct MetadataMessageFields {
    #[serde(rename = "datasetMetadata")]
    dataset_metadata: Option<DatasetMessageFields>,
}

#[derive(Deserialize)]
struct DatasetMessageFields {
    messages: Option<Value>,
}

pub(super) fn log_typed_messages(body: &[u8]) {
    if [
        Level::Error,
        Level::Warn,
        Level::Info,
        Level::Debug,
        Level::Trace,
    ]
    .into_iter()
    .any(|level| log::log_enabled!(target: LOG_TARGET, level))
        && let Ok(fields) = serde_json::from_slice::<ResponseMessageFields>(body)
    {
        fields.messages().for_each(ApiMessage::log);
    }
}

pub(super) fn log_messages(body: &Value) {
    extract_messages(body).for_each(ApiMessage::log);
}

fn extract_messages(value: &Value) -> impl Iterator<Item = ApiMessage<'_>> {
    extract_message_values(
        value.get("message"),
        value.get("messages"),
        value.pointer("/metadata/datasetMetadata/messages"),
    )
}

fn extract_message_values<'a>(
    message: Option<&'a Value>,
    structured_messages: Option<&'a Value>,
    dataset_messages: Option<&'a Value>,
) -> impl Iterator<Item = ApiMessage<'a>> {
    let plain = message.and_then(Value::as_str).map(|text| {
        let (level, content) = utils::split_prefixed_level(text);
        ApiMessage {
            level,
            content,
            date: None,
        }
    });
    plain.into_iter().chain(
        [structured_messages, dataset_messages]
            .into_iter()
            .flatten()
            .filter_map(Value::as_array)
            .flatten()
            .filter_map(|value| {
                Some(ApiMessage {
                    level: utils::level_from_severity(
                        value
                            .get("severity")
                            .and_then(Value::as_str)
                            .unwrap_or("info"),
                    ),
                    content: value.get("content")?.as_str()?,
                    date: value.get("date").and_then(Value::as_str),
                })
            }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_projection_preserves_message_order_and_formatting() {
        let body = br#"{
            "message": "WARNING: root",
            "messages": [{"severity": "error", "content": "structured"}, null, {}],
            "metadata": {"datasetMetadata": {"messages": [
                {"severity": "info", "content": "nested", "date": "today"}
            ]}},
            "largeUnrelatedField": [1, 2, 3]
        }"#;
        let raw: Value = serde_json::from_slice(body).unwrap();
        let fields: ResponseMessageFields = serde_json::from_slice(body).unwrap();
        let expected = vec![
            ApiMessage {
                level: Level::Warn,
                content: "root",
                date: None,
            },
            ApiMessage {
                level: Level::Error,
                content: "structured",
                date: None,
            },
            ApiMessage {
                level: Level::Info,
                content: "nested",
                date: Some("today"),
            },
        ];
        assert_eq!(fields.messages().collect::<Vec<_>>(), expected);
        assert_eq!(extract_messages(&raw).collect::<Vec<_>>(), expected);
    }
}
