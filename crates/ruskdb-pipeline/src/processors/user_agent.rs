//! `user_agent`: which browser sent a request, and from what.

use ruskdb_extract::agent::{self, Program};

use super::{Made, Processor};
use crate::config::{Options, wrong};
use crate::document::Document;
use crate::error::{Result, illegal};
use crate::path::Path;
use crate::pipeline::Making;
use crate::run::{Failed, Flow, Run};
use crate::value::{Map, Value};

const PROPERTIES: [&str; 5] = ["NAME", "OS", "DEVICE", "ORIGINAL", "VERSION"];

#[derive(Debug)]
struct UserAgent {
    field: Path,
    target: Path,
    /// Which of `PROPERTIES` are wanted.
    wanted: [bool; 5],
    ignore_missing: bool,
}

pub fn user_agent(options: &mut Options, _: &mut Making) -> Made {
    let field = Path::new(&options.text("field")?)?;
    let target = Path::new(options.text_if_any("target_field")?.as_deref().unwrap_or("user_agent"))?;
    if let Some(file) = options.text_if_any("regex_file")?.filter(|file| file != "_default_") {
        let why = format!("regex file [{file}] doesn't exist (has to exist at node startup)");
        return Err(wrong("regex_file", why));
    }
    if options.flag("extract_device_type", false)? {
        return Err(wrong("extract_device_type", "is not supported yet"));
    }
    let wanted = match options.texts("properties")? {
        None => [true; 5],
        Some(names) => {
            let mut wanted = [false; 5];
            for name in names {
                let at = PROPERTIES.iter().position(|known| known.eq_ignore_ascii_case(&name));
                let at = at.ok_or_else(|| {
                    let known = PROPERTIES.join(", ");
                    let why = format!("illegal property value [{name}]. valid values are [{known}]");
                    wrong("properties", why)
                })?;
                wanted[at] = true;
            }
            wanted
        }
    };
    let ignore_missing = options.flag("ignore_missing", false)?;
    Ok(Box::new(UserAgent { field, target, wanted, ignore_missing }))
}

const OTHER: &str = "Other";

impl UserAgent {
    fn details(&self, text: &str) -> Map {
        let [name, os, device, original, version] = self.wanted;
        let mut out = Map::new();
        let mut add = |key: &str, value: Value| out.insert(key.to_string(), value);
        if name || version {
            let program = agent::program(text);
            if name {
                add("name", program.as_ref().map_or(OTHER, |program| program.name.as_str()).into());
            }
            if let Some(number) = program.and_then(|program| program.version).filter(|_| version) {
                add("version", number.into());
            }
        }
        if let Some(Program { name, version }) = agent::system(text).filter(|_| os) {
            let mut system = Map::from([("name".to_string(), name.as_str().into())]);
            if let Some(version) = version {
                let full = format!("{name} {version}");
                system.insert("version".into(), version.into());
                system.insert("full".into(), full.into());
            }
            add("os", Value::Map(system));
        }
        if device {
            let name = agent::device(text).unwrap_or_else(|| OTHER.to_string());
            add("device", Value::Map(Map::from([("name".to_string(), name.into())])));
        }
        if original {
            add("original", text.into());
        }
        out
    }
}

impl Processor for UserAgent {
    fn run(&self, document: &mut Document, _: &mut Run) -> Result<Flow, Failed> {
        if !self.ignore_missing && matches!(document.get(&self.field), Ok(Value::Null)) {
            let reason = format!("field [{}] is null, cannot parse user-agent.", self.field.text);
            return Err(illegal(reason).into());
        }
        if let Some(text) = document.text(&self.field, self.ignore_missing)? {
            let details = self.details(text);
            document.set(&self.target, Value::Map(details))?;
        }
        Ok(Flow::Next)
    }
}
