use crate::engine::{Base, Patch, Result, Rollout, Scan};
use serde::{
    Deserializer,
    de::{DeserializeSeed, IgnoredAny, MapAccess, Visitor},
};
use serde_json::{Value, json};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    io::{BufReader, Read},
    rc::Rc,
};

const MAX_LEAF_CAPTURE: usize = 64 * 1024;

#[derive(Default)]
struct Tracker {
    position: Cell<u64>,
    last_byte: Cell<Option<u8>>,
    capture: RefCell<Option<Vec<u8>>>,
    overflowed: Cell<bool>,
}
struct Counting<R> {
    reader: R,
    tracker: Rc<Tracker>,
}
impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let n = self.reader.read(buffer)?;
        if n > 0 {
            self.tracker
                .position
                .set(self.tracker.position.get() + n as u64);
            self.tracker.last_byte.set(Some(buffer[n - 1]));
            if let Some(captured) = self.tracker.capture.borrow_mut().as_mut() {
                if captured.len() + n <= MAX_LEAF_CAPTURE {
                    captured.extend_from_slice(&buffer[..n]);
                } else {
                    self.tracker.overflowed.set(true);
                }
            }
        }
        Ok(n)
    }
}
struct Leaf {
    value: Value,
    begin: u64,
    raw: Option<Vec<u8>>,
}
#[derive(Default)]
struct Fields {
    leaves: HashMap<String, Leaf>,
    objects: HashMap<String, (u64, usize)>,
}
struct Object<'a> {
    path: String,
    fields: &'a mut Fields,
    tracker: Rc<Tracker>,
    descend_payload: bool,
}
impl<'de> DeserializeSeed<'de> for Object<'_> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}
impl<'de> Visitor<'de> for Object<'_> {
    type Value = ();
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a metadata object")
    }
    fn visit_bool<E: serde::de::Error>(self, _: bool) -> std::result::Result<(), E> {
        if self.path.is_empty() {
            Err(E::custom("Expected metadata object"))
        } else {
            Ok(())
        }
    }
    fn visit_i64<E: serde::de::Error>(self, _: i64) -> std::result::Result<(), E> {
        if self.path.is_empty() {
            Err(E::custom("Expected metadata object"))
        } else {
            Ok(())
        }
    }
    fn visit_u64<E: serde::de::Error>(self, _: u64) -> std::result::Result<(), E> {
        if self.path.is_empty() {
            Err(E::custom("Expected metadata object"))
        } else {
            Ok(())
        }
    }
    fn visit_f64<E: serde::de::Error>(self, _: f64) -> std::result::Result<(), E> {
        if self.path.is_empty() {
            Err(E::custom("Expected metadata object"))
        } else {
            Ok(())
        }
    }
    fn visit_str<E: serde::de::Error>(self, _: &str) -> std::result::Result<(), E> {
        if self.path.is_empty() {
            Err(E::custom("Expected metadata object"))
        } else {
            Ok(())
        }
    }
    fn visit_seq<A: serde::de::SeqAccess<'de>>(
        self,
        mut seq: A,
    ) -> std::result::Result<(), A::Error> {
        if self.path.is_empty() {
            return Err(serde::de::Error::custom("Expected metadata object"));
        }
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(())
    }
    fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<(), E> {
        if self.path.is_empty() {
            Err(E::custom("Expected metadata object"))
        } else {
            Ok(())
        }
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<(), A::Error> {
        let insertion = self.tracker.position.get();
        let mut seen = HashSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if !seen.insert(key.clone()) {
                return Err(serde::de::Error::custom("Duplicate metadata field"));
            }
            let path = if self.path.is_empty() {
                key
            } else {
                format!("{}.{}", self.path, key)
            };
            if self.descend_payload
                && matches!(
                    path.as_str(),
                    "payload" | "payload.thread_settings" | "payload.history_base"
                )
            {
                map.next_value_seed(Object {
                    path,
                    fields: self.fields,
                    tracker: self.tracker.clone(),
                    descend_payload: true,
                })?;
            } else if matches!(
                path.as_str(),
                "type"
                    | "ordinal"
                    | "payload.type"
                    | "payload.model_provider"
                    | "payload.thread_settings.model_provider_id"
                    | "payload.history_base.thread_id"
                    | "payload.history_base.end_byte_offset"
                    | "payload.history_base.end_ordinal_exclusive"
            ) {
                let (begin, initial) = match self.tracker.last_byte.get() {
                    Some(byte) if self.tracker.position.get() > 0 => {
                        (self.tracker.position.get() - 1, vec![byte])
                    }
                    _ => (self.tracker.position.get(), Vec::new()),
                };
                self.tracker.overflowed.set(false);
                *self.tracker.capture.borrow_mut() = Some(initial);
                let value = map.next_value::<Value>()?;
                let raw = self.tracker.capture.borrow_mut().take().unwrap_or_default();
                let raw = (!self.tracker.overflowed.get()).then_some(raw);
                self.fields.leaves.insert(path, Leaf { value, begin, raw });
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        self.fields
            .objects
            .insert(self.path, (insertion, seen.len()));
        Ok(())
    }
}
impl Fields {
    fn value(&self, path: &str) -> &Value {
        self.leaves.get(path).map_or(&Value::Null, |v| &v.value)
    }
    fn patch(&self, start: u64, path: &str, new: Value) -> Result<Patch> {
        let leaf = self.leaves.get(path).ok_or("Missing metadata field")?;
        let raw = leaf
            .raw
            .as_deref()
            .ok_or("Oversized metadata token cannot be patched")?;
        let colon = memchr::memchr(b':', raw).ok_or("Missing metadata colon")?;
        let begin = colon
            + 1
            + raw[colon + 1..]
                .iter()
                .take_while(|b| b.is_ascii_whitespace())
                .count();
        let mut parser = serde_json::Deserializer::from_slice(&raw[begin..]).into_iter::<Value>();
        if parser.next().transpose()?.as_ref() != Some(&leaf.value) {
            return Err("Metadata token changed while reading".into());
        }
        let length = parser.byte_offset();
        Ok(Patch {
            start: start + leaf.begin + begin as u64,
            end: start + leaf.begin + (begin + length) as u64,
            old: raw[begin..begin + length].to_vec(),
            new: serde_json::to_vec(&new)?,
        })
    }
}
fn fields_reader<R: Read>(reader: R, descend_payload: bool) -> Result<Fields> {
    let tracker = Rc::new(Tracker::default());
    let reader = Counting {
        reader: BufReader::with_capacity(128 * 1024, reader),
        tracker: tracker.clone(),
    };
    let mut parser = serde_json::Deserializer::from_reader(reader);
    let mut fields = Fields::default();
    Object {
        path: String::new(),
        fields: &mut fields,
        tracker,
        descend_payload,
    }
    .deserialize(&mut parser)?;
    parser.end()?;
    Ok(fields)
}

pub fn ordinal_reader<R: Read>(reader: R) -> Result<Option<i64>> {
    Ok(fields_reader(reader, false)?.value("ordinal").as_i64())
}

pub fn ordinal(file: &Rollout, start: u64, end: u64) -> Result<Option<i64>> {
    ordinal_reader(crate::platform::ReadRange {
        file: &file.file,
        offset: start,
        end,
    })
}

pub fn scan_reader<R: Read>(reader: R, start: u64, provider: Option<&str>) -> Result<Scan> {
    let fields = fields_reader(reader, true)?;
    let mut scan = Scan {
        patches: vec![],
        bases: vec![],
        logical_size: 0,
    };
    if fields.value("type") == "session_meta" {
        if let Some(provider) = provider.filter(|p| fields.value("payload.model_provider") != *p) {
            if fields.leaves.contains_key("payload.model_provider") {
                scan.patches.push(fields.patch(
                    start,
                    "payload.model_provider",
                    json!(provider),
                )?);
            } else {
                let &(at, count) = fields
                    .objects
                    .get("payload")
                    .ok_or("Missing metadata payload")?;
                let new = format!(
                    "\"model_provider\":{}{}",
                    serde_json::to_string(provider)?,
                    if count == 0 { "" } else { "," }
                );
                scan.patches.push(Patch {
                    start: start + at,
                    end: start + at,
                    old: vec![],
                    new: new.into_bytes(),
                });
            }
        }
        if fields.objects.contains_key("payload.history_base") {
            let id = fields
                .value("payload.history_base.thread_id")
                .as_str()
                .ok_or("Missing history base ID")?;
            scan.bases.push(Base {
                physical: id.into(),
                offset: fields
                    .value("payload.history_base.end_byte_offset")
                    .as_u64()
                    .ok_or("Invalid history offset")?,
                ordinal: fields
                    .value("payload.history_base.end_ordinal_exclusive")
                    .as_i64()
                    .ok_or("Invalid history ordinal")?,
                patch: fields.patch(
                    start,
                    "payload.history_base.end_byte_offset",
                    fields.value("payload.history_base.end_byte_offset").clone(),
                )?,
            });
        }
    } else if fields.value("type") == "event_msg"
        && fields.value("payload.type") == "thread_settings_applied"
        && let Some(provider) = provider
    {
        let key = "payload.thread_settings.model_provider_id";
        if !fields.leaves.contains_key(key) {
            return Err("Unknown thread settings schema".into());
        }
        if fields.value(key) != provider {
            scan.patches
                .push(fields.patch(start, key, json!(provider))?);
        }
    }
    Ok(scan)
}

pub fn scan(file: &Rollout, start: u64, end: u64, provider: Option<&str>) -> Result<Scan> {
    scan_reader(
        crate::platform::ReadRange {
            file: &file.file,
            offset: start,
            end,
        },
        start,
        provider,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn streamed_metadata_preserves_unknown_fields_and_exact_token_offsets() {
        let path = std::env::temp_dir().join(format!("switcher-record-{}", std::process::id()));
        for raw in [
            r#"{"type":"session_meta","ordinal":0,"payload":{"model_provider":"openai","history_base":null,"instructions":"ignore me"}}"#,
            r#"{ "payload" : { "history_base" : {"thread_id":"parent", "end_byte_offset" : 12345,"end_ordinal_exclusive":8},"model_provider" : "openai" },"ordinal":0,"type":"session_meta"}"#,
            r#"{"type":"session_meta","payload":{"id":"new"}}"#,
            r#"{"type":"session_meta","payload":{}}"#,
            r#"{"type":"event_msg","payload":{"type":"thread_settings_applied","thread_settings":{"model_provider_id":"openai"}}}"#,
        ] {
            std::fs::write(&path, format!("{raw}\n")).unwrap();
            let file = Rollout::open(path.to_str().unwrap()).unwrap();
            let result = scan(&file, 0, file.size, Some("codex-relay")).unwrap();
            let mut out = std::fs::read(&path).unwrap();
            for p in result.patches.iter().rev() {
                assert_eq!(&out[p.start as usize..p.end as usize], &p.old);
                out.splice(p.start as usize..p.end as usize, p.new.clone());
            }
            let value: Value = serde_json::from_slice(&out).unwrap();
            let pointer = if value["type"] == "session_meta" {
                "/payload/model_provider"
            } else {
                "/payload/thread_settings/model_provider_id"
            };
            assert_eq!(value.pointer(pointer).unwrap(), "codex-relay");
            if let Some(base) = result.bases.first() {
                assert_eq!(base.patch.old, b"12345");
                assert_eq!(base.offset, 12345);
                assert_eq!(base.physical, "parent");
            }
        }
        std::fs::remove_file(path).unwrap();
    }
}
