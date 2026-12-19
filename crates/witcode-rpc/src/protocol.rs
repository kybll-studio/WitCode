//! Request/response frame constants and header helpers.

use std::sync::Arc;

use crate::serialization::{DecodeError, Value};

/// Callback used to deliver one complete binary RPC frame.
pub type FrameSink = Arc<dyn Fn(Vec<u8>) + Send + Sync + 'static>;

/// Request frame types from `channels.shared.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum RequestType {
    Promise = 100,
    PromiseCancel = 101,
    EventListen = 102,
    EventDispose = 103,
}

impl RequestType {
    pub fn from_i32(value: i32) -> Option<Self> {
        match value {
            100 => Some(Self::Promise),
            101 => Some(Self::PromiseCancel),
            102 => Some(Self::EventListen),
            103 => Some(Self::EventDispose),
            _ => None,
        }
    }

    pub fn as_i32(self) -> i32 {
        self as i32
    }
}

/// Response frame types from `channels.shared.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum ResponseType {
    Initialize = 200,
    PromiseSuccess = 201,
    PromiseError = 202,
    PromiseErrorObj = 203,
    EventFire = 204,
    EventError = 205,
}

impl ResponseType {
    pub fn from_i32(value: i32) -> Option<Self> {
        match value {
            200 => Some(Self::Initialize),
            201 => Some(Self::PromiseSuccess),
            202 => Some(Self::PromiseError),
            203 => Some(Self::PromiseErrorObj),
            204 => Some(Self::EventFire),
            205 => Some(Self::EventError),
            _ => None,
        }
    }

    pub fn as_i32(self) -> i32 {
        self as i32
    }
}

pub(crate) fn header_int(values: &[Value], index: usize) -> Result<i32, DecodeError> {
    match values.get(index) {
        Some(Value::Int(value)) => Ok(*value),
        _ => Err(DecodeError::InvalidHeader(format!(
            "header[{index}] must be an integer"
        ))),
    }
}

pub(crate) fn header_string(values: &[Value], index: usize) -> Result<String, DecodeError> {
    match values.get(index) {
        Some(Value::String(value)) => Ok(value.clone()),
        _ => Err(DecodeError::InvalidHeader(format!(
            "header[{index}] must be a string"
        ))),
    }
}
