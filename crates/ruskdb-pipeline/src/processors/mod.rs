//! What processors do, by their names.

use std::fmt::Debug;

use ruskdb_common::Problem;

use crate::config::Options;
use crate::document::Document;
use crate::error::Result;
use crate::pipeline::Making;
use crate::run::{Failed, Flow, Run};

mod circle;
mod convert;
mod date;
mod extract;
mod failure;
mod fields;
mod flow;
mod hash;
mod lists;
mod network;
mod normalize;
mod reroute;
mod text;
mod user_agent;

pub trait Processor: Debug + Send + Sync {
    fn run(&self, document: &mut Document, run: &mut Run) -> Result<Flow, Failed>;

    /// The pipeline it calls, as far as that is known without a document.
    fn calls(&self) -> Option<String> {
        None
    }
}

type Made = Result<Box<dyn Processor>>;
type Make = fn(&mut Options, &mut Making) -> Made;

/// All processors there are.
const KNOWN: &[(&str, Make)] = &[
    ("append", lists::append),
    ("bytes", text::bytes),
    ("circle", circle::circle),
    ("community_id", hash::community_id),
    ("convert", convert::convert),
    ("csv", extract::csv),
    ("date", date::date),
    ("date_index_name", date::date_index_name),
    ("dissect", extract::dissect),
    ("dot_expander", fields::dot_expander),
    ("drop", flow::drop),
    ("fail", flow::fail),
    ("fingerprint", hash::fingerprint),
    ("foreach", flow::foreach),
    ("grok", extract::grok),
    ("gsub", text::gsub),
    ("html_strip", text::html_strip),
    ("join", lists::join),
    ("json", extract::json),
    ("kv", extract::kv),
    ("lowercase", text::lowercase),
    ("network_direction", network::network_direction),
    ("normalize_for_stream", normalize::normalize),
    ("pipeline", flow::pipeline),
    ("recover_failure_document", failure::recover),
    ("registered_domain", network::registered_domain),
    ("remove", fields::remove),
    ("rename", fields::rename),
    ("reroute", reroute::reroute),
    ("script", flow::script),
    ("set", fields::set),
    ("sort", lists::sort),
    ("split", lists::split),
    ("terminate", flow::terminate),
    ("trim", text::trim),
    ("uppercase", text::uppercase),
    ("uri_parts", extract::uri_parts),
    ("urldecode", text::urldecode),
    ("user_agent", user_agent::user_agent),
];

/// Processors of Elasticsearch that are missing here, and what for.
const MISSING: &[(&str, &str)] = &[
    ("attachment", "reading office documents"),
    ("enrich", "enrich policies"),
    ("geoip", "databases of addresses"),
    ("ip_location", "databases of addresses"),
    ("inference", "machine learning"),
    ("redact", "redacting"),
    ("set_security_user", "users"),
];

/// The processors there are, in the order of their names.
pub fn names() -> impl Iterator<Item = &'static str> {
    KNOWN.iter().map(|(name, _)| *name)
}

pub fn named(name: &str) -> Result<(&'static str, Make)> {
    if let Some(known) = KNOWN.iter().find(|(known, _)| *known == name) {
        return Ok(*known);
    }
    let reason = match MISSING.iter().find(|(missing, _)| *missing == name) {
        Some((_, what)) => format!("processor [{name}] is not supported: there is no {what} here"),
        None => format!("No processor type exists with name [{name}]"),
    };
    Err(Problem::bad("parse_exception", reason))
}
