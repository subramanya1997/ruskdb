//! Objects that are a fixed row of values with a getter for each.

use crate::types::ClassId;
use crate::value::{Object, Value};

pub(crate) struct Record {
    class: ClassId,
    values: Vec<Value>,
}

impl Record {
    pub fn value(class: ClassId, values: Vec<Value>) -> Value {
        Value::obj(Record { class, values })
    }

    pub fn get(on: &Value, at: usize) -> Value {
        on.as_obj::<Record>().and_then(|record| record.values.get(at).cloned()).unwrap_or_default()
    }
}

impl Object for Record {
    fn class(&self) -> ClassId {
        self.class
    }

    fn refers(&self, visit: &mut dyn FnMut(&Value)) {
        self.values.iter().for_each(visit);
    }
}
