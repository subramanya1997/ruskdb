//! What a request is told besides its answer: `Warning` headers, as clients
//! of Elasticsearch look for them. They say what the API keeps for older
//! clients only, and never that something was left out.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::sync::Arc;

use axum::extract::Request;
use axum::http::{HeaderValue, header};
use axum::middleware::Next;
use axum::response::Response;
use parking_lot::Mutex;
use serde_json::Value;

/// Clients refuse responses with too much in their headers.
const MAX_WARNINGS: usize = 20;
const MAX_LENGTH: usize = 1000;

#[derive(Default)]
struct Gathered {
    texts: Vec<String>,
    /// Whether this comes from a program that is made for this API, like
    /// Kibana. They may use names others should not.
    from_product: bool,
}

tokio::task_local! {
    static GATHERED: Arc<Mutex<Gathered>>;
}

/// Adds the warnings of a request to its response.
pub(crate) async fn tell(request: Request, next: Next) -> Response {
    let from_product = request.headers().contains_key("x-elastic-product-origin");
    let gathered = Arc::new(Mutex::new(Gathered { from_product, ..Gathered::default() }));
    let answer = async move {
        let mut response = next.run(request).await;
        let texts = GATHERED.with(|gathered| std::mem::take(&mut gathered.lock().texts));
        for text in texts {
            if let Ok(value) = HeaderValue::from_str(&header_text(&text)) {
                response.headers_mut().append(header::WARNING, value);
            }
        }
        response
    };
    GATHERED.scope(gathered, answer).await
}

/// Lets work that goes to a task of its own warn those who wait for it.
pub(crate) fn along<T>(work: impl Future<Output = T>) -> impl Future<Output = T> {
    let gathered = GATHERED.try_with(Arc::clone).ok();
    async move {
        match gathered {
            Some(gathered) => GATHERED.scope(gathered, work).await,
            None => work.await,
        }
    }
}

/// Adds a warning to the response of the request at hand, once.
pub(crate) fn warn(text: String) {
    // There is none where the node acts on its own.
    let _ = GATHERED.try_with(|gathered| {
        let texts = &mut gathered.lock().texts;
        if texts.len() < MAX_WARNINGS && !texts.contains(&text) {
            texts.push(text);
        }
    });
}

/// `299 agent "text"`, with what a header cannot hold written as in URLs.
fn header_text(text: &str) -> String {
    let mut out = format!("299 RuskDB-{} \"", env!("CARGO_PKG_VERSION"));
    let most = out.len() + MAX_LENGTH;
    for c in text.chars() {
        if out.len() >= most {
            out.push_str("...");
            break;
        }
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            ' '..='~' if c != '%' => out.push(c),
            c => c.encode_utf8(&mut [0; 4]).bytes().for_each(|byte| {
                let _ = write!(out, "%{byte:02X}");
            }),
        }
    }
    out.push('"');
    out
}

/// Names that begin with a dot are meant for the parts of a system.
pub(crate) fn about_dots(name: &str) {
    let from_product = GATHERED.try_with(|gathered| gathered.lock().from_product).unwrap_or(true);
    if name.trim_start_matches('<').starts_with('.') && !from_product {
        warn(format!(
            "Index [{name}] name begins with a dot (.), which is deprecated, and will not be allowed in a \
             future Elasticsearch version."
        ));
    }
}

/// Token filters with options that are to go.
pub(crate) fn about_filters<'a>(filters: impl IntoIterator<Item = &'a Value>) {
    let is_edge = |filter: &Value| {
        matches!(filter["type"].as_str(), Some("edge_ngram" | "edgeNGram")) && filter.get("side").is_some()
    };
    if filters.into_iter().any(is_edge) {
        warn(
            "The [side] parameter is deprecated and will be removed. Use a [reverse] before and after the \
             [edge_ngram] instead."
                .to_string(),
        );
    }
}

pub(crate) const DYNAMIC_TEMPLATES: &str = "dynamic_templates";

/// Dynamic templates of the same name. `place` says where they are.
pub(crate) fn about_doubles(templates: Option<&Value>, place: &str) {
    let templates = templates.and_then(Value::as_array);
    let mut seen = BTreeSet::new();
    for name in
        templates.into_iter().flatten().filter_map(Value::as_object).flat_map(|template| template.keys())
    {
        if !seen.insert(name) {
            warn(format!(
                "Dynamic template [{name}] in {place} is defined more than once. It is not defined which of the \
                 duplicate definitions takes effect. Defining multiple dynamic templates with the same name \
                 will be rejected in a future version."
            ));
        }
    }
}

/// A mapping that says how the source is kept, as was once the way to do it.
/// Elasticsearch takes no notice of it any more.
pub(crate) fn about_source_mode(mapping: &Value) {
    let mapping = mapping.get("_doc").filter(|inner| inner.is_object()).unwrap_or(mapping);
    if mapping.get("_source").is_some_and(|source| source.get("mode").is_some()) {
        warn(
            "Configuring source mode in mappings is deprecated and will be removed in future versions. Use \
             [index.mapping.source.mode] index setting instead."
                .into(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_hold_any_text() {
        let text = |text: &str| {
            let header = header_text(text);
            assert!(HeaderValue::from_str(&header).is_ok(), "{header:?}");
            header.split_once(" \"").unwrap().1.to_string()
        };
        assert_eq!(text("a [b]"), "a [b]\"");
        assert_eq!(text("\"\\\r\n%é"), "\\\"\\\\%0D%0A%25%C3%A9\"");
        assert!(text(&"中\"".repeat(100_000)).len() < MAX_LENGTH + 20);
    }
}
