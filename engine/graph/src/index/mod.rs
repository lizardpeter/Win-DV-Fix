//! Pure-Rust standalone index backend for the native FalkorDB host.
//!
//! This preserves the public API consumed by indexer.rs/planner/runtime while
//! removing the RediSearch C/Redis-module dependency entirely. Documents and
//! postings live in `store`, in persistent maps, so an index can be frozen for
//! a graph version at the cost of a few reference counts.

pub mod falkordb;
pub mod indexer;
mod store;
pub mod text_index_options;
pub mod vector_index_options;
pub use text_index_options::TextIndexOptions;
pub use vector_index_options::VectorIndexOptions;

use std::{
    cmp::Ordering as CmpOrdering,
    collections::{BTreeSet, HashMap, HashSet},
    ffi::CString,
    hash::Hash,
    marker::PhantomData,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use parking_lot::{Mutex, RwLock};
use store::{NativeDocument, NativeStore, NumericKey};

use crate::runtime::{value::Value, vec_distance};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum IndexType {
    Range,
    #[default]
    Fulltext,
    Vector,
}

#[derive(Debug)]
pub struct Field {
    pub name: CString,
    pub ty: IndexType,
    options: Option<TextIndexOptions>,
    vector_options: Option<VectorIndexOptions>,
    numeric_arr_name: Option<CString>,
    string_arr_name: Option<CString>,
    /// the name as documents and postings key it, shared by all of them
    key: Arc<str>,
}

impl Field {
    fn make_arr_names(name: &CString, ty: &IndexType) -> (Option<CString>, Option<CString>) {
        if *ty == IndexType::Range {
            let base = name.to_str().unwrap_or("");
            (
                CString::new(format!("{base}:numeric:arr")).ok(),
                CString::new(format!("{base}:string:arr")).ok(),
            )
        } else {
            (None, None)
        }
    }

    #[must_use]
    pub fn new(name: CString, ty: IndexType, options: Option<TextIndexOptions>) -> Self {
        let (numeric_arr_name, string_arr_name) = Self::make_arr_names(&name, &ty);
        Self {
            key: name.to_string_lossy().into(),
            name,
            ty,
            options,
            vector_options: None,
            numeric_arr_name,
            string_arr_name,
        }
    }

    #[must_use]
    pub fn new_with_vector_options(
        name: CString,
        ty: IndexType,
        vector_options: VectorIndexOptions,
    ) -> Self {
        let (numeric_arr_name, string_arr_name) = Self::make_arr_names(&name, &ty);
        Self {
            key: name.to_string_lossy().into(),
            name,
            ty,
            options: None,
            vector_options: Some(vector_options),
            numeric_arr_name,
            string_arr_name,
        }
    }

    #[must_use]
    pub(crate) const fn key(&self) -> &Arc<str> {
        &self.key
    }

    #[must_use]
    pub const fn options(&self) -> Option<&TextIndexOptions> {
        self.options.as_ref()
    }

    #[must_use]
    pub const fn vector_options(&self) -> Option<&VectorIndexOptions> {
        self.vector_options.as_ref()
    }

    #[must_use]
    pub const fn numeric_arr_name(&self) -> Option<&CString> {
        self.numeric_arr_name.as_ref()
    }

    #[must_use]
    pub const fn string_arr_name(&self) -> Option<&CString> {
        self.string_arr_name.as_ref()
    }
}

impl PartialEq for Field {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && self.ty == other.ty
    }
}
impl Eq for Field {}
impl Hash for Field {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.name.hash(state);
    }
}

pub struct IndexInfo {
    pub label: Arc<String>,
    pub pending: i32,
    pub progress: u64,
    pub total: u64,
    pub fields: HashMap<Arc<String>, Vec<Arc<Field>>>,
    pub field_order: Vec<Arc<String>>,
    pub language: Option<Arc<String>>,
    pub stopwords: Option<Vec<Arc<String>>>,
    pub entity_type: String,
}

#[derive(Debug)]
pub enum IndexQuery<T> {
    Equal { key: Arc<String>, value: T },
    Range {
        key: Arc<String>,
        min: Option<T>,
        max: Option<T>,
        include_min: bool,
        include_max: bool,
    },
    And(Vec<Self>),
    Or(Vec<Self>),
    Point { key: Arc<String>, point: T, radius: T },
    InList { key: Arc<String>, list: T },
    ArrayContains { key: Arc<String>, value: T },
}

pub struct IndexResultsIter<T, F = fn()> {
    inner: std::vec::IntoIter<T>,
    _marker: PhantomData<F>,
}

impl<T, F> IndexResultsIter<T, F> {
    fn from_vec(values: Vec<T>) -> Self {
        Self {
            inner: values.into_iter(),
            _marker: PhantomData,
        }
    }
}
impl<T, F> Iterator for IndexResultsIter<T, F> {
    type Item = T;
    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next()
    }
}

type IdMap = fn();
type ScoreMap = fn();
pub type IdIter = IndexResultsIter<u64, IdMap>;
pub type ScoredIdIter = IndexResultsIter<(u64, f64), ScoreMap>;

impl IndexResultsIter<u64, IdMap> {
    #[must_use]
    pub fn empty() -> Self {
        Self::from_vec(Vec::new())
    }
}
impl IndexResultsIter<(u64, f64), ScoreMap> {
    #[must_use]
    pub fn empty_scored() -> Self {
        Self::from_vec(Vec::new())
    }
}

pub struct EdgeTripleIter {
    inner: std::vec::IntoIter<(u64, u64, u64)>,
}
impl EdgeTripleIter {
    fn from_vec(v: Vec<(u64, u64, u64)>) -> Self {
        Self { inner: v.into_iter() }
    }
    #[must_use]
    pub fn empty() -> Self {
        Self::from_vec(Vec::new())
    }
}
impl Iterator for EdgeTripleIter {
    type Item = (u64, u64, u64);
    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next()
    }
}

pub struct ScoredEdgeTripleIter {
    inner: std::vec::IntoIter<(u64, u64, u64, f64)>,
}
impl ScoredEdgeTripleIter {
    fn from_vec(v: Vec<(u64, u64, u64, f64)>) -> Self {
        Self { inner: v.into_iter() }
    }
    #[must_use]
    pub fn empty() -> Self {
        Self::from_vec(Vec::new())
    }
}
impl Iterator for ScoredEdgeTripleIter {
    type Item = (u64, u64, u64, f64);
    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next()
    }
}

pub struct VectorScoredIdIter {
    inner: ScoredIdIter,
    _vector_owner: Arc<thin_vec::ThinVec<f32>>,
}
impl VectorScoredIdIter {
    #[must_use]
    pub fn empty(vector: Arc<thin_vec::ThinVec<f32>>) -> Self {
        Self {
            inner: IndexResultsIter::empty_scored(),
            _vector_owner: vector,
        }
    }
    fn from_vec(
        values: Vec<(u64, f64)>,
        vector: Arc<thin_vec::ThinVec<f32>>,
    ) -> Self {
        Self {
            inner: IndexResultsIter::from_vec(values),
            _vector_owner: vector,
        }
    }
}
impl Iterator for VectorScoredIdIter {
    type Item = (u64, f64);
    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next()
    }
}

pub struct VectorScoredEdgeTripleIter {
    inner: ScoredEdgeTripleIter,
    _vector_owner: Arc<thin_vec::ThinVec<f32>>,
}
impl VectorScoredEdgeTripleIter {
    #[must_use]
    pub fn empty(vector: Arc<thin_vec::ThinVec<f32>>) -> Self {
        Self {
            inner: ScoredEdgeTripleIter::empty(),
            _vector_owner: vector,
        }
    }
    fn from_vec(
        values: Vec<(u64, u64, u64, f64)>,
        vector: Arc<thin_vec::ThinVec<f32>>,
    ) -> Self {
        Self {
            inner: ScoredEdgeTripleIter::from_vec(values),
            _vector_owner: vector,
        }
    }
}
impl Iterator for VectorScoredEdgeTripleIter {
    type Item = (u64, u64, u64, f64);
    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next()
    }
}

pub struct Document {
    id: u64,
    edge: Option<(u64, u64, u64)>,
    values: Vec<(Arc<str>, Value)>,
}
impl Document {
    #[must_use]
    pub fn new(id: u64) -> Self {
        Self {
            id,
            edge: None,
            values: Vec::new(),
        }
    }
    #[must_use]
    pub fn new_edge(src: u64, dst: u64, edge_id: u64) -> Self {
        Self {
            id: edge_id,
            edge: Some((src, dst, edge_id)),
            values: Vec::new(),
        }
    }
    #[must_use]
    pub const fn id(&self) -> u64 {
        self.id
    }
    pub fn set(&mut self, field: &Field, value: &Value) {
        if value_matches_field(field.ty, value) {
            match self.values.iter_mut().find(|(name, _)| **name == *field.key) {
                Some((_, held)) => *held = value.clone(),
                None => self.values.push((Arc::clone(&field.key), value.clone())),
            }
        }
    }
}

#[derive(Debug, Default, Clone)]
struct PendingSlots {
    current_generation: u64,
    current_pending: i32,
    stale_pending: i32,
}

pub struct Index {
    id: u64,
    ready: bool,
    fields: HashMap<Arc<String>, Vec<Arc<Field>>>,
    field_order: Vec<Arc<String>>,
    pending_slots: Arc<Mutex<PendingSlots>>,
    progress: AtomicU64,
    total: AtomicU64,
    language: Option<Arc<String>>,
    stopwords: Option<Vec<Arc<String>>>,
    store: Arc<RwLock<NativeStore>>,
}

/// An index's documents and counters at one moment (see [`Index::contents`]).
struct IndexContents {
    store: NativeStore,
    pending: PendingSlots,
    progress: (u64, u64),
}

impl Default for Index {
    fn default() -> Self {
        static NEXT_INDEX_ID: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_INDEX_ID.fetch_add(1, Ordering::Relaxed);
        Self {
            id,
            ready: false,
            fields: HashMap::new(),
            field_order: Vec::new(),
            pending_slots: Arc::new(Mutex::new(PendingSlots {
                current_generation: id,
                current_pending: 0,
                stale_pending: 0,
            })),
            progress: AtomicU64::new(0),
            total: AtomicU64::new(0),
            language: None,
            stopwords: None,
            store: Arc::new(RwLock::new(NativeStore::default())),
        }
    }
}

impl Index {
    #[must_use]
    pub const fn id(&self) -> u64 { self.id }

    pub fn bump_id(&mut self) {
        static NEXT_INDEX_ID: AtomicU64 = AtomicU64::new(u64::MAX / 2);
        self.id = NEXT_INDEX_ID.fetch_add(1, Ordering::Relaxed);
        let mut slots = self.pending_slots.lock();
        slots.stale_pending += slots.current_pending;
        slots.current_generation = self.id;
        slots.current_pending = 0;
    }

    #[must_use]
    pub fn clone_for_update(&self) -> Self {
        Self {
            id: self.id,
            ready: self.ready,
            fields: self.fields.clone(),
            field_order: self.field_order.clone(),
            pending_slots: self.pending_slots.clone(),
            progress: AtomicU64::new(self.progress.load(Ordering::Relaxed)),
            total: AtomicU64::new(self.total.load(Ordering::Relaxed)),
            language: self.language.clone(),
            stopwords: self.stopwords.clone(),
            store: self.store.clone(),
        }
    }

    /// This index as it stands, for a graph version to keep: later changes to this one do not show in it. It has its own
    /// pending counter too: were the counter shared, a view taken while the index was still being built would call itself
    /// complete when the building ended, without the documents that came after.
    #[must_use]
    pub fn frozen(&self) -> Self {
        Self {
            pending_slots: Arc::new(Mutex::new(self.pending_slots.lock().clone())),
            store: Arc::new(RwLock::new(self.store.read().clone())),
            ..self.clone_for_update()
        }
    }

    /// What `restore_contents` needs to put this index back as it is now.
    fn contents(&self) -> IndexContents {
        IndexContents { store: self.store.read().clone(), pending: self.pending_slots.lock().clone(), progress: self.progress() }
    }

    fn restore_contents(&self, was: &IndexContents) {
        *self.store.write() = was.store.clone();
        *self.pending_slots.lock() = was.pending.clone();
        self.set_progress(was.progress.0, was.progress.1);
    }

    #[must_use]
    pub const fn has_rs_index(&self) -> bool { self.ready }

    pub fn create_rs_index(
        &mut self,
        _label: &Arc<String>,
        _stopwords: Option<&Vec<Arc<String>>>,
        _language: Option<&Arc<String>>,
    ) -> Result<(), String> {
        self.ready = true;
        Ok(())
    }

    pub fn register_fields(
        &self,
        _fields: &HashMap<Arc<String>, Vec<Arc<Field>>>,
        _field_options: Option<&TextIndexOptions>,
    ) -> Result<(), String> {
        Ok(())
    }

    pub fn add_document(&self, doc: &mut Document) {
        let document = NativeDocument {
            id: doc.id,
            edge: doc.edge,
            values: std::mem::take(&mut doc.values).into_boxed_slice(),
        };
        self.store.write().upsert(document, &self.fields);
    }

    pub fn delete_document(&self, id: u64) {
        self.store.write().remove(id, &self.fields);
    }

    pub fn delete_edge_document(&self, _src: u64, _dst: u64, edge_id: u64) {
        self.store.write().remove(edge_id, &self.fields);
    }

    /// The entities a query matches. With `first` = (k, descending), a range of strings gives the entities of its first keys
    /// in that direction, stopping after the key that brings them to k: enough for a sort by the key that keeps k rows,
    /// ties included. Any other query gives everything (numbers and booleans share an order here that they do not in a sort).
    pub fn query(&self, query: IndexQuery<Value>, first: Option<(usize, bool)>) -> IdIter {
        let store = self.store.read();
        if let (Some((enough, descending)), IndexQuery::Range { key, min, max, include_min, include_max }) = (first, &query)
            && let Some(field) = self.range_field_name(key)
            && let Some((min, max)) = match (min, max) {
                (Some(Value::String(a)), Some(Value::String(b))) => Some((Some(a.as_str()), Some(b.as_str()))),
                (Some(Value::String(a)), None) => Some((Some(a.as_str()), None)),
                (None, Some(Value::String(b))) => Some((None, Some(b.as_str()))),
                _ => None,
            }
        {
            return IndexResultsIter::from_vec(store::first_in_range(
                &store.scalar_string, field, min, max, *include_min, *include_max, enough, descending,
            ));
        }
        let ids = self.query_ids(&store, &query);
        IndexResultsIter::from_vec(ids.into_iter().collect())
    }

    pub fn query_edges(&self, query: IndexQuery<Value>) -> EdgeTripleIter {
        let store = self.store.read();
        let mut out: Vec<(u64, u64, u64)> = self
            .query_ids(&store, &query)
            .into_iter()
            .filter_map(|id| store.docs.get(&id).and_then(|doc| doc.edge))
            .collect();
        out.sort_unstable_by_key(|triple| triple.2);
        EdgeTripleIter::from_vec(out)
    }

    pub fn fulltext_query(&self, query: &str) -> Result<ScoredIdIter, String> {
        let store = self.store.read();
        let scores = self.fulltext_scores(&store, query);
        let mut out: Vec<(u64, f64)> = scores.into_iter().collect();
        out.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(CmpOrdering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        Ok(IndexResultsIter::from_vec(out))
    }

    pub fn fulltext_query_edges(&self, query: &str) -> Result<ScoredEdgeTripleIter, String> {
        let store = self.store.read();
        let mut out: Vec<(u64, u64, u64, f64)> = self
            .fulltext_scores(&store, query)
            .into_iter()
            .filter_map(|(id, score)| {
                store
                    .docs
                    .get(&id)
                    .and_then(|doc| doc.edge)
                    .map(|edge| (edge.0, edge.1, edge.2, score))
            })
            .collect();
        out.sort_by(|a, b| {
            b.3.partial_cmp(&a.3)
                .unwrap_or(CmpOrdering::Equal)
                .then_with(|| a.2.cmp(&b.2))
        });
        Ok(ScoredEdgeTripleIter::from_vec(out))
    }

    fn query_ids(
        &self,
        store: &NativeStore,
        query: &IndexQuery<Value>,
    ) -> BTreeSet<u64> {
        match query {
            IndexQuery::Equal { key, value } => {
                let Some(field) = self.range_field_name(key) else {
                    return BTreeSet::new();
                };
                if let Value::String(value) = value {
                    return store::equal(&store.scalar_string, field, value.as_str());
                }
                if let Some(numeric) = NumericKey::from_value(value) {
                    return store::equal(&store.scalar_numeric, field, &numeric);
                }
                if let Value::Point(point) = value {
                    return store
                        .points
                        .get(field)
                        .into_iter()
                        .flat_map(|points| points.iter())
                        .filter_map(|(&id, actual)| (actual == point).then_some(id))
                        .collect();
                }
                BTreeSet::new()
            }
            IndexQuery::Range {
                key,
                min,
                max,
                include_min,
                include_max,
            } => {
                let Some(field) = self.range_field_name(key) else {
                    return BTreeSet::new();
                };
                if min.as_ref().is_some_and(|v| matches!(v, Value::String(_)))
                    || max.as_ref().is_some_and(|v| matches!(v, Value::String(_)))
                {
                    let min = match min {
                        Some(Value::String(value)) => Some(value.as_str()),
                        None => None,
                        _ => return BTreeSet::new(),
                    };
                    let max = match max {
                        Some(Value::String(value)) => Some(value.as_str()),
                        None => None,
                        _ => return BTreeSet::new(),
                    };
                    store::range::<_, str>(
                        &store.scalar_string,
                        field,
                        min,
                        max,
                        *include_min,
                        *include_max,
                    )
                } else {
                    let min = match min {
                        Some(value) => match NumericKey::from_value(value) {
                            Some(key) => Some(key),
                            None => return BTreeSet::new(),
                        },
                        None => None,
                    };
                    let max = match max {
                        Some(value) => match NumericKey::from_value(value) {
                            Some(key) => Some(key),
                            None => return BTreeSet::new(),
                        },
                        None => None,
                    };
                    store::range(
                        &store.scalar_numeric,
                        field,
                        min.as_ref(),
                        max.as_ref(),
                        *include_min,
                        *include_max,
                    )
                }
            }
            IndexQuery::And(children) => {
                let mut sets: Vec<BTreeSet<u64>> =
                    children.iter().map(|child| self.query_ids(store, child)).collect();
                sets.sort_by_key(BTreeSet::len);
                let mut sets = sets.into_iter();
                let Some(mut out) = sets.next() else {
                    return BTreeSet::new();
                };
                for rhs in sets {
                    out.retain(|id| rhs.contains(id));
                    if out.is_empty() {
                        break;
                    }
                }
                out
            }
            IndexQuery::Or(children) => {
                let mut out = BTreeSet::new();
                for child in children {
                    out.extend(self.query_ids(store, child));
                }
                out
            }
            IndexQuery::Point { key, point, radius } => {
                let Some(field) = self.range_field_name(key) else {
                    return BTreeSet::new();
                };
                let (Value::Point(center), Some(radius)) = (point, numeric_value(radius)) else {
                    return BTreeSet::new();
                };
                if radius < 0.0 || !radius.is_finite() {
                    return BTreeSet::new();
                }
                store
                    .points
                    .get(field)
                    .into_iter()
                    .flat_map(|points| points.iter())
                    .filter_map(|(&id, actual)| {
                        (center.distance(actual) <= radius).then_some(id)
                    })
                    .collect()
            }
            IndexQuery::InList {
                key,
                list: Value::List(items),
            } => {
                let mut out = BTreeSet::new();
                for item in items.iter() {
                    out.extend(self.query_ids(
                        store,
                        &IndexQuery::Equal {
                            key: Arc::clone(key),
                            value: item.clone(),
                        },
                    ));
                }
                out
            }
            IndexQuery::ArrayContains { key, value } => {
                let Some(field) = self.range_field_name(key) else {
                    return BTreeSet::new();
                };
                if let Value::String(value) = value {
                    return store::equal(&store.array_string, field, value.as_str());
                }
                if let Some(numeric) = NumericKey::from_value(value) {
                    return store::equal(&store.array_numeric, field, &numeric);
                }
                BTreeSet::new()
            }
            _ => BTreeSet::new(),
        }
    }

    fn range_field_name(&self, attr: &Arc<String>) -> Option<&str> {
        self.fields
            .get(attr)?
            .iter()
            .find(|field| field.ty == IndexType::Range)
            .map(|field| &*field.key)
    }

    fn fulltext_scores(
        &self,
        store: &NativeStore,
        query: &str,
    ) -> HashMap<u64, f64> {
        let groups = query_groups(query, self.stopwords.as_ref());

        // Prefix queries need the original token text. The optimized postings
        // may contain stemmed or phonetic keys depending on field options, so
        // use the exact document scorer for wildcard terms rather than guessing
        // from transformed postings. Non-prefix queries stay on the fast path.
        if groups.iter().flatten().any(|term| term.ends_with('*')) {
            return store
                .docs
                .values()
                .filter_map(|doc| {
                    let score = self.fulltext_score(doc, query);
                    (score > 0.0).then_some((doc.id, score))
                })
                .collect();
        }

        let mut best = HashMap::<u64, f64>::new();

        for group in groups {
            let mut terms = group.into_iter();
            let Some(first) = terms.next() else {
                continue;
            };
            let mut group_scores = store.fulltext_term_scores(&first);

            for term in terms {
                let rhs = store.fulltext_term_scores(&term);
                group_scores.retain(|id, score| {
                    if let Some(rhs_score) = rhs.get(id) {
                        *score += rhs_score;
                        true
                    } else {
                        false
                    }
                });
                if group_scores.is_empty() {
                    break;
                }
            }

            for (id, score) in group_scores {
                best.entry(id)
                    .and_modify(|current| *current = current.max(score))
                    .or_insert(score);
            }
        }

        best
    }

    pub fn vector_query(
        &self,
        field: &str,
        vector: Arc<thin_vec::ThinVec<f32>>,
        k: usize,
    ) -> Result<VectorScoredIdIter, String> {
        let Some(meta) = self.vector_field(field) else {
            return Ok(VectorScoredIdIter::empty(vector));
        };
        if let Some(opts) = meta.vector_options()
            && opts.dimension > 0
            && opts.dimension as usize != vector.len()
        {
            return Err(format!(
                "Vector dimension mismatch, expected {} but got {}",
                opts.dimension,
                vector.len()
            ));
        }

        let metric = meta
            .vector_options()
            .and_then(|options| options.similarity_function.as_deref());
        let field_name = &*meta.key;
        let store = self.store.read();

        if let Some(err) = store.vector_errors.get(field_name) {
            return Err(format!("native HNSW index {field_name}: {err}"));
        }
        let Some(index) = store.vectors.get(field_name) else {
            return Ok(VectorScoredIdIter::empty(vector));
        };
        if k == 0 || index.len() == 0 {
            return Ok(VectorScoredIdIter::empty(vector));
        }

        let matches = index
            .search(vector.as_slice(), k)
            .map_err(|e| format!("HNSW vector search failed: {e}"))?;

        let mut out = Vec::with_capacity(matches.len());
        for id in matches {
            let Some(doc) = store.docs.get(&id) else {
                continue;
            };
            let Some(Value::VecF32(candidate)) = doc.value(field_name) else {
                continue;
            };
            let Some(distance) =
                vec_distance::distance(metric, vector.as_slice(), candidate.as_slice())
            else {
                return Err("Vector distance computation failed".to_string());
            };
            out.push((id, distance));
        }
        out.sort_by(|a, b| {
            a.1.partial_cmp(&b.1)
                .unwrap_or(CmpOrdering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        out.truncate(k);
        Ok(VectorScoredIdIter::from_vec(out, vector))
    }

    pub fn vector_query_edges(
        &self,
        field: &str,
        vector: Arc<thin_vec::ThinVec<f32>>,
        k: usize,
    ) -> Result<VectorScoredEdgeTripleIter, String> {
        let Some(meta) = self.vector_field(field) else {
            return Ok(VectorScoredEdgeTripleIter::empty(vector));
        };
        if let Some(opts) = meta.vector_options()
            && opts.dimension > 0
            && opts.dimension as usize != vector.len()
        {
            return Err(format!(
                "Vector dimension mismatch, expected {} but got {}",
                opts.dimension,
                vector.len()
            ));
        }

        let metric = meta
            .vector_options()
            .and_then(|options| options.similarity_function.as_deref());
        let field_name = &*meta.key;
        let store = self.store.read();

        if let Some(err) = store.vector_errors.get(field_name) {
            return Err(format!("native HNSW index {field_name}: {err}"));
        }
        let Some(index) = store.vectors.get(field_name) else {
            return Ok(VectorScoredEdgeTripleIter::empty(vector));
        };
        if k == 0 || index.len() == 0 {
            return Ok(VectorScoredEdgeTripleIter::empty(vector));
        }

        let matches = index
            .search(vector.as_slice(), k)
            .map_err(|e| format!("HNSW edge vector search failed: {e}"))?;

        let mut out = Vec::with_capacity(matches.len());
        for id in matches {
            let Some(doc) = store.docs.get(&id) else {
                continue;
            };
            let Some(edge) = doc.edge else {
                continue;
            };
            let Some(Value::VecF32(candidate)) = doc.value(field_name) else {
                continue;
            };
            let Some(distance) =
                vec_distance::distance(metric, vector.as_slice(), candidate.as_slice())
            else {
                return Err("Vector distance computation failed".to_string());
            };
            out.push((edge.0, edge.1, edge.2, distance));
        }
        out.sort_by(|a, b| {
            a.3.partial_cmp(&b.3)
                .unwrap_or(CmpOrdering::Equal)
                .then_with(|| a.2.cmp(&b.2))
        });
        out.truncate(k);
        Ok(VectorScoredEdgeTripleIter::from_vec(out, vector))
    }

    fn vector_field(&self, attr: &str) -> Option<&Field> {
        self.fields
            .get(&Arc::new(attr.to_string()))?
            .iter()
            .find(|f| f.ty == IndexType::Vector)
            .map(Arc::as_ref)
    }

    fn range_value<'a>(&self, doc: &'a NativeDocument, attr: &Arc<String>) -> Option<&'a Value> {
        let field = self.fields.get(attr)?
            .iter()
            .find(|f| f.ty == IndexType::Range)?;
        doc.value(&field.key)
    }

    fn matches_query(&self, doc: &NativeDocument, query: &IndexQuery<Value>) -> bool {
        match query {
            IndexQuery::Equal { key, value } => self
                .range_value(doc, key)
                .is_some_and(|actual| values_equal(actual, value)),
            IndexQuery::Range {
                key,
                min,
                max,
                include_min,
                include_max,
            } => self.range_value(doc, key).is_some_and(|actual| {
                value_in_range(actual, min.as_ref(), max.as_ref(), *include_min, *include_max)
            }),
            IndexQuery::And(children) => children.iter().all(|q| self.matches_query(doc, q)),
            IndexQuery::Or(children) => children.iter().any(|q| self.matches_query(doc, q)),
            IndexQuery::Point { key, point, radius } => {
                let (Some(Value::Point(actual)), Value::Point(center), Some(r)) = (
                    self.range_value(doc, key),
                    point,
                    numeric_value(radius),
                ) else {
                    return false;
                };
                r >= 0.0 && r.is_finite() && center.distance(actual) <= r
            }
            IndexQuery::InList { key, list: Value::List(items) } => self
                .range_value(doc, key)
                .is_some_and(|actual| items.iter().any(|candidate| values_equal(actual, candidate))),
            IndexQuery::ArrayContains { key, value } => {
                let Some(Value::List(items)) = self.range_value(doc, key) else {
                    return false;
                };
                items.iter().any(|candidate| values_equal(candidate, value))
            }
            _ => false,
        }
    }

    fn fulltext_score(&self, doc: &NativeDocument, query: &str) -> f64 {
        let groups = query_groups(query, self.stopwords.as_ref());
        if groups.is_empty() {
            return 0.0;
        }
        let mut best: f64 = 0.0;
        for group in groups {
            let mut score = 0.0;
            let mut all_matched = true;
            for term in &group {
                let mut term_score: f64 = 0.0;
                for fields in self.fields.values() {
                    for field in fields.iter().filter(|f| f.ty == IndexType::Fulltext) {
                        let Some(Value::String(text)) =
                            doc.value(&field.key)
                        else {
                            continue;
                        };
                        let opts = field.options();
                        let weight = opts.and_then(|o| o.weight).unwrap_or(1.0);
                        let nostem = opts.and_then(|o| o.nostem).unwrap_or(false);
                        let phonetic = opts
                            .and_then(|o| o.phonetic.as_deref())
                            .is_some_and(|p| !p.is_empty());
                        let tokens = tokenize(text);
                        for token in tokens {
                            let prefix = term.strip_suffix('*');
                            let matched = if let Some(prefix) = prefix {
                                token.starts_with(prefix)
                            } else if phonetic {
                                soundex(&token) == soundex(term)
                            } else if nostem {
                                token == *term
                            } else {
                                stem(&token) == stem(term)
                            };
                            if matched {
                                term_score += weight;
                            }
                        }
                    }
                }
                if term_score == 0.0 {
                    all_matched = false;
                    break;
                }
                score += term_score;
            }
            if all_matched {
                best = best.max(score);
            }
        }
        best
    }

    #[must_use]
    pub fn has_fulltext_field(&self) -> bool {
        self.fields.values().any(|fields| fields.iter().any(|f| f.ty == IndexType::Fulltext))
    }
    #[must_use]
    pub fn contains_field(&self, attr: &Arc<String>) -> bool { self.fields.contains_key(attr) }
    #[must_use]
    pub fn has_field_with_type(&self, attr: &Arc<String>, ty: &IndexType) -> bool {
        self.fields.get(attr).is_some_and(|v| v.iter().any(|f| f.ty == *ty))
    }
    #[must_use]
    pub fn get_fields(&self, attr: &Arc<String>) -> Option<&Vec<Arc<Field>>> { self.fields.get(attr) }
    pub fn add_field_to_existing(&mut self, attr: &Arc<String>, field: Arc<Field>) {
        if let Some(fields) = self.fields.get_mut(attr) {
            fields.push(field);
            self.store.write().rebuild(&self.fields);
        }
    }
    pub fn insert_field(&mut self, attr: Arc<String>, field: Arc<Field>) {
        if !self.fields.contains_key(&attr) {
            self.field_order.push(attr.clone());
        }
        self.fields.insert(attr, vec![field]);
        self.store.write().rebuild(&self.fields);
    }
    pub fn remove_field(&mut self, attr: &Arc<String>) -> bool {
        let removed = self.fields.remove(attr).is_some();
        if removed {
            self.field_order.retain(|a| a != attr);
            self.store.write().rebuild(&self.fields);
        }
        removed
    }
    pub fn retain_fields(&mut self, attr: &Arc<String>, ty: &IndexType) {
        let mut changed = false;
        if let Some(fields) = self.fields.get_mut(attr) {
            let before = fields.len();
            fields.retain(|f| f.ty != *ty);
            changed = fields.len() != before;
            if fields.is_empty() {
                self.fields.remove(attr);
                self.field_order.retain(|a| a != attr);
            }
        }
        if changed {
            self.store.write().rebuild(&self.fields);
        }
    }
    #[must_use]
    pub fn is_empty(&self) -> bool { self.fields.is_empty() }
    #[must_use]
    pub fn field_keys(&self) -> Vec<Arc<String>> { self.fields.keys().cloned().collect() }
    #[must_use]
    pub const fn fields(&self) -> &HashMap<Arc<String>, Vec<Arc<Field>>> { &self.fields }
    #[must_use]
    pub fn field_order(&self) -> &[Arc<String>] { &self.field_order }
    pub fn all_fields(&self) -> impl Iterator<Item=&Arc<Field>> { self.fields.values().flat_map(|f| f.iter()) }

    #[must_use]
    pub fn is_operational(&self) -> bool { self.pending_count() == 0 }
    pub fn set_progress(&self, progress: u64, total: u64) {
        self.progress.store(progress, Ordering::Relaxed);
        self.total.store(total, Ordering::Relaxed);
    }
    #[must_use]
    pub fn progress(&self) -> (u64, u64) {
        (self.progress.load(Ordering::Relaxed), self.total.load(Ordering::Relaxed))
    }
    pub fn increment_pending_for_generation(&self, generation_id: u64) -> i32 {
        let mut slots = self.pending_slots.lock();
        if generation_id == slots.current_generation {
            let prev=slots.current_pending; slots.current_pending += 1; prev
        } else {
            let prev=slots.stale_pending; slots.stale_pending += 1; prev
        }
    }
    pub fn try_decrement_pending_for_generation(&self, generation_id: u64) -> i32 {
        let mut slots = self.pending_slots.lock();
        let value = if generation_id == slots.current_generation {
            &mut slots.current_pending
        } else {
            &mut slots.stale_pending
        };
        let prev=*value;
        if prev>0 { *value-=1; }
        prev
    }
    #[must_use]
    pub fn pending_count_for_generation(&self, generation_id: u64) -> i32 {
        let slots=self.pending_slots.lock();
        if generation_id==slots.current_generation { slots.current_pending } else { slots.stale_pending }
    }
    #[must_use]
    pub fn pending_count(&self) -> i32 { self.pending_slots.lock().current_pending }
    #[must_use]
    pub const fn language(&self) -> Option<&Arc<String>> { self.language.as_ref() }
    pub fn set_language(&mut self, language: Option<Arc<String>>) { self.language=language; }
    #[must_use]
    pub const fn stopwords(&self) -> Option<&Vec<Arc<String>>> { self.stopwords.as_ref() }
    pub fn set_stopwords(&mut self, stopwords: Option<Vec<Arc<String>>>) { self.stopwords=stopwords; }

    #[must_use]
    pub fn memory_usage(&self) -> usize {
        self.store.read().doc_bytes()
    }
    #[must_use]
    pub fn index_count(&self) -> usize { self.fields.values().map(Vec::len).sum() }

    pub fn recreate_index(&mut self, _label: &Arc<String>) -> Result<(), String> {
        // Publish a fresh backing store for the new generation. Older Index
        // generations keep their Arc and therefore retain a stable read snapshot.
        self.store = Arc::new(RwLock::new(NativeStore::default()));
        self.ready = true;
        self.bump_id();
        Ok(())
    }

    #[must_use]
    pub const fn int_loses_f64_precision(i: i64) -> bool {
        i.unsigned_abs() & 0x7FF0_0000_0000_0000 != 0
    }
}

fn value_matches_field(ty: IndexType, value: &Value) -> bool {
    match ty {
        IndexType::Range => matches!(
            value,
            Value::Bool(_) | Value::Int(_) | Value::Float(_) | Value::String(_)
                | Value::List(_) | Value::Point(_)
        ),
        IndexType::Fulltext => matches!(value, Value::String(_)),
        IndexType::Vector => matches!(value, Value::VecF32(_)),
    }
}

fn numeric_value(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(v) => Some(f64::from(*v)),
        Value::Int(v) => Some(*v as f64),
        Value::Float(v) => Some(*v),
        Value::Datetime(v) | Value::Date(v) | Value::Time(v) | Value::Duration(v) => Some(*v as f64),
        _ => None,
    }
}

fn values_equal(a: &Value, b: &Value) -> bool {
    if let (Some(a), Some(b)) = (numeric_value(a), numeric_value(b)) {
        return a == b;
    }
    match (a,b) {
        (Value::String(a), Value::String(b)) => a == b,
        (Value::Point(a), Value::Point(b)) => a == b,
        (Value::Bool(a), Value::Bool(b)) => a == b,
        _ => false,
    }
}

fn value_in_range(
    actual: &Value,
    min: Option<&Value>,
    max: Option<&Value>,
    include_min: bool,
    include_max: bool,
) -> bool {
    if matches!(actual, Value::String(_)) {
        let Value::String(actual) = actual else { return false; };
        let min_ok = match min {
            None => true,
            Some(Value::String(v)) => if include_min { actual.as_str() >= v.as_str() } else { actual.as_str() > v.as_str() },
            _ => false,
        };
        let max_ok = match max {
            None => true,
            Some(Value::String(v)) => if include_max { actual.as_str() <= v.as_str() } else { actual.as_str() < v.as_str() },
            _ => false,
        };
        return min_ok && max_ok;
    }
    let Some(actual)=numeric_value(actual) else { return false; };
    let min_ok = match min.and_then(numeric_value) {
        None if min.is_none() => true,
        Some(v) => if include_min { actual >= v } else { actual > v },
        None => false,
    };
    let max_ok = match max.and_then(numeric_value) {
        None if max.is_none() => true,
        Some(v) => if include_max { actual <= v } else { actual < v },
        None => false,
    };
    min_ok && max_ok
}

fn tokenize(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn query_groups(query: &str, stopwords: Option<&Vec<Arc<String>>>) -> Vec<Vec<String>> {
    let stop: HashSet<String> = stopwords
        .map(|v| v.iter().map(|s| s.to_lowercase()).collect())
        .unwrap_or_default();

    query
        .split('|')
        .map(|group| {
            group
                .split(|c: char| !c.is_alphanumeric() && c != '*')
                .filter_map(|raw| {
                    let prefix = raw.ends_with('*');
                    let base = raw.trim_end_matches('*').to_lowercase();
                    if base.is_empty() || stop.contains(&base) {
                        None
                    } else if prefix {
                        Some(format!("{base}*"))
                    } else {
                        Some(base)
                    }
                })
                .collect::<Vec<_>>()
        })
        .filter(|terms| !terms.is_empty())
        .collect()
}

fn stem(token: &str) -> String {
    for suffix in ["ingly","edly","ing","ed","es","s"] {
        if token.len() > suffix.len()+2 && token.ends_with(suffix) {
            return token[..token.len()-suffix.len()].to_string();
        }
    }
    token.to_string()
}

fn soundex(word: &str) -> String {
    let mut chars=word.chars().filter(|c| c.is_ascii_alphabetic());
    let Some(first)=chars.next() else { return String::new(); };
    fn code(c: char)->char {
        match c.to_ascii_lowercase() {
            'b'|'f'|'p'|'v'=>'1',
            'c'|'g'|'j'|'k'|'q'|'s'|'x'|'z'=>'2',
            'd'|'t'=>'3',
            'l'=>'4',
            'm'|'n'=>'5',
            'r'=>'6',
            _=>'0',
        }
    }
    let mut out=String::with_capacity(4);
    out.push(first.to_ascii_uppercase());
    let mut prev=code(first);
    for c in chars {
        let v=code(c);
        if v!='0' && v!=prev { out.push(v); }
        prev=v;
        if out.len()==4 { break; }
    }
    while out.len()<4 { out.push('0'); }
    out
}

#[cfg(test)]
mod temporal_tests {
    use super::*;

    #[test]
    fn temporals_are_not_indexed_as_numbers() {
        let field = Field::new(CString::new("v").unwrap(), IndexType::Range, None);
        for v in [Value::Date(86_400), Value::Datetime(5), Value::Time(5), Value::Duration(5)] {
            let mut doc = Document::new(1);
            doc.set(&field, &v);
            assert!(doc.values.is_empty(), "{v:?} must not be indexed");
            assert!(NumericKey::from_value(&v).is_none());
        }
        // A temporal inside a list is skipped too; numbers still index.
        assert!(NumericKey::from_value(&Value::Int(5)).is_some());
        assert!(NumericKey::from_value(&Value::Bool(true)).is_some());
    }
}

#[cfg(test)]
mod vector_dimension_tests {
    use super::*;

    #[test]
    fn a_wrong_dimension_vector_is_skipped_not_fatal_to_the_index() {
        let field = Arc::new(Field::new_with_vector_options(
            CString::new("emb").unwrap(),
            IndexType::Vector,
            VectorIndexOptions {
                dimension: 3,
                similarity_function: Some("euclidean".to_string()),
                ..Default::default()
            },
        ));
        let mut index = Index::default();
        index.insert_field(Arc::new("emb".to_string()), field.clone());
        let vec = |v: &[f32]| Value::VecF32(Arc::new(v.iter().copied().collect()));
        for (id, v) in [(1u64, vec(&[1.0, 0.0, 0.0])), (2, vec(&[1.0, 0.0])), (3, vec(&[0.0, 1.0, 0.0]))] {
            let mut doc = Document::new(id);
            doc.set(&field, &v);
            index.add_document(&mut doc);
        }
        let query = Arc::new([1.0f32, 0.0, 0.0].into_iter().collect());
        let hits: Vec<u64> = index
            .vector_query("emb", query, 10)
            .expect("one bad vector must not poison the index")
            .map(|(id, _)| id)
            .collect();
        assert_eq!(hits, vec![1, 3]);
    }
}

#[cfg(test)]
mod range_bound_tests {
    use super::store::range_is_empty;
    use std::collections::BTreeMap;
    use std::ops::Bound::{Excluded, Included, Unbounded};

    #[test]
    fn equal_bounds_with_an_exclusion_are_empty_not_a_panic() {
        let map: BTreeMap<i64, ()> = (0..10).map(|k| (k, ())).collect();
        let cases = [
            (Excluded(5), Excluded(5), true),
            (Included(5), Excluded(5), true),
            (Excluded(5), Included(5), true),
            (Included(5), Included(5), false),
            (Included(6), Included(5), true),
            (Excluded(6), Excluded(5), true),
            (Included(4), Excluded(6), false),
            (Unbounded, Excluded(5), false),
            (Excluded(5), Unbounded, false),
        ];
        for (lower, upper, empty) in cases {
            assert_eq!(range_is_empty(&lower, &upper), empty, "{lower:?}..{upper:?}");
            if !empty {
                // Every non-empty verdict must be safe to hand to BTreeMap.
                let _ = map.range((lower, upper)).count();
            }
        }
    }
}
