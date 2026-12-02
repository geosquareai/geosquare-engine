//! Upkeep of catalog-less Iceberg cell datasets.
//!
//! `expire_snapshots(path, retain_last := 2, older_than := NULL, orphan_age_hours := 24,
//! dry_run := true)`: drop old snapshots from the table metadata and delete the files only
//! they used (data files, manifests, manifest lists, older metadata files). Dry run is the
//! default: the call reports what it would delete and deletes nothing. Pass
//! `dry_run := false` to delete. Files in the table folders that no metadata refers to (left
//! by a failed or running write) are deleted only when older than `orphan_age_hours`, so a
//! write in progress is never touched.
//!
//! Snapshot tags (Iceberg `refs` of type `tag`): `tag_cell_dataset(path, tag := ..., snapshot_id
//! := <current>)`, `untag_cell_dataset(path, tag := ...)`, and `cell_dataset_snapshots(path)`.
//! A tagged snapshot is never expired: `expire_snapshots` keeps it, and the files it uses, in
//! addition to the `retain_last` newest snapshots.

use crate::{
    avro::{self, D},
    dataset::{self, join},
    sql::{self, lit, Lease, Params, Plan, E},
    storage::Storage,
    writer,
};
use serde_json::{json, Value as Json};
use std::collections::HashSet;

/// Paths in metadata are absolute under the table `location`; the table may be read from
/// another folder (moved / copied), so map them to `root`.
fn relocate(path: &str, location: &str, root: &str) -> String {
    let loc = location.trim_end_matches('/');
    match path.strip_prefix(loc) {
        Some(rest) => format!("{}{}", root.trim_end_matches('/'), rest),
        None => path.to_string(),
    }
}

/// Manifest paths of a manifest list, and the live data files of each manifest.
fn snapshot_files(
    store: &Storage,
    list: &str,
    loc: &str,
    root: &str,
    manifests: &mut HashSet<String>,
    data: &mut HashSet<String>,
    seen: &mut HashSet<String>,
) -> Result<(), E> {
    let entries = crate::iceberg::read_manifest_list(&store.get(list)?)?;
    for m in entries {
        let path = relocate(&m.path, loc, root);
        manifests.insert(path.clone());
        if !seen.insert(path.clone()) {
            continue; // shared by several snapshots: read once
        }
        let (_, records) = avro::read_container(&store.get(&path)?)?;
        for e in records {
            // status 2 = DELETED in this snapshot: not a live file of it
            if e.get("status").and_then(D::long) == Some(2) {
                continue;
            }
            if let Some(D::Str(f)) = e.get("data_file").and_then(|d| d.get("file_path")) {
                data.insert(relocate(f, loc, root));
            }
        }
    }
    Ok(())
}

fn ts_param(p: &Params, name: &str) -> Result<Option<i64>, E> {
    let Some(text) = p.text(name) else {
        return Ok(None);
    };
    if let Ok(ms) = text.trim().parse::<i64>() {
        return Ok(Some(ms));
    }
    // A timestamp text: let DuckDB parse it.
    let lease = sql::lease()?;
    let r = sql::query_text_on(
        &lease,
        &format!("SELECT epoch_ms(CAST({} AS TIMESTAMPTZ))", lit(&text)),
    )?;
    r.into_iter()
        .next()
        .and_then(|r| r.into_iter().next().flatten())
        .and_then(|v| v.parse().ok())
        .map(Some)
        .ok_or_else(|| format!("{name} must be a timestamp or epoch milliseconds").into())
}

pub fn plan_expire(p: &Params) -> Result<Plan, E> {
    let path = p.pos_text(0, "path")?;
    let retain = p.int("retain_last").unwrap_or(2);
    if retain < 1 {
        return Err("retain_last must be at least 1".into());
    }
    let older_than = ts_param(p, "older_than")?;
    let orphan_hours = p.float("orphan_age_hours").unwrap_or(24.0);
    if orphan_hours < 0.0 {
        return Err("orphan_age_hours must not be negative".into());
    }
    let dry = p.get("dry_run").and_then(sql::Param::int).unwrap_or(1) != 0;
    let s3 = writer::s3_params_pub(p);
    Ok(Plan::Action(
        Box::new(move || expire(&path, retain as usize, older_than, orphan_hours, dry, &s3)),
        [
            "snapshots_kept",
            "snapshots_expired",
            "files_deleted",
            "bytes_deleted",
            "orphans_kept",
            "metadata",
            "dry_run",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect(),
    ))
}

fn expire(
    path: &str,
    retain: usize,
    older_than: Option<i64>,
    orphan_hours: f64,
    dry: bool,
    s3: &crate::storage::S3Params,
) -> Result<Vec<Vec<Option<String>>>, E> {
    let lease: Lease = sql::lease()?;
    let root = path.trim_end_matches('/').to_string();
    let store = Storage::for_path(&lease, &root, s3)?;
    let src = dataset::open(&lease, &root)?;
    let dataset::Layout::Iceberg { metadata } = &src.layout else {
        return Err("expire_snapshots is for Iceberg tables".into());
    };
    let hint_path = join(&root, "metadata/version-hint.text");
    let hint_tag = store.version_tag(&hint_path)?;
    let meta = dataset::metadata_json(&lease, metadata)?;
    let loc = meta
        .get("location")
        .and_then(Json::as_str)
        .unwrap_or(&root)
        .to_string();
    let current = meta.get("current-snapshot-id").and_then(Json::as_i64);
    let mut snaps: Vec<Json> = meta
        .get("snapshots")
        .and_then(Json::as_array)
        .cloned()
        .unwrap_or_default();
    snaps.sort_by_key(|s| {
        std::cmp::Reverse(s.get("timestamp-ms").and_then(Json::as_i64).unwrap_or(0))
    });
    // Snapshots a ref names (tags, branches) are kept whatever their age; they do not count
    // toward retain_last, which keeps the newest snapshots by time.
    let referenced: HashSet<Option<i64>> = meta
        .get("refs")
        .and_then(Json::as_object)
        .into_iter()
        .flatten()
        .map(|(_, r)| r.get("snapshot-id").and_then(Json::as_i64))
        .collect();
    let mut keep_ids = HashSet::new();
    for (i, s) in snaps.iter().enumerate() {
        let id = s.get("snapshot-id").and_then(Json::as_i64);
        let ts = s.get("timestamp-ms").and_then(Json::as_i64).unwrap_or(0);
        if id == current
            || i < retain
            || older_than.is_some_and(|t| ts >= t)
            || referenced.contains(&id)
        {
            keep_ids.insert(id);
        }
    }
    let (kept, expired): (Vec<Json>, Vec<Json>) = snaps
        .into_iter()
        .partition(|s| keep_ids.contains(&s.get("snapshot-id").and_then(Json::as_i64)));

    // Files every kept snapshot needs.
    let (mut lists, mut manifests, mut data, mut seen) = (
        HashSet::new(),
        HashSet::new(),
        HashSet::new(),
        HashSet::new(),
    );
    for s in &kept {
        if let Some(l) = s.get("manifest-list").and_then(Json::as_str) {
            let l = relocate(l, &loc, &root);
            lists.insert(l.clone());
            snapshot_files(
                &store,
                &l,
                &loc,
                &root,
                &mut manifests,
                &mut data,
                &mut seen,
            )?;
        }
    }
    // Files the expired snapshots used (deleted whatever their age).
    let (mut old_lists, mut old_manifests, mut old_data) =
        (HashSet::new(), HashSet::new(), HashSet::new());
    for s in &expired {
        if let Some(l) = s.get("manifest-list").and_then(Json::as_str) {
            let l = relocate(l, &loc, &root);
            if store.get(&l).is_err() {
                continue; // already gone
            }
            old_lists.insert(l.clone());
            snapshot_files(
                &store,
                &l,
                &loc,
                &root,
                &mut old_manifests,
                &mut old_data,
                &mut seen,
            )?;
        }
    }

    // The new metadata: kept snapshots only, history restarted.
    let mut next = meta.clone();
    let obj = next.as_object_mut().ok_or("metadata is not an object")?;
    let kept_ids: HashSet<i64> = kept
        .iter()
        .filter_map(|s| s.get("snapshot-id").and_then(Json::as_i64))
        .collect();
    let mut kept_sorted = kept.clone();
    kept_sorted.sort_by_key(|s| s.get("timestamp-ms").and_then(Json::as_i64).unwrap_or(0));
    obj.insert("snapshots".into(), Json::Array(kept_sorted));
    let log: Vec<Json> = obj
        .get("snapshot-log")
        .and_then(Json::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|e| {
            e.get("snapshot-id")
                .and_then(Json::as_i64)
                .is_some_and(|i| kept_ids.contains(&i))
        })
        .collect();
    obj.insert("snapshot-log".into(), Json::Array(log));
    obj.insert("metadata-log".into(), json!([]));
    if let Some(refs) = obj.get_mut("refs").and_then(Json::as_object_mut) {
        refs.retain(|_, r| {
            r.get("snapshot-id")
                .and_then(Json::as_i64)
                .is_some_and(|i| kept_ids.contains(&i))
        });
    }
    obj.insert("last-updated-ms".into(), json!(writer::now_ms()));

    let version = writer::max_metadata_version(&lease, &root)?.map_or(0, |v| v + 1);
    let stem = format!("{version:05}-{}", writer::uuid4());
    let new_meta = join(&root, &format!("metadata/{stem}.metadata.json"));

    // What is in the folders now.
    let now = writer::now_ms();
    let min_age_ms = (orphan_hours * 3_600_000.0) as i64;
    let mut files = store.list(&join(&root, "metadata"))?;
    files.extend(store.list(&join(&root, "data"))?);
    let live: HashSet<&String> = lists.iter().chain(&manifests).chain(&data).collect();
    // Safety: every file the kept snapshots need must be in the listing, else the paths in the
    // metadata and the folder do not match and nothing may be deleted.
    let listed: HashSet<&String> = files.iter().map(|(f, _, _)| f).collect();
    if let Some(missing) = live.iter().find(|f| !listed.contains(**f)) {
        return Err(format!(
            "{missing} is used by the table but not found under {root}; nothing was deleted"
        )
        .into());
    }
    let known_old: HashSet<&String> = old_lists
        .iter()
        .chain(&old_manifests)
        .chain(&old_data)
        .collect();
    let (mut delete, mut bytes, mut orphans_kept) = (Vec::new(), 0u64, 0usize);
    for (f, size, modified) in &files {
        if live.contains(f) || f.ends_with("/version-hint.text") {
            continue;
        }
        let old_metadata = f.ends_with(".metadata.json");
        if known_old.contains(f) || old_metadata || now - modified >= min_age_ms {
            delete.push(f.clone());
            bytes += size;
        } else {
            orphans_kept += 1;
        }
    }
    let expired_n = expired.len();
    if !dry && (expired_n > 0 || !delete.is_empty()) {
        if &dataset::latest_iceberg_metadata(&lease, &root)?.0 != metadata {
            return Err(format!("{root} changed during expire_snapshots; retry").into());
        }
        crate::iceberg::normalize_defaults(&mut next);
        store.put(&new_meta, serde_json::to_vec_pretty(&next)?)?;
        store.put_if(&hint_path, stem.into_bytes(), hint_tag.as_deref())?;
        // Data and manifests first, metadata files last.
        let (meta_files, rest): (Vec<String>, Vec<String>) = delete
            .iter()
            .cloned()
            .partition(|f| f.ends_with(".metadata.json"));
        store.delete_many(&rest)?;
        store.delete_many(&meta_files)?;
    }
    Ok(vec![vec![
        Some(kept.len().to_string()),
        Some(expired_n.to_string()),
        Some(delete.len().to_string()),
        Some(bytes.to_string()),
        Some(orphans_kept.to_string()),
        Some(if dry || (expired_n == 0 && delete.is_empty()) {
            metadata.clone()
        } else {
            new_meta
        }),
        Some(dry.to_string()),
    ]])
}

// ---------------------------------------------------------------------------
// Snapshot tags
// ---------------------------------------------------------------------------

/// tag_cell_dataset(path, tag := 'release-2026-11', snapshot_id := NULL): name a snapshot (the
/// current one by default) with an Iceberg tag. A tag already on the same snapshot is kept; on
/// another snapshot it is refused (untag it first).
pub fn plan_tag(p: &Params) -> Result<Plan, E> {
    let path = p.pos_text(0, "path")?;
    let tag = tag_name(p)?;
    let snapshot = p.int("snapshot_id");
    let s3 = writer::s3_params_pub(p);
    Ok(Plan::Action(
        Box::new(move || set_ref(&path, &tag, Some(snapshot), &s3)),
        ["path", "tag", "snapshot_id", "metadata"]
            .iter()
            .map(|s| s.to_string())
            .collect(),
    ))
}

/// untag_cell_dataset(path, tag := ...): remove a tag (the snapshot may then be expired).
pub fn plan_untag(p: &Params) -> Result<Plan, E> {
    let path = p.pos_text(0, "path")?;
    let tag = tag_name(p)?;
    let s3 = writer::s3_params_pub(p);
    Ok(Plan::Action(
        Box::new(move || set_ref(&path, &tag, None, &s3)),
        ["path", "tag", "snapshot_id", "metadata"]
            .iter()
            .map(|s| s.to_string())
            .collect(),
    ))
}

fn tag_name(p: &Params) -> Result<String, E> {
    let tag = p
        .text("tag")
        .map(|t| t.trim().to_string())
        .unwrap_or_default();
    if tag.is_empty() {
        return Err("pass tag := '<name>' (e.g. 'release-2026-11')".into());
    }
    if tag == "main" {
        return Err("'main' is the table's branch, not a tag".into());
    }
    Ok(tag)
}

/// Set (`snapshot` Some: the id, or None for the current snapshot) or remove (`snapshot` None)
/// the tag `tag`, as a new metadata file with the same snapshots.
fn set_ref(
    path: &str,
    tag: &str,
    snapshot: Option<Option<i64>>,
    s3: &crate::storage::S3Params,
) -> Result<Vec<Vec<Option<String>>>, E> {
    let lease: Lease = sql::lease()?;
    let root = path.trim_end_matches('/').to_string();
    let store = Storage::for_path(&lease, &root, s3)?;
    let src = dataset::open(&lease, &root)?;
    let dataset::Layout::Iceberg { metadata } = &src.layout else {
        return Err(
            "snapshot tags are for Iceberg tables (flat and partitioned folders have no snapshots)"
                .into(),
        );
    };
    let hint_path = join(&root, "metadata/version-hint.text");
    let hint_tag = store.version_tag(&hint_path)?;
    let mut meta = dataset::metadata_json(&lease, metadata)?;
    let existing = meta
        .pointer(&format!(
            "/refs/{}",
            tag.replace('~', "~0").replace('/', "~1")
        ))
        .cloned();
    let row = |id: Option<i64>, m: &str| {
        vec![vec![
            Some(root.clone()),
            Some(tag.to_string()),
            id.map(|i| i.to_string()),
            Some(m.to_string()),
        ]]
    };
    let id = match snapshot {
        Some(given) => {
            let id = match given.or_else(|| {
                meta.get("current-snapshot-id")
                    .and_then(Json::as_i64)
                    .filter(|i| *i >= 0)
            }) {
                Some(i) => i,
                None => return Err("the table has no snapshot to tag".into()),
            };
            let known = meta
                .get("snapshots")
                .and_then(Json::as_array)
                .into_iter()
                .flatten()
                .any(|s| s.get("snapshot-id").and_then(Json::as_i64) == Some(id));
            if !known {
                return Err(format!("snapshot {id} is not in the table (expired or wrong id); see cell_dataset_snapshots").into());
            }
            if let Some(r) = &existing {
                if r.get("type").and_then(Json::as_str) != Some("tag") {
                    return Err(format!("{tag:?} is a branch of the table, not a tag").into());
                }
                let at = r.get("snapshot-id").and_then(Json::as_i64);
                if at == Some(id) {
                    return Ok(row(Some(id), metadata)); // already there
                }
                return Err(format!(
                    "tag {tag:?} already names snapshot {}; tags do not move: untag_cell_dataset first",
                    at.map_or("?".into(), |a| a.to_string())
                )
                .into());
            }
            Some(id)
        }
        None => {
            match &existing {
                Some(r) if r.get("type").and_then(Json::as_str) == Some("tag") => {}
                Some(_) => {
                    return Err(format!("{tag:?} is a branch of the table, not a tag").into())
                }
                None => return Err(format!("the table has no tag {tag:?}").into()),
            }
            None
        }
    };
    let now = writer::now_ms();
    let obj = meta.as_object_mut().ok_or("metadata is not an object")?;
    let refs = obj
        .entry("refs")
        .or_insert(json!({}))
        .as_object_mut()
        .ok_or("refs is not an object")?;
    let removed = match id {
        Some(i) => {
            refs.insert(tag.to_string(), json!({"snapshot-id": i, "type": "tag"}));
            None
        }
        None => refs
            .remove(tag)
            .and_then(|r| r.get("snapshot-id").and_then(Json::as_i64)),
    };
    let prev_ts = obj.get("last-updated-ms").cloned().unwrap_or(json!(now));
    obj.insert("last-updated-ms".into(), json!(now));
    obj.entry("metadata-log")
        .or_insert(json!([]))
        .as_array_mut()
        .ok_or("metadata-log")?
        .push(json!({"metadata-file": metadata, "timestamp-ms": prev_ts}));
    if &dataset::latest_iceberg_metadata(&lease, &root)?.0 != metadata {
        return Err(format!("{root} changed meanwhile; retry").into());
    }
    let version = writer::max_metadata_version(&lease, &root)?.map_or(0, |v| v + 1);
    let stem = format!("{version:05}-{}", writer::uuid4());
    let meta_path = join(&root, &format!("metadata/{stem}.metadata.json"));
    crate::iceberg::normalize_defaults(&mut meta);
    store.put(&meta_path, serde_json::to_vec_pretty(&meta)?)?;
    store.put_if(&hint_path, stem.into_bytes(), hint_tag.as_deref())?;
    Ok(row(id.or(removed), &meta_path))
}

/// cell_dataset_snapshots(path): one row per snapshot of an Iceberg table, oldest first:
/// snapshot_id, committed_at (TIMESTAMP, UTC), operation, total_records, added_records,
/// parent_snapshot_id, is_current, tags (VARCHAR[], the tags naming it).
pub fn plan_snapshots(p: &Params) -> Result<Plan, E> {
    let path = p.pos_text(0, "path")?;
    let lease = sql::lease()?;
    let src = dataset::open(&lease, path.trim_end_matches('/'))?;
    let dataset::Layout::Iceberg { metadata } = &src.layout else {
        return Err("cell_dataset_snapshots is for Iceberg tables (flat and partitioned folders have no snapshots)".into());
    };
    let meta = dataset::metadata_json(&lease, metadata)?;
    let current = meta.get("current-snapshot-id").and_then(Json::as_i64);
    let mut tags: std::collections::HashMap<i64, Vec<String>> = Default::default();
    for (name, r) in meta
        .get("refs")
        .and_then(Json::as_object)
        .into_iter()
        .flatten()
    {
        if r.get("type").and_then(Json::as_str) == Some("tag") {
            if let Some(id) = r.get("snapshot-id").and_then(Json::as_i64) {
                tags.entry(id).or_default().push(name.clone());
            }
        }
    }
    let mut snaps: Vec<&Json> = meta
        .get("snapshots")
        .and_then(Json::as_array)
        .into_iter()
        .flatten()
        .collect();
    snaps.sort_by_key(|s| {
        (
            s.get("timestamp-ms").and_then(Json::as_i64).unwrap_or(0),
            s.get("sequence-number").and_then(Json::as_i64).unwrap_or(0),
        )
    });
    let int = |v: Option<i64>| v.map_or("NULL::BIGINT".into(), |n| format!("{n}::BIGINT"));
    let summary = |s: &Json, k: &str| {
        s.pointer(&format!("/summary/{k}"))
            .and_then(Json::as_str)
            .and_then(|v| v.parse::<i64>().ok())
    };
    let rows: Vec<String> = snaps
        .iter()
        .map(|s| {
            let id = s.get("snapshot-id").and_then(Json::as_i64);
            let mut t = id.and_then(|i| tags.get(&i)).cloned().unwrap_or_default();
            t.sort();
            format!(
                "({}, TIMESTAMP {}, {}, {}, {}, {}, {}, [{}]::VARCHAR[])",
                int(id),
                lit(&writer::timestamp_text(
                    s.get("timestamp-ms").and_then(Json::as_i64).unwrap_or(0)
                )),
                s.pointer("/summary/operation")
                    .and_then(Json::as_str)
                    .map_or("NULL::VARCHAR".into(), lit),
                int(summary(s, "total-records")),
                int(summary(s, "added-records")),
                int(s.get("parent-snapshot-id").and_then(Json::as_i64)),
                if id.is_some() && id == current {
                    "true"
                } else {
                    "false"
                },
                t.iter().map(|x| lit(x)).collect::<Vec<_>>().join(", ")
            )
        })
        .collect();
    const COLS: &str = "snapshot_id, committed_at, operation, total_records, added_records, parent_snapshot_id, is_current, tags";
    Ok(Plan::Query(if rows.is_empty() {
        "SELECT NULL::BIGINT AS snapshot_id, NULL::TIMESTAMP AS committed_at, NULL::VARCHAR AS operation, NULL::BIGINT AS total_records, \
         NULL::BIGINT AS added_records, NULL::BIGINT AS parent_snapshot_id, NULL::BOOLEAN AS is_current, NULL::VARCHAR[] AS tags LIMIT 0"
            .into()
    } else {
        format!("SELECT * FROM (VALUES {}) AS t({COLS})", rows.join(", "))
    }))
}
