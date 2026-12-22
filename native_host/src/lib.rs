//! Native non-Redis host for FalkorDB's `graph` crate.

pub mod api;
pub mod bulk;
pub mod browser;
mod client;
pub mod dashboard;
pub mod diagnostics;
pub mod file_import;
pub mod mcp;
mod oauth_grants;
pub mod property_index;
pub mod query_scheduler;
pub mod range_index;
pub mod rdb_file;
pub mod redis_dump;
pub mod server;
pub mod native_config;
pub mod udf_store;
pub mod plugin_host;
pub mod snapshot;
pub mod slowlog;
pub mod wal;
pub mod wire;

use std::{ffi::c_void, path::Path, sync::Arc, time::{Duration, Instant}};

use graph::{
    effects::{
        EffectsBuffer, EffectsPayload,
        announce::{AnnouncedConstraint, SchemaBaseline},
    },
    entity_type::EntityType,
    graph::{
        constraint::{ConstraintStatus, ConstraintType},
        graph::{Plan, NODE_CREATION_BUFFER},
        graphblas::matrix,
        mvcc_graph::MvccGraph,
    },
    locks::WriteEscalation,
    planner::IR,
    runtime::{
        functions::{init_functions, init_udf_functions},
        runtime::{QueryStatistics, ResultSummary, Runtime},
    },
};
use orx_tree::{Collection, Dfs, NodeRef};
use parking_lot::{Mutex, MutexGuard, RwLock};
use query_scheduler::{QueryMode, QueryPermit};
use slowlog::{SlowLog, SlowLogEntry};
use wal::Wal;
use wire::WireValue;

unsafe extern "C" {
    fn malloc(size: usize) -> *mut c_void;
    fn calloc(count: usize, size: usize) -> *mut c_void;
    fn realloc(ptr: *mut c_void, size: usize) -> *mut c_void;
    fn free(ptr: *mut c_void);
}

pub struct Engine {
    _private: (),
}

impl Engine {
    pub fn init() -> Result<Self, String> {
        matrix::init(Some(malloc), Some(calloc), Some(realloc), Some(free))?;
        init_functions()
            .map_err(|_| "FalkorDB built-in function registry was already initialized".to_string())?;
        init_udf_functions();
        graph::udf::init_udf_repo();
        graph::thread_id::set_main_thread();

        let threads = std::thread::available_parallelism()
            .map_or(4, std::num::NonZeroUsize::get);
        let _ = graph::threadpool::init_thread_pool(threads);

        NODE_CREATION_BUFFER.store(16_384, std::sync::atomic::Ordering::Relaxed);
        Ok(Self { _private: () })
    }
}

/// Initializes the engine once for the whole test binary. Tests that open a
/// `GraphCatalog` or run queries need the function and UDF registries; the
/// engine is process-global and deliberately never torn down here, because
/// tests run concurrently on several threads.
#[cfg(test)]
pub(crate) fn init_engine_for_tests() {
    static ENGINE: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    ENGINE.get_or_init(|| {
        let engine = Engine::init().expect("engine init for tests");
        std::mem::forget(engine);
    });
}

impl Drop for Engine {
    fn drop(&mut self) {
        graph::threadpool::shutdown();
        matrix::shutdown();
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SchemaSummary {
    pub labels: usize,
    pub relationship_types: usize,
    pub property_keys: usize,
    pub index_definitions: usize,
    pub constraints: usize,
    pub schema_version: u64,
}

#[derive(Debug)]
pub struct QueryOutput {
    pub columns: Vec<String>,
    /// Typed values used by the RESP/FalkorDB network compatibility layer.
    pub wire_rows: Vec<Vec<WireValue>>,
    pub stats: OutputStats,
    pub graph_version: u64,
}

#[derive(Debug, Default)]
pub struct OutputStats {
    pub labels_added: usize,
    pub labels_removed: usize,
    pub nodes_created: u64,
    pub relationships_created: usize,
    pub nodes_deleted: u64,
    pub relationships_deleted: usize,
    pub properties_set: usize,
    pub properties_removed: usize,
    pub indexes_created: usize,
    pub indexes_dropped: usize,
    pub execution_time_ms: f64,
    pub cached: bool,
}

impl From<&QueryStatistics> for OutputStats {
    fn from(s: &QueryStatistics) -> Self {
        Self {
            labels_added: s.labels_added,
            labels_removed: s.labels_removed,
            nodes_created: s.nodes_created,
            relationships_created: s.relationships_created,
            nodes_deleted: s.nodes_deleted,
            relationships_deleted: s.relationships_deleted,
            properties_set: s.properties_set,
            properties_removed: s.properties_removed,
            indexes_created: s.indexes_created,
            indexes_dropped: s.indexes_dropped,
            execution_time_ms: s.execution_time,
            cached: s.cached,
        }
    }
}

struct ReadOnlyEscalation;

impl WriteEscalation for ReadOnlyEscalation {
    fn upgrade_to_write(&self) -> Result<(), String> {
        Err("native host: a read query attempted to escalate to write".to_string())
    }
}

/// Write-side escalation for a query that already holds the graph's writer slot: there is nothing left to acquire, because
/// readers run on versions of their own, indexes included. It only records that the query did write.
#[derive(Default)]
struct WriterEscalation {
    crossed: std::cell::Cell<bool>,
}

impl WriterEscalation {
    fn crossed(&self) -> bool {
        self.crossed.get()
    }
}

impl WriteEscalation for WriterEscalation {
    fn upgrade_to_write(&self) -> Result<(), String> {
        self.crossed.set(true);
        Ok(())
    }
}

pub struct PreparedFalkorImport {
    graph: graph::graph::graph::Graph,
}

pub struct NativeGraph {
    /// The current version. Held only to take it (readers) or to replace it (a commit): never while a query runs.
    inner: RwLock<MvccGraph>,
    /// The writer slot: one write at a time builds the next version. Readers never take it.
    writer: Mutex<()>,
    /// One checkpoint at a time. Taken before the writer slot by whoever needs both.
    checkpointing: Mutex<()>,
    /// The last memory report, with the version and the sample count it is for.
    memory_report: Mutex<Option<(u64, usize, graph::graph::graph::MemoryUsageReport)>>,
    name: String,
    wal: Option<Wal>,
    import_folder: String,
    result_set_size: i64,
    timeout_ms: Option<u64>,
    slow_log: SlowLog,
}

/// The writer slot of a graph, held. A write builds its version from the current one and publishes it at the end; readers go
/// on taking the current version meanwhile, and the ones that hold it keep it for as long as they run.
struct Writer<'a> {
    graph: &'a RwLock<MvccGraph>,
    _slot: MutexGuard<'a, ()>,
}

impl Writer<'_> {
    fn read(&self) -> SharedGraph {
        self.graph.read().read()
    }

    fn write(&self) -> Option<SharedGraph> {
        self.graph.read().write()
    }

    fn commit(&self, version: SharedGraph) {
        self.graph.write().commit(version);
    }

    fn rollback(&self) {
        self.graph.read().rollback();
    }
}

type SharedGraph = Arc<atomic_refcell::AtomicRefCell<graph::graph::graph::Graph>>;

impl NativeGraph {
    fn writer(&self) -> Writer<'_> {
        Writer { _slot: self.writer.lock(), graph: &self.inner }
    }

    /// The current version. Whatever is written later, it stays as it is.
    fn current(&self) -> SharedGraph {
        self.inner.read().read()
    }

    pub fn new(name: &str) -> Self {
        Self {
            inner: RwLock::new(MvccGraph::new(16_384, 16_384, 25, name)),
            writer: Mutex::new(()),
            checkpointing: Mutex::new(()),
            memory_report: Mutex::new(None),
            name: name.to_string(),
            wal: None,
            import_folder: String::new(),
            result_set_size: -1,
            timeout_ms: None,
            slow_log: SlowLog::new(),
        }
    }

    /// Open a standalone graph backed by a durable effects WAL.
    ///
    /// Recovery replays FalkorDB's deterministic GRAPH.EFFECT payloads rather
    /// than re-running Cypher text, so transaction-time/random expressions are
    /// not re-evaluated after restart.
    pub fn open_persistent(
        name: &str,
        wal_path: impl AsRef<Path>,
    ) -> Result<Self, String> {
        let wal_path = wal_path.as_ref().to_path_buf();
        let loaded_snapshot = snapshot::load_latest(&wal_path, name)?;
        let has_snapshot = loaded_snapshot.is_some();
        let snapshot_sequence = loaded_snapshot
            .as_ref()
            .map_or(0, |snapshot| snapshot.sequence);

        let (wal, records) = Wal::open_after(&wal_path, snapshot_sequence)?;
        let mut mvcc = if let Some(snapshot) = loaded_snapshot {
            MvccGraph::from_graph(snapshot.graph)
        } else {
            MvccGraph::new(16_384, 16_384, 25, name)
        };

        let replay: Vec<_> = records
            .iter()
            .filter(|record| record.sequence > snapshot_sequence)
            .collect();

        if !replay.is_empty() {
            let private = mvcc
                .write()
                .ok_or_else(|| "native host: failed to claim MVCC writer during recovery".to_string())?;

            {
                let mut graph = private.borrow_mut();
                for record in replay {
                    if record.key.as_slice() != name.as_bytes() {
                        return Err(format!(
                            "WAL sequence {} belongs to graph {:?}, expected {:?}",
                            record.sequence,
                            String::from_utf8_lossy(&record.key),
                            name
                        ));
                    }
                    EffectsPayload::apply(&mut graph, &record.payload).map_err(|e| {
                        format!("WAL recovery failed at sequence {}: {e}", record.sequence)
                    })?;
                }
            }

            mvcc.commit(Arc::clone(&private));
            wait_for_recovered_indexes(&mvcc, Duration::from_secs(60))?;

            // Effects replay uses FalkorDB's normal asynchronous CREATE INDEX
            // path. Multiple index-DDL records for the same label can cause
            // generation-safe population workers to cancel one another; once
            // every worker has released its ticket (pending == 0), perform one
            // deterministic final population from the fully replayed graph.
            //
            // The native Windows index store is id-keyed and ADD_REPLACE
            // semantics make this pass idempotent: documents already populated
            // by a background worker are replaced, while any index whose worker
            // exited without populating is filled here. This keeps WAL recovery
            // deterministic without re-introducing the snapshot progress-counter
            // hang fixed by the pending-only readiness predicate.
            private.borrow().populate_indexes_sync();
        } else if has_snapshot {
            // MvccGraph::from_graph does not perform a commit, so publish the
            // restored graph Arc into its indexers explicitly for subsequent
            // background index work. Sequence 0 is valid for an imported
            // upstream GRAPH.RESTORE payload, so key this on snapshot presence
            // rather than sequence > 0.
            let committed = mvcc.read();
            committed.borrow().set_indexer_graph(Arc::clone(&committed));
        }

        Ok(Self {
            inner: RwLock::new(mvcc),
            writer: Mutex::new(()),
            checkpointing: Mutex::new(()),
            memory_report: Mutex::new(None),
            name: name.to_string(),
            wal: Some(wal),
            import_folder: String::new(),
            result_set_size: -1,
            timeout_ms: None,
            slow_log: SlowLog::new(),
        })
    }

    /// Export the current committed graph in FalkorDB's upstream v19
    /// single-key GRAPH.RESTORE payload format.
    #[must_use]
    pub fn export_falkordb_v19_payload(&self) -> Vec<u8> {
        let committed = self.current();
        let graph = committed.borrow();
        snapshot::save_falkordb_v19_payload(&graph, &self.name)
    }

    /// Fully decode and validate an upstream FalkorDB v19 payload without
    /// touching destination persistence. RESTORE REPLACE uses this phase so a
    /// corrupt-but-well-framed Redis DUMP cannot destroy the existing graph.
    pub fn prepare_falkordb_v19_payload(
        name: &str,
        payload: &[u8],
    ) -> Result<PreparedFalkorImport, String> {
        Ok(PreparedFalkorImport {
            graph: snapshot::load_falkordb_v19_payload(payload, name)?,
        })
    }

    /// Persist a graph that has already passed the complete v19 decoder.
    pub fn restore_prepared_falkordb(
        name: &str,
        wal_path: impl AsRef<Path>,
        prepared: PreparedFalkorImport,
    ) -> Result<Self, String> {
        let wal_path = wal_path.as_ref().to_path_buf();

        if wal_path.exists() {
            return Err(format!(
                "destination graph storage already exists: {}",
                wal_path.display()
            ));
        }
        if snapshot::load_latest(&wal_path, name)?.is_some() {
            return Err(format!(
                "destination graph checkpoint already exists for {name:?}"
            ));
        }

        let graph = prepared.graph;
        if let Some(parent) = wal_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create graph storage directory {}: {e}", parent.display()))?;
        }

        // Sequence 0 means the checkpoint is the imported baseline and the
        // first native mutation starts at WAL sequence 1. The checkpoint is
        // published before the WAL is created, so a crash in between leaves
        // a complete graph (startup finds it by its checkpoint) rather than
        // an empty WAL that makes the name look taken.
        let checkpoint = snapshot::write_checkpoint(&wal_path, name, 0, &graph)?;
        if let Err(err) = std::fs::File::create(&wal_path) {
            let _ = std::fs::remove_file(&checkpoint);
            return Err(format!("create imported graph WAL {}: {e}", wal_path.display(), e = err));
        }

        match Self::open_persistent(name, &wal_path) {
            Ok(graph) => Ok(graph),
            Err(err) => {
                let _ = std::fs::remove_file(&wal_path);
                let _ = std::fs::remove_file(&checkpoint);
                Err(err)
            }
        }
    }

    /// Install an upstream FalkorDB v19 GRAPH.RESTORE payload as a durable
    /// native graph. The import is a one-time conversion: after this returns,
    /// normal native checkpoints/WAL provide durability.
    pub fn restore_falkordb_v19_payload(
        name: &str,
        wal_path: impl AsRef<Path>,
        payload: &[u8],
    ) -> Result<Self, String> {
        let prepared = Self::prepare_falkordb_v19_payload(name, payload)?;
        Self::restore_prepared_falkordb(name, wal_path, prepared)
    }


    /// Create a durable full-graph checkpoint and compact all WAL history that
    /// the checkpoint contains. The graph stays query-consistent throughout:
    /// it writes out one version while queries and writes go on.
    pub fn checkpoint(&self) -> Result<std::path::PathBuf, String> {
        let wal = self
            .wal
            .as_ref()
            .ok_or_else(|| "native host: checkpoint requires a persistent graph".to_string())?;

        let _one = self.checkpointing.lock();
        // The writer slot is held only to take a version and the log position that belongs to it. The version is written out
        // without it: queries, writes included, go on while a large graph goes to disk (it used to hold up all of them).
        // Writes made meanwhile are in the log after `sequence`, which `reset_after` keeps.
        let (committed, sequence) = self.version_and_sequence(wal);

        let path = {
            let graph = committed.borrow();
            snapshot::write_checkpoint(wal.path(), &self.name, sequence, &graph)?
        };

        // The checkpoint is durable before any WAL bytes are discarded. A
        // crash before this line leaves the old full WAL; a crash after it can
        // recover from the checkpoint plus any subsequent absolute-sequence
        // frames. Recovery accepts a WAL that still overlaps the checkpoint,
        // so a failed truncation only costs disk space and is retried by the
        // next checkpoint — it must not be reported as a failed checkpoint.
        if let Err(err) = wal.reset_after(sequence) {
            eprintln!(
                "FalkorDB native checkpoint {:?}: checkpoint {sequence} is durable but WAL compaction failed (will retry next checkpoint): {err}",
                self.name
            );
        }
        snapshot::cleanup_old_checkpoints(wal.path(), 2)?;

        Ok(path)
    }


    /// The current version and the sequence of the last log record it contains.
    fn version_and_sequence(&self, wal: &Wal) -> (SharedGraph, u64) {
        let writer = self.writer();
        (writer.read(), wal.last_sequence())
    }

    /// The sequence of the last record in the graph's log; 0 for a graph without one.
    #[must_use]
    pub fn log_sequence(&self) -> u64 {
        self.wal.as_ref().map_or(0, Wal::last_sequence)
    }

    pub fn wal_len(&self) -> Result<u64, String> {
        let wal = self
            .wal
            .as_ref()
            .ok_or_else(|| "native host: WAL length requires a persistent graph".to_string())?;
        std::fs::metadata(wal.path())
            .map(|meta| meta.len())
            .map_err(|e| format!("stat WAL {}: {e}", wal.path().display()))
    }


    /// Constant-time live graph cardinalities and version, read from the
    /// committed graph snapshot without planning or executing Cypher.
    pub fn cardinality_and_version(&self) -> (u64, u64, u64) {
        let committed = self.current();
        let graph = committed.borrow();
        (graph.node_count(), graph.relationship_count(), graph.version)
    }

    /// Lightweight schema cardinalities from the committed graph snapshot.
    /// This avoids planning multiple db.* introspection procedures merely to
    /// populate status/monitoring surfaces.
    pub fn schema_summary(&self) -> SchemaSummary {
        let committed = self.current();
        let graph = committed.borrow();
        SchemaSummary {
            labels: graph.get_labels().len(),
            relationship_types: graph.get_types().len(),
            property_keys: graph.build_global_attrs().len(),
            index_definitions: graph.index_info().len(),
            constraints: graph.constraints().len(),
            schema_version: graph.schema_version,
        }
    }

    pub fn memory_usage_report(
        &self,
        samples: usize,
    ) -> graph::graph::graph::MemoryUsageReport {
        // it walks every node, and a version does not change: one report for each version is enough
        let committed = self.current();
        let version = committed.borrow().version;
        let mut kept = self.memory_report.lock();
        if let Some((v, n, report)) = kept.as_ref()
            && (*v, *n) == (version, samples)
        {
            return report.clone();
        }
        let report = committed.borrow().memory_usage_report(samples);
        *kept = Some((version, samples, report.clone()));
        report
    }

    /// Apply an upstream-compatible GRAPH.BULK batch with a durable checkpoint boundary.
    pub fn bulk_insert(&self, request: &bulk::BulkRequest) -> Result<String, String> {
        let _permit = QueryPermit::acquire(&self.name, "GRAPH.BULK", QueryMode::Write)?;
        let _one = self.checkpointing.lock();     // a bulk insert is made durable by a checkpoint of its own
        let host_guard = self.writer();
        release_claim_on_error(&host_guard, |host_guard| {
            self.bulk_insert_locked(host_guard, request)
        })
    }

    fn bulk_insert_locked(
        &self,
        host_guard: &Writer<'_>,
        request: &bulk::BulkRequest,
    ) -> Result<String, String> {
        let private = host_guard
            .write()
            .ok_or_else(|| "native host: another MVCC write is in progress".to_string())?;

        let mut docs = {
            let mut graph = private.borrow_mut();
            match bulk::apply(&mut graph, request) {
                Ok(docs) => docs,
                Err(err) => {
                    drop(graph);
                    host_guard.rollback();
                    return Err(format!("ERR bulk insert failed: {err}"));
                }
            }
        };

        let mut checkpoint_sequence = None;
        if let Some(wal) = &self.wal {
            let sequence = wal.last_sequence().saturating_add(1);
            let staged = {
                let graph = private.borrow();
                match snapshot::stage_checkpoint(wal.path(), &self.name, sequence, &graph) {
                    Ok(staged) => staged,
                    Err(err) => {
                        drop(graph);
                        host_guard.rollback();
                        return Err(err);
                    }
                }
            };

            let marker_sequence = match wal.append_checkpoint_marker(self.name.as_bytes()) {
                Ok(sequence) => sequence,
                Err(err) => {
                    snapshot::abort_staged_checkpoint(staged);
                    host_guard.rollback();
                    return Err(err);
                }
            };
            debug_assert_eq!(marker_sequence, sequence);

            if let Err(err) = snapshot::publish_staged_checkpoint(staged) {
                host_guard.rollback();
                return Err(err);
            }
            checkpoint_sequence = Some(sequence);
        }

        {
            let mut graph = private.borrow_mut();
            docs.publish(&mut graph);
            drop(graph);
            host_guard.commit(Arc::clone(&private));
        }

        if let (Some(wal), Some(sequence)) = (&self.wal, checkpoint_sequence) {
            if let Err(err) = wal.reset_after(sequence) {
                eprintln!("FalkorDB native GRAPH.BULK: WAL compaction after checkpoint failed: {err}");
            } else if let Err(err) = snapshot::cleanup_old_checkpoints(wal.path(), 2) {
                eprintln!("FalkorDB native GRAPH.BULK: old checkpoint cleanup failed: {err}");
            }
        }

        Ok(format!(
            "{} nodes created, {} relations created",
            request.node_count, request.edge_count
        ))
    }

    pub fn query(&self, cypher: &str) -> Result<QueryOutput, String> {
        self.query_with_timeout(cypher, None)
    }

    pub fn query_with_timeout(
        &self,
        cypher: &str,
        per_query_timeout: Option<i64>,
    ) -> Result<QueryOutput, String> {
        let mut breadcrumb = diagnostics::start_query(&self.name, cypher, "QUERY");
        let wall = Instant::now();
        let is_write = {
            let snapshot = self.current();
            let plan = {
                let graph_ref = snapshot.borrow();
                graph_ref.get_plan(cypher)?
            };
            plan_is_write(&plan)
        };

        let timeout_ms = native_config::effective_timeout(per_query_timeout, is_write)?;
        let result = if is_write {
            let _permit = QueryPermit::acquire(&self.name, cypher, QueryMode::Write)?;
            self.execute_write(cypher, timeout_ms)
        } else {
            let _permit = QueryPermit::acquire(&self.name, cypher, QueryMode::Read)?;
            let snapshot = self.current();
            let plan = {
                let graph_ref = snapshot.borrow();
                graph_ref.get_plan(cypher)?
            };
            self.execute_read(snapshot, plan, timeout_ms)
        };

        if result.is_ok() {
            self.slow_log
                .add("GRAPH.QUERY", cypher, wall.elapsed().as_secs_f64() * 1000.0);
        }
        breadcrumb.complete(result.is_ok());
        result
    }

    /// Execute a query under the GRAPH.RO_QUERY contract.
    ///
    /// Write plans are rejected before runtime execution, matching FalkorDB's
    /// read-only network command semantics.
    pub fn query_read_only(&self, cypher: &str) -> Result<QueryOutput, String> {
        self.query_read_only_with_timeout(cypher, None)
    }

    pub fn query_read_only_with_timeout(
        &self,
        cypher: &str,
        per_query_timeout: Option<i64>,
    ) -> Result<QueryOutput, String> {
        let mut breadcrumb = diagnostics::start_query(&self.name, cypher, "READ");
        let wall = Instant::now();
        {
            let snapshot = self.current();
            let plan = {
                let graph_ref = snapshot.borrow();
                graph_ref.get_plan(cypher)?
            };
            if plan_is_write(&plan) {
                return Err("Read only query cannot perform writes".to_string());
            }
        }

        let _permit = QueryPermit::acquire(&self.name, cypher, QueryMode::Read)?;
        let snapshot = self.current();
        let plan = {
            let graph_ref = snapshot.borrow();
            graph_ref.get_plan(cypher)?
        };
        debug_assert!(!plan_is_write(&plan));
        let timeout_ms = native_config::effective_timeout(per_query_timeout, false)?;
        let result = self.execute_read(snapshot, plan, timeout_ms);
        if result.is_ok() {
            self.slow_log
                .add("GRAPH.RO_QUERY", cypher, wall.elapsed().as_secs_f64() * 1000.0);
        }
        breadcrumb.complete(result.is_ok());
        result
    }

    pub fn schema_version(&self) -> u64 {
        let committed = self.current();
        committed.borrow().schema_version
    }

    pub fn slowlog_entries(&self) -> Vec<SlowLogEntry> {
        self.slow_log.entries()
    }

    pub fn slowlog_reset(&self) {
        self.slow_log.reset();
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn copy_persistent(
        &self,
        destination_name: &str,
        destination_wal: impl AsRef<Path>,
    ) -> Result<Self, String> {
        let destination_wal = destination_wal.as_ref();
        if destination_wal.exists()
            && std::fs::metadata(destination_wal)
                .map_err(|e| format!("inspect destination WAL {}: {e}", destination_wal.display()))?
                .len()
                != 0
        {
            return Err("destination key already exists".to_string());
        }

        let source_wal = self
            .wal
            .as_ref()
            .ok_or_else(|| "native host: GRAPH.COPY requires a persistent source graph".to_string())?;
        let (committed, sequence) = self.version_and_sequence(source_wal);

        // Copy the current committed graph, not merely the current WAL. The WAL
        // may have been compacted after a checkpoint, so its remaining frames
        // are not necessarily the graph's full history.
        {
            let graph = committed.borrow();
            snapshot::write_checkpoint(
                destination_wal,
                destination_name,
                sequence,
                &graph,
            )?;
        }
        drop(committed);

        Self::open_persistent(destination_name, destination_wal)
    }


    pub fn mutate_constraint(
        &self,
        create: bool,
        constraint_type: ConstraintType,
        entity_type: EntityType,
        label: &str,
        properties: &[String],
    ) -> Result<(), String> {
        if properties.is_empty() {
            return Err("constraint must include at least one property".to_string());
        }

        let host_guard = self.writer();
        release_claim_on_error(
            &host_guard,
            |host_guard| {
                self.mutate_constraint_locked(
                    host_guard,
                    create,
                    constraint_type,
                    entity_type,
                    label,
                    properties,
                )
            },
        )
    }

    fn mutate_constraint_locked(
        &self,
        host_guard: &Writer<'_>,
        create: bool,
        constraint_type: ConstraintType,
        entity_type: EntityType,
        label: &str,
        properties: &[String],
    ) -> Result<(), String> {
        let private = host_guard
            .write()
            .ok_or_else(|| "native host: another MVCC write is in progress".to_string())?;

        let label_arc = Arc::new(label.to_string());
        let property_arcs: Vec<Arc<String>> = properties
            .iter()
            .cloned()
            .map(Arc::new)
            .collect();

        let mut graph = private.borrow_mut();
        let baseline = SchemaBaseline::of(&graph);

        let status = if create {
            graph.create_constraint(
                constraint_type,
                entity_type,
                &label_arc,
                &property_arcs,
            )?;

            // The Redis host settles large constraints asynchronously. The
            // standalone host validates them before publishing so a successful
            // command never leaves an unenforced constraint stranded.
            graph.validate_pending_constraints();

            match entity_type {
                EntityType::Node => {
                    graph.get_label_id_mut(&label_arc);
                }
                EntityType::Relationship => {
                    graph.get_type_id_mut(&label_arc);
                }
            }
            for property in &property_arcs {
                graph.add_node_attribute_name(property);
            }

            graph
                .constraints()
                .iter()
                .find(|constraint| {
                    constraint.matches(
                        &constraint_type,
                        &entity_type,
                        label,
                        &property_arcs,
                    )
                })
                .map(|constraint| constraint.status)
                .ok_or_else(|| "constraint creation did not produce a constraint".to_string())?
        } else {
            graph.drop_constraint(
                &constraint_type,
                &entity_type,
                label,
                &property_arcs,
            )?;
            ConstraintStatus::Operational
        };

        let mut effects = EffectsBuffer::new();
        effects.build_constraint(
            &graph,
            create,
            &AnnouncedConstraint {
                ct: constraint_type,
                entity_type,
                status: create.then_some(status),
                label,
                properties: &property_arcs,
            },
            &baseline,
        )?;
        drop(graph);

        if let Some(wal) = &self.wal {
            if let Err(err) = wal.append_effects(effects, self.name.as_bytes()) {
                host_guard.rollback();
                return Err(err);
            }
        }

        host_guard.commit(Arc::clone(&private));
        Ok(())
    }


    pub fn explain(&self, cypher: &str) -> Result<Vec<String>, String> {
        let snapshot = self.current();
        let plan = {
            let graph_ref = snapshot.borrow();
            graph_ref.get_plan(cypher)?.plan
        };

        Ok(plan
            .root()
            .indices::<Dfs>()
            .map(|idx| {
                let node = plan.node(idx);
                format!("{}{}", " ".repeat(node.depth() * 4), node.data())
            })
            .collect())
    }

    pub fn profile(&self, cypher: &str) -> Result<Vec<String>, String> {
        let wall = Instant::now();
        let is_write = {
            let snapshot = self.current();
            let plan = {
                let graph_ref = snapshot.borrow();
                graph_ref.get_plan(cypher)?
            };
            plan_is_write(&plan)
        };

        let result = if is_write {
            let _permit = QueryPermit::acquire(&self.name, cypher, QueryMode::Write)?;
            self.execute_write_profile(cypher, native_config::effective_timeout(None, true)?)
        } else {
            let _permit = QueryPermit::acquire(&self.name, cypher, QueryMode::Read)?;
            let (snapshot, plan) = {
                let snapshot = self.current();
                let plan = {
                    let graph_ref = snapshot.borrow();
                    graph_ref.get_plan(cypher)?
                };
                (snapshot, plan)
            };
            self.execute_read_profile(
                snapshot,
                plan,
                native_config::effective_timeout(None, false)?,
            )
        };

        if result.is_ok() {
            self.slow_log
                .add("GRAPH.PROFILE", cypher, wall.elapsed().as_secs_f64() * 1000.0);
        }
        result
    }

    fn execute_read_profile(
        &self,
        snapshot: Arc<atomic_refcell::AtomicRefCell<graph::graph::graph::Graph>>,
        Plan {
            plan,
            parameters,
            ..
        }: Plan,
        timeout_ms: Option<u64>,
    ) -> Result<Vec<String>, String> {
        let lock = ReadOnlyEscalation;
        let runtime = Runtime::new(
            snapshot,
            parameters,
            false,
            plan,
            false,
            native_config::runtime_config().import_folder,
            native_config::runtime_config().result_set_size,
            true,
            timeout_ms,
            native_config::runtime_config().query_mem_capacity,
            None,
            &lock,
        );
        let _ = runtime.query()?;
        Ok(format_profile(&runtime))
    }

    fn execute_write_profile(
        &self,
        cypher: &str,
        timeout_ms: Option<u64>,
    ) -> Result<Vec<String>, String> {
        let host_guard = self.writer();
        release_claim_on_error(&host_guard, |host_guard| {
            self.execute_write_profile_locked(host_guard, cypher, timeout_ms)
        })
    }

    fn execute_write_profile_locked(
        &self,
        host_guard: &Writer<'_>,
        cypher: &str,
        timeout_ms: Option<u64>,
    ) -> Result<Vec<String>, String> {

        let Plan {
            plan,
            parameters,
            ..
        } = {
            let committed = host_guard.read();
            let graph_ref = committed.borrow();
            graph_ref.get_plan(cypher)?
        };

        let private = host_guard
            .write()
            .ok_or_else(|| "native host: another MVCC write is in progress".to_string())?;

        let escalation = WriterEscalation::default();
        let runtime = Runtime::new(
            Arc::clone(&private),
            parameters,
            true,
            plan,
            false,
            native_config::runtime_config().import_folder,
            native_config::runtime_config().result_set_size,
            true,
            timeout_ms,
            native_config::runtime_config().query_mem_capacity,
            None,
            &escalation,
        );
        runtime.build_effects.set(self.wal.is_some());

        let result = match runtime.query() {
            Ok(result) => result,
            Err(err) => {
                host_guard.rollback();
                return Err(err);
            }
        };

        let modified = query_modified(&runtime, &result.stats);
        let lines = format_profile(&runtime);
        drop(result);

        if escalation.crossed() {
            if modified
                && let Some(wal) = &self.wal
            {
                // Nothing reached the effects stream (e.g. `OPTIONAL MATCH
                // (n:Missing) SET n:L` only registers a label name). The WAL
                // would hold nothing, so publishing the private version would
                // leave memory ahead of disk; discard it instead. The graph's
                // data is unchanged either way.
                let Some(effects) = runtime.effects_buffer.borrow_mut().take() else {
                    host_guard.rollback();
                    return Ok(lines);
                };

                if let Err(err) = wal.append_effects(effects, self.name.as_bytes()) {
                    host_guard.rollback();
                    return Err(err);
                }
            }
            host_guard.commit(Arc::clone(&private));
        } else {
            host_guard.rollback();
        }

        Ok(lines)
    }

    fn execute_read(
        &self,
        snapshot: Arc<atomic_refcell::AtomicRefCell<graph::graph::graph::Graph>>,
        Plan {
            plan,
            cached,
            parameters,
            ..
        }: Plan,
        timeout_ms: Option<u64>,
    ) -> Result<QueryOutput, String> {
        let lock = ReadOnlyEscalation;
        let runtime = Runtime::new(
            snapshot,
            parameters,
            false,
            plan,
            false,
            native_config::runtime_config().import_folder,
            native_config::runtime_config().result_set_size,
            false,
            timeout_ms,
            native_config::runtime_config().query_mem_capacity,
            None,
            &lock,
        );

        diagnostics::mark_stage("runtime_read");
        let mut result = runtime.query()?;
        result.stats.cached = cached;
        diagnostics::mark_stage("capture_read");
        capture_output(&runtime, &result)
    }

    fn execute_write(
        &self,
        cypher: &str,
        timeout_ms: Option<u64>,
    ) -> Result<QueryOutput, String> {
        let host_guard = self.writer();
        release_claim_on_error(&host_guard, |host_guard| {
            self.execute_write_locked(host_guard, cypher, timeout_ms)
        })
    }

    fn execute_write_locked(
        &self,
        host_guard: &Writer<'_>,
        cypher: &str,
        timeout_ms: Option<u64>,
    ) -> Result<QueryOutput, String> {

        let Plan {
            plan,
            cached,
            parameters,
            ..
        } = {
            let committed = host_guard.read();
            let graph_ref = committed.borrow();
            graph_ref.get_plan(cypher)?
        };

        debug_assert!(plan.iter().any(|n| matches!(
            n,
            IR::Commit | IR::CreateIndex { .. } | IR::DropIndex { .. }
        )));

        let private = host_guard
            .write()
            .ok_or_else(|| "native host: another MVCC write is in progress".to_string())?;

        let escalation = WriterEscalation::default();
        let runtime = Runtime::new(
            Arc::clone(&private),
            parameters,
            true,
            plan,
            false,
            native_config::runtime_config().import_folder,
            native_config::runtime_config().result_set_size,
            false,
            timeout_ms,
            native_config::runtime_config().query_mem_capacity,
            None,
            &escalation,
        );
        runtime.build_effects.set(self.wal.is_some());

        diagnostics::mark_stage("runtime_write");
        let mut result = match runtime.query() {
            Ok(result) => result,
            Err(err) => {
                host_guard.rollback();
                return Err(err);
            }
        };

        result.stats.cached = cached;
        let modified = query_modified(&runtime, &result.stats);
        diagnostics::mark_stage("capture_write");
        let output = match capture_output(&runtime, &result) {
            Ok(output) => output,
            Err(err) => {
                host_guard.rollback();
                return Err(err);
            }
        };
        drop(result);
        diagnostics::mark_stage("commit_write");

        if escalation.crossed() {
            // Durability order is WAL first, MVCC publication second. A crash
            // can therefore lose an unpublished private version, but can never
            // expose a graph mutation that was not durable.
            if modified
                && let Some(wal) = &self.wal
            {
                // Nothing reached the effects stream (e.g. `OPTIONAL MATCH
                // (n:Missing) SET n:L` only registers a label name). The WAL
                // would hold nothing, so publishing the private version would
                // leave memory ahead of disk; discard it instead. The graph's
                // data is unchanged either way.
                let Some(effects) = runtime.effects_buffer.borrow_mut().take() else {
                    host_guard.rollback();
                    return Ok(output);
                };

                if let Err(err) = wal.append_effects(effects, self.name.as_bytes()) {
                    host_guard.rollback();
                    return Err(err);
                }
            }

            host_guard.commit(Arc::clone(&private));
        } else {
            host_guard.rollback();
        }

        Ok(output)
    }
}

impl NativeGraph {
    /// Run several Cypher statements as ONE all-or-nothing write: every statement runs against the same private MVCC version,
    /// later statements see what earlier ones wrote, and the version is published (and made durable as one WAL payload) only if
    /// every statement succeeds. On any error nothing is published and the index of the failing statement is returned.
    ///
    /// Index and constraint DDL are refused inside a transaction.
    pub fn transaction(&self, cyphers: &[String]) -> Result<Vec<QueryOutput>, (usize, String)> {
        self.transaction_flagged(cyphers, &[])
    }

    /// `transaction` where `read_only[i]` marks statement i as read-only: a write plan there fails the transaction (adv_v23 K2).
    pub fn transaction_flagged(&self, cyphers: &[String], read_only: &[bool]) -> Result<Vec<QueryOutput>, (usize, String)> {
        if cyphers.is_empty() {
            return Ok(Vec::new());
        }
        let mut breadcrumb = diagnostics::start_query(&self.name, "<transaction>", "TXN");
        let timeout_ms = native_config::effective_timeout(None, true).map_err(|e| (0, e))?;
        let _permit = QueryPermit::acquire(&self.name, "<transaction>", QueryMode::Write).map_err(|e| (0, e))?;
        let mut failed_at = 0usize;
        let result = {
            let host_guard = self.writer();
            release_claim_on_error(&host_guard, |host_guard| {
                self.transaction_locked(host_guard, cyphers, read_only, timeout_ms, &mut failed_at)
            })
        };
        breadcrumb.complete(result.is_ok());
        result.map_err(|e| (failed_at, e))
    }

    /// Run several read-only Cypher statements against ONE committed snapshot: every statement sees the same graph version,
    /// whatever is written meanwhile. Write plans are refused (the index of the first one is returned).
    pub fn snapshot_read(&self, cyphers: &[String]) -> Result<Vec<QueryOutput>, (usize, String)> {
        let mut breadcrumb = diagnostics::start_query(&self.name, "<snapshot>", "SNAPSHOT");
        // One permit and one version for the whole batch.
        let _permit = QueryPermit::acquire(&self.name, "<snapshot>", QueryMode::Read).map_err(|e| (0, e))?;
        let snapshot = self.current();
        let mut outputs = Vec::with_capacity(cyphers.len());
        for (i, cypher) in cyphers.iter().enumerate() {
            let timeout_ms = native_config::effective_timeout(None, false).map_err(|e| (i, e))?;
            let plan = {
                let g = snapshot.borrow();
                g.get_plan(cypher).map_err(|e| (i, e))?
            };
            if plan_is_write(&plan) {
                breadcrumb.complete(false);
                return Err((i, "a snapshot read can't contain a write".to_string()));
            }
            match self.execute_read(Arc::clone(&snapshot), plan, timeout_ms) {
                Ok(o) => outputs.push(o),
                Err(e) => {
                    breadcrumb.complete(false);
                    return Err((i, e));
                }
            }
        }
        breadcrumb.complete(true);
        Ok(outputs)
    }

    fn transaction_locked(
        &self,
        host_guard: &Writer<'_>,
        cyphers: &[String],
        read_only: &[bool],
        timeout_ms: Option<u64>,
        failed_at: &mut usize,
    ) -> Result<Vec<QueryOutput>, String> {
        let private = host_guard
            .write()
            .ok_or_else(|| "native host: another MVCC write is in progress".to_string())?;
        let escalation = WriterEscalation::default();
        let mut effects: Option<EffectsBuffer> = None;
        let mut outputs = Vec::with_capacity(cyphers.len());
        let mut modified_any = false;

        // Undo everything: the private version is discarded, and the indexes are as they were before the first statement.
        let abort = |err: String| -> Result<Vec<QueryOutput>, String> {
            host_guard.rollback();
            Err(err)
        };

        for (i, cypher) in cyphers.iter().enumerate() {
            *failed_at = i;
            let planned = {
                let g = private.borrow();
                g.get_plan(cypher)
            };
            let planned = match planned {
                Ok(p) => p,
                Err(err) => return abort(err),
            };
            if planned
                .plan
                .iter()
                .any(|n| matches!(n, IR::CreateIndex { .. } | IR::DropIndex { .. }))
            {
                return abort("index DDL is not allowed inside a transaction".to_string());
            }
            let is_write = plan_is_write(&planned);
            if is_write && read_only.get(i).copied().unwrap_or(false) {
                return abort("Read only query cannot perform writes".to_string());
            }
            let Plan { plan, cached, parameters, .. } = planned;
            let runtime = Runtime::new(
                Arc::clone(&private),
                parameters,
                is_write,
                plan,
                false,
                native_config::runtime_config().import_folder,
                native_config::runtime_config().result_set_size,
                false,
                timeout_ms,
                native_config::runtime_config().query_mem_capacity,
                None,
                &escalation,
            );
            runtime.build_effects.set(self.wal.is_some());
            // one effects payload for the whole transaction: replayed from the WAL as one unit
            if let Some(buf) = effects.take() {
                *runtime.effects_buffer.borrow_mut() = Some(buf);
            }
            let mut result = match runtime.query() {
                Ok(result) => result,
                Err(err) => return abort(err),
            };
            result.stats.cached = cached;
            modified_any |= query_modified(&runtime, &result.stats);
            let output = capture_output(&runtime, &result);
            drop(result);
            effects = runtime.effects_buffer.borrow_mut().take();
            match output {
                Ok(o) => outputs.push(o),
                Err(err) => return abort(err),
            }
        }
        *failed_at = cyphers.len();

        if escalation.crossed() {
            if modified_any
                && let Some(wal) = &self.wal
            {
                let Some(buf) = effects.take() else {
                    // nothing reached the effects stream: the data is unchanged, so publish nothing
                    let _ = abort(String::new());
                    return Ok(outputs);
                };
                if let Err(err) = wal.append_effects(buf, self.name.as_bytes()) {
                    return abort(err);
                }
            }
            host_guard.commit(Arc::clone(&private));
        } else {
            host_guard.rollback();
        }
        Ok(outputs)
    }
}


fn format_profile(runtime: &Runtime<'_>) -> Vec<String> {
    let plan = &runtime.plan;
    let all_ops: Vec<_> = plan.root().indices::<Dfs>().collect();
    let profile_data = runtime.profile_data.borrow();

    all_ops
        .into_iter()
        .filter(|idx| !matches!(plan.node(*idx).data(), IR::Commit))
        .map(|idx| {
            let node = plan.node(idx);
            let mut depth = node.depth();
            let mut cur = idx;
            while let Some(parent) = plan.node(cur).parent() {
                if matches!(parent.data(), IR::Commit) {
                    depth = depth.saturating_sub(1);
                }
                cur = parent.idx();
            }

            let (records, time) = profile_data
                .get(&idx)
                .copied()
                .unwrap_or((0, Duration::ZERO));
            format!(
                "{}{} | Records produced: {records}, Execution time: {:.6} ms",
                "    ".repeat(depth),
                node.data(),
                time.as_secs_f64() * 1000.0
            )
        })
        .collect()
}

fn wait_for_recovered_indexes(
    mvcc: &MvccGraph,
    timeout: Duration,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;

    loop {
        let snapshot = mvcc.read();
        if !snapshot.borrow().is_populating_indexes() {
            return Ok(());
        }
        let infos = snapshot.borrow().index_info();

        // FalkorDB's actual operational predicate is the generation-scoped
        // pending counter. The progress/total pair is informational metadata:
        // synchronous RDB/checkpoint population can finish with pending == 0
        // without advancing that counter, and sparse indexed properties can
        // legitimately produce fewer documents than the label cardinality.
        //
        // Treating progress < total as "not recovered" therefore wedges a
        // correctly rebuilt checkpoint forever (for example pending=0,
        // progress=0/1). Waiting on pending preserves the same readiness
        // contract used by Indexer::is_operational()/enabled().
        let incomplete: Vec<String> = infos
            .iter()
            .filter(|info| info.pending > 0)
            .map(|info| {
                format!(
                    "{}:{} pending={} progress={}/{}",
                    info.entity_type, info.label, info.pending, info.progress, info.total
                )
            })
            .collect();

        if Instant::now() >= deadline {
            return Err(format!(
                "native host: timed out waiting for recovered index population: {}",
                incomplete.join(", ")
            ));
        }

        // Drop the graph snapshot before sleeping so population workers can
        // borrow and update their index stores without unnecessary retention.
        drop(snapshot);
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Runs a write body that may claim the MVCC writer, and clears that claim if
/// the body returns an error by any path.
///
/// `MvccGraph::write()` sets a flag that only `commit` or `rollback` clears;
/// an early `?` that skipped both used to leave the graph rejecting every
/// later write ("another MVCC write is in progress") until restart. The caller
/// holds the graph's writer slot for the whole body, so no other writer can
/// have claimed the flag in between, and `rollback` is idempotent — calling it
/// after a body that already rolled back is a no-op.
///
/// A panic inside the body (an engine bug) is handled the same way and turned
/// into an error: the half-built private version is discarded and the graph
/// stays writable, instead of the connection dying with the claim held.
fn release_claim_on_error<T>(
    host_guard: &Writer<'_>,
    body: impl FnOnce(&Writer<'_>) -> Result<T, String>,
) -> Result<T, String> {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(host_guard)))
        .unwrap_or_else(|panic| {
            let detail = panic
                .downcast_ref::<&str>()
                .map(|s| (*s).to_string())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".to_string());
            Err(format!("internal error during write (changes discarded): {detail}"))
        });
    if result.is_err() {
        host_guard.rollback();
    }
    result
}

fn query_modified(
    runtime: &Runtime<'_>,
    stats: &QueryStatistics,
) -> bool {
    // Same predicate used by FalkorDB's Redis host when deciding whether a
    // write query produced durable/replicable state.
    stats.nodes_created > 0
        || stats.nodes_deleted > 0
        || stats.relationships_created > 0
        || stats.relationships_deleted > 0
        || stats.properties_set > 0
        || stats.properties_removed > 0
        || stats.labels_added > 0
        || stats.labels_removed > 0
        || stats.indexes_created > 0
        || stats.indexes_dropped > 0
        || runtime.effects_count.get() > 0
}

fn plan_is_write(plan: &Plan) -> bool {
    plan.plan.iter().any(|n| {
        matches!(
            n,
            IR::Commit | IR::CreateIndex { .. } | IR::DropIndex { .. }
        )
    })
}

impl QueryOutput {
    /// The rows as text, for diagnostics and the smoke tests. Made when asked for: it used to be built for every query beside
    /// the typed values, which doubled the work of returning a large result.
    #[must_use]
    pub fn rows(&self) -> Vec<Vec<String>> {
        self.wire_rows.iter().map(|row| row.iter().map(|value| format!("{value:?}")).collect()).collect()
    }
}

fn capture_output(
    runtime: &Runtime<'_>,
    result: &ResultSummary<'_>,
) -> Result<QueryOutput, String> {
    let columns: Vec<String> = runtime
        .return_names
        .iter()
        .map(ToString::to_string)
        .collect();

    let graph_version = runtime.g.borrow().version;
    let mut wire_rows = Vec::new();

    for batch in &result.result {
        for row_idx in batch.active_indices() {
            let mut wire_row = Vec::with_capacity(runtime.return_names.len());

            for var in &runtime.return_names {
                if let Some(value) = batch.value_at(var.id, row_idx) {
                    wire_row.push(WireValue::capture(runtime, &value)?);
                } else {
                    wire_row.push(WireValue::Null);
                }
            }

            wire_rows.push(wire_row);
        }
    }

    Ok(QueryOutput {
        columns,
        wire_rows,
        stats: OutputStats::from(&result.stats),
        graph_version,
    })
}
#[cfg(test)]
mod stall_tests {
    //! The stall of 2026-12-20: one read that never ended, a write that waited for it at commit, and every later query of
    //! the graph waiting behind that write. No query waits for another graph query now, except a write for the write before.
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    fn graph(name: &str) -> NativeGraph {
        let g = NativeGraph::new(name);
        g.query("CREATE INDEX FOR (n:T) ON (n.k)").unwrap();
        while g.current().borrow().is_populating_indexes() {
            std::thread::sleep(Duration::from_millis(2));
        }
        g.query("UNWIND range(0, 99) AS i CREATE (:T {i: i, k: 0})").unwrap();
        g
    }

    fn number(out: &QueryOutput) -> i64 {
        match out.wire_rows[0][0] {
            WireValue::Int(n) => n,
            ref other => panic!("{other:?}"),
        }
    }

    const BY_INDEX: &str = "MATCH (n:T) WHERE n.k = 1 RETURN count(n)";

    #[test]
    fn a_write_commits_while_a_read_runs_and_the_read_keeps_its_version() {
        let g = graph("t_read_running");
        let endless = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let r = g.query("UNWIND range(1, 100000) AS a UNWIND range(1, 100000) AS b WITH a, b WHERE a * b = -1 RETURN count(a)");
                endless.store(true, Ordering::Relaxed);
                r
            });
            while !query_scheduler::snapshot_running().iter().any(|q| q.graph_name == "t_read_running") {
                std::thread::sleep(Duration::from_millis(2));
            }
            let held = g.current();
            let began = Instant::now();
            g.query("MATCH (n:T) WHERE n.i < 10 SET n.k = 1").unwrap();
            assert_eq!(number(&g.query(BY_INDEX).unwrap()), 10, "a new read sees the write");
            assert!(began.elapsed() < Duration::from_secs(5), "neither waited for the running read");
            assert!(!endless.load(Ordering::Relaxed), "which is still running");
            let plan = held.borrow().get_plan(BY_INDEX).unwrap();
            assert_eq!(number(&g.execute_read(Arc::clone(&held), plan, None).unwrap()), 0, "the version taken before is as it was, in its index too");
            let id = query_scheduler::snapshot_running().into_iter().find(|q| q.graph_name == "t_read_running").unwrap().id;
            assert!(query_scheduler::cancel(id));
            assert!(reader.join().unwrap().is_err_and(|e| e.contains("cancelled")));
        });
    }

    #[test]
    fn a_read_starts_and_status_answers_while_a_write_runs() {
        let g = graph("t_write_running");
        let _writer = g.writer();     // a write that does not end
        let claimed = _writer.write().unwrap();
        assert_eq!(number(&g.query("MATCH (n:T) RETURN count(n)").unwrap()), 100);
        assert_eq!(g.cardinality_and_version().0, 100);
        assert_eq!(g.schema_summary().index_definitions, 1);
        drop(claimed);
        _writer.rollback();
    }

    #[test]
    fn a_graph_recovers_from_its_log_with_its_indexes_again_and_again() {
        // the index builders of a replayed log are still finishing when recovery goes on: it panicked on the graph's borrow
        let dir = std::env::temp_dir().join(format!("fdb-recover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let wal = dir.join("g.wal");
        {
            let g = NativeGraph::open_persistent("g", &wal).unwrap();
            for (label, key) in [("T", "k"), ("T", "i"), ("U", "k"), ("V", "k")] {
                g.query(&format!("CREATE INDEX FOR (n:{label}) ON (n.{key})")).unwrap();
            }
            for label in ["T", "U", "V"] {
                g.query(&format!("UNWIND range(1, 3000) AS i CREATE (:{label} {{i: i, k: i % 2}})")).unwrap();
            }
        }
        for _ in 0..25 {
            let g = NativeGraph::open_persistent("g", &wal).unwrap();
            for label in ["T", "U", "V"] {
                assert_eq!(number(&g.query(&format!("MATCH (n:{label}) WHERE n.k = 1 RETURN count(n)")).unwrap()), 1500);
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_page_in_key_order_is_the_page_a_full_sort_gives() {
        let g = graph("t_pages");
        g.query("CREATE INDEX FOR (n:P) ON (n.k)").unwrap();
        while g.current().borrow().is_populating_indexes() {
            std::thread::sleep(Duration::from_millis(2));
        }
        // keys that repeat, keys of other types, nodes without the key
        g.query("UNWIND range(0, 299) AS i CREATE (:P {i: i, k: 'k' + toString(i * 37 % 83)})").unwrap();
        g.query("UNWIND range(300, 330) AS i CREATE (:P {i: i, k: i})").unwrap();
        g.query("UNWIND range(331, 340) AS i CREATE (:P {i: i})").unwrap();
        for order in ["n.k, n.i", "n.k DESC, n.i DESC", "n.k ASC, n.i DESC"] {
            for (from, limit) in [("k1", "LIMIT 7"), ("k", "SKIP 20 LIMIT 15"), ("k5", "LIMIT 500"), ("k9", "LIMIT 3"), ("k3", "LIMIT 0")] {
                for shape in ["RETURN n.k, n.i", "RETURN n.k AS a, n.i AS b", "WITH n AS n, n.i AS z RETURN n.k, z"] {
                    let order = match shape {
                        "RETURN n.k AS a, n.i AS b" => order.replace("n.k", "a").replace("n.i", "b"),
                        "WITH n AS n, n.i AS z RETURN n.k, z" => order.replace("n.i", "z"),
                        _ => order.to_string(),
                    };
                    for op in [">", ">=", "<"] {
                        let by_index = format!("MATCH (n:P) WHERE n.k {op} '{from}' {shape} ORDER BY {order} {limit}");
                        // `n.k + ''` is not usable by the index
                        let by_scan = format!("MATCH (n:P) WHERE n.k {op} '{from}' AND n.k + '' = n.k {shape} ORDER BY {order} {limit}")
                            .replace("MATCH (n:P) WHERE n.k ", "MATCH (n:P) WHERE toString(n.k) = n.k AND n.k + '' ");
                        assert_eq!(g.query(&by_index).unwrap().rows(), g.query(&by_scan).unwrap().rows(), "{by_index}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_result_written_as_text_is_the_same_json_as_its_tree() {
        let g = graph("t_json");
        let out = g.query("MATCH (n:T {i: 3}) RETURN n, n.i, 1.5, 0.0/0.0, true, null, 'q\"\\n\u{e9}', [1, 'a', [null, {b: 2, a: 'x'}]], {z: 1, y: [2.0]}, point({latitude: 1.0, longitude: 2.0}), date('2026-12-21')").unwrap();
        let text: serde_json::Value = serde_json::from_slice(&api::query_output_body("t_json", &out)).unwrap();
        assert_eq!(text, serde_json::from_str::<serde_json::Value>(&api::query_output_json("t_json", out).to_string()).unwrap());
    }

    #[test]
    fn a_failed_write_leaves_the_indexes_as_they_were() {
        let g = graph("t_failed_write");
        let all = "MATCH (n:T) WHERE n.k >= 0 RETURN count(n)";
        let failing = [
            "MATCH (n:T) SET n.k = 1".to_string(),
            "MATCH (n:T) WHERE n.k = 1 AND n.i < 50 DELETE n".to_string(),
            "UNWIND range(1, 5) AS i CREATE (:T {i: 1000 + i, k: 1})".to_string(),
            "MATCH (n:T) RETURN toInteger(n)".to_string(),
        ];
        assert_eq!(g.transaction(&failing).err().map(|e| e.0), Some(3));
        assert_eq!(number(&g.query(BY_INDEX).unwrap()), 0);
        assert_eq!(number(&g.query(all).unwrap()), 100);
        g.query("MATCH (n:T {i: 7}) SET n.k = 1").unwrap();
        assert_eq!(number(&g.query(BY_INDEX).unwrap()), 1, "and later writes index as usual");
    }

    #[test]
    fn index_and_scan_agree_in_every_version_while_writes_and_index_builds_go_on() {
        let g = graph("t_agree");
        let stop = AtomicBool::new(false);
        let reads = AtomicU64::new(0);
        std::thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| {
                    while !stop.load(Ordering::Relaxed) {
                        // `k` and `j` are indexed (`j` comes and goes); `k + 0` is not usable by an index, so it scans
                        let out = g.snapshot_read(&[
                            "MATCH (n:T) WHERE n.k = 1 RETURN count(n)".into(),
                            "MATCH (n:T) WHERE n.k + 0 = 1 RETURN count(n)".into(),
                            "MATCH (n:T) WHERE n.j = 2 RETURN count(n)".into(),
                            "MATCH (n:T) WHERE n.j + 0 = 2 RETURN count(n)".into(),
                            "MATCH (n:T) RETURN count(n)".into(),
                        ]).unwrap();
                        let n: Vec<i64> = out.iter().map(number).collect();
                        assert_eq!(n[0], n[1], "the index of a version answers as a scan of it: {n:?}");
                        assert_eq!(n[2], n[3], "also while it is being built, and after a drop: {n:?}");
                        assert_eq!(n[4], 100, "a write is seen whole: {n:?}");
                        reads.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
            for step in 0..300i64 {
                let lo = step * 7 % 90;
                g.query(&format!("MATCH (n:T) WHERE n.i >= {lo} AND n.i < {} SET n.k = 1 - n.k, n.j = {}", lo + 10, step % 4)).unwrap();
                // same number of entities before and after, in one transaction
                g.transaction(&[
                    format!("MATCH (n:T {{i: {}}}) DELETE n", step % 100),
                    format!("CREATE (:T {{i: {}, k: {}, j: 2}})", step % 100, step % 2),
                ]).unwrap();
                match step % 60 {
                    20 => { g.query("CREATE INDEX FOR (n:T) ON (n.j)").unwrap(); }
                    55 => { g.query("DROP INDEX ON :T(n.j)").or_else(|_| g.query("DROP INDEX FOR (n:T) ON (n.j)")).unwrap(); }
                    _ => {}
                }
            }
            stop.store(true, Ordering::Relaxed);
        });
        assert!(reads.load(Ordering::Relaxed) > 20, "readers got through while the writer ran: {reads:?}");
    }

    #[test]
    fn a_checkpoint_taken_while_writes_go_on_recovers_every_write() {
        // found 2026-12-21: compaction emptied the log, and with it writes made while the checkpoint was written
        let dir = std::env::temp_dir().join(format!("fdb-ckpt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let wal = dir.join("g.wal");
        {
            let g = NativeGraph::open_persistent("g", &wal).unwrap();
            g.query("CREATE INDEX FOR (n:T) ON (n.k)").unwrap();
            let stop = AtomicBool::new(false);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    while !stop.load(Ordering::Relaxed) {
                        g.checkpoint().unwrap();
                    }
                });
                for i in 0..400 {
                    g.query(&format!("CREATE (:T {{i: {i}, k: {}}})", i % 2)).unwrap();
                }
                stop.store(true, Ordering::Relaxed);
            });
        }
        let g = NativeGraph::open_persistent("g", &wal).unwrap();
        assert_eq!(number(&g.query("MATCH (n:T) RETURN count(DISTINCT n.i)").unwrap()), 400);
        assert_eq!(number(&g.query("MATCH (n:T) RETURN count(n)").unwrap()), 400);
        assert_eq!(number(&g.query(BY_INDEX).unwrap()), 200);
        drop(g);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
