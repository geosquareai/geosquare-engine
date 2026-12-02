//! Cell datasets (geosquare-v2 cell dataset contract) in three layouts:
//!
//! * `flat`        — `<root>/manifest.json` + `<root>/data/*.parquet`
//! * `partitioned` — `<root>/manifest.json` + `<root>/data/gid_prefix=<L chars>/*.parquet`
//!   (spec 2.0 section 15; `storage.partitioning` holds `gid_prefix:<L>`)
//! * `iceberg`     — an Iceberg table at `<root>` (`<root>/metadata/*.metadata.json`).
//!   The newest metadata is used automatically; the cell manifest lives in the table
//!   property `geosquare.manifest`.
//!
//! Reading runs inside DuckDB (read_parquet / iceberg_scan), so local paths, s3://,
//! http(s):// and anything else DuckDB can open work the same way. Plain HTTP cannot list
//! folders, so over http(s) the reader uses fixed names instead of globs: `manifest.json`,
//! `data/part-00000.parquet`, the partition index `gid_prefixes.json` written next to the
//! manifest, and `metadata/version-hint.text` for Iceberg.

use crate::{
    geom, polyfill,
    sql::{self, lit, Lease, Param, Params, Plan, E},
};
use geosquare_core::{codec, domain::Domain, packing, Cell};
use serde_json::Value as Json;

pub const MANIFEST_FILE: &str = "manifest.json";
/// Partition index of a gid_prefix dataset, for readers that cannot list folders.
pub const PREFIX_INDEX_FILE: &str = "gid_prefixes.json";
/// Flat time cube data file (geosquare_v2.time_store).
pub const TIME_FILE: &str = "time_values.parquet";
/// Partitioned time cube: period chunk files per gid prefix.
pub const CHUNK_INDEX_FILE: &str = "period_chunks.json";
pub const MANIFEST_KEY: &str = "geosquare.manifest";

#[derive(Debug, Clone)]
pub enum Layout {
    Flat,
    Partitioned(usize),
    Iceberg { metadata: String },
}

pub struct Source {
    pub root: String,
    pub layout: Layout,
    pub manifest: Option<Json>,
    /// Iceberg snapshot to read instead of the current one (snapshot_id / as_of).
    pub snapshot: Option<i64>,
}

pub fn join(root: &str, rest: &str) -> String {
    format!(
        "{}/{}",
        root.trim_end_matches('/'),
        rest.trim_start_matches('/')
    )
}

/// Plain HTTP(S) has no directory listing.
pub fn is_http(path: &str) -> bool {
    let p = path.to_ascii_lowercase();
    p.starts_with("http://") || p.starts_with("https://")
}

fn glob(lease: &Lease, pattern: &str) -> Result<Vec<String>, E> {
    match sql::query_text_on(
        lease,
        &format!("SELECT file FROM glob({}) ORDER BY file", lit(pattern)),
    ) {
        Ok(rows) => Ok(rows
            .into_iter()
            .filter_map(|r| r.into_iter().next().flatten())
            .collect()),
        // Object stores answer a missing exact key with 404 instead of an empty listing.
        Err(e) if is_not_found(&e.to_string()) => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

pub(crate) fn is_not_found(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    m.contains("404")
        || m.contains("not found")
        || m.contains("no such file")
        || m.contains("no files found")
}

pub(crate) fn read_text(lease: &Lease, path: &str) -> Result<String, E> {
    sql::query_text_on(
        lease,
        &format!("SELECT content FROM read_text({})", lit(path)),
    )?
    .into_iter()
    .next()
    .and_then(|r| r.into_iter().next().flatten())
    .ok_or_else(|| format!("{path}: not found").into())
}

/// Version number in an Iceberg metadata file name: `00012-<uuid>.metadata.json` or `v12.metadata.json`.
fn metadata_version(file: &str) -> Option<u64> {
    let name = file.rsplit('/').next()?;
    let stem = name.strip_suffix(".metadata.json")?;
    let digits: String = stem
        .trim_start_matches('v')
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

/// The newest metadata file of an Iceberg table at `root`.
///
/// `version-hint.text` wins when present. Otherwise the three files with the highest
/// version numbers are read and the one with the largest `last-updated-ms` is used, so a
/// stale high-numbered file cannot shadow the real head.
pub fn latest_iceberg_metadata(lease: &Lease, root: &str) -> Result<(String, Json), E> {
    if is_http(root) {
        let hint = read_text(lease, &join(root, "metadata/version-hint.text")).map_err(|_| {
            format!("{root}: over HTTP an Iceberg table needs metadata/version-hint.text")
        })?;
        let hint = hint.trim();
        for cand in [
            format!("metadata/{hint}.metadata.json"),
            format!("metadata/v{hint}.metadata.json"),
        ] {
            let f = join(root, &cand);
            if let Ok(text) = read_text(lease, &f) {
                return Ok((f, serde_json::from_str(&text)?));
            }
        }
        return Err(format!("{root}: version-hint.text points to a missing metadata file").into());
    }
    let files = glob(lease, &join(root, "metadata/*.metadata.json"))?;
    if files.is_empty() {
        return Err(format!("no Iceberg metadata under {}", join(root, "metadata")).into());
    }
    if let Ok(hint) = read_text(lease, &join(root, "metadata/version-hint.text")) {
        let hint = hint.trim();
        for cand in [
            format!("{hint}.metadata.json"),
            format!("v{hint}.metadata.json"),
        ] {
            if let Some(f) = files.iter().find(|f| f.ends_with(&format!("/{cand}"))) {
                let j: Json = serde_json::from_str(&read_text(lease, f)?)?;
                return Ok((f.clone(), j));
            }
        }
    }
    let mut ranked: Vec<&String> = files.iter().collect();
    ranked.sort_by_key(|f| std::cmp::Reverse(metadata_version(f).unwrap_or(0)));
    let mut best: Option<(i64, String, Json)> = None;
    for f in ranked.into_iter().take(3) {
        let j: Json = serde_json::from_str(&read_text(lease, f)?)?;
        let ts = j.get("last-updated-ms").and_then(Json::as_i64).unwrap_or(0);
        if best.as_ref().is_none_or(|(b, _, _)| ts > *b) {
            best = Some((ts, f.clone(), j));
        }
    }
    let (_, f, j) = best.ok_or("no readable Iceberg metadata")?;
    Ok((f, j))
}

/// Parsed Iceberg metadata file, cached by path (metadata files are never rewritten).
pub fn metadata_json(lease: &Lease, path: &str) -> Result<Json, E> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static C: OnceLock<Mutex<HashMap<String, Json>>> = OnceLock::new();
    let c = C.get_or_init(Default::default);
    if let Some(j) = c.lock().unwrap().get(path) {
        return Ok(j.clone());
    }
    let j: Json = serde_json::from_str(&read_text(lease, path)?)?;
    c.lock().unwrap().insert(path.to_string(), j.clone());
    Ok(j)
}

/// The metadata file named by `metadata/version-hint.text`, when the hint exists.
fn hinted_metadata(lease: &Lease, root: &str) -> Option<(String, Json)> {
    let hint = read_text(lease, &join(root, "metadata/version-hint.text")).ok()?;
    let hint = hint.trim();
    [
        format!("metadata/{hint}.metadata.json"),
        format!("metadata/v{hint}.metadata.json"),
    ]
    .iter()
    .find_map(|cand| {
        let f = join(root, cand);
        metadata_json(lease, &f).ok().map(|j| (f, j))
    })
}

fn partition_level(manifest: &Json) -> Option<usize> {
    manifest
        .pointer("/storage/partitioning")?
        .as_array()?
        .iter()
        .find_map(|p| p.as_str()?.strip_prefix("gid_prefix:")?.parse().ok())
}

/// Detect the layout of the dataset at `path`.
pub fn open(lease: &Lease, path: &str) -> Result<Source, E> {
    let path = path.trim_end_matches('/').to_string();
    if path.ends_with(".metadata.json") {
        let j = metadata_json(lease, &path)?;
        let root = j
            .get("location")
            .and_then(Json::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| path.rsplitn(3, '/').nth(2).unwrap_or("").to_string());
        let manifest = iceberg_manifest(&j)?;
        return Ok(Source {
            root,
            layout: Layout::Iceberg { metadata: path },
            manifest,
            snapshot: None,
        });
    }
    // An Iceberg table with a version hint: two small reads, no listing.
    if let Some((metadata, j)) = hinted_metadata(lease, &path) {
        let manifest = iceberg_manifest(&j)?;
        return Ok(Source {
            root: path,
            layout: Layout::Iceberg { metadata },
            manifest,
            snapshot: None,
        });
    }
    // Read the manifest directly: globbing an exact S3 key returns it even when it is absent.
    let manifest_text = match read_text(lease, &join(&path, MANIFEST_FILE)) {
        Ok(t) => Some(t),
        Err(e) if is_http(&path) || is_not_found(&e.to_string()) => None,
        Err(e) => return Err(e),
    };
    if let Some(text) = manifest_text {
        let manifest: Json = serde_json::from_str(&text)?;
        let layout = match partition_level(&manifest) {
            Some(l) => Layout::Partitioned(l),
            None => Layout::Flat,
        };
        return Ok(Source {
            root: path,
            layout,
            manifest: Some(manifest),
            snapshot: None,
        });
    }
    if is_http(&path) || !glob(lease, &join(&path, "metadata/*.metadata.json"))?.is_empty() {
        let (metadata, j) = latest_iceberg_metadata(lease, &path)?;
        let manifest = iceberg_manifest(&j)?;
        return Ok(Source {
            root: path,
            layout: Layout::Iceberg { metadata },
            manifest,
            snapshot: None,
        });
    }
    Err(format!("{path}: no {MANIFEST_FILE} and no Iceberg metadata found").into())
}

fn iceberg_manifest(metadata: &Json) -> Result<Option<Json>, E> {
    match metadata
        .pointer(&format!("/properties/{}", MANIFEST_KEY.replace('/', "~1")))
        .and_then(Json::as_str)
    {
        Some(s) => Ok(Some(serde_json::from_str(s)?)),
        None => Ok(None),
    }
}

/// Make sure the iceberg extension is loaded on the inner connection.
pub fn load_iceberg_ext(lease: &Lease) -> Result<(), E> {
    if sql::exec_on(lease, "LOAD iceberg").is_ok() {
        return Ok(());
    }
    sql::exec_on(lease, "INSTALL iceberg")
        .and_then(|_| sql::exec_on(lease, "LOAD iceberg"))
        .map_err(|e| {
            format!("the iceberg extension is needed to read Iceberg datasets: {e}").into()
        })
}

/// Partition files of a gid_prefix dataset (listing, or the index over HTTP). A time cube
/// has one file per (prefix, period chunk): with `period`, chunks outside the range are left
/// out.
fn partition_files(
    lease: &Lease,
    src: &Source,
    period: Option<&crate::timequery::PeriodRange>,
) -> Result<Vec<String>, E> {
    let keep = |f: &String| match (
        period,
        f.rsplit('/').next().and_then(|n| n.strip_prefix("period=")),
    ) {
        (Some(r), Some(n)) => r.overlaps_chunk(n.strip_suffix(".parquet").unwrap_or(n)),
        _ => true,
    };
    if !is_http(&src.root) {
        return Ok(glob(lease, &join(&src.root, "data/*/*.parquet"))?
            .into_iter()
            .filter(keep)
            .collect());
    }
    let timed = crate::timequery::grain_of(src.manifest.as_ref())?.is_some();
    let chunks: Option<Json> = if timed {
        read_text(lease, &join(&src.root, CHUNK_INDEX_FILE))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
    } else {
        None
    };
    if let Some(Json::Object(map)) = chunks {
        return Ok(map
            .iter()
            .flat_map(|(prefix, list)| {
                list.as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Json::as_str)
                    .map(move |c| {
                        join(
                            &src.root,
                            &format!("data/gid_prefix={prefix}/period={c}.parquet"),
                        )
                    })
            })
            .filter(keep)
            .collect());
    }
    let index: Json = serde_json::from_str(
        &read_text(lease, &join(&src.root, PREFIX_INDEX_FILE)).map_err(|_| {
            format!(
                "{}: over HTTP a partitioned dataset needs {PREFIX_INDEX_FILE}",
                src.root
            )
        })?,
    )?;
    Ok(index
        .get("gid_prefixes")
        .and_then(Json::as_array)
        .ok_or("gid_prefixes.json has no gid_prefixes array")?
        .iter()
        .filter_map(Json::as_str)
        .map(|p| {
            join(
                &src.root,
                &format!("data/gid_prefix={p}/part-00000.parquet"),
            )
        })
        .collect())
}

/// FROM-clause for the whole dataset (or for selected partition files).
fn from_clause(lease: &Lease, src: &Source, files: Option<&[String]>) -> Result<String, E> {
    if let (Layout::Partitioned(_), None, true) = (&src.layout, files, is_http(&src.root)) {
        let all = partition_files(lease, src, None)?;
        return from_clause(lease, src, Some(&all));
    }
    Ok(match &src.layout {
        Layout::Flat if is_http(&src.root) => format!(
            "read_parquet({}, hive_partitioning = false)",
            lit(&join(
                &src.root,
                if crate::timequery::grain_of(src.manifest.as_ref())?.is_some() {
                    "data/time_values.parquet"
                } else {
                    "data/part-00000.parquet"
                }
            ))
        ),
        Layout::Flat => format!(
            "read_parquet({}, hive_partitioning = false)",
            lit(&join(&src.root, "data/*.parquet"))
        ),
        Layout::Partitioned(_) => match files {
            Some(list) => format!(
                "read_parquet([{}], hive_partitioning = false)",
                list.iter().map(|f| lit(f)).collect::<Vec<_>>().join(", ")
            ),
            None => format!(
                "read_parquet({}, hive_partitioning = false)",
                lit(&join(&src.root, "data/*/*.parquet"))
            ),
        },
        Layout::Iceberg { metadata } => {
            load_iceberg_ext(lease)?;
            // Scan the table folder at the chosen metadata version with allow_moved_paths,
            // so a table copied away from where it was written (local -> S3/CDN) still
            // resolves its manifests and data files under the new folder.
            match metadata.rsplit_once("/metadata/") {
                Some((dir, file)) => format!(
                    "iceberg_scan({}, version = {}, allow_moved_paths = true{})",
                    lit(dir),
                    lit(file.strip_suffix(".metadata.json").unwrap_or(file)),
                    src.snapshot
                        .map_or(String::new(), |id| format!(", snapshot_from_id = {id}"))
                ),
                None => format!(
                    "iceberg_scan({}{})",
                    lit(metadata),
                    src.snapshot
                        .map_or(String::new(), |id| format!(", snapshot_from_id = {id}"))
                ),
            }
        }
    })
}

/// Identity of the dataset: domain and level from the manifest, else from parameters.
fn identity(src: &Source, p: &Params) -> Result<(&'static Domain, u8), E> {
    let code = p
        .text("domain_code")
        .or_else(|| {
            src.manifest
                .as_ref()?
                .get("domain_code")?
                .as_str()
                .map(str::to_string)
        })
        .ok_or("domain_code is unknown: the dataset has no manifest, pass domain_code := ...")?;
    let level = p
        .int("level")
        .or_else(|| src.manifest.as_ref()?.get("level")?.as_i64())
        .ok_or("level is unknown: the dataset has no manifest, pass level := ...")?;
    let current = crate::grid::domain_by_code(&code)?;
    // The dataset's own profile picks the datum step: 2.2.0 or the legacy 2.1.0 of geosquare-v2 1.0.0.
    let profile = src
        .manifest
        .as_ref()
        .and_then(|m| m.get("profile_version"))
        .and_then(Json::as_str);
    let d = match profile {
        None => current,
        Some(pv) => geosquare_core::domain::by_code_for_profile(&code, pv).ok_or_else(|| {
            format!(
                "dataset profile_version {pv:?} is not supported; this engine reads {:?} and {:?}",
                geosquare_core::domain::PROFILE_VERSION,
                geosquare_core::domain::LEGACY_PROFILE_VERSION
            )
        })?,
    };
    if let Some(m) = &src.manifest {
        if let Some(id) = m.get("domain_id").and_then(Json::as_i64) {
            if id != d.id as i64 {
                return Err(
                    format!("manifest domain_id {id} does not match domain {}", d.code).into(),
                );
            }
        }
    }
    Ok((d, crate::grid::level_u8(level as i32)?))
}

fn columns(lease: &Lease, from: &str) -> Result<Vec<String>, E> {
    Ok(sql::query_text_on(
        lease,
        &format!("SELECT column_name FROM (DESCRIBE SELECT * FROM {from})"),
    )?
    .into_iter()
    .filter_map(|r| r.into_iter().next().flatten())
    .collect())
}

/// read_cell_dataset(path, domain_code := NULL, level := NULL)
/// `with_geometry := 'wkt' | 'geojson'` (and `geometry_crs`, default EPSG:4326): add each
/// cell's outline as a `cell_geometry` column.
fn add_geometry(plan: Plan, p: &Params, domain_code: Option<&str>) -> Result<Plan, E> {
    let Some(format) = p.text("with_geometry") else {
        return Ok(plan);
    };
    let format = format.to_ascii_lowercase();
    if !matches!(format.as_str(), "wkt" | "geojson" | "wkb") {
        return Err(format!(
            "with_geometry must be 'wkt', 'geojson' or 'wkb'; received {format:?}"
        )
        .into());
    }
    let crs = p.text("geometry_crs").unwrap_or_else(|| "EPSG:4326".into());
    let code = domain_code.ok_or("with_geometry needs the domain: pass domain_code := '<code>' (the dataset has no cell manifest)")?;
    let allow_candidate = p.int("allow_candidate_crs").unwrap_or(0) != 0;
    let expr = if format == "wkb" {
        if allow_candidate {
            return Err("allow_candidate_crs is not supported with with_geometry := 'wkb'; use 'wkt' or 'geojson'".into());
        }
        format!("cell_to_wkb({}, gid, {})", lit(code), lit(&crs))
    } else if allow_candidate {
        format!(
            "cell_to_geometry({}, gid, {}, {}, true)",
            lit(code),
            lit(&crs),
            lit(&format)
        )
    } else {
        format!(
            "cell_to_geometry({}, gid, {}, {})",
            lit(code),
            lit(&crs),
            lit(&format)
        )
    };
    let null_type = if format == "wkb" { "BLOB" } else { "VARCHAR" };
    Ok(match plan {
        Plan::Query(sql) => Plan::Query(format!(
            "SELECT *, {expr} AS cell_geometry FROM ({sql}) AS gs_g"
        )),
        Plan::Typed(sql, probe) => Plan::Typed(
            format!("SELECT *, {expr} AS cell_geometry FROM ({sql}) AS gs_g"),
            format!("SELECT *, NULL::{null_type} AS cell_geometry FROM ({probe}) AS gs_p"),
        ),
        other => other,
    })
}

/// Metadata as if snapshot `id` were the current one (its schema too).
fn meta_at_snapshot(meta: &Json, id: i64) -> Json {
    let mut m = meta.clone();
    let schema = m
        .get("snapshots")
        .and_then(Json::as_array)
        .and_then(|a| {
            a.iter()
                .find(|s| s.get("snapshot-id").and_then(Json::as_i64) == Some(id))
        })
        .and_then(|s| s.get("schema-id").cloned());
    m["current-snapshot-id"] = Json::from(id);
    if let Some(sid) = schema {
        m["current-schema-id"] = sid;
    }
    m
}

/// `snapshot_id := id`, `as_of := timestamp | epoch ms` or `snapshot_tag := 'name'`: read an
/// older Iceberg snapshot (the newest one at or before `as_of`; the snapshot a tag names).
/// Expired snapshots cannot be read; tagged ones are never expired.
pub fn select_snapshot(lease: &Lease, src: &mut Source, p: &Params) -> Result<(), E> {
    let tag = p.text("snapshot_tag");
    let id = p.int("snapshot_id");
    let as_of = p.text("as_of");
    if id.is_none() && as_of.is_none() && tag.is_none() {
        return Ok(());
    }
    if [id.is_some(), as_of.is_some(), tag.is_some()]
        .iter()
        .filter(|x| **x)
        .count()
        > 1
    {
        return Err("pass one of snapshot_id, as_of and snapshot_tag".into());
    }
    let Layout::Iceberg { metadata } = &src.layout else {
        return Err(
            "snapshot_id / as_of / snapshot_tag read older versions of Iceberg tables only".into(),
        );
    };
    let meta = metadata_json(lease, metadata)?;
    let id = match &tag {
        Some(t) => Some(
            meta.pointer(&format!(
                "/refs/{}",
                t.replace('~', "~0").replace('/', "~1")
            ))
            .and_then(|r| r.get("snapshot-id"))
            .and_then(Json::as_i64)
            .ok_or_else(|| format!("the table has no tag {t:?} (see cell_dataset_snapshots)"))?,
        ),
        None => id,
    };
    let snaps: Vec<(i64, i64)> = meta
        .get("snapshots")
        .and_then(Json::as_array)
        .into_iter()
        .flatten()
        .filter_map(|s| {
            Some((
                s.get("snapshot-id")?.as_i64()?,
                s.get("timestamp-ms").and_then(Json::as_i64).unwrap_or(0),
            ))
        })
        .collect();
    let chosen = match (id, as_of) {
        (Some(id), _) => snaps
            .iter()
            .find(|(s, _)| *s == id)
            .map(|(s, _)| *s)
            .ok_or_else(|| format!("snapshot {id} is not in the table (expired or wrong id)"))?,
        (None, Some(text)) => {
            let ts = match text.trim().parse::<i64>() {
                Ok(ms) => ms,
                Err(_) => sql::query_text_on(
                    lease,
                    &format!("SELECT epoch_ms(CAST({} AS TIMESTAMPTZ))", lit(&text)),
                )?
                .into_iter()
                .next()
                .and_then(|r| r.into_iter().next().flatten())
                .and_then(|v| v.parse().ok())
                .ok_or("as_of must be a timestamp or epoch milliseconds")?,
            };
            snaps
                .iter()
                .filter(|(_, t)| *t <= ts)
                .max_by_key(|(_, t)| *t)
                .map(|(s, _)| *s)
                .ok_or_else(|| format!("the table has no snapshot at or before {text}"))?
        }
        _ => unreachable!(),
    };
    src.snapshot = Some(chosen);
    Ok(())
}

/// A whole Iceberg table read with read_parquet over its live files (from the cached
/// manifests) instead of iceberg_scan, which is very slow on S3. None when the table needs
/// iceberg_scan (delete files, nothing to prune on, not Iceberg).
fn iceberg_read_plan(
    lease: &Lease,
    src: &Source,
    period: Option<&crate::timequery::PeriodRange>,
) -> Result<Option<(Plan, Vec<String>)>, E> {
    let Layout::Iceberg { metadata } = &src.layout else {
        return Ok(None);
    };
    let (key, meta) = match src.snapshot {
        Some(id) => (
            format!("{metadata}#{id}"),
            meta_at_snapshot(&metadata_json(lease, metadata)?, id),
        ),
        None => (metadata.clone(), metadata_json(lease, metadata)?),
    };
    let Some(t) = crate::icefast::load(lease, &src.root, &key, &meta)? else {
        return Ok(None);
    };
    let Some(files) = t.all_files(lease, period)? else {
        return Ok(None);
    };
    let names: Vec<String> = t.columns.iter().map(|(n, _)| n.clone()).collect();
    let probe = format!("SELECT {}", t.empty_select());
    if files.is_empty() {
        return Ok(Some((Plan::Query(format!("{probe} LIMIT 0")), names)));
    }
    let cols: Vec<String> = t
        .columns
        .iter()
        .map(|(n, ty)| format!("CAST({0} AS {ty}) AS {0}", sql::ident(n)))
        .collect();
    Ok(Some((
        Plan::Typed(
            format!("SELECT {} FROM {}", cols.join(", "), t.scan(&files)),
            probe,
        ),
        names,
    )))
}

pub fn plan_read(p: &Params) -> Result<Plan, E> {
    let path = p.pos_text(0, "path")?;
    let lease = sql::lease()?;
    let mut src = open(&lease, &path)?;
    if crate::compact_store::is_compact(src.manifest.as_ref()) {
        // A compact set: its rows, or its cells at `level := L`.
        return crate::compact_store::read_plan(&src.root, p.int("level"));
    }
    select_snapshot(&lease, &mut src, p)?;
    let id = if src.manifest.is_some() || p.text("domain_code").is_some() {
        Some(identity(&src, p)?) // also validates the manifest against the engine
    } else {
        None
    };
    let time = crate::timequery::parse(p, src.manifest.as_ref(), false)?;
    let range = time.as_ref().and_then(|t| t.range.as_ref());
    let mut present = None;
    let plan = match iceberg_read_plan(&lease, &src, range)? {
        Some((plan, cols)) => {
            present = Some(cols);
            plan
        }
        None => {
            let from = match (&src.layout, range) {
                (Layout::Partitioned(_), Some(r)) => {
                    let files = partition_files(&lease, &src, Some(r))?;
                    if files.is_empty() {
                        // No chunk in the range: the columns of the dataset, no rows.
                        format!(
                            "(SELECT * FROM {} LIMIT 0)",
                            from_clause(&lease, &src, None)?
                        )
                    } else {
                        from_clause(&lease, &src, Some(&files))?
                    }
                }
                _ => from_clause(&lease, &src, None)?,
            };
            Plan::Query(format!("SELECT * FROM {from}"))
        }
    };
    let plan = match id {
        Some((d, _)) => boundary_filter(plan, p, d)?,
        None if p.text("boundary").is_some() => {
            return Err("boundary needs the domain: the dataset has no cell manifest".into())
        }
        None => plan,
    };
    let plan = match &time {
        Some(t) => crate::timequery::rollup(
            crate::timequery::filter(plan, t),
            t,
            src.manifest.as_ref(),
            present.as_deref(),
        )?,
        None => plan,
    };
    let plan = match id {
        Some((d, level)) => add_rollup(
            plan,
            p,
            &QueryCtx {
                code: d.code,
                level,
                manifest: src.manifest.clone(),
                weight: None,
                extra: None,
                present,
                time,
                info: if p.int("rollup_level").is_some() {
                    dataset_info(&lease, &src).ok()
                } else {
                    None
                },
            },
        )?,
        None if p.int("rollup_level").is_some() => {
            return Err(
                "rollup_level needs the domain and level: the dataset has no cell manifest".into(),
            )
        }
        None => plan,
    };
    add_geometry(plan, p, id.map(|(d, _)| d.code))
}

/// What a query plan knows about its dataset, for the roll-up and the geometry.
pub struct QueryCtx {
    pub code: &'static str,
    pub level: u8,
    pub manifest: Option<Json>,
    /// Column with the share of each cell inside the query area (`coverage_ratio` or
    /// `length_ratio`); None when every cell counts fully (read_cell_dataset) or for points.
    pub weight: Option<&'static str>,
    /// The column the query adds per cell (`coverage_ratio`, `length_ratio`, `point_count`).
    pub extra: Option<&'static str>,
    /// Columns the plan returns, when known (an older snapshot may lack newer columns).
    pub present: Option<Vec<String>>,
    /// Time cube read (period range, roll-up in time); None for cell_values datasets.
    pub time: Option<crate::timequery::TimeQuery>,
    /// dataset_info (stored 1.0 parent rules), read when the query rolls up.
    pub info: Option<Json>,
}

impl QueryCtx {
    /// Whether the rows have a `period` column (a time cube not rolled up over all periods).
    pub fn has_period(&self) -> bool {
        self.time.as_ref().is_some_and(|t| t.has_period())
    }

    /// Whether the rows have column `c` of the period bounds or the knowledge time: from the
    /// columns read when known, else from the manifest (`period_bounds`, `vintages_kept`).
    pub fn present_or_flag(&self, c: &str) -> bool {
        match &self.present {
            Some(p) => p.iter().any(|x| x == c),
            None => self.time.as_ref().is_some_and(|t| {
                (t.bounds && crate::timequery::BOUND_COLUMNS.contains(&c))
                    || (t.vintage.is_some() && crate::timequery::VINTAGE_COLUMNS.contains(&c))
            }),
        }
    }
}

/// SQL aggregate of value column `c` by rule, each cell weighted by `w`.
pub fn rollup_expr(name: &str, rule: &str, w: &str) -> Result<String, E> {
    let c = format!("r.{}", sql::ident(name));
    Ok(match rule.to_ascii_lowercase().as_str() {
        "sum" | "count" => format!("CAST(sum({c} * {w}) AS DOUBLE)"),
        "mean" | "avg" | "average" | "weighted_mean" => format!(
            "CAST(sum({c} * {w}) / nullif(sum(CASE WHEN {c} IS NOT NULL THEN {w} END), 0) AS DOUBLE)"
        ),
        "min" => format!("min({c})"),
        "max" => format!("max({c})"),
        // The plain median of the child values, with no weight. It needs at least 3 child
        // values with data; with fewer the parent value is NULL.
        "median" => format!("CASE WHEN count({c}) >= 3 THEN median({c}) END"),
        other => {
            return Err(format!(
                "column {name} has aggregation_rule {other:?}, which rollup_level cannot apply; \
                 pass rollup_rule := '{{\"{name}\": \"sum\" | \"mean\" | \"min\" | \"max\" | \"median\"}}'"
            )
            .into())
        }
    })
}

/// The parent rules spec 2.0 (dataset metadata, section 4) allows for each semantics.
fn allowed_space_rules(semantics: &str) -> Option<&'static [&'static str]> {
    Some(match semantics.to_ascii_uppercase().as_str() {
        "COUNT" | "TOTAL" => &["sum", "none"],
        "DENSITY" => &["weighted_mean", "none"],
        "MEASUREMENT" => &["weighted_mean", "median", "max", "min", "none"],
        "RATE" => &["weighted_mean", "none"],
        "CATEGORICAL" => &["majority_weighted", "none"],
        "ORDINAL" => &["max", "min", "none"],
        "RANGE" => &["none"],
        _ => return None,
    })
}

/// The parent rule and weight of one value column. `rule` and `weight` are the explicit
/// parameter if given, else the manifest value (spec 1.1 `space_aggregation`, `space_weight`).
///
/// With neither, COUNT and TOTAL sum, and DENSITY is a mean weighted by `area`. Other
/// semantics have no default and must name a rule. `none` returns `None`: the column is not
/// rolled up. Every other rule must be allowed for the semantics, and must have a weight
/// exactly when the table says so.
pub fn space_rule(
    column: &str,
    semantics: &str,
    rule: Option<String>,
    weight: Option<String>,
) -> Result<Option<(String, Option<String>)>, E> {
    let sem = semantics.to_ascii_uppercase();
    let Some(allowed) = allowed_space_rules(&sem) else {
        return Err(format!("column {column}: unknown semantics {semantics:?}").into());
    };
    let rule = match (rule, sem.as_str()) {
        (Some(r), _) => r,
        (None, "COUNT" | "TOTAL") => "sum".into(),
        (None, "DENSITY") => "weighted_mean".into(),
        (None, _) => {
            return Err(format!(
                "column {column} ({sem}) has no space_aggregation: name one of {}",
                allowed.join(", ")
            )
            .into())
        }
    };
    if rule == "none" {
        return Ok(None);
    }
    if !allowed.contains(&rule.as_str()) {
        return Err(format!(
            "column {column}: {rule:?} is not allowed for {sem} (allowed: {})",
            allowed.join(", ")
        )
        .into());
    }
    let weight = match (weight, sem.as_str(), rule.as_str()) {
        (None, "DENSITY", "weighted_mean") => Some("area".to_string()),
        (w, _, _) => w,
    };
    match rule.as_str() {
        "weighted_mean" if weight.is_none() => Err(format!(
            "column {column}: weighted_mean needs a space_weight: a COUNT or TOTAL column, or area"
        )
        .into()),
        "sum" | "min" | "max" | "median" if weight.is_some() => {
            Err(format!("column {column}: {rule} takes no space_weight").into())
        }
        _ => Ok(Some((rule, weight))),
    }
}

/// The rollup expression of one column for a resolved parent rule and weight. `area_weight` is
/// the cell's share inside the query area (`1.0` when there is none). A weight that names a
/// field multiplies it in. `area` needs no field: cells at one level have the same area.
pub fn space_expr(
    column: &str,
    rule: &str,
    weight: Option<&str>,
    area_weight: &str,
) -> Result<String, E> {
    let w = match weight {
        None | Some("area") => area_weight.to_string(),
        Some(field) => format!("(r.{} * {area_weight})", sql::ident(field)),
    };
    if rule == "majority_weighted" {
        // Scores per class are summed in majority_finish: here the (class, weight) pairs.
        let c = format!("r.{}", sql::ident(column));
        return Ok(format!(
            "list(struct_pack(c := {c}, w := CAST({w} AS DOUBLE))) FILTER (WHERE {c} IS NOT NULL)"
        ));
    }
    let engine_rule = if rule == "weighted_mean" {
        "mean"
    } else {
        rule
    };
    rollup_expr(column, engine_rule, &w).map_err(|e| format!("column {column}: {e}").into())
}

/// `rollup_level := R`: one row per level-R ancestor cell instead of one per dataset cell.
/// Each value column is aggregated by its `aggregation_rule` from the cell manifest (sum:
/// weighted sum, mean: weighted mean, min, max, median; without a rule COUNT columns are summed and
/// the others averaged), weighted by the share of each cell inside the query area.
/// `rollup_rule` overrides the rule: one word for every column or `{column or pattern: rule}`.
/// Adds `cell_count` (dataset cells in the group) and, for areas, the ancestor's
/// `coverage_ratio` (its share inside the area).
fn add_rollup(plan: Plan, p: &Params, ctx: &QueryCtx) -> Result<Plan, E> {
    let Some(r) = p.int("rollup_level") else {
        if p.text("rollup_rule").is_some() {
            return Err("rollup_rule needs rollup_level".into());
        }
        if p.text("space_weight").is_some() {
            return Err("space_weight needs rollup_level".into());
        }
        return Ok(plan);
    };
    if r < 0 || r > ctx.level as i64 {
        return Err(format!(
            "rollup_level must be between 0 and the dataset level {}; received {r}",
            ctx.level
        )
        .into());
    }
    if ctx.weight.is_none() && p.text("geometry").is_some() && p.get("bbox").is_none() {
        if let Some(g) = p.text("geometry") {
            if matches!(geom::parse_geometry(&g)?, geom::Geometry::Points(_)) {
                return Err(
                    "rollup_level works with a polygon, a line or bbox, not with points".into(),
                );
            }
        }
    }
    if ctx
        .time
        .as_ref()
        .is_some_and(|t| t.vintage == Some(crate::timequery::Vintage::All))
    {
        return Err("rollup_level needs one vintage per cell and period: use vintage := 'latest' (default) or vintage_as_of, not vintage := 'all'".into());
    }
    let fields = ctx
        .manifest
        .as_ref()
        .and_then(|m| m.get("value_fields"))
        .and_then(Json::as_array)
        .filter(|f| !f.is_empty())
        .ok_or("rollup_level needs the value columns of the cell manifest (value_fields)")?;
    let over_rule = crate::metadata::PerColumn::parse(p.text("rollup_rule"), "rollup_rule")?;
    let over_weight = crate::metadata::PerColumn::parse(p.text("space_weight"), "space_weight")?;
    let w = ctx
        .weight
        .map(|w| format!("r.{w}"))
        .unwrap_or_else(|| "1.0".into());
    let mut aggs = Vec::new();
    let mut majority: Vec<String> = Vec::new();
    for f in fields {
        let name = f.get("name").and_then(Json::as_str).unwrap_or("");
        if name.is_empty()
            || ctx
                .present
                .as_ref()
                .is_some_and(|p| !p.iter().any(|c| c == name))
        {
            continue;
        }
        // Parameters win over the manifest (spec 1.1 space_aggregation / space_weight).
        let semantics = f.get("semantics").and_then(Json::as_str).unwrap_or("");
        // Stored rule: the manifest value field (1.1), else dataset_info (1.0).
        let (stored_rule, stored_weight) = match &ctx.manifest {
            Some(m) => crate::metadata::stored_rule(m, ctx.info.as_ref(), name),
            None => (None, None),
        };
        let rule = over_rule.get(name).map(str::to_string).or(stored_rule);
        let weight = over_weight.get(name).map(str::to_string).or(stored_weight);
        let Some((rule, weight)) = space_rule(name, semantics, rule, weight)? else {
            continue; // `none`: the column is not rolled up
        };
        if rule == "majority_weighted" {
            majority.push(name.to_string());
        }
        aggs.push(format!(
            "{} AS {}",
            space_expr(name, &rule, weight.as_deref(), &w)?,
            sql::ident(name)
        ));
    }
    let r = r as u8;
    let side = |l: u8| codec::side_cell_count(l).map(|n| n as f64);
    let children = (side(ctx.level)? / side(r)?).powi(2);
    let coverage = match ctx.weight {
        Some(w) => format!(", CAST(sum(r.{w}) / {children:?} AS DOUBLE) AS {w}"),
        None => String::new(),
    };
    // A time cube rolls up per period: one row per (ancestor, period).
    let (period, group, order) = if ctx.has_period() {
        ("r.period AS period, ", "1, 3", "2, 3")
    } else {
        ("", "1", "2")
    };
    // Period bounds (one period per group, or the span after time_rollup 'all') and the
    // knowledge time of the cells (newest vintage and write, any revision).
    let mut period = period.to_string();
    if ctx.present_or_flag("period_start") && ctx.present_or_flag("period_end") {
        period.push_str("min(r.period_start) AS period_start, max(r.period_end) AS period_end, ");
    }
    if crate::timequery::VINTAGE_COLUMNS
        .iter()
        .all(|c| ctx.present_or_flag(c))
    {
        aggs.push("max(r.vintage_date) AS vintage_date".into());
        aggs.push("max(r.ingested_at) AS ingested_at".into());
        aggs.push("bool_or(r.is_revision) AS is_revision".into());
    }
    let wrap = |inner: &str| {
        majority_finish(
            &format!(
                "SELECT left(r.gid, {r}) AS gid, pack({}, left(r.gid, {r})) AS packed_id, {period}{}, \
                 count(*) AS cell_count{coverage} FROM ({inner}) AS r GROUP BY {group} ORDER BY {order}",
                lit(ctx.code),
                aggs.join(", ")
            ),
            &majority,
            order,
        )
    };
    Ok(match plan {
        Plan::Query(q) => Plan::Query(wrap(&q)),
        Plan::Typed(q, probe) => Plan::Typed(wrap(&q), wrap(&probe)),
        other => other,
    })
}

/// `boundary`, `boundary_predicate` (default CENTROID_COVERED for cells), `boundary_min_coverage`
/// and `boundary_sha256` as extra arguments of geometry_to_cells (", spec, predicate, t"), or
/// "" without a boundary. The boundary is loaded and checked here, at bind time.
pub fn boundary_args(p: &Params, d: &'static geosquare_core::domain::Domain) -> Result<String, E> {
    let Some(spec) = p.text("boundary") else {
        for k in [
            "boundary_predicate",
            "boundary_min_coverage",
            "boundary_sha256",
        ] {
            if p.get(k).is_some() {
                return Err(
                    format!("{k} needs boundary := '<GeoJSON or WKT, or a file path>'").into(),
                );
            }
        }
        return Ok(String::new());
    };
    let pred = p
        .text("boundary_predicate")
        .unwrap_or_else(|| "CENTROID_COVERED".into());
    let t = p.float("boundary_min_coverage");
    crate::boundary::Rule::parse(&pred, t).map_err(|e| e.to_string())?;
    crate::boundary::load(
        d,
        &spec,
        p.text("boundary_sha256").as_deref(),
        crate::boundary::read_file,
    )
    .map_err(|e| e.to_string())?;
    Ok(format!(
        ", {}, {}{}",
        lit(&spec),
        lit(&pred),
        t.map_or(String::new(), |t| format!(", {t:?}"))
    ))
}

/// Keep the cells the boundary rule accepts (`boundary := ...`, see boundary_args).
fn boundary_filter(
    plan: Plan,
    p: &Params,
    d: &'static geosquare_core::domain::Domain,
) -> Result<Plan, E> {
    let args = boundary_args(p, d)?;
    if args.is_empty() {
        return Ok(plan);
    }
    if p.text("boundary_predicate")
        .is_some_and(|x| x.eq_ignore_ascii_case("COVERS_POINT"))
    {
        return Err("COVERS_POINT is for points; filter cells with CENTROID_COVERED, INTERSECTS or MIN_COVERAGE".into());
    }
    let cond = format!("boundary_cell_matches({}, gid{args})", lit(d.code));
    let wrap = |q: &str| format!("SELECT * FROM ({q}) WHERE {cond}");
    Ok(match plan {
        Plan::Query(q) => Plan::Query(wrap(&q)),
        Plan::Typed(q, probe) => Plan::Typed(wrap(&q), probe),
        other => other,
    })
}

/// `majority_weighted` columns: replace each column's (class, weight) list from space_expr
/// with the class of the largest summed weight; a tie goes to the greatest class as text
/// (the rule of geosquare_v2.aggregation.aggregate_categorical). No class: NULL.
pub fn majority_finish(sql: &str, columns: &[String], order: &str) -> String {
    if columns.is_empty() {
        return sql.to_string();
    }
    let picks: Vec<String> = columns
        .iter()
        .map(|c| {
            let c = sql::ident(c);
            format!(
                "(SELECT u.c FROM (SELECT unnest(g.{c}, recursive := true)) AS u GROUP BY u.c \
                 ORDER BY sum(u.w) DESC, CAST(u.c AS VARCHAR) DESC LIMIT 1) AS {c}"
            )
        })
        .collect();
    format!(
        "SELECT * REPLACE ({}) FROM ({sql}) AS g ORDER BY {order}",
        picks.join(", ")
    )
}

/// Value columns of a dataset (from its cell manifest).
fn value_columns(ctx: &QueryCtx) -> Vec<String> {
    ctx.manifest
        .as_ref()
        .and_then(|m| m.get("value_fields"))
        .and_then(Json::as_array)
        .into_iter()
        .flatten()
        .filter_map(|f| f.get("name").and_then(Json::as_str).map(str::to_string))
        .filter(|n| ctx.present.as_ref().is_none_or(|p| p.contains(n)))
        .collect()
}

/// Upper-case semantics of a value column, from the cell manifest.
fn semantics_of(manifest: Option<&Json>, name: &str) -> Option<String> {
    manifest?
        .get("value_fields")?
        .as_array()?
        .iter()
        .find(|f| f.get("name").and_then(Json::as_str) == Some(name))?
        .get("semantics")?
        .as_str()
        .map(str::to_ascii_uppercase)
}

/// COUNT and TOTAL: values that add up over cells (split when a cell is shared).
fn is_additive(semantics: Option<&str>) -> bool {
    matches!(semantics, Some("COUNT" | "TOTAL"))
}

/// Short name of a dataset path for prefixing clashing columns: the last folder, without
/// `data_name=`.
fn dataset_alias(path: &str) -> String {
    let last = path
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(path);
    last.strip_prefix("data_name=").unwrap_or(last).to_string()
}

/// Run `f` on every item, in parallel threads on this thread's pool (each `f` leases its own
/// connection); results in input order. Used to open and plan several datasets at once: each
/// costs a few sequential metadata round trips.
fn par_plan<T: Send, R: Send>(
    items: Vec<T>,
    f: impl Fn(T) -> Result<R, E> + Sync,
) -> Result<Vec<R>, E> {
    #[cfg(target_family = "wasm")]
    {
        return items.into_iter().map(f).collect();
    }
    #[cfg(not(target_family = "wasm"))]
    {
        if items.len() <= 1 {
            return items.into_iter().map(f).collect();
        }
        let pool =
            sql::current_pool().ok_or("geosquare_v2: no internal connections for this database")?;
        let results: Vec<Result<R, String>> = std::thread::scope(|s| {
            let handles: Vec<_> = items
                .into_iter()
                .map(|item| {
                    let (f, pool) = (&f, pool.clone());
                    s.spawn(move || sql::with_pool(&pool, || f(item).map_err(|e| e.to_string())))
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| Err("planning thread panicked".into()))
                })
                .collect()
        });
        results.into_iter().map(|r| r.map_err(E::from)).collect()
    }
}

/// query_cell_datasets([path, ...], <the parameters of query_cell_dataset>, fill_nulls := true)
///
/// Several datasets over one area (or one cell list) in one call: one row per cell (or per
/// `rollup_level` cell) with the value columns of every dataset. A column name used by more than
/// one dataset is prefixed with the dataset's folder name (`demographyhires_v2023__population`).
/// Cells that a dataset lacks get 0 in its columns (`fill_nulls := false` keeps NULL).
///
/// Levels: the rows are at `downscale_level`, else at the finest level of the datasets; a
/// coarser dataset is joined through the ancestor of each cell (COUNT and TOTAL split over the
/// descendants, other semantics copied: `downscale_rule`). With `rollup_level` and a geometry
/// (no cell list, no downscale_level) each dataset is read at its own level and rolled up, as
/// before.
///
/// Periods: without period parameters (`time_join := 'latest'`, the default then) every cube
/// reads its own default period (stored `default_period`, else its latest) and the datasets join
/// on the cell alone: one row per cell, each cube's period in `<table>__period`. With period
/// parameters time cubes join on (cell, period), equal labels (`time_join := 'exact'`, the
/// default then); datasets without periods repeat for every period. With `time_join := 'asof'` only the cubes of
/// the finest period type join on equal labels, and a coarser cube (a yearly cube next to a
/// daily one) gives each row the value of its latest selected period that starts at or before
/// the row's period (the period containing it when there is one).
pub fn plan_query_multi(p: &Params) -> Result<Plan, E> {
    let paths: Vec<String> = match p.positional.first() {
        Some(Param::List(items)) => items
            .iter()
            .filter_map(|i| i.text().map(str::to_string))
            .collect(),
        Some(Param::Text(t)) => vec![t.clone()],
        _ => Vec::new(),
    };
    if paths.is_empty() {
        return Err("query_cell_datasets needs a list of dataset paths".into());
    }
    let input = KeyInput::of(p)?;
    let rollup = p.int("rollup_level").is_some();
    if rollup && matches!(input, KeyInput::V1(_)) {
        return Err("rollup_level does not combine with v1_gids (one row per v1 gid); roll up the v2 cells with cells := [...] instead".into());
    }
    let time_join = crate::timequery::time_join(p)?;
    let asof_join = time_join == crate::timequery::TimeJoin::Asof;
    let mut opened = par_plan(paths.clone(), |path| open_dataset(p, &path))?;
    // time_join := 'asof': cubes coarser than the finest period type of the query join ASOF.
    let out: Vec<Option<crate::timecube::Grain>> = opened
        .iter()
        .map(|o| crate::timequery::out_grain(p, o.src.manifest.as_ref()))
        .collect::<Result<_, _>>()?;
    if let Some(g) = out
        .iter()
        .flatten()
        .find(|g| {
            out.iter()
                .flatten()
                .all(|o| crate::timecube::asof_nests(g, o))
        })
        .filter(|_| asof_join)
    {
        for (o, og) in opened.iter_mut().zip(&out) {
            o.asof = og.is_some_and(|x| x != *g);
        }
    }
    let code = opened[0].domain.code;
    for o in &opened {
        if o.domain.code != code {
            return Err(format!(
                "{} is in domain {}, the first dataset in {code}",
                o.path, o.domain.code
            )
            .into());
        }
    }
    let finest = opened.iter().map(|o| o.level).max().unwrap_or(0);
    // Legacy roll-up: each dataset polyfilled at its own level and rolled up.
    let legacy = rollup && matches!(input, KeyInput::Area) && p.int("downscale_level").is_none();
    let target = result_level(p, &input, opened[0].domain, finest)?;
    let mut keys_at: std::collections::HashMap<u8, std::sync::Arc<Keys>> = Default::default();
    for o in &opened {
        let l = if legacy { o.level } else { target };
        if !legacy && o.level > l {
            return Err(format!(
                "{} is at level {}, finer than the result level {l} (downscale_level): pass rollup_level := {l} to roll it up",
                o.path, o.level
            )
            .into());
        }
        if let std::collections::hash_map::Entry::Vacant(e) = keys_at.entry(l) {
            e.insert(std::sync::Arc::new(build_keys(
                p,
                &input,
                opened[0].domain,
                l,
            )?));
        }
    }
    let jobs: Vec<(Opened, std::sync::Arc<Keys>)> = opened
        .into_iter()
        .map(|o| {
            let k = keys_at[&if legacy { o.level } else { target }].clone();
            (o, k)
        })
        .collect();
    let mut extras = sql::Extras::default();
    let mut parts = Vec::new();
    for (path, (plan, ctx, x)) in paths
        .iter()
        .zip(par_plan(jobs, |(o, k)| plan_part(p, o, &k, true))?)
    {
        let plan = add_rollup(plan, p, &ctx)?;
        extras.extend(x);
        parts.push((path.clone(), plan, ctx));
    }
    let keys = keys_at.get(&target).cloned();

    // Columns per dataset; clashing names are prefixed.
    let cols: Vec<Vec<String>> = parts.iter().map(|(_, _, c)| value_columns(c)).collect();
    // Knowledge time of the cubes that keep vintages (the vintage each row took).
    let knowledge: Vec<Vec<String>> = parts
        .iter()
        .map(|(_, _, c)| {
            crate::timequery::VINTAGE_COLUMNS
                .iter()
                .filter(|k| c.present_or_flag(k))
                .map(|k| k.to_string())
                .collect()
        })
        .collect();
    let mut count = std::collections::HashMap::<&str, usize>::new();
    for c in cols.iter().flatten().chain(knowledge.iter().flatten()) {
        *count.entry(c.as_str()).or_default() += 1;
    }
    let fill = p.get("fill_nulls").and_then(Param::int).unwrap_or(1) != 0;
    let key = if rollup { "gid" } else { "packed_id" };
    let n = parts.len();
    // Time cubes: the finest period type joins on (cell, period); coarser cubes join ASOF.
    let grains: Vec<Option<crate::timecube::Grain>> = parts
        .iter()
        .map(|(_, _, c)| {
            c.time
                .as_ref()
                .filter(|t| t.has_period())
                .and_then(|t| t.out_grain())
        })
        .collect();
    let finest_grain = grains
        .iter()
        .flatten()
        .find(|g| {
            grains
                .iter()
                .flatten()
                .all(|o| crate::timecube::asof_nests(g, o))
        })
        .copied();
    if asof_join && grains.iter().flatten().count() > 0 && finest_grain.is_none() {
        return Err("the time cubes' period types do not nest in one another (e.g. 4-hour and 6-hour buckets): roll them up to a common type with time_rollup".into());
    }
    // Quarter and week labels do not compare in time order with other types' labels: the ASOF
    // join then compares period starts.
    let by_start = asof_join && grains.iter().flatten().any(crate::timecube::is_extension);
    let timed: Vec<bool> = grains.iter().map(Option::is_some).collect();
    // time_join := 'latest' (default without period parameters): with two or more time cubes
    // each keeps its own default period and they join on the cell alone. With one cube the
    // exact join gives the same rows, so its output (a `period` column) stays as before.
    let latest =
        time_join == crate::timequery::TimeJoin::Latest && timed.iter().filter(|t| **t).count() > 1;
    // Default (time_join := 'exact'): every cube joins on equal period labels, as before.
    let coarse: Vec<bool> = grains
        .iter()
        .map(|g| asof_join && g.is_some() && *g != finest_grain)
        .collect();
    let base: Vec<usize> = (0..n).filter(|i| !coarse[*i]).collect();
    let coalesce = |items: Vec<String>| {
        if items.len() == 1 {
            items[0].clone()
        } else {
            format!("coalesce({})", items.join(", "))
        }
    };
    let base_col = |c: &str| coalesce(base.iter().map(|i| format!("t{i}.{c}")).collect());
    let base_periods: Vec<String> = base
        .iter()
        .filter(|i| timed[**i])
        .map(|i| format!("t{i}.period"))
        .collect();
    let any_timed = !base_periods.is_empty() && !latest;
    let mut select = vec![
        format!("{} AS packed_id", base_col("packed_id")),
        format!("{} AS gid", base_col("gid")),
    ];
    if any_timed {
        select.push(format!("{} AS period", coalesce(base_periods.clone())));
        // Period bounds of the base cubes that store them.
        let bounded: Vec<usize> = base
            .iter()
            .copied()
            .filter(|i| {
                timed[*i]
                    && parts[*i]
                        .2
                        .present_or_flag(crate::timequery::BOUND_COLUMNS[0])
            })
            .collect();
        if !bounded.is_empty() {
            for c in crate::timequery::BOUND_COLUMNS {
                select.push(format!(
                    "{} AS {c}",
                    coalesce(bounded.iter().map(|i| format!("t{i}.{c}")).collect())
                ));
            }
        }
    }
    let names: Vec<String> = parts.iter().map(|(p, _, _)| dataset_alias(p)).collect();
    let aliases: Vec<String> = names
        .iter()
        .enumerate()
        .map(|(i, a)| {
            if names.iter().filter(|b| *b == a).count() > 1 {
                format!("{a}_{}", i + 1)
            } else {
                a.clone()
            }
        })
        .collect();
    // (output name, additive) of every value column, for the v1 split and fill_nulls.
    let mut out_cols: Vec<(String, bool)> = Vec::new();
    for (i, (_, _, ctx)) in parts.iter().enumerate() {
        let alias = &aliases[i];
        for c in &cols[i] {
            let out = if count[c.as_str()] > 1 {
                format!("{alias}__{c}")
            } else {
                c.clone()
            };
            let v = format!("t{i}.{}", sql::ident(c));
            let v = if fill { format!("coalesce({v}, 0)") } else { v };
            select.push(format!("{v} AS {}", sql::ident(&out)));
            out_cols.push((
                out,
                is_additive(semantics_of(ctx.manifest.as_ref(), c).as_deref()),
            ));
        }
        for c in &knowledge[i] {
            let out = if count[c.as_str()] > 1 {
                format!("{alias}__{c}")
            } else {
                c.clone()
            };
            select.push(format!("t{i}.{} AS {}", sql::ident(c), sql::ident(&out)));
        }
    }
    if latest {
        // The period each cube took, per cube (labels differ between cubes).
        for (i, alias) in aliases.iter().enumerate().filter(|(i, _)| timed[*i]) {
            select.push(format!(
                "t{i}.period AS {}",
                sql::ident(&format!("{alias}__period"))
            ));
        }
    }
    if rollup {
        let items: Vec<String> = (0..n).map(|i| format!("t{i}.cell_count")).collect();
        select.push(format!("list_max([{}]) AS cell_count", items.join(", ")));
    }
    if let Some(extra) = parts[0].2.extra {
        select.push(format!("{} AS {extra}", base_col(extra)));
    }
    let join = |sqls: &[String]| {
        let b0 = base[0];
        let mut from = format!("({}) AS t{b0}", sqls[b0]);
        for (j, &i) in base.iter().enumerate().skip(1) {
            let on = coalesce(base[..j].iter().map(|k| format!("t{k}.{key}")).collect());
            let prior: Vec<String> = base[..j]
                .iter()
                .filter(|k| timed[**k])
                .map(|k| format!("t{k}.period"))
                .collect();
            let on_period = if timed[i] && !prior.is_empty() && !latest {
                format!(" AND t{i}.period = {}", coalesce(prior))
            } else {
                String::new()
            };
            from.push_str(&format!(
                " FULL JOIN ({}) AS t{i} ON t{i}.{key} = {on}{on_period}",
                sqls[i]
            ));
        }
        for i in (0..n).filter(|i| coarse[*i]) {
            if by_start {
                let (fine, own) = (
                    finest_grain.map(|g| g.spec()).unwrap_or_default(),
                    grains[i].map(|g| g.spec()).unwrap_or_default(),
                );
                from.push_str(&format!(
                    " ASOF LEFT JOIN (SELECT *, period_interval(period, {}).start AS gs_pstart FROM ({})) AS t{i} \
                     ON t{i}.{key} = {} AND period_interval({}, {}).start >= t{i}.gs_pstart",
                    lit(&own),
                    sqls[i],
                    base_col(key),
                    coalesce(base_periods.clone()),
                    lit(&fine)
                ));
            } else {
                from.push_str(&format!(
                    " ASOF LEFT JOIN ({}) AS t{i} ON t{i}.{key} = {} AND {} >= t{i}.period",
                    sqls[i],
                    base_col(key),
                    coalesce(base_periods.clone())
                ));
            }
        }
        let order = if any_timed { "1, 3" } else { "1" };
        format!("SELECT {} FROM {from} ORDER BY {order}", select.join(", "))
    };
    let typed = parts.iter().all(|(_, pl, _)| matches!(pl, Plan::Typed(..)));
    let plan = if typed {
        let (q, pr): (Vec<String>, Vec<String>) = parts
            .iter()
            .map(|(_, pl, _)| match pl {
                Plan::Typed(q, pr) => (q.clone(), pr.clone()),
                _ => unreachable!(),
            })
            .unzip();
        Plan::Typed(join(&q), join(&pr))
    } else {
        let q: Vec<String> = parts
            .iter()
            .map(|(_, pl, _)| match pl {
                Plan::Query(q) | Plan::Typed(q, _) => Ok(q.clone()),
                _ => Err::<String, E>("unexpected plan".into()),
            })
            .collect::<Result<_, _>>()?;
        Plan::Query(join(&q))
    };
    let plan = match keys {
        Some(k) if !legacy => {
            let (plan, x) = finish(plan, &k, &out_cols, fill, any_timed, rollup, true)?;
            extras.extend(x);
            plan
        }
        _ => plan,
    };
    sql::keep(extras);
    add_geometry(plan, p, Some(code))
}

/// Polygon of `n` vertices around (lon, lat) at `r` metres on the sphere (destination-point
/// formula, mean Earth radius), counter-clockwise, as WKT.
pub fn circle_wkt(lon: f64, lat: f64, r: f64, n: usize) -> String {
    let (phi1, lam1, d) = (lat.to_radians(), lon.to_radians(), r / 6_371_008.8);
    let pts: Vec<String> = (0..=n)
        .map(|i| {
            let brg = 2.0 * std::f64::consts::PI * ((n - i % n) % n) as f64 / n as f64;
            let phi2 = (phi1.sin() * d.cos() + phi1.cos() * d.sin() * brg.cos()).asin();
            let lam2 =
                lam1 + (brg.sin() * d.sin() * phi1.cos()).atan2(d.cos() - phi1.sin() * phi2.sin());
            format!("{} {}", lam2.to_degrees(), phi2.to_degrees())
        })
        .collect();
    format!("POLYGON (({}))", pts.join(", "))
}

/// Query polygon in the grid CRS and its source CRS for `polygon_to_cells`.
fn query_polygon(p: &Params, d: &Domain, level: u8) -> Result<(String, String, f64), E> {
    let min_cov = p.float("min_coverage").unwrap_or(0.0);
    if let Some(r) = p.float("radius_m") {
        // A circle around one lon/lat point, built on the sphere (true distance): 64 vertices.
        let wkt = p
            .text("geometry")
            .ok_or("radius_m needs geometry := 'POINT (lon lat)'")?;
        let crs = p.text("source_crs").unwrap_or_else(|| "EPSG:4326".into());
        if !matches!(
            crs.to_ascii_uppercase().as_str(),
            "EPSG:4326" | "OGC:CRS84" | "WGS84"
        ) {
            return Err("radius_m needs a lon/lat point (source_crs EPSG:4326)".into());
        }
        let (lon, lat) = match geom::parse_geometry(&wkt)? {
            geom::Geometry::Points(pts) if pts.len() == 1 => (pts[0].0, pts[0].1),
            _ => return Err("radius_m needs exactly one POINT".into()),
        };
        if !(r > 0.0 && r <= 1_000_000.0) {
            return Err("radius_m must be in (0, 1000000]".into());
        }
        return Ok((circle_wkt(lon, lat, r, 64), "EPSG:4326".into(), min_cov));
    }
    if let Some(wkt) = p.text("geometry") {
        // Any WKT geometry; plan_query dispatches on its type.
        let crs = p.text("source_crs").unwrap_or_else(|| "EPSG:4326".into());
        return Ok((wkt, crs, min_cov));
    }
    if let Some(Param::List(b)) = p.get("bbox") {
        let allow_candidate = p.int("allow_candidate_crs").unwrap_or(0) != 0;
        if !d.crs_released() && !allow_candidate {
            return Err(format!(
                "domain {} is not released for lon/lat: pass allow_candidate_crs := true for technical use",
                d.code
            )
            .into());
        }
        let v: Vec<f64> = b.iter().filter_map(Param::float).collect();
        if v.len() != 4 {
            return Err("bbox must be [min_lon, min_lat, max_lon, max_lat]".into());
        }
        let (x0, y0, x1, y1) = (v[0], v[1], v[2], v[3]);
        if !(x0 < x1 && y0 < y1) {
            return Err("bbox must have min < max (antimeridian bboxes are not supported)".into());
        }
        // Like geosquare-v2 query_cell_dataset: project the four corners, take their envelope,
        // and return every cell that overlaps it.
        let mut xs = Vec::new();
        let mut ys = Vec::new();
        for (lon, lat) in [(x0, y0), (x0, y1), (x1, y0), (x1, y1)] {
            let (x, y) = d
                .grid_crs
                .forward(lon, lat)
                .ok_or("bbox corner cannot be projected")?;
            xs.push(x);
            ys.push(y);
        }
        let (a, b) = (
            xs.iter().cloned().fold(f64::MAX, f64::min),
            xs.iter().cloned().fold(f64::MIN, f64::max),
        );
        let (c, e) = (
            ys.iter().cloned().fold(f64::MAX, f64::min),
            ys.iter().cloned().fold(f64::MIN, f64::max),
        );
        let wkt = format!("POLYGON (({a} {c}, {b} {c}, {b} {e}, {a} {e}, {a} {c}))");
        let _ = level;
        return Ok((wkt, "grid".into(), 0.0));
    }
    Err("pass geometry := '<WKT>' or bbox := [min_lon, min_lat, max_lon, max_lat]".into())
}

/// query_cell_dataset(path, geometry := WKT | bbox := [..] | cells := [..] | v1_gids := [..],
///   min_coverage, source_crs, coverage_mode, max_candidate_limit, domain_code, level,
///   downscale_level, downscale_rule, ...)
///
/// `geometry` may be a polygon, a line or points (WKT, lon/lat unless `source_crs`):
/// * POLYGON / MULTIPOLYGON → rows of the covered cells + `coverage_ratio`
/// * LINESTRING / MULTILINESTRING → rows of the crossed cells + `length_ratio`
/// * POINT / MULTIPOINT → rows of the cells holding the points + `point_count`
///
/// `bbox` behaves like a polygon (every cell overlapping the projected envelope). `cells` (packed
/// ids) and `v1_gids` (GeoSquare v1 gids) list the cells instead of an area; see Keys.
pub fn plan_query(p: &Params) -> Result<Plan, E> {
    if let Some(Param::List(_)) = p.positional.first() {
        return plan_query_multi(p);
    }
    if p.get("fill_nulls").is_some() {
        return Err("fill_nulls is for several datasets: query_cell_dataset([path, ...])".into());
    }
    let path = p.pos_text(0, "path")?;
    let input = KeyInput::of(p)?;
    if p.int("rollup_level").is_some() && matches!(input, KeyInput::V1(_)) {
        return Err("rollup_level does not combine with v1_gids (one row per v1 gid); roll up the v2 cells with cells := [...] instead".into());
    }
    let opened = open_dataset(p, &path)?;
    let target = result_level(p, &input, opened.domain, opened.level)?;
    if opened.level > target {
        return Err(format!(
            "the rows would be at level {target} (downscale_level or the cells' level), coarser than the dataset level {}: use rollup_level := {target}",
            opened.level
        )
        .into());
    }
    let keys = build_keys(p, &input, opened.domain, target)?;
    let (plan, ctx, mut extras) = plan_part(p, opened, &keys, false)?;
    let rolled = p.int("rollup_level").is_some();
    let plan = add_rollup(plan, p, &ctx)?;
    let out_cols: Vec<(String, bool)> = value_columns(&ctx)
        .into_iter()
        .map(|c| {
            let add = is_additive(semantics_of(ctx.manifest.as_ref(), &c).as_deref());
            (c, add)
        })
        .collect();
    let ordered = rolled || ctx.time.as_ref().is_some_and(|t| t.rollup.is_some());
    let (plan, x) = finish(
        plan,
        &keys,
        &out_cols,
        false,
        ctx.has_period(),
        rolled,
        ordered,
    )?;
    extras.extend(x);
    sql::keep(extras);
    add_geometry(plan, p, Some(ctx.code))
}

/// The rows' level: `downscale_level` when given (finer than a dataset: its rows are copied or
/// split over the descendants), else the level of a `cells` list, else `default` (the dataset
/// level, the finest of several).
fn result_level(p: &Params, input: &KeyInput, d: &Domain, default: u8) -> Result<u8, E> {
    if let Some(l) = p.int("downscale_level") {
        return crate::grid::level_u8(l as i32).map_err(|e| format!("downscale_level: {e}").into());
    }
    if let KeyInput::Cells(list) = input {
        if let Some(&v) = list.first() {
            let (dom, c) =
                packing::unpack(v).map_err(|e| format!("cells: {v} is not a packed id: {e}"))?;
            if dom != d.id {
                return Err(format!(
                    "cells: {v} is in domain id {dom}; the dataset is in {} (id {})",
                    d.code, d.id
                )
                .into());
            }
            return Ok(c.level);
        }
    }
    Ok(default)
}

/// What a query names its cells with.
enum KeyInput {
    /// `geometry`, `bbox` or `radius_m`.
    Area,
    /// `cells := [packed_id, ...]`.
    Cells(Vec<i64>),
    /// `v1_gids := ['<v1 gid>', ...]`.
    V1(Vec<String>),
}

impl KeyInput {
    fn of(p: &Params) -> Result<KeyInput, E> {
        let area = p.get("geometry").is_some() || p.get("bbox").is_some();
        let cells = match p.get("cells") {
            Some(Param::List(items)) => Some(
                items
                    .iter()
                    .map(|i| i.int().ok_or_else(|| E::from("cells must not hold NULL")))
                    .collect::<Result<Vec<i64>, E>>()?,
            ),
            Some(_) => return Err("cells must be a list of packed ids (BIGINT[])".into()),
            None => None,
        };
        let v1 = match p.get("v1_gids") {
            Some(Param::List(items)) => Some(
                items
                    .iter()
                    .map(|i| {
                        i.text()
                            .map(str::to_string)
                            .ok_or_else(|| E::from("v1_gids must not hold NULL"))
                    })
                    .collect::<Result<Vec<String>, E>>()?,
            ),
            Some(_) => return Err("v1_gids must be a list of v1 gids (VARCHAR[])".into()),
            None => None,
        };
        match (area, cells, v1) {
            (false, None, None) => Err("pass geometry := '<WKT>', bbox := [min_lon, min_lat, max_lon, max_lat], cells := [packed ids] or v1_gids := [v1 gids]".into()),
            (true, None, None) => Ok(KeyInput::Area),
            (false, Some(c), None) => {
                for k in ["min_coverage", "radius_m", "coverage_mode", "source_crs"] {
                    if p.get(k).is_some() {
                        return Err(format!("{k} is for geometry queries, not for cells").into());
                    }
                }
                Ok(KeyInput::Cells(c))
            }
            (false, None, Some(g)) => Ok(KeyInput::V1(g)),
            _ => Err("pass one of geometry / bbox, cells and v1_gids".into()),
        }
    }
}

/// The column an area query adds per cell, with its values (in key order).
enum KeyExtra {
    Ratio(&'static str, Vec<f64>),
    Points(Vec<i64>),
}

impl KeyExtra {
    fn name(&self) -> &'static str {
        match self {
            KeyExtra::Ratio(n, _) => n,
            KeyExtra::Points(_) => "point_count",
        }
    }
    fn sql_type(&self) -> &'static str {
        match self {
            KeyExtra::Ratio(..) => "DOUBLE",
            KeyExtra::Points(_) => "BIGINT",
        }
    }
    fn col(&self) -> crate::rows::Col {
        match self {
            KeyExtra::Ratio(_, v) => crate::rows::Col::F64(v.clone()),
            KeyExtra::Points(v) => crate::rows::Col::I64(v.clone()),
        }
    }
}

/// v1 gids and the v2 cell holding each one's centre, one entry per distinct gid in input order.
struct V1Map {
    gids: Vec<String>,
    packed: Vec<i64>,
    cell_gids: Vec<String>,
    /// How many of the listed v1 gids share the v2 cell (COUNT and TOTAL are divided by it).
    split: Vec<i64>,
}

/// The cells of a query at one level, distinct, in order (row-major for areas, first
/// appearance for lists).
struct Keys {
    domain: &'static Domain,
    level: u8,
    cells: Vec<Cell>,
    packed: Vec<i64>,
    gids: Vec<String>,
    extra: Option<KeyExtra>,
    /// The cells came from a list (cells or v1_gids): rows keep its order.
    listed: bool,
    v1: Option<V1Map>,
}

/// The cells of `input` at `level` in domain `d`.
fn build_keys(p: &Params, input: &KeyInput, d: &'static Domain, level: u8) -> Result<Keys, E> {
    let mut keys = Keys {
        domain: d,
        level,
        cells: Vec::new(),
        packed: Vec::new(),
        gids: Vec::new(),
        extra: None,
        listed: !matches!(input, KeyInput::Area),
        v1: None,
    };
    let mut seen = std::collections::HashSet::new();
    let mut push = |keys: &mut Keys, c: Cell, packed: i64| -> Result<bool, E> {
        if !seen.insert(packed) {
            return Ok(false);
        }
        keys.cells.push(c);
        keys.packed.push(packed);
        keys.gids.push(codec::encode(c)?);
        Ok(true)
    };
    match input {
        KeyInput::Area => {
            let limit = p.int("max_candidate_limit").unwrap_or(100_000);
            let (wkt, crs, min_cov) = query_polygon(p, d, level)?;
            let allow_candidate = p.int("allow_candidate_crs").unwrap_or(0) != 0;
            match geom::parse_geometry(&wkt)? {
                geom::Geometry::Polygons(polys) => {
                    let opts = polyfill::PolyfillOptions {
                        source_crs: crs.clone(),
                        coverage_mode: p
                            .text("coverage_mode")
                            .unwrap_or_else(|| "GRID_PLANAR".into()),
                        min_coverage: min_cov,
                        max_candidate_limit: limit,
                        allow_candidate_crs: allow_candidate,
                    };
                    let mut ratios = Vec::new();
                    for (c, r) in polyfill::polyfill(d, polys, level, &opts)? {
                        if push(&mut keys, c, packing::pack(d.id, c)?)? {
                            ratios.push(r);
                        }
                    }
                    keys.extra = Some(KeyExtra::Ratio("coverage_ratio", ratios));
                }
                geom::Geometry::Lines(lines) => {
                    let mut ratios = Vec::new();
                    for (c, r) in crate::lines::line_to_cells(d, &lines, level, &crs, limit)? {
                        if push(&mut keys, c, packing::pack(d.id, c)?)? {
                            ratios.push(r);
                        }
                    }
                    keys.extra = Some(KeyExtra::Ratio("length_ratio", ratios));
                }
                geom::Geometry::Points(points) => {
                    let mut counts = Vec::new();
                    for (c, n) in
                        crate::lines::points_to_cells(d, &points, level, &crs, allow_candidate)?
                    {
                        if push(&mut keys, c, packing::pack(d.id, c)?)? {
                            counts.push(n);
                        }
                    }
                    keys.extra = Some(KeyExtra::Points(counts));
                }
            }
        }
        KeyInput::Cells(list) => {
            for &v in list {
                let (dom, c) = packing::unpack(v)
                    .map_err(|e| format!("cells: {v} is not a packed id: {e}"))?;
                if dom != d.id {
                    return Err(format!(
                        "cells: {v} is in domain id {dom}; the dataset is in {} (id {})",
                        d.code, d.id
                    )
                    .into());
                }
                if c.level != level {
                    return Err(format!(
                        "cells: {v} is at level {}; the rows are at level {level} (the first cell's level, or downscale_level): one level per list",
                        c.level
                    )
                    .into());
                }
                push(&mut keys, c, v)?;
            }
        }
        KeyInput::V1(list) => {
            let v1_level = list.first().map_or(0, String::len);
            if list.iter().any(|g| g.len() != v1_level) {
                return Err("v1_gids must all have the same length (one v1 level)".into());
            }
            if !list.is_empty() && v1_level < level as usize {
                return Err(format!(
                    "v1_gids are at v1 level {v1_level}, coarser than the level-{level} rows: a v1 cell would cover several v2 cells; query its outline with geometry := v1_gid_to_geometry(gid)"
                )
                .into());
            }
            let mut map = V1Map {
                gids: Vec::new(),
                packed: Vec::new(),
                cell_gids: Vec::new(),
                split: Vec::new(),
            };
            let mut seen_v1 = std::collections::HashSet::new();
            for g in list {
                if !seen_v1.insert(g.as_str()) {
                    continue;
                }
                let (lon, lat) =
                    crate::v1::center(g).map_err(|e| format!("v1_gids: {g:?}: {e}"))?;
                let c = geosquare_core::geo::point_to_cell(d, lon, lat, level)
                    .map_err(|e| format!("v1_gids: {g:?}: {e}"))?;
                let packed = packing::pack(d.id, c)?;
                push(&mut keys, c, packed)?;
                map.gids.push(g.clone());
                map.packed.push(packed);
                map.cell_gids.push(codec::encode(c)?);
            }
            let mut n: std::collections::HashMap<i64, i64> = Default::default();
            for v in &map.packed {
                *n.entry(*v).or_default() += 1;
            }
            map.split = map.packed.iter().map(|v| n[v]).collect();
            keys.v1 = Some(map);
        }
    }
    Ok(keys)
}

/// A dataset of a query, opened: layout, manifest, snapshot, domain and level.
struct Opened {
    path: String,
    src: Source,
    domain: &'static Domain,
    level: u8,
    /// A time cube coarser than another cube of the query: joined ASOF (see plan_query_multi).
    asof: bool,
}

fn open_dataset(p: &Params, path: &str) -> Result<Opened, E> {
    let lease = sql::lease()?;
    let mut src = open(&lease, path)?;
    select_snapshot(&lease, &mut src, p)?;
    let (domain, level) = identity(&src, p)?;
    Ok(Opened {
        path: path.to_string(),
        src,
        domain,
        level,
        asof: false,
    })
}

/// Number of level-`fine` cells under one level-`coarse` cell.
fn descendants(coarse: u8, fine: u8) -> Result<f64, E> {
    let side = |l: u8| codec::side_cell_count(l).map(|n| n as f64);
    Ok((side(fine)? / side(coarse)?).powi(2))
}

/// `downscale_rule` for a value column read at a finer level than its dataset: `split` divides
/// the value by the number of descendants (default for COUNT and TOTAL), `copy` repeats it
/// (default for every other semantics).
fn downscale_split(
    rules: &crate::metadata::PerColumn,
    name: &str,
    semantics: Option<&str>,
) -> Result<bool, E> {
    match rules.get(name).map(str::to_ascii_lowercase).as_deref() {
        None => Ok(is_additive(semantics)),
        Some("split") => Ok(true),
        Some("copy") => Ok(false),
        Some(other) => Err(format!(
            "downscale_rule of {name} must be 'copy' or 'split'; received {other:?}"
        )
        .into()),
    }
}

/// Most packed_id ranges a read filters on (`GEOSQUARE_V2_KEY_RANGES`, default 32; 1 is the
/// single min..max range of 0.3.0).
fn max_key_ranges() -> usize {
    std::env::var("GEOSQUARE_V2_KEY_RANGES")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(32)
        .max(1)
}

/// At most `max` ranges covering the sorted, distinct ids: split at the largest gaps. A query
/// area that crosses a 100 km partition (or holds several far-apart blocks of it in packed_id
/// order) then skips the row groups and pages between its blocks; one min..max range read
/// most of both files.
pub(crate) fn key_ranges(sorted: &[i64], max: usize) -> Vec<(i64, i64)> {
    let (Some(&first), Some(&last)) = (sorted.first(), sorted.last()) else {
        return Vec::new();
    };
    let mut gaps: Vec<(i64, usize)> = sorted
        .windows(2)
        .enumerate()
        .filter(|(_, w)| w[1] - w[0] > 1)
        .map(|(i, w)| (w[1] - w[0], i + 1))
        .collect();
    if max <= 1 || gaps.is_empty() {
        return vec![(first, last)];
    }
    if gaps.len() >= max {
        gaps.select_nth_unstable_by(max - 2, |a, b| b.0.cmp(&a.0));
        gaps.truncate(max - 1);
    }
    let mut cuts: Vec<usize> = gaps.into_iter().map(|(_, i)| i).collect();
    cuts.sort_unstable();
    let mut out = Vec::with_capacity(cuts.len() + 1);
    let mut start = 0;
    for c in cuts {
        out.push((sorted[start], sorted[c - 1]));
        start = c;
    }
    out.push((sorted[start], last));
    out
}

/// SQL condition: `col` in one of the ranges (FALSE for none).
fn range_filter(col: &str, ranges: &[(i64, i64)]) -> String {
    match ranges {
        [] => "FALSE".into(),
        [(a, b)] => format!("{col} BETWEEN {a} AND {b}"),
        _ => format!(
            "({})",
            ranges
                .iter()
                .map(|(a, b)| if a == b {
                    format!("{col} = {a}")
                } else {
                    format!("{col} BETWEEN {a} AND {b}")
                })
                .collect::<Vec<_>>()
                .join(" OR ")
        ),
    }
}

/// Rows of one dataset for the query cells `keys`. `keys.level` may be finer than the dataset:
/// each cell then takes its ancestor's row (`downscale_rule`). The dataset's files are picked
/// from the cells (Iceberg: partition values from the cached manifests; partitioned: the
/// gid_prefix folders), and Iceberg files up to `GEOSQUARE_V2_WHOLE_FILE_BYTES` are fetched whole
/// before the query runs (returned in the extras, with the row set the SQL joins).
fn plan_part(
    p: &Params,
    o: Opened,
    keys: &Keys,
    multi: bool,
) -> Result<(Plan, QueryCtx, sql::Extras), E> {
    use crate::rows::{Col, RowSet};
    let Opened {
        path,
        src,
        domain: d,
        level,
        asof,
    } = o;
    if d.id != keys.domain.id {
        return Err(format!(
            "{path} is in domain {}, the query cells in {}",
            d.code, keys.domain.code
        )
        .into());
    }
    let r = keys.level;
    if level > r {
        return Err(format!("{path} is at level {level}, finer than the result level {r}").into());
    }
    let lease = sql::lease()?;
    let coarsen = multi && crate::timequery::asof_join(p)?;
    let time = crate::timequery::parse_with(p, src.manifest.as_ref(), multi, coarsen, asof)?;
    let range = time.as_ref().and_then(|t| t.range.clone());
    let down = level < r;
    let mut extras = sql::Extras::default();
    // The dataset cells each key reads: the key itself, or its level-`level` ancestor.
    let anc_cells: Vec<Cell> = if down {
        keys.cells
            .iter()
            .map(|c| {
                let mut a = *c;
                while a.level > level {
                    a = geosquare_core::topology::parent(a).ok_or("no parent")?;
                }
                Ok(a)
            })
            .collect::<Result<_, E>>()?
    } else {
        keys.cells.clone()
    };
    let anc: Vec<i64> = if down {
        anc_cells
            .iter()
            .map(|c| packing::pack(d.id, *c))
            .collect::<Result<_, _>>()?
    } else {
        keys.packed.clone()
    };
    let mut sorted = anc.clone();
    sorted.sort_unstable();
    sorted.dedup();
    let key_filter = range_filter("d.packed_id", &key_ranges(&sorted, max_key_ranges()));
    let mut row_cols = vec![
        ("packed_id".to_string(), Col::I64(keys.packed.clone())),
        ("gid".to_string(), Col::Str(keys.gids.clone())),
    ];
    if down {
        row_cols.push(("gs_anc".into(), Col::I64(anc.clone())));
        row_cols.push((
            "gs_anc_gid".into(),
            Col::Str(
                anc_cells
                    .iter()
                    .map(|c| codec::encode(*c))
                    .collect::<Result<_, _>>()?,
            ),
        ));
        row_cols.push((
            "x_idx".into(),
            Col::I64(keys.cells.iter().map(|c| c.x_idx as i64).collect()),
        ));
        row_cols.push((
            "y_idx".into(),
            Col::I64(keys.cells.iter().map(|c| c.y_idx as i64).collect()),
        ));
    }
    if let Some(e) = &keys.extra {
        row_cols.push((e.name().to_string(), e.col()));
    }
    let (rid, guard) = crate::rows::register(RowSet { columns: row_cols });
    extras.guards.push(guard);
    let k_sql = crate::rows::sql(rid);
    let (join_pk, join_gid) = if down {
        ("gs_anc", "gs_anc_gid")
    } else {
        ("packed_id", "gid")
    };
    let extra = keys.extra.as_ref().map(|e| (e.name(), e.sql_type()));
    let info = if p.int("rollup_level").is_some() {
        dataset_info(&lease, &src).ok()
    } else {
        None
    };
    let mut ctx = QueryCtx {
        code: d.code,
        level: r,
        manifest: src.manifest.clone(),
        weight: extra.and_then(|(n, _)| (n != "point_count").then_some(n)),
        extra: extra.map(|(n, _)| n),
        present: None,
        time,
        info,
    };
    let rules = crate::metadata::PerColumn::parse(p.text("downscale_rule"), "downscale_rule")?;
    let n_desc = descendants(level, r)?;
    let manifest = src.manifest.clone();
    let is_value = |c: &str| semantics_of(manifest.as_ref(), c).is_some();
    // The expression of dataset column `c` (DuckDB type `ty` when known) for a key's row.
    let value_expr = |c: &str, ty: Option<&str>| -> Result<(String, Option<String>), E> {
        let col = format!("d.{}", sql::ident(c));
        if down
            && is_value(c)
            && downscale_split(&rules, c, semantics_of(manifest.as_ref(), c).as_deref())?
        {
            return Ok((
                format!("CAST(CAST({col} AS DOUBLE) / {n_desc:?} AS DOUBLE)"),
                Some("DOUBLE".into()),
            ));
        }
        Ok(match ty {
            Some(t) => (format!("CAST({col} AS {t})"), Some(t.to_string())),
            None => (col, None),
        })
    };
    const IDS: [&str; 4] = ["packed_id", "gid", "x_idx", "y_idx"];

    // Iceberg: choose data files from the cached manifests, read them with read_parquet.
    if let Layout::Iceberg { metadata } = &src.layout {
        let (key, meta) = match src.snapshot {
            Some(id) => (
                format!("{metadata}#{id}"),
                meta_at_snapshot(&metadata_json(&lease, metadata)?, id),
            ),
            None => (metadata.clone(), metadata_json(&lease, metadata)?),
        };
        if let Some(t) = crate::icefast::load(&lease, &src.root, &key, &meta)? {
            if let Some(sel) = t.files_for(&lease, &sorted, range.as_ref())? {
                let limit = sql::whole_file_limit();
                if limit > 0 {
                    extras
                        .prefetch
                        .extend(sel.iter().map(|f| (f.path.clone(), f.size)));
                }
                ctx.present = Some(t.columns.iter().map(|(n, _)| n.clone()).collect());
                // Every column is cast to the type the probe declares: the proxy copies values
                // by the declared type, so they must match exactly (e.g. point_count BIGINT).
                let mut cols = Vec::new();
                let mut probe = Vec::new();
                for (n, ty) in &t.columns {
                    let (expr, out_ty) = if down && IDS.contains(&n.as_str()) {
                        let ty = if n == "gid" { "VARCHAR" } else { "BIGINT" };
                        (format!("CAST(k.{} AS {ty})", sql::ident(n)), ty.to_string())
                    } else {
                        let (e, t2) = value_expr(n, Some(ty))?;
                        (e, t2.unwrap_or_else(|| ty.clone()))
                    };
                    cols.push(format!("{expr} AS {}", sql::ident(n)));
                    probe.push(format!("NULL::{out_ty} AS {}", sql::ident(n)));
                }
                if let Some((e, ty)) = extra {
                    cols.push(format!("CAST(k.{e} AS {ty}) AS {e}"));
                    probe.push(format!("NULL::{ty} AS {e}"));
                }
                let from = if sel.is_empty() {
                    format!("(SELECT {} LIMIT 0)", t.empty_select())
                } else {
                    let files: Vec<String> = sel.iter().map(|f| f.path.clone()).collect();
                    t.scan(&files)
                };
                let sql = format!(
                    "SELECT {} FROM {from} AS d JOIN {k_sql} AS k ON d.packed_id = k.{join_pk} \
                     WHERE {key_filter}",
                    cols.join(", ")
                );
                let plan = Plan::Typed(sql, format!("SELECT {}", probe.join(", ")));
                return Ok((part_filters(plan, p, &ctx)?, ctx, extras));
            }
        }
    }
    let files = match &src.layout {
        Layout::Partitioned(l) => {
            let mut prefixes: Vec<String> = anc_cells
                .iter()
                .map(|c| codec::encode(*c).map(|g| g.chars().take(*l).collect()))
                .collect::<Result<_, _>>()?;
            prefixes.sort();
            prefixes.dedup();
            let all = partition_files(&lease, &src, range.as_ref())?;
            Some(
                all.into_iter()
                    .filter(|f| {
                        prefixes
                            .iter()
                            .any(|p| f.contains(&format!("/gid_prefix={p}/")))
                    })
                    .collect::<Vec<_>>(),
            )
        }
        _ => None,
    };
    let full = from_clause(&lease, &src, None)?;
    let from = match &files {
        // No partition intersects the cells: same columns, no rows.
        Some(f) if f.is_empty() => format!("(SELECT * FROM {full} LIMIT 0)"),
        Some(f) => from_clause(&lease, &src, Some(f))?,
        None => full,
    };
    let cols = columns(&lease, &from)?;
    ctx.present = Some(cols.clone());
    let has_pk = cols.iter().any(|c| c == "packed_id");
    if !has_pk && !cols.iter().any(|c| c == "gid") {
        return Err("dataset has neither a packed_id nor a gid column".into());
    }
    let on = if has_pk {
        format!("d.packed_id = k.{join_pk} WHERE {key_filter}")
    } else {
        // No packed_id in the files (the flat time cube): take it from the query cells.
        format!("d.gid = k.{join_gid}")
    };
    let mut select = Vec::new();
    if down {
        select.push("k.packed_id AS packed_id".to_string());
        select.push("k.gid AS gid".to_string());
        for c in ["x_idx", "y_idx"] {
            if cols.iter().any(|x| x == c) {
                select.push(format!("k.{c} AS {c}"));
            }
        }
        for c in cols.iter().filter(|c| !IDS.contains(&c.as_str())) {
            select.push(format!("{} AS {}", value_expr(c, None)?.0, sql::ident(c)));
        }
    } else if has_pk {
        select.push("d.*".into());
    } else {
        select.push("k.packed_id AS packed_id".into());
        select.push("d.*".into());
    }
    if let Some((e, _)) = extra {
        select.push(format!("k.{e}"));
    }
    let sql = format!(
        "SELECT {} FROM {from} AS d JOIN {k_sql} AS k ON {on}",
        select.join(", ")
    );
    Ok((part_filters(Plan::Query(sql), p, &ctx)?, ctx, extras))
}

/// Boundary filter, period range and roll-up in time of one dataset's rows.
fn part_filters(plan: Plan, p: &Params, ctx: &QueryCtx) -> Result<Plan, E> {
    let plan = boundary_filter(
        plan,
        p,
        crate::grid::domain_by_code(ctx.code).map_err(|e| e.to_string())?,
    )?;
    Ok(match &ctx.time {
        Some(t) => crate::timequery::rollup(
            crate::timequery::filter(plan, t),
            t,
            ctx.manifest.as_ref(),
            ctx.present.as_deref(),
        )?,
        None => plan,
    })
}

/// The order and the v1 rows of a query's result. `out_cols`: (output column, COUNT/TOTAL) of
/// every value column. `has_period`: the rows have a `period` column. `ordered`: the plan
/// already sorts its rows (roll-ups).
///
/// * v1_gids: one row per listed v1 gid (and period) in list order: the row of the v2 cell
///   holding the gid's centre, COUNT and TOTAL columns divided by `v1_split` (how many listed
///   gids share that v2 cell), `v1_gid` first and `v1_split` last. A gid whose cell has no row
///   gets NULLs (0 with fill_nulls).
/// * cells: rows in list order.
/// * areas: rows sorted by packed_id (and period).
///
/// The sort is also what lets DuckDB scan the files in parallel: a streamed result that keeps
/// insertion order is collected by one thread, so without a pipeline breaker before it the
/// Parquet scan feeding it ran on one thread too (row groups and files read one after another).
fn finish(
    plan: Plan,
    keys: &Keys,
    out_cols: &[(String, bool)],
    fill: bool,
    has_period: bool,
    rolled: bool,
    ordered: bool,
) -> Result<(Plan, sql::Extras), E> {
    use crate::rows::{Col, RowSet};
    let mut extras = sql::Extras::default();
    let period = if has_period { ", r.period" } else { "" };
    let wrap = |plan: Plan, f: &dyn Fn(&str, bool) -> String| -> Plan {
        match plan {
            Plan::Query(q) => Plan::Query(f(&q, false)),
            Plan::Typed(q, probe) => Plan::Typed(f(&q, false), f(&probe, true)),
            other => other,
        }
    };
    if let Some(m) = &keys.v1 {
        let n = m.gids.len();
        let (rid, guard) = crate::rows::register(RowSet {
            columns: vec![
                ("v1_gid".into(), Col::Str(m.gids.clone())),
                ("gs_ord".into(), Col::I64((0..n as i64).collect())),
                ("packed_id".into(), Col::I64(m.packed.clone())),
                ("gid".into(), Col::Str(m.cell_gids.clone())),
                ("v1_split".into(), Col::I64(m.split.clone())),
            ],
        });
        extras.guards.push(guard);
        let map = crate::rows::sql(rid);
        let mut replace = vec![
            "m.packed_id AS packed_id".to_string(),
            "m.gid AS gid".to_string(),
        ];
        for (c, additive) in out_cols {
            let col = format!("r.{}", sql::ident(c));
            let v = if *additive {
                format!("CAST({col} / m.v1_split AS DOUBLE)")
            } else {
                col
            };
            let v = if fill { format!("coalesce({v}, 0)") } else { v };
            if *additive || fill {
                replace.push(format!("{v} AS {}", sql::ident(c)));
            }
        }
        let replace = replace.join(", ");
        let f = |q: &str, probe: bool| {
            let m = if probe {
                "(SELECT NULL::VARCHAR AS v1_gid, NULL::BIGINT AS gs_ord, NULL::BIGINT AS packed_id, \
                 NULL::VARCHAR AS gid, NULL::BIGINT AS v1_split LIMIT 0)"
                    .to_string()
            } else {
                map.clone()
            };
            format!(
                "SELECT m.v1_gid AS v1_gid, r.* REPLACE ({replace}), m.v1_split AS v1_split \
                 FROM {m} AS m LEFT JOIN ({q}) AS r ON r.packed_id = m.packed_id ORDER BY m.gs_ord{period}"
            )
        };
        return Ok((wrap(plan, &f), extras));
    }
    if keys.listed && !rolled {
        let (rid, guard) = crate::rows::register(RowSet {
            columns: vec![
                ("packed_id".into(), Col::I64(keys.packed.clone())),
                (
                    "gs_ord".into(),
                    Col::I64((0..keys.packed.len() as i64).collect()),
                ),
            ],
        });
        extras.guards.push(guard);
        let ord = crate::rows::sql(rid);
        let f = |q: &str, probe: bool| {
            if probe {
                return q.to_string();
            }
            format!("SELECT r.* FROM ({q}) AS r JOIN {ord} AS o ON r.packed_id = o.packed_id ORDER BY o.gs_ord{period}")
        };
        return Ok((wrap(plan, &f), extras));
    }
    if ordered {
        return Ok((plan, extras));
    }
    let f = |q: &str, probe: bool| {
        if probe {
            return q.to_string();
        }
        format!("SELECT * FROM ({q}) AS r ORDER BY r.packed_id{period}")
    };
    Ok((wrap(plan, &f), extras))
}

// ---------------------------------------------------------------------------
// cell_dataset_info / cell_dataset_columns: the metadata of a dataset as rows
// ---------------------------------------------------------------------------

/// (cell manifest, dataset_info) of a dataset.
fn describe_dataset(p: &Params) -> Result<(Source, Json, Json), E> {
    let path = p.pos_text(0, "path")?;
    let lease = sql::lease()?;
    let src = open(&lease, &path)?;
    let manifest = src.manifest.clone().unwrap_or(Json::Null);
    let info = dataset_info(&lease, &src)?;
    Ok((src, manifest, info))
}

/// The dataset_info document (title, description, period, version, column descriptions).
pub fn dataset_info(lease: &Lease, src: &Source) -> Result<Json, E> {
    Ok(match &src.layout {
        Layout::Iceberg { metadata } => metadata_json(lease, metadata)?
            .pointer(&format!(
                "/properties/{}",
                crate::metadata::INFO_KEY.replace('/', "~1")
            ))
            .and_then(Json::as_str)
            .and_then(|t| serde_json::from_str(t).ok()),
        _ => read_text(lease, &join(&src.root, crate::metadata::INFO_FILE))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok()),
    }
    .unwrap_or(Json::Null))
}

fn jlit(v: &Json) -> String {
    format!("{}::JSON", lit(&v.to_string()))
}

fn slit(v: Option<&Json>) -> String {
    match v.and_then(Json::as_str) {
        Some(s) => lit(s),
        None => "NULL::VARCHAR".into(),
    }
}

/// The governance of a dataset: the manifest 1.1 `governance` block, else the one kept in
/// dataset_info (manifest 1.0 datasets and time cubes).
pub fn governance_of(m: &Json, info: &Json) -> Json {
    m.get("governance")
        .filter(|g| g.is_object())
        .or_else(|| info.get("governance").filter(|g| g.is_object()))
        .cloned()
        .unwrap_or(Json::Null)
}

/// Free table properties (`gsq.*`): Iceberg table properties, else dataset_info.properties.
pub fn properties_of(lease: &Lease, src: &Source, info: &Json) -> Result<Json, E> {
    Ok(match &src.layout {
        Layout::Iceberg { metadata } => {
            let meta = metadata_json(lease, metadata)?;
            let map: serde_json::Map<String, Json> = meta
                .get("properties")
                .and_then(Json::as_object)
                .into_iter()
                .flatten()
                .filter(|(k, _)| k.starts_with(crate::metadata::PROPERTY_PREFIX))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            Json::Object(map)
        }
        _ => info
            .get("properties")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| serde_json::json!({})),
    })
}

/// cell_dataset_info(path): one row with the dataset's identity and descriptive metadata.
pub fn plan_info(p: &Params) -> Result<Plan, E> {
    let (src, m, info) = describe_dataset(p)?;
    let lease = sql::lease()?;
    let gov = governance_of(&m, &info);
    let props = properties_of(&lease, &src, &info)?;
    let flag = |k: &str| match m.get(k).and_then(Json::as_bool) {
        Some(true) => "true",
        _ if crate::timequery::grain_of(Some(&m))
            .ok()
            .flatten()
            .is_some() =>
        {
            "false"
        }
        _ => "NULL::BOOLEAN",
    };
    let layout = match src.layout {
        Layout::Flat => "flat",
        Layout::Partitioned(_) => "partitioned",
        Layout::Iceberg { .. } => "iceberg",
    };
    let int = |v: Option<&Json>| {
        v.and_then(Json::as_i64)
            .map_or("NULL::BIGINT".into(), |n| format!("{n}::BIGINT"))
    };
    Ok(Plan::Query(format!(
        "SELECT {} AS path, {} AS layout, {} AS domain_code, {} AS level, {} AS row_count, \
         {} AS title, {} AS description, {} AS data_period, {} AS data_version, \
         {} AS source, {} AS coverage, {} AS provenance, {} AS manifest, {} AS dataset_info, \
         {} AS dataset_type, {} AS period_type, {} AS period_start, {} AS period_end, \
         {} AS default_period, {} AS resolved_default_period, \
         {} AS owner, {} AS source_name, {} AS license, {} AS share_policy, {} AS refresh, \
         {} AS properties, {} AS period_bounds, {} AS vintages_kept",
        lit(&src.root),
        lit(layout),
        slit(m.get("domain_code")),
        int(m.get("level")),
        int(m.pointer("/storage/row_count")),
        slit(info.get("title")),
        slit(info.get("description")),
        slit(info.get("data_period")),
        slit(info.get("data_version")),
        jlit(m.get("source").unwrap_or(&Json::Null)),
        jlit(m.get("coverage").unwrap_or(&Json::Null)),
        jlit(m.get("provenance").unwrap_or(&Json::Null)),
        jlit(&m),
        jlit(&info),
        slit(m.get("dataset_type")),
        // 'day', 'hour:4' (bucket written in), as period_type := takes it
        match crate::timequery::grain_of(Some(&m)).ok().flatten() {
            Some(g) => lit(&g.spec()),
            None => "NULL::VARCHAR".into(),
        },
        slit(m.get("period_start")),
        slit(m.get("period_end")),
        slit(m.get("default_period")),
        match crate::timequery::resolved_default(Some(&m)).ok().flatten() {
            Some(d) => lit(&d),
            None => "NULL::VARCHAR".into(),
        },
        slit(gov.get("owner")),
        slit(gov.get("source_name")),
        slit(gov.get("license")),
        slit(gov.get("share_policy")),
        slit(gov.get("refresh")),
        jlit(&props),
        flag("period_bounds"),
        flag("vintages_kept"),
    )))
}

/// cell_dataset_columns(path): one row per value column of the cell manifest.
pub fn plan_columns(p: &Params) -> Result<Plan, E> {
    let (_, m, info) = describe_dataset(p)?;
    let fields = m
        .get("value_fields")
        .and_then(Json::as_array)
        .cloned()
        .unwrap_or_default();
    if fields.is_empty() {
        return Ok(Plan::Query("SELECT NULL::VARCHAR AS \"column\", NULL::VARCHAR AS parquet_type, NULL::VARCHAR AS semantics, \
            NULL::VARCHAR AS aggregation_rule, NULL::VARCHAR AS unit, NULL::VARCHAR AS description, NULL::BOOLEAN AS nullable, \
            NULL::VARCHAR AS time_aggregation LIMIT 0".into()));
    }
    let rows: Vec<String> = fields
        .iter()
        .map(|f| {
            let name = f.get("name").and_then(Json::as_str).unwrap_or("");
            format!(
                "({}, {}, {}, {}, {}, {}, {}, {})",
                lit(name),
                slit(f.get("parquet_type")),
                slit(f.get("semantics")),
                slit(f.get("aggregation_rule")),
                slit(f.get("unit")),
                slit(info.pointer(&format!(
                    "/columns/{}/description",
                    name.replace('~', "~0").replace('/', "~1")
                ))),
                if f.get("nullable").and_then(Json::as_bool).unwrap_or(true) {
                    "true"
                } else {
                    "false"
                },
                slit(f.get("time_aggregation")),
            )
        })
        .collect();
    Ok(Plan::Query(format!(
        "SELECT * FROM (VALUES {}) AS t(\"column\", parquet_type, semantics, aggregation_rule, unit, description, nullable, time_aggregation)",
        rows.join(", ")
    )))
}

/// cell_dataset_content_hashes(path): one row per data file listed in `storage.data_files` of a
/// manifest 1.1 dataset. `content_sha256` is computed now from the file's rows (section 3.1).
/// `manifest_content_sha256` is the hash the manifest records, or NULL if it records none.
pub fn plan_content_hashes(p: &Params) -> Result<Plan, E> {
    let path = p.pos_text(0, "path")?;
    let lease = sql::lease()?;
    let src = open(&lease, &path)?;
    let m = src.manifest.clone().ok_or("the dataset has no manifest")?;
    let fields = m
        .get("value_fields")
        .and_then(Json::as_array)
        .ok_or("the manifest has no value_fields")?
        .iter()
        .map(|f| {
            Ok(crate::content_hash::ValueField {
                name: f["name"]
                    .as_str()
                    .ok_or("a value field has no name")?
                    .to_string(),
                parquet_type: f["parquet_type"]
                    .as_str()
                    .ok_or("a value field has no parquet_type")?
                    .to_string(),
            })
        })
        .collect::<Result<Vec<_>, E>>()?;
    let files = m
        .pointer("/storage/data_files")
        .and_then(Json::as_array)
        .cloned()
        .unwrap_or_default();
    let mut rows = Vec::with_capacity(files.len());
    for f in &files {
        let rel = f["path"].as_str().ok_or("a data file has no path")?;
        let recorded = f["content_sha256"]
            .as_str()
            .map_or("NULL::VARCHAR".into(), lit);
        let hash = crate::content_hash::file_content_hash(&lease, &join(&src.root, rel), &fields)?;
        rows.push(format!(
            "({}, {}::BIGINT, {}, {recorded})",
            lit(rel),
            hash.rows,
            lit(&hash.sha256)
        ));
    }
    Ok(Plan::Query(if rows.is_empty() {
        "SELECT NULL::VARCHAR AS file, NULL::BIGINT AS row_count, NULL::VARCHAR AS content_sha256, \
         NULL::VARCHAR AS manifest_content_sha256 LIMIT 0"
            .into()
    } else {
        format!(
            "SELECT * FROM (VALUES {}) AS t(file, row_count, content_sha256, manifest_content_sha256)",
            rows.join(", ")
        )
    }))
}

#[cfg(test)]
mod tests {
    use super::key_ranges;

    #[test]
    fn ranges_split_at_largest_gaps() {
        let ids = [1, 2, 3, 100, 101, 1000, 1001, 1002, 5000];
        assert_eq!(key_ranges(&ids, 1), vec![(1, 5000)]);
        assert_eq!(key_ranges(&ids, 2), vec![(1, 1002), (5000, 5000)]);
        assert_eq!(
            key_ranges(&ids, 3),
            vec![(1, 101), (1000, 1002), (5000, 5000)]
        );
        assert_eq!(
            key_ranges(&ids, 64),
            vec![(1, 3), (100, 101), (1000, 1002), (5000, 5000)]
        );
        assert_eq!(key_ranges(&[7], 32), vec![(7, 7)]);
        assert!(key_ranges(&[], 32).is_empty());
        assert_eq!(key_ranges(&[4, 5, 6], 32), vec![(4, 6)]);
    }
}
