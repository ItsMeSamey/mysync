//! Linux adapter compatibility path for the shared pure device-name codec.
pub use centeral_sdk::device_names::NameAnswer;
pub(crate) use centeral_sdk::device_names::{
    MAX_MESSAGE, NameTarget, Question, alias_label, identity_label, zone,
};
