//! Descriptive metadata of a cell dataset, beyond the identity the writer fills in itself.
//!
//! Contract fields (geosquare-v2 cell manifest): `value_fields[].unit`, `source.*`,
//! `coverage.*`, `provenance.notes`. Fields the contract has no place for (it forbids extra
//! keys) go to a separate document, `dataset_info`: title, description, data period and
//! version, and a description per column. Iceberg keeps it in the table property
//! `geosquare.dataset_info` (plus each column's `doc` in the schema); flat and partitioned
//! datasets keep it in `<path>/dataset_info.json`.

use crate::sql::{Params, E};
use serde_json::{json, Map, Value as Json};

pub const INFO_KEY: &str = "geosquare.dataset_info";
pub const INFO_FILE: &str = "dataset_info.json";
/// Prefix of the free table properties (`update_cell_metadata(path, properties := ...)`).
pub const PROPERTY_PREFIX: &str = "gsq.";

/// Per-column text: one value for every value column, or `{column or pattern: value}`
/// where a pattern may use `*` (e.g. `{"people_*": "persons"}`; exact names win).
#[derive(Debug, Clone, Default)]
pub struct PerColumn {
    all: Option<String>,
    map: Vec<(String, String)>,
}

impl PerColumn {
    pub fn parse(text: Option<String>, what: &str) -> Result<Self, E> {
        let Some(t) = text else {
            return Ok(Self::default());
        };
        let t = t.trim().to_string();
        if !t.starts_with('{') {
            return Ok(Self {
                all: Some(t),
                map: Vec::new(),
            });
        }
        match serde_json::from_str::<Json>(&t) {
            Ok(Json::Object(m)) => Ok(Self {
                all: None,
                map: m
                    .into_iter()
                    .map(|(k, v)| {
                        (
                            k,
                            v.as_str()
                                .map(str::to_string)
                                .unwrap_or_else(|| v.to_string()),
                        )
                    })
                    .collect(),
            }),
            _ => Err(format!("{what} must be text or a JSON object {{column: text}}").into()),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.all.is_none() && self.map.is_empty()
    }

    /// The value for `column`: exact key, else the longest matching pattern, else `all`.
    pub fn get(&self, column: &str) -> Option<&str> {
        if let Some((_, v)) = self.map.iter().find(|(k, _)| k == column) {
            return Some(v);
        }
        self.map
            .iter()
            .filter(|(k, _)| k.contains('*') && glob(k, column))
            .max_by_key(|(k, _)| k.len())
            .map(|(_, v)| v.as_str())
            .or(self.all.as_deref())
    }
}

fn glob(pattern: &str, s: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if !s.starts_with(first) || !s.ends_with(last) || s.len() < first.len() + last.len() {
        return false;
    }
    let mut rest = &s[first.len()..s.len() - last.len()];
    for p in &parts[1..parts.len() - 1] {
        match rest.find(p) {
            Some(i) => rest = &rest[i + p.len()..],
            None => return false,
        }
    }
    true
}

/// Descriptive metadata given to write_cell_dataset or update_cell_metadata.
#[derive(Debug, Clone, Default)]
pub struct Extra {
    pub units: PerColumn,
    pub descriptions: PerColumn,
    pub title: Option<String>,
    pub description: Option<String>,
    pub data_period: Option<String>,
    pub data_version: Option<String>,
    pub source: Option<Map<String, Json>>,
    pub coverage: Option<Map<String, Json>>,
    pub notes: Option<String>,
    /// Parent rule per value column (spec `space_aggregation`): a manifest 1.1 dataset keeps it
    /// in `value_fields`, a 1.0 dataset (the 1.0 contract has no key for it) in
    /// `dataset_info.columns.<name>.space_aggregation`.
    pub space_aggregation: PerColumn,
    /// Weight of the parent rule (`area` or a COUNT / TOTAL column), stored like the rule.
    pub space_weight: PerColumn,
    /// Governance given (`owner`, `source_name`, `license`, `share_policy`, `refresh`): a
    /// manifest 1.1 dataset keeps it in its `governance` block, every other dataset (1.0, time
    /// cubes) in `dataset_info.governance`.
    pub governance: Map<String, Json>,
    /// Free table properties given (`properties := '{"gsq.key": "value"}'`), keys under
    /// PROPERTY_PREFIX; a JSON null removes the property. Iceberg keeps them as table properties,
    /// folders in `dataset_info.properties`.
    pub properties: Map<String, Json>,
}

/// Keys of the governance block.
pub const GOVERNANCE_KEYS: [&str; 5] =
    ["owner", "source_name", "license", "share_policy", "refresh"];

/// `properties := '{"gsq.card_version": "3", ...}'`: keys must start with `gsq.`; values are
/// text (numbers and booleans are written as text, as Iceberg properties are strings) or null
/// (remove the property).
pub fn parse_properties(text: Option<String>) -> Result<Map<String, Json>, E> {
    let Some(t) = text else { return Ok(Map::new()) };
    let Ok(Json::Object(m)) = serde_json::from_str::<Json>(&t) else {
        return Err("properties must be a JSON object {\"gsq.<name>\": \"value\"}".into());
    };
    let mut out = Map::new();
    for (k, v) in m {
        if !k.starts_with(PROPERTY_PREFIX) || k.len() == PROPERTY_PREFIX.len() {
            return Err(format!(
                "property {k:?}: free table properties must start with {PROPERTY_PREFIX:?} (e.g. \"gsq.card_version\"); other keys are the engine's"
            )
            .into());
        }
        let v = match v {
            Json::String(_) | Json::Null => v,
            Json::Number(n) => Json::String(n.to_string()),
            Json::Bool(b) => Json::String(b.to_string()),
            _ => {
                return Err(format!(
                    "property {k:?}: the value must be text, a number, a boolean or null"
                )
                .into())
            }
        };
        out.insert(k, v);
    }
    Ok(out)
}

fn object(text: Option<String>, what: &str) -> Result<Option<Map<String, Json>>, E> {
    match text {
        None => Ok(None),
        Some(t) => match serde_json::from_str::<Json>(&t) {
            Ok(Json::Object(m)) => Ok(Some(m)),
            _ => Err(format!("{what} must be a JSON object").into()),
        },
    }
}

impl Extra {
    pub fn from_params(p: &Params) -> Result<Self, E> {
        Ok(Self {
            units: PerColumn::parse(p.text("units"), "units")?,
            descriptions: PerColumn::parse(p.text("column_descriptions"), "column_descriptions")?,
            title: p.text("title"),
            description: p.text("description"),
            data_period: p.text("data_period"),
            data_version: p.text("data_version"),
            source: object(p.text("source"), "source")?,
            coverage: object(p.text("coverage"), "coverage")?,
            notes: p.text("notes"),
            space_aggregation: PerColumn::parse(p.text("space_aggregation"), "space_aggregation")?,
            space_weight: PerColumn::parse(p.text("space_weight"), "space_weight")?,
            governance: GOVERNANCE_KEYS
                .iter()
                .filter_map(|k| p.text(k).map(|v| (k.to_string(), Json::String(v))))
                .collect(),
            properties: parse_properties(p.text("properties"))?,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.units.is_empty()
            && self.descriptions.is_empty()
            && self.title.is_none()
            && self.description.is_none()
            && self.data_period.is_none()
            && self.data_version.is_none()
            && self.source.is_none()
            && self.coverage.is_none()
            && self.notes.is_none()
            && self.space_aggregation.is_empty()
            && self.space_weight.is_empty()
            && self.governance.is_empty()
            && self.properties.is_empty()
    }
}

/// Merge `given` into the manifest section `name`; only keys of the contract are allowed.
fn merge_section(
    manifest: &mut Json,
    name: &str,
    given: &Option<Map<String, Json>>,
) -> Result<(), E> {
    let Some(given) = given else { return Ok(()) };
    let section = manifest
        .get_mut(name)
        .and_then(Json::as_object_mut)
        .ok_or_else(|| format!("manifest has no {name} section"))?;
    for (k, v) in given {
        if !section.contains_key(k) {
            let allowed: Vec<&String> = section.keys().collect();
            return Err(format!(
                "{name}.{k} is not a field of the cell manifest; allowed: {allowed:?}"
            )
            .into());
        }
        section.insert(k.clone(), v.clone());
    }
    Ok(())
}

/// Whether a manifest is 1.1 (stores the parent rules in its value fields).
pub fn is_v11(manifest: &Json) -> bool {
    manifest.get("manifest_version").and_then(Json::as_str) == Some("1.1")
}

/// The stored parent rule and weight of `column`: the manifest value field (1.1), else the
/// dataset_info column entry (1.0).
pub fn stored_rule(
    manifest: &Json,
    info: Option<&Json>,
    column: &str,
) -> (Option<String>, Option<String>) {
    let field = manifest
        .get("value_fields")
        .and_then(Json::as_array)
        .and_then(|a| {
            a.iter()
                .find(|f| f.get("name").and_then(Json::as_str) == Some(column))
        });
    let text = |v: Option<&Json>, k: &str| {
        v.and_then(|v| v.get(k))
            .and_then(Json::as_str)
            .map(str::to_string)
    };
    let col = info
        .and_then(|i| i.get("columns"))
        .and_then(|c| c.get(column));
    (
        text(field, "space_aggregation").or_else(|| text(col, "space_aggregation")),
        text(field, "space_weight").or_else(|| text(col, "space_weight")),
    )
}

/// Check the parent rules `e` gives against each column's semantics (spec 2.0 dataset metadata
/// section 4): the rule must be allowed for the semantics and a weight must be `area` or a COUNT
/// or TOTAL value column. A rule given without a weight keeps the stored weight, and the other
/// way round. A 1.1 manifest gets them in its value fields; 1.0 keeps them in dataset_info
/// (see `info`).
fn apply_rules(manifest: &mut Json, e: &Extra, prev_info: Option<&Json>) -> Result<(), E> {
    if e.space_aggregation.is_empty() && e.space_weight.is_empty() {
        return Ok(());
    }
    let snapshot = manifest.clone();
    let fields: Vec<Json> = snapshot
        .get("value_fields")
        .and_then(Json::as_array)
        .cloned()
        .unwrap_or_default();
    let sem_of = |n: &str| {
        fields
            .iter()
            .find(|f| f.get("name").and_then(Json::as_str) == Some(n))
            .and_then(|f| f.get("semantics"))
            .and_then(Json::as_str)
            .map(str::to_ascii_uppercase)
    };
    for k in e
        .space_aggregation
        .map
        .iter()
        .chain(&e.space_weight.map)
        .map(|(k, _)| k)
    {
        if !k.contains('*') && sem_of(k).is_none() {
            return Err(format!(
                "space_aggregation / space_weight name {k:?}, which is not a value column"
            )
            .into());
        }
    }
    let v11 = is_v11(&snapshot);
    let mut out = Vec::new();
    for f in &fields {
        let name = f.get("name").and_then(Json::as_str).unwrap_or("");
        let (rule_given, weight_given) = (e.space_aggregation.get(name), e.space_weight.get(name));
        if rule_given.is_none() && weight_given.is_none() {
            continue;
        }
        let (rule_old, weight_old) = stored_rule(&snapshot, prev_info, name);
        let rule = rule_given.map(str::to_string).or(rule_old);
        let weight = match weight_given {
            Some(w) if w.eq_ignore_ascii_case("null") || w.is_empty() => None,
            Some(w) => Some(w.to_string()),
            None if rule_given.is_some() => None, // a new rule starts without the old weight
            None => weight_old,
        };
        let semantics = f.get("semantics").and_then(Json::as_str).unwrap_or("");
        let (rule, weight) = match crate::dataset::space_rule(name, semantics, rule, weight)? {
            Some(rw) => rw,
            None => ("none".to_string(), None),
        };
        if let Some(w) = weight.as_deref().filter(|w| *w != "area") {
            match sem_of(w).as_deref() {
                Some("COUNT" | "TOTAL") => {}
                _ => return Err(format!("column {name}: space_weight {w:?} must be area or a COUNT or TOTAL value column").into()),
            }
        }
        out.push((name.to_string(), rule, weight));
    }
    if v11 {
        if let Some(fs) = manifest
            .get_mut("value_fields")
            .and_then(Json::as_array_mut)
        {
            for f in fs {
                let name = f
                    .get("name")
                    .and_then(Json::as_str)
                    .unwrap_or("")
                    .to_string();
                if let Some((_, r, w)) = out.iter().find(|(n, _, _)| *n == name) {
                    f["space_aggregation"] = json!(r);
                    f["space_weight"] = json!(w);
                }
            }
        }
    }
    Ok(())
}

/// Apply the contract fields of `e` to a cell manifest. `prev_info` is the dataset_info of the
/// dataset being changed (stored 1.0 rules).
pub fn apply(manifest: &mut Json, e: &Extra, prev_info: Option<&Json>) -> Result<(), E> {
    apply_rules(manifest, e, prev_info)?;
    if let Some(fields) = manifest
        .get_mut("value_fields")
        .and_then(Json::as_array_mut)
    {
        for f in fields {
            let name = f
                .get("name")
                .and_then(Json::as_str)
                .unwrap_or("")
                .to_string();
            if let Some(unit) = e.units.get(&name) {
                f["unit"] = json!(unit);
            }
        }
    }
    merge_section(manifest, "source", &e.source)?;
    merge_section(manifest, "coverage", &e.coverage)?;
    if let Some(n) = &e.notes {
        manifest["provenance"]["notes"] = json!(n);
    }
    Ok(())
}

/// The dataset_info document: `prev` updated with `e`, units mirrored from the manifest.
pub fn info(prev: Option<&Json>, manifest: &Json, e: &Extra) -> Json {
    let mut out = prev
        .cloned()
        .filter(Json::is_object)
        .unwrap_or_else(|| json!({}));
    for (k, v) in [
        ("title", &e.title),
        ("description", &e.description),
        ("data_period", &e.data_period),
        ("data_version", &e.data_version),
    ] {
        if let Some(v) = v {
            out[k] = json!(v);
        } else if out.get(k).is_none() {
            out[k] = Json::Null;
        }
    }
    let mut columns = out
        .get("columns")
        .and_then(Json::as_object)
        .cloned()
        .unwrap_or_default();
    for f in manifest
        .get("value_fields")
        .and_then(Json::as_array)
        .into_iter()
        .flatten()
    {
        let name = f.get("name").and_then(Json::as_str).unwrap_or("");
        let entry = columns
            .entry(name.to_string())
            .or_insert_with(|| json!({"description": null}));
        if let Some(d) = e.descriptions.get(name) {
            entry["description"] = json!(d);
        }
        entry["unit"] = f.get("unit").cloned().unwrap_or(Json::Null);
        // Manifest 1.0 has no key for the parent rule: it is kept here (checked in apply).
        if !is_v11(manifest) {
            if let Some(r) = e.space_aggregation.get(name) {
                entry["space_aggregation"] = json!(r);
                if e.space_weight.get(name).is_none() {
                    entry["space_weight"] = Json::Null;
                }
            }
            if let Some(w) = e.space_weight.get(name) {
                let none = w.eq_ignore_ascii_case("null") || w.is_empty();
                entry["space_weight"] = if none { Json::Null } else { json!(w) };
            }
        }
    }
    out["columns"] = Json::Object(columns);
    // Governance of datasets whose manifest has no place for it (1.0, time cubes).
    if !is_v11(manifest) && !e.governance.is_empty() {
        let mut g = out
            .get("governance")
            .and_then(Json::as_object)
            .cloned()
            .unwrap_or_default();
        for (k, v) in &e.governance {
            g.insert(k.clone(), v.clone());
        }
        out["governance"] = Json::Object(g);
    }
    out
}

/// `dataset_info.properties` of a folder dataset with `e.properties` applied (null removes).
pub fn info_properties(info: &mut Json, e: &Extra) {
    if e.properties.is_empty() || !info.is_object() {
        return;
    }
    let mut p = info
        .get("properties")
        .and_then(Json::as_object)
        .cloned()
        .unwrap_or_default();
    for (k, v) in &e.properties {
        if v.is_null() {
            p.remove(k);
        } else {
            p.insert(k.clone(), v.clone());
        }
    }
    info["properties"] = Json::Object(p);
}

/// Set each field's `doc` in an Iceberg schema from the dataset_info column descriptions.
pub fn schema_docs(schema: &mut Json, info: &Json) {
    let cols = info.get("columns").and_then(Json::as_object);
    for f in schema
        .get_mut("fields")
        .and_then(Json::as_array_mut)
        .into_iter()
        .flatten()
    {
        let name = f
            .get("name")
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_string();
        match cols
            .and_then(|c| c.get(&name))
            .and_then(|c| c.get("description"))
            .and_then(Json::as_str)
        {
            Some(d) => {
                f["doc"] = json!(d);
            }
            None => {
                if let Some(o) = f.as_object_mut() {
                    o.remove("doc");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        let p = PerColumn::parse(Some(r#"{"people_*": "persons", "people_*_night": "persons at night", "people_counts": "all"}"#.into()), "x").unwrap();
        assert_eq!(p.get("people_counts"), Some("all"));
        assert_eq!(p.get("people_gen_z_night"), Some("persons at night"));
        assert_eq!(p.get("people_gen_z"), Some("persons"));
        assert_eq!(p.get("hazard_eq"), None);
        let a = PerColumn::parse(Some("index 0-1".into()), "x").unwrap();
        assert_eq!(a.get("anything"), Some("index 0-1"));
        assert!(glob("a*b*c", "aXXbYYc") && !glob("a*b*c", "aXXc"));
    }
}
