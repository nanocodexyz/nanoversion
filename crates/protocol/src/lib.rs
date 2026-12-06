mod auth;
mod behind;
mod combiner;
mod refusal;
mod remote;
mod serve;
mod source;
mod unframe;
mod url;
pub mod wire;

pub use auth::{Auth, Gate, admit_head, authorize_request, denied, required_scope, system_now_s};
pub use behind::{WriteBehind, Writers};
pub use combiner::{Combiner, CombinerConfig};
pub use refusal::{decode_refusal, encode_refusal, refusal_response, status_of};
pub use remote::{RemoteConfig, RemoteRepo};
pub use serve::{Forward, Peers, RepoService, ref_name_check, ref_owner};
pub use source::{ObjectSource, serve_objects, verify};
pub use unframe::{FrameSource, Unframer, wire_header};
pub use url::{percent_decode, percent_encode, query_param};
pub use wire::{Edit, Limits, MergeRequest, WriteRequest, WriteResponse};

pub const REFUSAL_HEADER: &str = "x-nv-refusal";
pub const ID_HEADER: &str = "x-nv-id";
pub const BINARY_TYPE: &str = "application/octet-stream";
pub const REF_NAME_BYTES_MAX: usize = 255;
