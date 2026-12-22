//! Index lifecycle management for property-based graph lookups.
//!
//! The [`Indexer`] is the top-level coordinator for all indexes in a graph.
//! It owns one [`Index`](super::Index) per label and exposes methods for
//! creating, dropping, querying, and populating indexes.
//!
//! # Responsibilities
//!
//! - **Create / drop** indexes for (label, attribute, type) triples.
//! - **Route queries** -- delegates [`IndexQuery`] execution to the correct
//!   per-label [`Index`](super::Index).
//! - **Commit mutations** -- batches of added/removed documents are flushed
//!   to RediSearch during transaction commit.
//! - **Background population** -- tracks progress, serializes background
//!   batches with writes via a shared `write_lock`, and supports
//!   cancellation.
//!
//! # Internal layout
//!
//! ```text
//! Indexer
//!    |
//!    +-- index: ArcSwap<HashMap<Label, Arc<Index>>>
//!    |      One Index per label; each Index wraps a single
//!    |      RSIndex handle and its field definitions.
//!    |      Readers `load()` a lock-free snapshot; schema changes
//!    |      clone the map, modify the copy, and `store()` it.
//!    |
//!    +-- write_lock: Mutex<()>
//!    |      Serializes map mutations (create/drop/remove/recreate)
//!    |      and background population batches with write-path
//!    |      commit_index calls so they never run concurrently.
//!    |
//!    +-- graph: Mutex<Option<Arc<Graph>>>
//!           Latest committed graph snapshot shared with
//!           background index population threads.
//! ```
//!
//! # Concurrency
//!
//! There is one *working copy* of the indexes, shared by every version of a
//! graph, and each version has a frozen *view* of it.
//!
//! * Reads (`query`, `fulltext_query`, `is_label_indexed`, ...) use the view of
//!   the version they run on. Nothing changes a view under them, so a reader
//!   takes no lock a writer holds, and a writer waits for no reader.
//! * A write changes the working copy (`commit`, `create_index`, ...), and the
//!   version it is building sees its own changes at once. Its first change
//!   opens a *change* (`begin_change`), which remembers the working copy as it
//!   was. Committing the version freezes the working copy as that version's view
//!   (`settle`); rolling back puts the working copy back (`abort_change`).
//! * Background population also adds to the working copy, from the latest
//!   committed version, and waits while a write's change is open: otherwise a
//!   batch could put an entity's committed values over the ones the write has
//!   just indexed. When a label is complete, the committed version's view of it
//!   is replaced, so the index comes into use without a write.
//!
//! `write_lock` serializes everything that touches the working copy.

use std::{
    collections::HashMap,
    ffi::CString,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use arc_swap::{ArcSwap, ArcSwapOption};
use atomic_refcell::AtomicRefCell;
use parking_lot::Mutex;
use roaring::RoaringTreemap;

use super::Index;
pub use super::{
    Document, Field, IdIter, IndexInfo, IndexQuery, IndexResultsIter, IndexType, ScoredIdIter,
    TextIndexOptions, VectorIndexOptions, VectorScoredEdgeTripleIter, VectorScoredIdIter,
};
use crate::{graph::graph::Graph, runtime::value::Value};

pub enum IndexOptions {
    Text(TextIndexOptions),
    Vector(VectorIndexOptions),
}

#[derive(Clone, Debug)]
pub struct PopulationTicket {
    label: Arc<String>,
    generation_id: u64,
}

#[derive(Clone, Debug)]
pub struct PopulationSnapshot {
    pub fields: HashMap<Arc<String>, Vec<Arc<Field>>>,
    pub ticket: PopulationTicket,
}

impl PopulationTicket {
    #[must_use]
    pub const fn generation_id(&self) -> u64 {
        self.generation_id
    }

    #[must_use]
    pub const fn label(&self) -> &Arc<String> {
        &self.label
    }
}

impl IndexOptions {
    /// Extract language from the options (only applicable for Text index options).
    #[must_use]
    pub const fn language(&self) -> &Option<Arc<String>> {
        match self {
            Self::Text(opts) => &opts.language,
            Self::Vector(_) => &None,
        }
    }

    /// Extract stopwords from the options (only applicable for Text index options).
    #[must_use]
    pub const fn stopwords(&self) -> &Option<Vec<Arc<String>>> {
        match self {
            Self::Text(opts) => &opts.stopwords,
            Self::Vector(_) => &None,
        }
    }

    /// Extract per-field text options (weight, nostem, phonetic).
    #[must_use]
    pub fn field_options(&self) -> Option<TextIndexOptions> {
        match self {
            Self::Text(opts) => {
                if opts.weight.is_some() || opts.nostem.is_some() || opts.phonetic.is_some() {
                    Some(TextIndexOptions {
                        weight: opts.weight,
                        nostem: opts.nostem,
                        phonetic: opts.phonetic.clone(),
                        ..Default::default()
                    })
                } else {
                    None
                }
            }
            Self::Vector(_) => None,
        }
    }

    /// Extract vector index options (only applicable for Vector index options).
    #[must_use]
    pub const fn vector_options(&self) -> Option<&VectorIndexOptions> {
        match self {
            Self::Vector(opts) => Some(opts),
            Self::Text(_) => None,
        }
    }
}

/// The working copy before a write's first change: the map, and what each index in it held.
struct Change {
    map: Arc<HashMap<Arc<String>, Arc<Index>>>,
    contents: Vec<(Arc<Index>, super::IndexContents)>,
}

#[derive(Default, Clone)]
pub struct Indexer {
    /// The working copy. Schema mutations clone the map, modify the copy (via
    /// [`Index::clone_for_update`]), and `store()` it under `write_lock`.
    index: Arc<ArcSwap<HashMap<Arc<String>, Arc<Index>>>>,
    /// This version's frozen view of the working copy. A clone of the indexer (a population job's) shares it; the indexer
    /// of a new graph version gets its own (`fork`).
    view: Arc<ArcSwap<HashMap<Arc<String>, Arc<Index>>>>,
    /// The working copy as it was before the open write's first change to it.
    change: Arc<Mutex<Option<Change>>>,
    /// Serializes map mutations and background index population batches with
    /// write-path `commit_index` calls so they never run concurrently.
    write_lock: Arc<Mutex<()>>,
    cancelled: Arc<AtomicBool>,
    /// Latest committed graph, shared with background index population.
    /// Updated by `MvccGraph::commit()` so background batches see fresh data.
    graph: Arc<ArcSwapOption<AtomicRefCell<Graph>>>,
}

unsafe impl Send for Indexer {}
unsafe impl Sync for Indexer {}

impl Indexer {
    /// The indexer of a new graph version: the same working copy, and a view of its own that starts as this one's.
    #[must_use]
    pub fn fork(&self) -> Self {
        Self { view: Arc::new(ArcSwap::new(self.view.load_full())), ..self.clone() }
    }

    /// Remember the working copy before this write changes it. Caller holds `write_lock`; a no-op once a change is open.
    fn begin_change(&self) {
        let mut change = self.change.lock();
        if change.is_none() {
            let map = self.index.load_full();
            let contents = map.values().map(|index| (Arc::clone(index), index.contents())).collect();
            *change = Some(Change { map, contents });
        }
    }

    /// True while a write has changed the working copy and has neither committed nor rolled back.
    #[must_use]
    pub fn change_is_open(&self) -> bool {
        self.change.lock().is_some()
    }

    /// Publish this version: its view becomes the working copy as it now stands, the open change is over, and `graph` (if
    /// given) is the version population reads from now on. One step under `write_lock`: a population batch between the
    /// first two and the last would read the previous version and put its values over this one's.
    pub fn settle(&self, graph: Option<Arc<AtomicRefCell<Graph>>>) {
        let _guard = self.write_lock.lock();
        self.view.store(Arc::new(
            self.index.load().iter().map(|(label, index)| (Arc::clone(label), Arc::new(index.frozen()))).collect(),
        ));
        *self.change.lock() = None;
        if graph.is_some() {
            self.graph.store(graph);
        }
    }

    /// True while a population job of the working copy has not finished.
    #[must_use]
    pub fn is_populating(&self) -> bool {
        self.index.load().values().any(|index| index.pending_count() > 0)
    }

    /// Undo the open write's changes to the working copy, its index definitions included.
    pub fn abort_change(&self) {
        let _guard = self.write_lock.lock();
        if let Some(was) = self.change.lock().take() {
            for (index, contents) in &was.contents {
                index.restore_contents(contents);
            }
            self.index.store(was.map);
        }
    }

    /// Bring this version's view of these labels up to the working copy. Caller holds `write_lock`.
    fn refresh_view<'a>(&self, labels: impl Iterator<Item = &'a Arc<String>>) {
        let head = self.index.load();
        let mut view = (*self.view.load_full()).clone();
        for label in labels {
            match head.get(label) {
                Some(index) => view.insert(Arc::clone(label), Arc::new(index.frozen())),
                None => view.remove(label),
            };
        }
        self.view.store(Arc::new(view));
    }

    /// A population job has completed `label`: the committed version (this indexer) starts using it. Caller holds
    /// `write_lock`, and no change is open.
    pub fn use_populated(&self, label: &Arc<String>) {
        self.refresh_view(std::iter::once(label));
    }

    /// Add documents from background or recovery population, which is no write's change.
    pub fn populate(&self, label: &Arc<String>, docs: Vec<Document>) {
        if let Some(index) = self.index.load().get(label) {
            for mut doc in docs {
                index.add_document(&mut doc);
            }
        }
    }

    #[must_use]
    pub fn has_indices(&self) -> bool {
        !self.index.load().is_empty()
    }

    #[must_use]
    pub fn memory_usage(&self) -> usize {
        self.index
            .load()
            .values()
            .map(|index| index.memory_usage())
            .sum()
    }

    pub fn create_index(
        &self,
        index_type: &IndexType,
        label: &Arc<String>,
        attrs: &Vec<Arc<String>>,
        total: u64,
        options: Option<IndexOptions>,
    ) -> Result<(), String> {
        // Serialize with any in-flight populate batch and other schema
        // mutations. Without this, a recreate (e.g. adding a second vector
        // field) can land between a batch's id check and its commit, causing
        // the batch to flush docs built against a stale field set into
        // the freshly recreated rs_idx — corrupting HNSW state.
        let _guard = self.write_lock.lock();
        self.begin_change();
        let map = self.index.load_full();

        let (language, stopwords, field_options, vector_options) = match options {
            Some(IndexOptions::Text(text_opts)) => {
                let language = text_opts.language.clone();
                // RediSearch lowercases stopwords internally; mirror that in
                // the index metadata so db.indexes() and the RDB encoding
                // report what the index actually matches on.
                let stopwords = text_opts.stopwords.as_ref().map(|words| {
                    words
                        .iter()
                        .map(|w| Arc::new(w.to_lowercase()))
                        .collect::<Vec<_>>()
                });
                (language, stopwords, Some(text_opts), None)
            }
            Some(IndexOptions::Vector(vec_opts)) => (None, None, None, Some(vec_opts)),
            None => (None, None, None, None),
        };

        // Pre-validate against the existing entry (if any) *before*
        // materializing a new one, so a validation error publishes nothing —
        // `has_index()` / `has_indices()` never lie about the label being
        // indexed.
        let existing = map.get(label).map(Arc::as_ref);

        // Validate language/stopwords are not already set for existing fulltext indexes
        let has_fulltext = existing.is_some_and(Index::has_fulltext_field);

        if has_fulltext {
            if language.is_some() {
                return Err(format!(
                    "Can not override index configuration: Language is already set for label '{label}'"
                ));
            }

            if stopwords.is_some() {
                return Err(format!(
                    "Can not override index configuration: Stopwords are already set for label '{label}'"
                ));
            }
        }

        // For now, field_options is match against full text indexes only
        if field_options.is_some() && *index_type != IndexType::Fulltext {
            return Err("Text index options are only valid for fulltext indexes".into());
        }

        // Pre-validate: check all attrs for conflicts BEFORE inserting any,
        // so that a conflict on a later attribute does not leave earlier
        // attributes partially registered. `attrs` is always small, so
        // the O(n²) prefix scan for intra-request duplicates is fine.
        for (i, attr) in attrs.iter().enumerate() {
            if attrs[..i].contains(attr) {
                // Distinguish from the "already indexed" case below:
                // the attribute isn't indexed yet — the caller
                // listed it twice in the same statement.
                return Err(format!(
                    "Attribute '{attr}' is duplicated in the same request"
                ));
            }
            if existing.is_some_and(|idx| idx.has_field_with_type(attr, index_type)) {
                return Err(format!("Attribute '{attr}' is already indexed"));
            }
        }

        // Validation passed — materialize a private copy of the entry
        // (sharing the RS spec handle and pending counters with the
        // published generation) to mutate and publish below.
        let mut label_indexes = existing.map_or_else(Index::default, Index::clone_for_update);

        let mut new_fields: HashMap<Arc<String>, Vec<Arc<Field>>> = HashMap::new();

        for attr in attrs {
            let field_name = match index_type {
                IndexType::Range => Arc::new(format!("range:{attr}")),
                IndexType::Fulltext => attr.clone(),
                IndexType::Vector => Arc::new(format!("vector:{attr}")),
            };

            let field = if let Some(ref vopts) = vector_options {
                Arc::new(Field::new_with_vector_options(
                    CString::new(field_name.as_str()).map_err(|e| e.to_string())?,
                    *index_type,
                    vopts.clone(),
                ))
            } else {
                Arc::new(Field::new(
                    CString::new(field_name.as_str()).map_err(|e| e.to_string())?,
                    *index_type,
                    field_options.clone(),
                ))
            };

            new_fields
                .entry(attr.clone())
                .or_default()
                .push(field.clone());

            if label_indexes.contains_field(attr) {
                label_indexes.add_field_to_existing(attr, field);
            } else {
                label_indexes.insert_field(attr.clone(), field);
            }
        }
        if label_indexes.has_rs_index() {
            // Adding fields to an existing RediSearch index. For most
            // field types we append to the live spec, but adding a
            // vector field forces a drop+rebuild: RediSearch's HNSW
            // state on the existing vector field gets corrupted when
            // the subsequent populate phase re-adds documents with
            // ADD_REPLACE, leaving KNN queries returning fewer hits
            // than the data warrants. Matches the C FalkorDB behavior
            // (Index_Disable + Index_ConstructStructure).
            let adds_vector = *index_type == IndexType::Vector;
            if adds_vector {
                label_indexes.recreate_index(label)?;
            } else {
                label_indexes.register_fields(&new_fields, field_options.as_ref())?;
            }
        } else {
            let effective_stopwords = stopwords
                .clone()
                .or_else(|| label_indexes.stopwords().cloned());
            let effective_language = language
                .clone()
                .or_else(|| label_indexes.language().cloned());
            label_indexes.create_rs_index(
                label,
                effective_stopwords.as_ref(),
                effective_language.as_ref(),
            )?;
            label_indexes.register_fields(&new_fields, field_options.as_ref())?;
        }

        // Update the label indexes with global settings
        // Default to "english" for fulltext indexes when no language is specified,
        // matching RediSearch's default behavior.
        if label_indexes.language().is_none() && *index_type == IndexType::Fulltext {
            match language {
                Some(lang) => label_indexes.set_language(Some(lang)),
                None => label_indexes.set_language(Some(Arc::new(String::from("english")))),
            }
        } else if language.is_some() && label_indexes.language().is_none() {
            label_indexes.set_language(language);
        }
        if stopwords.is_some() && label_indexes.stopwords().is_none() {
            label_indexes.set_stopwords(stopwords);
        }

        label_indexes.set_progress(0, total);

        // Every field added to an existing entry starts a new population
        // generation, not only the vector rebuild above. A populate job still
        // running for the previous generation holds a field snapshot without
        // the new field. Bumping makes that job bail at its next batch
        // (`is_ticket_current`), and the job `populate_index` spawns for this
        // generation indexes everything from the start. Without the bump both
        // jobs share one generation: the new job can see two pending tickets
        // and bail first, and the old job then finishes with its stale
        // snapshot, so the index goes OPERATIONAL with the new field never
        // populated. The bump comes after every fallible step because the
        // pending counters are shared with the published entry, and a bump
        // on an entry that is never published would desynchronize them.
        if existing.is_some() {
            label_indexes.bump_id();
        }

        let mut new_map = (*map).clone();
        new_map.insert(label.clone(), Arc::new(label_indexes));
        self.index.store(Arc::new(new_map));
        Ok(())
    }

    /// Drop index fields and return (dropped_count, remaining_count).
    /// Returns `None` if the label has no index.
    ///
    /// Caller must hold [`Self::write_lock`] — map mutations are published
    /// via clone-and-swap and would otherwise race with other schema ops.
    #[must_use]
    pub fn drop_index(
        &self,
        label: &Arc<String>,
        attrs: &[Arc<String>],
        index_type: &IndexType,
        total: u64,
    ) -> Option<(usize, usize)> {
        self.begin_change();
        let map = self.index.load_full();
        let mut index = map.get(label)?.clone_for_update();
        let before = index.index_count();
        let mut removed = false;
        // Empty `attrs` means "drop all fields of this index_type"
        // (e.g. db.idx.fulltext.drop('L') drops every fulltext field
        // on label L without requiring callers to enumerate them).
        let target_attrs: Vec<Arc<String>> = if attrs.is_empty() {
            index
                .fields()
                .iter()
                .filter(|(_, fields)| fields.iter().any(|f| f.ty == *index_type))
                .map(|(attr, _)| attr.clone())
                .collect()
        } else {
            attrs.to_vec()
        };
        for attr in &target_attrs {
            let (has_type, field_count) = if let Some(fields) = index.get_fields(attr) {
                (fields.iter().any(|f| f.ty == *index_type), fields.len())
            } else {
                continue;
            };
            if has_type {
                if field_count == 1 {
                    index.remove_field(attr);
                } else {
                    index.retain_fields(attr, index_type);
                }
                removed = true;
            }
        }
        if removed {
            index.set_progress(0, total);
        }
        let after = index.index_count();
        let mut new_map = (*map).clone();
        new_map.insert(label.clone(), Arc::new(index));
        self.index.store(Arc::new(new_map));
        Some((before - after, after))
    }

    /// Remove the whole per-label index entry.
    ///
    /// Caller must hold [`Self::write_lock`] (see `drop_index_bg`).
    pub fn remove(
        &self,
        label: &Arc<String>,
    ) {
        self.begin_change();
        let map = self.index.load_full();
        if !map.contains_key(label) {
            return;
        }
        let mut new_map = (*map).clone();
        new_map.remove(label);
        self.index.store(Arc::new(new_map));
    }

    #[must_use]
    pub fn has_field_for_label(
        &self,
        label: &Arc<String>,
        field: &Arc<String>,
        index_type: &IndexType,
    ) -> bool {
        if let Some(index) = self.index.load().get(label) {
            return index.has_field_with_type(field, index_type);
        }
        false
    }

    #[must_use]
    pub fn is_label_indexed(
        &self,
        label: &Arc<String>,
        field: &Arc<String>,
        index_type: &IndexType,
    ) -> bool {
        if let Some(index) = self.view.load().get(label)
            && index.is_operational()
        {
            return index.has_field_with_type(field, index_type);
        }
        false
    }

    #[must_use]
    pub fn is_attr_indexed(
        &self,
        label: &Arc<String>,
        field: &Arc<String>,
    ) -> bool {
        if let Some(index) = self.view.load().get(label)
            && index.is_operational()
        {
            return index.contains_field(field);
        }
        false
    }

    /// `first`: the caller needs only this many entities, those of the lowest keys (highest if true). See [`Index::query`].
    #[must_use]
    pub fn query(
        &self,
        label: &Arc<String>,
        query: IndexQuery<Value>,
        first: Option<(usize, bool)>,
    ) -> IdIter {
        if let Some(index) = self.view.load().get(label) {
            return index.query(query, first);
        }
        IndexResultsIter::empty()
    }

    /// Like `query`, but for edge indexes: yields `(src, dst, edge_id)`
    /// triples read from the 24-byte document key.
    #[must_use]
    pub fn query_edges(
        &self,
        label: &Arc<String>,
        query: IndexQuery<Value>,
    ) -> super::EdgeTripleIter {
        if let Some(index) = self.view.load().get(label) {
            return index.query_edges(query);
        }
        super::EdgeTripleIter::empty()
    }

    pub fn fulltext_query(
        &self,
        label: &Arc<String>,
        query: &str,
    ) -> Result<ScoredIdIter, String> {
        if let Some(index) = self.view.load().get(label) {
            return index.fulltext_query(query);
        }
        Ok(IndexResultsIter::empty_scored())
    }

    /// Like [`fulltext_query`], but for *edge* indexes: yields
    /// `(src, dst, edge_id, score)` tuples read from the 24-byte
    /// document key plus the RediSearch relevance score.
    pub fn fulltext_query_edges(
        &self,
        label: &Arc<String>,
        query: &str,
    ) -> Result<super::ScoredEdgeTripleIter, String> {
        if let Some(index) = self.view.load().get(label) {
            return index.fulltext_query_edges(query);
        }
        Ok(super::ScoredEdgeTripleIter::empty())
    }

    /// Execute a KNN vector query against the per-label index and
    /// yield `(entity_id, distance)` pairs ordered by ascending
    /// distance. Returns an empty iterator if no index exists for
    /// `label`.
    ///
    /// Takes the vector by `Arc` so the underlying `f32` buffer can be
    /// pinned for the iterator's lifetime — see
    /// [`super::Index::vector_query`].
    pub fn vector_query(
        &self,
        label: &Arc<String>,
        field: &str,
        vector: Arc<thin_vec::ThinVec<f32>>,
        k: usize,
    ) -> Result<VectorScoredIdIter, String> {
        if let Some(index) = self.view.load().get(label) {
            return index.vector_query(field, vector, k);
        }
        Ok(VectorScoredIdIter::empty(vector))
    }

    /// Like [`vector_query`], but for *edge* indexes: yields
    /// `(src, dst, edge_id, distance)` tuples.
    pub fn vector_query_edges(
        &self,
        label: &Arc<String>,
        field: &str,
        vector: Arc<thin_vec::ThinVec<f32>>,
        k: usize,
    ) -> Result<VectorScoredEdgeTripleIter, String> {
        if let Some(index) = self.view.load().get(label) {
            return index.vector_query_edges(field, vector, k);
        }
        Ok(VectorScoredEdgeTripleIter::empty(vector))
    }

    /// Look up the similarity-function name (`"euclidean"`,
    /// `"cosine"`, or `"ip"`) for the vector field on the given label.
    /// Returns `None` if the label has no index, the attribute has no
    /// vector field, or the field is missing similarity metadata.
    /// Used by the runtime to compute distances when materializing
    /// KNN results — RediSearch's iterator-level score is not the
    /// distance, so the caller must compute it manually using the
    /// query and entity vectors plus this metric.
    #[must_use]
    pub fn get_vector_metric(
        &self,
        label: &Arc<String>,
        attr: &Arc<String>,
    ) -> Option<String> {
        let guard = self.view.load();
        let index = guard.get(label)?;
        let fields = index.get_fields(attr)?;
        for field in fields {
            if field.ty == super::IndexType::Vector
                && let Some(opts) = field.vector_options()
                && let Some(sim) = opts.similarity_function.as_ref()
            {
                return Some(sim.clone());
            }
        }
        None
    }

    /// Look up the configured dimension for the vector field on the
    /// given label, if any. Returns `None` if no such vector field
    /// exists on the index.
    #[must_use]
    pub fn get_vector_dimension(
        &self,
        label: &Arc<String>,
        attr: &Arc<String>,
    ) -> Option<u64> {
        let guard = self.view.load();
        let index = guard.get(label)?;
        let fields = index.get_fields(attr)?;
        for field in fields {
            if field.ty == super::IndexType::Vector
                && let Some(opts) = field.vector_options()
            {
                return Some(opts.dimension);
            }
        }
        None
    }

    /// Reserve one population ticket for the current generation of `label`.
    ///
    /// The returned ticket is generation-scoped: releasing it later decrements
    /// only that generation's pending counter, even if the label was recreated.
    #[must_use]
    pub fn acquire_population_ticket(
        &self,
        label: &Arc<String>,
    ) -> Option<PopulationTicket> {
        let index = self.index.load();
        let index = index.get(label)?;
        let generation_id = index.id();
        index.increment_pending_for_generation(generation_id);
        Some(PopulationTicket {
            label: label.clone(),
            generation_id,
        })
    }

    /// Capture a field snapshot and ticket for one label while holding the
    /// same index read lock, so the schema used to build documents matches
    /// the generation the ticket was taken from.
    #[must_use]
    pub fn acquire_population_snapshot(
        &self,
        label: &Arc<String>,
    ) -> Option<PopulationSnapshot> {
        let index = self.index.load();
        let index = index.get(label)?;
        let generation_id = index.id();
        let fields = index.fields().clone();
        index.increment_pending_for_generation(generation_id);
        Some(PopulationSnapshot {
            fields,
            ticket: PopulationTicket {
                label: label.clone(),
                generation_id,
            },
        })
    }

    /// Capture field snapshots and tickets for all currently indexed labels.
    /// Used by synchronous population so each label's field set is coupled to
    /// the ticket acquired for the same read-side snapshot.
    #[must_use]
    pub fn acquire_population_snapshots(&self) -> Vec<PopulationSnapshot> {
        self.index
            .load()
            .iter()
            .map(|(label, index)| {
                let generation_id = index.id();
                index.increment_pending_for_generation(generation_id);
                PopulationSnapshot {
                    fields: index.fields().clone(),
                    ticket: PopulationTicket {
                        label: label.clone(),
                        generation_id,
                    },
                }
            })
            .collect()
    }

    /// Release a previously-acquired population ticket.
    ///
    /// Saturating for that ticket's generation: if the counter was already 0,
    /// no decrement happens.
    pub fn release_population_ticket(
        &self,
        ticket: &PopulationTicket,
    ) {
        let index = self.index.load();
        if let Some(index) = index.get(ticket.label()) {
            index.try_decrement_pending_for_generation(ticket.generation_id());
        }
    }

    /// Returns true if `ticket` still targets the current generation.
    #[must_use]
    pub fn is_ticket_current(
        &self,
        ticket: &PopulationTicket,
    ) -> bool {
        self.index
            .load()
            .get(ticket.label())
            .is_some_and(|index| index.id() == ticket.generation_id())
    }

    /// Return pending count for the ticket's generation.
    #[must_use]
    pub fn ticket_pending_changes(
        &self,
        ticket: &PopulationTicket,
    ) -> i32 {
        self.index.load().get(ticket.label()).map_or(0, |index| {
            index.pending_count_for_generation(ticket.generation_id())
        })
    }

    #[must_use]
    pub fn enabled(
        &self,
        label: &Arc<String>,
    ) -> bool {
        if let Some(index) = self.view.load().get(label) {
            return index.pending_count() == 0;
        }
        false
    }

    pub fn commit(
        &self,
        add_docs: &mut HashMap<Arc<String>, Vec<Document>>,
        remove_docs: &mut HashMap<Arc<String>, RoaringTreemap>,
    ) {
        self.begin_change();
        let touched: Vec<Arc<String>> = add_docs.keys().chain(remove_docs.keys()).cloned().collect();
        let index = self.index.load();
        for (label, add_docs) in add_docs {
            let Some(index) = index.get(label) else {
                continue;
            };
            for mut doc in add_docs.drain(..) {
                index.add_document(&mut doc);
            }
        }
        for (label, remove_docs) in remove_docs {
            let Some(index) = index.get(label) else {
                continue;
            };
            for id in remove_docs.iter() {
                index.delete_document(id);
            }
        }
        self.refresh_view(touched.iter());
    }

    /// Edge-index variant of `commit`: adds documents built with
    /// `Document::new_edge`, deletes by the 24-byte `[src, dst, edge_id]`
    /// key. Callers pass the delete set as
    /// `relationship-type-name → { edge_id → (src, dst) }`; the
    /// type-id → name conversion is done upstream in
    /// `Graph::commit_edge_index` before this call.
    pub fn commit_edge(
        &self,
        add_docs: &mut HashMap<Arc<String>, Vec<Document>>,
        remove_docs: &mut HashMap<Arc<String>, std::collections::HashMap<u64, (u64, u64)>>,
    ) {
        self.begin_change();
        let touched: Vec<Arc<String>> = add_docs.keys().chain(remove_docs.keys()).cloned().collect();
        let index = self.index.load();
        for (label, add_docs) in add_docs {
            let Some(index) = index.get(label) else {
                continue;
            };
            for mut doc in add_docs.drain(..) {
                index.add_document(&mut doc);
            }
        }
        for (label, edges) in remove_docs {
            let Some(index) = index.get(label) else {
                continue;
            };
            for (&edge_id, &(src, dst)) in edges.iter() {
                index.delete_edge_document(src, dst, edge_id);
            }
            edges.clear();
        }
        self.refresh_view(touched.iter());
    }

    #[must_use]
    pub fn get_fields(
        &self,
        label: &Arc<String>,
    ) -> HashMap<Arc<String>, Vec<Arc<Field>>> {
        self.index
            .load()
            .get(label)
            .map(|index| index.fields().clone())
            .unwrap_or_default()
    }

    /// Get fields for all labels.
    #[must_use]
    pub fn get_all_fields(&self) -> Vec<(Arc<String>, HashMap<Arc<String>, Vec<Arc<Field>>>)> {
        self.index
            .load()
            .iter()
            .filter(|(_, index)| !index.is_empty())
            .map(|(label, index)| (label.clone(), index.fields().clone()))
            .collect()
    }

    #[must_use]
    pub fn index_info(&self) -> Vec<IndexInfo> {
        // Lock-free snapshot: safe to call from a BGSAVE fork child even if
        // the parent's writer thread was mid-commit at fork time.
        let working = self.index.load();
        let mut infos: Vec<IndexInfo> = self
            .view
            .load()
            .iter()
            .filter(|(_, index)| !index.is_empty())
            .map(|(label, index)| {
                // how far a population has come is the working copy's; whether the index is in use is the view's
                let (progress, total) = working.get(label).unwrap_or(index).progress();
                IndexInfo {
                    label: label.clone(),
                    pending: index.pending_count(),
                    progress,
                    total,
                    fields: index.fields().clone(),
                    field_order: index.field_order().to_vec(),
                    language: index.language().cloned(),
                    stopwords: index.stopwords().cloned(),
                    entity_type: String::new(),
                }
            })
            .collect();
        infos.sort_by(|a, b| a.label.cmp(&b.label));
        infos
    }

    #[must_use]
    pub fn has_index(
        &self,
        label: &Arc<String>,
    ) -> bool {
        self.index.load().contains_key(label)
    }

    #[must_use]
    pub fn has_indexed_attr(
        &self,
        label: &Arc<String>,
        field: &Arc<String>,
    ) -> bool {
        if let Some(index) = self.index.load().get(label) {
            return index.contains_field(field);
        }
        false
    }

    pub fn update_progress(
        &self,
        label: &Arc<String>,
        progress: u64,
    ) {
        if let Some(index) = self.index.load().get(label) {
            let (_, total) = index.progress();
            index.set_progress(progress, total);
        }
    }

    /// Get a clone of the serialization lock for index mutations.
    ///
    /// Used by background index population and `commit_index` to serialize
    /// their index mutations so they never run concurrently.  Returns a
    /// cloned `Arc` so the caller can lock it without borrowing `self`.
    #[must_use]
    pub fn write_lock(&self) -> Arc<Mutex<()>> {
        self.write_lock.clone()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        // Clear the graph reference to break the circular Arc:
        // MvccGraph → Arc<Graph> → Indexer → Arc<Graph>
        self.graph.store(None);
    }

    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    /// Rebuild the RediSearch spec for `label` from scratch (drop + create +
    /// re-register fields), bumping the generation id so stale populate
    /// workers bail out.
    ///
    /// Caller must hold [`Self::write_lock`] — the new generation is
    /// published via clone-and-swap.
    pub fn recreate_index(
        &self,
        label: &Arc<String>,
    ) -> Result<(), String> {
        self.begin_change();
        let map = self.index.load_full();
        if let Some(index) = map.get(label) {
            let mut index = index.clone_for_update();
            index.recreate_index(label)?;
            let mut new_map = (*map).clone();
            new_map.insert(label.clone(), Arc::new(index));
            self.index.store(Arc::new(new_map));
        }
        Ok(())
    }

    #[must_use]
    pub fn get_graph(&self) -> Option<Arc<AtomicRefCell<Graph>>> {
        self.graph.load_full()
    }
}
