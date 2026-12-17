//! Row sets the planner builds in Rust and inner queries read as a table:
//! `__geosquare_rows(id)`.
//!
//! A query's cells (the cells of a polygon with their coverage, a `cells := [...]` list, the v1
//! gids and the v2 cell each maps to) are computed once in Rust for planning (which files to
//! read). Before, the inner SQL computed them a second time (`polygon_to_cells(...)` as the join
//! keys, once per dataset), and a long cell list would have had to be written into the SQL text.
//! Here the rows are registered under an id and the inner query joins `__geosquare_rows(id)`.
//! The registration lives as long as the bound table function that planned it (a [`Guard`] in
//! its bind data), so a prepared statement can run many times.

use duckdb::ffi::*;
use std::{
    collections::HashMap,
    ffi::{c_void, CString},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
};

pub enum Col {
    I64(Vec<i64>),
    F64(Vec<f64>),
    Str(Vec<String>),
}

impl Col {
    fn len(&self) -> usize {
        match self {
            Col::I64(v) => v.len(),
            Col::F64(v) => v.len(),
            Col::Str(v) => v.len(),
        }
    }
}

pub struct RowSet {
    pub columns: Vec<(String, Col)>,
}

impl RowSet {
    pub fn rows(&self) -> usize {
        self.columns.first().map_or(0, |(_, c)| c.len())
    }
}

type Registry = Mutex<HashMap<u64, Arc<RowSet>>>;

fn registry() -> &'static Registry {
    static R: OnceLock<Registry> = OnceLock::new();
    R.get_or_init(Default::default)
}

/// Keeps a row set registered; dropping it removes the rows.
pub struct Guard(u64);

impl Drop for Guard {
    fn drop(&mut self) {
        registry().lock().unwrap().remove(&self.0);
    }
}

/// Register `rows`; the SQL reads them with `__geosquare_rows(<id>)` while the guard lives.
pub fn register(rows: RowSet) -> (u64, Guard) {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    registry().lock().unwrap().insert(id, Arc::new(rows));
    (id, Guard(id))
}

/// `__geosquare_rows(id)` in SQL.
pub fn sql(id: u64) -> String {
    format!("__geosquare_rows({id})")
}

struct Bind {
    rows: Arc<RowSet>,
}

struct Init {
    offset: Mutex<usize>,
}

unsafe extern "C" fn destroy<T>(p: *mut c_void) {
    if !p.is_null() {
        drop(unsafe { Box::from_raw(p as *mut T) });
    }
}

unsafe extern "C" fn bind(info: duckdb_bind_info) {
    unsafe {
        let mut v = duckdb_bind_get_parameter(info, 0);
        let id = duckdb_get_int64(v) as u64;
        duckdb_destroy_value(&mut v);
        let Some(rows) = registry().lock().unwrap().get(&id).cloned() else {
            let msg = CString::new(format!(
                "__geosquare_rows: no row set {id} (it belongs to a finished query)"
            ))
            .unwrap_or_default();
            duckdb_bind_set_error(info, msg.as_ptr());
            return;
        };
        for (name, col) in &rows.columns {
            let ty = match col {
                Col::I64(_) => DUCKDB_TYPE_DUCKDB_TYPE_BIGINT,
                Col::F64(_) => DUCKDB_TYPE_DUCKDB_TYPE_DOUBLE,
                Col::Str(_) => DUCKDB_TYPE_DUCKDB_TYPE_VARCHAR,
            };
            let mut t = duckdb_create_logical_type(ty);
            let c = CString::new(name.as_str()).unwrap_or_default();
            duckdb_bind_add_result_column(info, c.as_ptr(), t);
            duckdb_destroy_logical_type(&mut t);
        }
        duckdb_bind_set_cardinality(info, rows.rows() as u64, true);
        duckdb_bind_set_bind_data(
            info,
            Box::into_raw(Box::new(Bind { rows })) as *mut c_void,
            Some(destroy::<Bind>),
        );
    }
}

unsafe extern "C" fn init(info: duckdb_init_info) {
    unsafe {
        duckdb_init_set_max_threads(info, 1);
        duckdb_init_set_init_data(
            info,
            Box::into_raw(Box::new(Init {
                offset: Mutex::new(0),
            })) as *mut c_void,
            Some(destroy::<Init>),
        );
    }
}

unsafe extern "C" fn function(info: duckdb_function_info, output: duckdb_data_chunk) {
    unsafe {
        let b = &*(duckdb_function_get_bind_data(info) as *const Bind);
        let st = &*(duckdb_function_get_init_data(info) as *const Init);
        let mut off = st.offset.lock().unwrap();
        let total = b.rows.rows();
        let n = (total - *off).min(duckdb_vector_size() as usize);
        for (c, (_, col)) in b.rows.columns.iter().enumerate() {
            let v = duckdb_data_chunk_get_vector(output, c as u64);
            match col {
                Col::I64(x) => {
                    std::ptr::copy_nonoverlapping(
                        x[*off..].as_ptr(),
                        duckdb_vector_get_data(v) as *mut i64,
                        n,
                    );
                }
                Col::F64(x) => {
                    std::ptr::copy_nonoverlapping(
                        x[*off..].as_ptr(),
                        duckdb_vector_get_data(v) as *mut f64,
                        n,
                    );
                }
                Col::Str(x) => {
                    for (i, s) in x[*off..*off + n].iter().enumerate() {
                        duckdb_vector_assign_string_element_len(
                            v,
                            i as u64,
                            s.as_ptr() as *const _,
                            s.len() as u64,
                        );
                    }
                }
            }
        }
        *off += n;
        duckdb_data_chunk_set_size(output, n as u64);
    }
}

/// Register `__geosquare_rows(id BIGINT)` on a connection.
pub unsafe fn register_function(con: duckdb_connection) -> Result<(), Box<dyn std::error::Error>> {
    unsafe {
        let mut tf = duckdb_create_table_function();
        let name = CString::new("__geosquare_rows")?;
        duckdb_table_function_set_name(tf, name.as_ptr());
        let mut t = duckdb_create_logical_type(DUCKDB_TYPE_DUCKDB_TYPE_BIGINT);
        duckdb_table_function_add_parameter(tf, t);
        duckdb_destroy_logical_type(&mut t);
        duckdb_table_function_set_bind(tf, Some(bind));
        duckdb_table_function_set_init(tf, Some(init));
        duckdb_table_function_set_function(tf, Some(function));
        let st = duckdb_register_table_function(con, tf);
        duckdb_destroy_table_function(&mut tf);
        if st != duckdb_state_DuckDBSuccess {
            return Err("could not register __geosquare_rows".into());
        }
        Ok(())
    }
}
