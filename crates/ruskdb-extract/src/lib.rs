//! Taking values out of text: grok and dissect, regular expressions the way
//! Java writes them, addresses, sizes and community IDs. Scripts and ingest
//! pipelines both do it.
//!
//! Patterns come from whoever may call the API, so nothing here takes long:
//! expressions run in linear time, or for a bounded number of steps.

pub mod agent;
mod community_id;
mod dissect;
mod expression;
mod grok;
mod html;
mod machine;
mod percent;
mod size;
mod syntax;
mod uri;

pub use community_id::{Ends, Flow, protocol};
pub use dissect::{Dissect, Malformed};
pub use expression::{Expression, Failed, Replacement};
pub use grok::{Found, Grok, Kind, Naming, dictionary};
pub use html::Html;
pub use machine::TooManySteps;
pub use percent::decode_form;
pub use size::parse_bytes;
pub use syntax::Flavour;
pub use uri::Uri;
