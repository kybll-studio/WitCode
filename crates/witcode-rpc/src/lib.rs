//! WitCode-compatible RPC layer: VQL binary serialization and Channel RPC.
//!
//! Mirrors `@witcode/rpc` (`packages/rpc/src`) from WitCode v4.2.0:
//!
//! - [`serialization`]: `VSBuffer`-equivalent byte buffers, VQL integers, the
//!   `serialize`/`deserialize` type tags (Undefined/String/Buffer/VSBuffer/Array/
//!   Object-JSON/Int) and the nested `Uint8Array` marker encoding.
//! - [`protocol`]: request/response frame types and framing helpers.
//! - [`channel_server`]: `ChannelServer` + `ServerChannel` trait (call/listen,
//!   cancellation, event dispose, unknown-channel timeout, error encoding).
//! - [`channel_client`]: in-process/client `ChannelClient` with matching framing.
//! - [`error`]: `RpcError` payload fields (`PromiseError` / `EventError`).
//! - [`cancellation`]: cancellation token primitives.

pub mod cancellation;
pub mod channel_client;
pub mod channel_server;
pub mod error;
pub mod protocol;
pub mod serialization;

pub use cancellation::{CancellationToken, CancellationTokenSource};
pub use channel_client::{Channel, ChannelClient, EventSubscription};
pub use channel_server::{BoxFuture, ChannelServer, EventListener, ServerChannel, Subscription};
pub use error::{Error, RpcError};
pub use protocol::{FrameSink, RequestType, ResponseType};
pub use serialization::{
    deserialize, deserialize_from_slice, serialize, serialize_frame, serialize_to_vec,
    BufferReader, BufferWriter, DataType, DecodeError, Value, RPC_NESTED_UINT8_ARRAY_BASE64_KEY,
    RPC_NESTED_UINT8_ARRAY_MARKER,
};
