//! `conversation-share` ServiceChannel adapter over `witcode-rpc`.

use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{Map, Number, Value as Json};
use witcode_rpc::{
    BoxFuture, CancellationToken, ChannelServer, Error, EventListener, ServerChannel, Subscription,
    Value,
};
use witcode_shared::channels::service_channels::CONVERSATION_SHARE;

use crate::error::ShareError;
use crate::service::ConversationShareService;
use crate::types::{
    ConversationSharePreflightInput, GetContinuationInput, GetImportedConversationInput,
    ImportConversationShareInput, ListManagedSharesInput, PublishTextConversationInput,
    IMPORT_PROGRESS_EVENT, PUBLISH_PROGRESS_EVENT,
};
use crate::wire::{
    args_from_value, event_not_found, json_to_value, json_type_name, method_not_found,
    optional_arg, required_arg, string_arg,
};

pub const CONVERSATION_SHARE_METHODS: [&str; 11] = [
    "deleteManagedShare",
    "getCapabilities",
    "getContinuation",
    "getImportedConversation",
    "getPreview",
    "importShare",
    "listManagedShares",
    "preflight",
    "publish",
    "restoreManagedShare",
    "revokeManagedShare",
];

pub const CONVERSATION_SHARE_EVENTS: [&str; 2] = [PUBLISH_PROGRESS_EVENT, IMPORT_PROGRESS_EVENT];

fn to_wire<T: Serialize>(value: &T) -> Result<Value, Error> {
    serde_json::to_value(value)
        .map(json_to_value)
        .map_err(|error| Error::new(format!("Unable to serialize result: {error}")))
}

/// Converts RPC values to JSON for input parsing. The wire protocol encodes
/// numbers wider than i32 as IEEE-754 doubles, so integral safe integers are
/// restored to JSON integers (timestamps / TTL values are `i64` in our DTOs).
fn input_json(value: &Value) -> Json {
    match value {
        Value::Undefined | Value::Null => Json::Null,
        Value::Bool(inner) => Json::Bool(*inner),
        Value::Int(inner) => Json::Number(Number::from(*inner)),
        Value::Float(inner) => {
            if inner.is_finite() && inner.fract() == 0.0 && inner.abs() <= 9_007_199_254_740_991.0 {
                Json::Number(Number::from(*inner as i64))
            } else {
                Number::from_f64(*inner)
                    .map(Json::Number)
                    .unwrap_or(Json::Null)
            }
        }
        Value::String(inner) => Json::String(inner.clone()),
        Value::Buffer(bytes) | Value::VSBuffer(bytes) => Json::Array(
            bytes
                .iter()
                .map(|byte| Json::Number(Number::from(*byte)))
                .collect(),
        ),
        Value::Array(items) => Json::Array(items.iter().map(input_json).collect()),
        Value::Object(entries) => {
            let mut map = Map::new();
            for (key, entry) in entries {
                map.insert(key.clone(), input_json(entry));
            }
            Json::Object(map)
        }
    }
}

fn parse_input_value<T: DeserializeOwned>(value: &Value, name: &str) -> Result<T, Error> {
    let json = input_json(value);
    let Json::Object(object) = json else {
        return Err(Error::new(format!(
            "{name} must be an object (got {})",
            json_type_name(&json)
        )));
    };
    serde_json::from_value(Json::Object(object))
        .map_err(|error| Error::new(format!("Invalid {name}: {error}")))
}

fn parse_input<T: DeserializeOwned>(args: &[&Value], index: usize, name: &str) -> Result<T, Error> {
    let value = required_arg(args, index, name)?;
    parse_input_value(value, name)
}

fn service_error(error: ShareError) -> Error {
    error.into_rpc()
}

fn operation_id_arg(arg: &Value) -> String {
    match arg {
        Value::String(id) => id.clone(),
        _ => "undefined".to_owned(),
    }
}

pub struct ConversationShareChannel {
    service: Arc<ConversationShareService>,
}

impl ConversationShareChannel {
    pub fn new(service: impl Into<Arc<ConversationShareService>>) -> Self {
        Self {
            service: service.into(),
        }
    }

    pub fn service(&self) -> &Arc<ConversationShareService> {
        &self.service
    }

    fn subscribe(
        &self,
        event: &str,
        arg: &Value,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        match event {
            PUBLISH_PROGRESS_EVENT => {
                let operation_id = operation_id_arg(arg);
                Ok(self
                    .service
                    .subscribe_publish_progress(&operation_id, listener))
            }
            IMPORT_PROGRESS_EVENT => {
                let operation_id = operation_id_arg(arg);
                Ok(self
                    .service
                    .subscribe_import_progress(&operation_id, listener))
            }
            other => Err(event_not_found(other)),
        }
    }

    async fn dispatch(&self, command: &str, arg: &Value) -> Result<Value, Error> {
        let args = args_from_value(arg);
        match command {
            "getCapabilities" => {
                let capabilities = self
                    .service
                    .get_capabilities()
                    .await
                    .map_err(service_error)?;
                to_wire(&capabilities)
            }
            "preflight" => {
                let input: ConversationSharePreflightInput = parse_input(&args, 0, "input")?;
                let result = self.service.preflight(input).await.map_err(service_error)?;
                to_wire(&result)
            }
            "publish" => {
                let input: PublishTextConversationInput = parse_input(&args, 0, "input")?;
                let operation_id =
                    string_arg(required_arg(&args, 1, "operationId")?, "operationId")?;
                let result = self
                    .service
                    .publish(input, &operation_id)
                    .await
                    .map_err(service_error)?;
                to_wire(&result)
            }
            "importShare" => {
                let input: ImportConversationShareInput = parse_input(&args, 0, "input")?;
                let operation_id =
                    string_arg(required_arg(&args, 1, "operationId")?, "operationId")?;
                let result = self
                    .service
                    .import_share(input, &operation_id)
                    .await
                    .map_err(service_error)?;
                to_wire(&result)
            }
            "getPreview" => {
                let share_code = string_arg(required_arg(&args, 0, "shareCode")?, "shareCode")?;
                let preview = self
                    .service
                    .get_preview(&share_code)
                    .await
                    .map_err(service_error)?;
                to_wire(&preview)
            }
            "getContinuation" => {
                let input: GetContinuationInput = parse_input(&args, 0, "input")?;
                let continuation = self
                    .service
                    .get_continuation(input)
                    .await
                    .map_err(service_error)?;
                to_wire(&continuation)
            }
            "listManagedShares" => {
                let input: ListManagedSharesInput = match optional_arg(&args, 0) {
                    None | Some(Value::Undefined) | Some(Value::Null) => {
                        ListManagedSharesInput::default()
                    }
                    Some(value) => parse_input_value(value, "input")?,
                };
                let list = self
                    .service
                    .list_managed_shares(input.cursor.as_deref())
                    .await
                    .map_err(service_error)?;
                to_wire(&list)
            }
            "revokeManagedShare" => {
                let share_id = string_arg(required_arg(&args, 0, "shareId")?, "shareId")?;
                let item = self
                    .service
                    .revoke_managed_share(&share_id)
                    .await
                    .map_err(service_error)?;
                to_wire(&item)
            }
            "restoreManagedShare" => {
                let share_id = string_arg(required_arg(&args, 0, "shareId")?, "shareId")?;
                let item = self
                    .service
                    .restore_managed_share(&share_id)
                    .await
                    .map_err(service_error)?;
                to_wire(&item)
            }
            "deleteManagedShare" => {
                let share_id = string_arg(required_arg(&args, 0, "shareId")?, "shareId")?;
                self.service
                    .delete_managed_share(&share_id)
                    .await
                    .map_err(service_error)?;
                Ok(Value::Undefined)
            }
            "getImportedConversation" => {
                let input: GetImportedConversationInput = parse_input(&args, 0, "input")?;
                let imported = self
                    .service
                    .get_imported_conversation(input)
                    .await
                    .map_err(service_error)?;
                to_wire(&imported)
            }
            other => Err(method_not_found(other)),
        }
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for ConversationShareChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        Box::pin(async move { self.dispatch(command, &arg).await })
    }

    fn listen(
        &self,
        _ctx: Arc<C>,
        event: &str,
        arg: Value,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        self.subscribe(event, &arg, listener)
    }
}

pub fn register_conversation_share_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: impl Into<Arc<ConversationShareService>>,
) {
    server.register_channel(
        CONVERSATION_SHARE,
        Arc::new(ConversationShareChannel::new(service.into())),
    );
}

pub fn register_all<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: impl Into<Arc<ConversationShareService>>,
) {
    register_conversation_share_channel(server, service);
}

pub const fn implemented_channel_names() -> [&'static str; 1] {
    [CONVERSATION_SHARE]
}
